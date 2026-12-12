//! One worker owns the Downloads journal for a host lease. Only MediaStore
//! operations cross the JNI boundary; a private receipt never proves publication.
#[cfg(feature = "host-runtime")]
use miocube_native::file_transfer::{FileState, FileTaskStatus};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::host_ipc::{FileStateDto as FileState, FileTaskStatusDto as FileTaskStatus};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use DownloadExportStage as Stage;
use DownloadExportState as State;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DownloadExportStage {
    ReadSource,
    Reserve,
    Copy,
    Publish,
    Journal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DownloadExportState {
    PrivateReceived {
        retry: Option<Retry>,
    },
    Reserved {
        pending_uri: String,
        candidate_name: String,
        retry: Option<Retry>,
    },
    Copied {
        pending_uri: String,
        // Older failed publish records retained only the URI, not the copy details.
        candidate_name: Option<String>,
        bytes: Option<u64>,
        confirmation: Option<Retry>,
    },
    Published {
        uri: String,
        display_name: String,
        relative_path: String,
    },
    Failed {
        stage: DownloadExportStage,
        error: String,
        pending_uri: Option<String>,
        cleanup_attempted: bool,
    },
}

// Persist a wall-clock deadline, not a process-local Instant. A clock rollback
// must not strand an export longer than the maximum retry interval.
const MAX_DELAY: u64 = 60;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Retry {
    pub(crate) reason: String,
    delay: u64,
    retry_at: u64,
}

impl Retry {
    fn next(previous: Option<&Self>, reason: &str, now: u64) -> Self {
        let delay = previous.map_or(2, |retry| (retry.delay * 2).min(MAX_DELAY));
        Self {
            reason: crate::sanitize_diagnostic_text(reason),
            delay,
            retry_at: now.saturating_add(delay),
        }
    }

    fn waiting(&self, now: u64) -> bool {
        (1..=self.delay).contains(&self.retry_at.saturating_sub(now))
    }

    fn to_json(&self) -> Value {
        json!({"reason": self.reason, "delay": self.delay, "retry_at": self.retry_at})
    }

    // Old Copied records have no deadline. Never discard a valid URI over
    // missing or damaged scheduling metadata.
    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            reason: value["reason"].as_str()?.to_owned(),
            delay: value["delay"].as_u64()?.clamp(1, MAX_DELAY),
            retry_at: value["retry_at"].as_u64()?,
        })
    }
}

pub(crate) type ExportRecords = BTreeMap<String, DownloadExportState>;
pub(crate) type ExportViews = Arc<Mutex<ExportRecords>>;

impl DownloadExportStage {
    fn name(self) -> &'static str {
        match self {
            Self::ReadSource => "read_source",
            Self::Reserve => "reserve",
            Self::Copy => "copy",
            Self::Publish => "publish",
            Self::Journal => "journal",
        }
    }

    fn parse(value: &Value) -> Result<Self, String> {
        for stage in [
            Self::ReadSource,
            Self::Reserve,
            Self::Copy,
            Self::Publish,
            Self::Journal,
        ] {
            if value.as_str() == Some(stage.name()) {
                return Ok(stage);
            }
        }
        Err("invalid export stage".into())
    }
}

pub(super) fn media_uri(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .filter(|uri| uri.starts_with("content://media/"))
        .map(str::to_owned)
        .ok_or_else(|| "invalid MediaStore URI".into())
}

pub(super) fn media_text(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing MediaStore metadata".into())
}

impl DownloadExportState {
    fn to_json(&self) -> Value {
        match self {
            Self::PrivateReceived { retry } => {
                json!({"state": "private_received", "retry": retry.as_ref().map(Retry::to_json)})
            }
            Self::Reserved {
                pending_uri,
                candidate_name,
                retry,
            } => {
                json!({"state": "reserved", "pending_uri": pending_uri, "candidate_name": candidate_name,
                    "retry": retry.as_ref().map(Retry::to_json)})
            }
            Self::Copied {
                pending_uri,
                candidate_name,
                bytes,
                confirmation,
            } => {
                json!({"state": "copied", "pending_uri": pending_uri, "candidate_name": candidate_name,
                    "bytes": bytes, "confirmation": confirmation.as_ref().map(Retry::to_json)})
            }
            Self::Published {
                uri,
                display_name,
                relative_path,
            } => {
                json!({"state": "published", "uri": uri, "display_name": display_name, "relative_path": relative_path})
            }
            Self::Failed {
                stage,
                error,
                pending_uri,
                cleanup_attempted,
            } => {
                json!({"state": "failed", "stage": stage.name(), "error": error, "pending_uri": pending_uri,
                    "cleanup_attempted": cleanup_attempted})
            }
        }
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        match value["state"].as_str() {
            Some("private_received") => Ok(Self::PrivateReceived {
                retry: Retry::from_json(&value["retry"]),
            }),
            Some("reserved") => Ok(Self::Reserved {
                retry: Retry::from_json(&value["retry"]),
                pending_uri: media_uri(&value["pending_uri"])?,
                candidate_name: media_text(&value["candidate_name"])?,
            }),
            Some("copied") => Ok(Self::Copied {
                confirmation: Retry::from_json(&value["confirmation"]),
                pending_uri: media_uri(&value["pending_uri"])?,
                candidate_name: value["candidate_name"].as_str().map(str::to_owned),
                bytes: value["bytes"].as_u64(),
            }),
            Some("published") => Ok(Self::Published {
                uri: media_uri(&value["uri"])?,
                display_name: media_text(&value["display_name"])?,
                relative_path: media_text(&value["relative_path"])?,
            }),
            // The old worker attempted cleanup on *every* publish error, even
            // after a committed update. Confirmed absence never requests cleanup.
            Some("failed")
                if value["stage"] == Stage::Publish.name()
                    && value["cleanup_attempted"] == true
                    && !value["pending_uri"].is_null() =>
            {
                Ok(Self::Copied {
                    pending_uri: media_uri(&value["pending_uri"])?,
                    candidate_name: None,
                    bytes: None,
                    confirmation: None,
                })
            }
            Some("failed") => Ok(Self::Failed {
                stage: DownloadExportStage::parse(&value["stage"])?,
                error: media_text(&value["error"])?,
                pending_uri: if value["pending_uri"].is_null() {
                    None
                } else {
                    Some(media_uri(&value["pending_uri"])?)
                },
                cleanup_attempted: value["cleanup_attempted"]
                    .as_bool()
                    .ok_or("missing cleanup status")?,
            }),
            _ => Err("invalid export journal state".into()),
        }
    }

    fn unfinished_uri(&self) -> Option<&str> {
        match self {
            Self::Reserved { pending_uri, .. } | Self::Copied { pending_uri, .. } => {
                Some(pending_uri)
            }
            _ => None,
        }
    }
}

fn read_export_journal(journal: &Path) -> io::Result<ExportRecords> {
    let bytes = match fs::read(journal) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    let mut records = BTreeMap::new();
    let mut damaged = false;
    match parsed.as_ref().and_then(Value::as_object) {
        Some(entries) => {
            for (id, value) in entries {
                match DownloadExportState::from_json(value) {
                    Ok(state) => {
                        records.insert(id.clone(), state);
                    }
                    Err(_) => damaged = true,
                }
            }
        }
        None => damaged = true,
    }
    if damaged {
        // Reserve a new backup name exclusively; never overwrite another recovery copy.
        let mut suffix = 0u32;
        loop {
            let backup = journal.with_extension(format!("corrupt-{suffix}.json"));
            match fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&backup)
            {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                    write_export_journal(journal, &records)?;
                    eprintln!(
                        "MioCube Downloads index recovered; original: {}",
                        backup.display()
                    );
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => suffix += 1,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(records)
}

fn write_export_journal(journal: &Path, records: &ExportRecords) -> io::Result<()> {
    let tmp = journal.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    let records = records
        .iter()
        .map(|(id, state)| (id.clone(), state.to_json()))
        .collect::<serde_json::Map<String, Value>>();
    serde_json::to_writer(&mut file, &records)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, journal)
}

pub(crate) enum PreparationError {
    Transient(String),
    PermanentError(String),
}

pub(crate) enum Publication {
    Published {
        uri: String,
        display_name: String,
        relative_path: String,
    },
    PendingConfirmation {
        reason: String,
    },
    ConfirmedMissing {
        reason: String,
    },
}

impl Publication {
    // A lost JNI reply, a malformed response and an incomplete readback all
    // leave publication uncertain. Only a successful empty query proves absence.
    pub(crate) fn from_reply(expected: &str, reply: Result<Value, String>) -> Self {
        let value = match reply {
            Ok(value) => value,
            Err(reason) => return Self::PendingConfirmation { reason },
        };
        let reason = value["error"]
            .as_str()
            .unwrap_or("Cannot confirm published Downloads item")
            .to_owned();
        match (value["ok"].as_bool(), value["outcome"].as_str()) {
            (Some(false), Some("confirmed_missing")) => Self::ConfirmedMissing { reason },
            (Some(true), Some("published")) if value["uri"].as_str() == Some(expected) => {
                match (
                    media_text(&value["display_name"]),
                    media_text(&value["relative_path"]),
                ) {
                    (Ok(display_name), Ok(relative_path)) => Self::Published {
                        uri: expected.to_owned(),
                        display_name,
                        relative_path,
                    },
                    _ => Self::PendingConfirmation { reason },
                }
            }
            _ => Self::PendingConfirmation { reason },
        }
    }
}

pub(crate) trait MediaStore {
    fn reconcile(&mut self, keep: &[&str]) -> Result<(), String>;
    fn reserve(&mut self, id: &str, name: &str) -> Result<(String, String), PreparationError>;
    fn copy(&mut self, uri: &str, path: &Path, bytes: u64) -> Result<u64, PreparationError>;
    fn publish(&mut self, uri: &str) -> Publication;
    fn cleanup_pending(&mut self, uri: &str);
}

fn is_download_task(task: &FileTaskStatus) -> bool {
    task.direction == "receive"
        && !task.directory
        && task.state == FileState::Complete
        && task.receipt.is_some()
}

pub(crate) fn snapshot(views: &ExportViews, tasks: &[FileTaskStatus]) -> ExportRecords {
    let mut snapshot = views.lock().unwrap().clone();
    for task in tasks.iter().filter(|task| is_download_task(task)) {
        snapshot
            .entry(task.id.clone())
            .or_insert(State::PrivateReceived { retry: None });
    }
    snapshot
}

fn private_source(task: &FileTaskStatus, root: Option<&Path>) -> Result<PathBuf, String> {
    let receipt = task.receipt.as_ref().expect("complete task receipt");
    if receipt.size > i64::MAX as u64 {
        return Err("Export size exceeds Android Long".into());
    }
    #[cfg(feature = "host-runtime")]
    if !miocube_native::file_transfer::is_basename(&receipt.saved_name) {
        return Err("Invalid receipt file name".into());
    }
    let path = task
        .saved_receive_path()
        .ok_or("Missing private receipt path")?;
    if path.file_name().and_then(|s| s.to_str()) != Some(receipt.saved_name.as_str())
        || !path
            .symlink_metadata()
            .map_err(|e| e.to_string())?
            .is_file()
    {
        return Err("Invalid private receipt path".into());
    }
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if !root.is_some_and(|root| path.starts_with(root)) {
        return Err("Receipt path outside private files".into());
    }
    Ok(path)
}

pub(crate) struct ExportWorker<'a> {
    journal: PathBuf,
    private: Option<PathBuf>,
    views: ExportViews,
    records: ExportRecords,
    loaded: bool,
    reconciled: bool,
    shutdown: &'a AtomicBool,
    now: &'a dyn Fn() -> u64,
}

impl<'a> ExportWorker<'a> {
    pub(crate) fn new(
        profile: &Path,
        private: Option<&Path>,
        views: ExportViews,
        shutdown: &'a AtomicBool,
        now: &'a dyn Fn() -> u64,
    ) -> Self {
        Self {
            journal: profile.join("android-download-exports.json"),
            private: private.and_then(|path| path.canonicalize().ok()),
            views,
            records: BTreeMap::new(),
            loaded: false,
            reconciled: false,
            shutdown,
            now,
        }
    }

    pub(crate) fn poll(&mut self, store: &mut impl MediaStore, tasks: &[FileTaskStatus]) {
        let mut jobs: BTreeMap<_, _> = tasks
            .iter()
            .filter(|task| is_download_task(task))
            .map(|task| (task.id.clone(), Some(task)))
            .collect();
        if !self.loaded {
            match read_export_journal(&self.journal) {
                Ok(records) => {
                    *self.views.lock().unwrap() = records.clone();
                    self.records = records;
                    self.loaded = true;
                }
                Err(error) => {
                    let mut views = self.views.lock().unwrap();
                    for id in jobs.keys() {
                        views.insert(id.clone(), journal_error(&error));
                    }
                    return;
                }
            }
        }
        if !self.reconciled {
            let keep: Vec<_> = self
                .records
                .values()
                .filter_map(State::unfinished_uri)
                .collect();
            match store.reconcile(&keep) {
                Ok(()) => self.reconciled = true,
                Err(error) => eprintln!("MioCube Downloads startup reconciliation: {error}"),
            }
        }
        // Copied is self-contained, including when the transfer has disappeared.
        for (id, state) in &self.records {
            if state.unfinished_uri().is_some() {
                jobs.entry(id.clone()).or_insert(None);
            }
        }
        for (id, task) in jobs {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            match self.records.get(&id) {
                Some(State::Published { .. } | State::Failed { .. }) => continue,
                Some(State::Copied { .. }) => self.confirm(store, &id),
                _ => self.prepare(store, &id, task),
            }
        }
    }

    fn checkpoint(&mut self, id: &str, state: State) -> bool {
        let previous = self.records.insert(id.to_owned(), state.clone());
        let mut view = state;
        let result = write_export_journal(&self.journal, &self.records);
        if let Err(error) = &result {
            // A journal error after publication cannot invalidate the durable
            // Copied checkpoint. Keep the same URI and throttle further probes.
            if let Some(State::Copied {
                pending_uri,
                candidate_name,
                bytes,
                confirmation,
            }) = previous
            {
                view = State::Copied {
                    pending_uri,
                    candidate_name,
                    bytes,
                    confirmation: Some(Retry::next(
                        confirmation.as_ref(),
                        &error.to_string(),
                        (self.now)(),
                    )),
                };
                self.records.insert(id.to_owned(), view.clone());
            } else {
                if let Some(previous) = previous {
                    self.records.insert(id.to_owned(), previous);
                } else {
                    self.records.remove(id);
                }
                view = journal_error(error);
            }
        }
        self.views.lock().unwrap().insert(id.to_owned(), view);
        result.is_ok()
    }

    fn prepare(&mut self, store: &mut impl MediaStore, id: &str, task: Option<&FileTaskStatus>) {
        let (reservation, retry) = match self.records.get(id).cloned() {
            Some(State::Reserved {
                pending_uri,
                candidate_name,
                retry,
            }) => (Some((pending_uri, candidate_name)), retry),
            Some(State::PrivateReceived { retry }) => (None, retry),
            None => (None, None),
            _ => unreachable!("only private or reserved tasks need a copy"),
        };
        if retry.as_ref().is_some_and(|r| r.waiting((self.now)())) {
            return;
        }
        let source = task
            .ok_or_else(|| "Private receipt is no longer available".to_owned())
            .and_then(|task| {
                let path = private_source(task, self.private.as_deref())?;
                Ok((task, path))
            });
        let (task, path) = match source {
            Ok(source) => source,
            Err(error) => {
                self.fail_before_publish(
                    store,
                    id,
                    Stage::ReadSource,
                    &error,
                    reservation.map(|r| r.0),
                );
                return;
            }
        };
        let bytes = task.receipt.as_ref().expect("complete task receipt").size;
        let (pending_uri, candidate_name) = match reservation {
            Some(pair) => pair,
            None => match store.reserve(id, &task.name) {
                Ok((uri, name)) => {
                    if !self.checkpoint(
                        id,
                        State::Reserved {
                            pending_uri: uri.clone(),
                            candidate_name: name.clone(),
                            retry: None,
                        },
                    ) {
                        store.cleanup_pending(&uri);
                        return;
                    }
                    (uri, name)
                }
                Err(PreparationError::PermanentError(error)) => {
                    self.fail_before_publish(store, id, Stage::Reserve, &error, None);
                    return;
                }
                Err(PreparationError::Transient(error)) => {
                    // A lost insert reply can leave an unindexed pending row.
                    self.reconciled = false;
                    self.checkpoint(
                        id,
                        State::PrivateReceived {
                            retry: Some(Retry::next(retry.as_ref(), &error, (self.now)())),
                        },
                    );
                    return;
                }
            },
        };
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let result = store.copy(&pending_uri, &path, bytes);
        if self.shutdown.load(Ordering::Acquire) && result.is_err() {
            return; // An interrupted stream is truncated on replay of Reserved.
        }
        match result {
            Ok(count) if count == bytes => {
                if self.checkpoint(
                    id,
                    State::Copied {
                        pending_uri,
                        candidate_name: Some(candidate_name),
                        bytes: Some(bytes),
                        confirmation: None,
                    },
                ) && !self.shutdown.load(Ordering::Acquire)
                {
                    self.confirm(store, id);
                }
            }
            Err(PreparationError::Transient(error)) => {
                self.checkpoint(
                    id,
                    State::Reserved {
                        pending_uri,
                        candidate_name,
                        retry: Some(Retry::next(retry.as_ref(), &error, (self.now)())),
                    },
                );
            }
            Ok(_) => self.fail_before_publish(
                store,
                id,
                Stage::Copy,
                "Copied byte count differs from receipt",
                Some(pending_uri),
            ),
            Err(PreparationError::PermanentError(error)) => {
                self.fail_before_publish(store, id, Stage::Copy, &error, Some(pending_uri));
            }
        }
    }

    fn fail_before_publish(
        &mut self,
        store: &mut impl MediaStore,
        id: &str,
        stage: Stage,
        error: &str,
        uri: Option<String>,
    ) {
        if let Some(uri) = &uri {
            store.cleanup_pending(uri);
        }
        self.checkpoint(
            id,
            State::Failed {
                stage,
                error: crate::sanitize_diagnostic_text(error),
                cleanup_attempted: uri.is_some(),
                pending_uri: uri,
            },
        );
    }

    fn confirm(&mut self, store: &mut impl MediaStore, id: &str) {
        let State::Copied {
            pending_uri,
            candidate_name,
            bytes,
            confirmation,
        } = &self.records[id]
        else {
            unreachable!("publication requires a durable copy");
        };
        if confirmation
            .as_ref()
            .is_some_and(|r| r.waiting((self.now)()))
        {
            return;
        }
        let next = match store.publish(pending_uri) {
            Publication::Published {
                uri,
                display_name,
                relative_path,
            } => State::Published {
                uri,
                display_name,
                relative_path,
            },
            Publication::PendingConfirmation { reason } => State::Copied {
                pending_uri: pending_uri.clone(),
                candidate_name: candidate_name.clone(),
                bytes: *bytes,
                confirmation: Some(Retry::next(confirmation.as_ref(), &reason, (self.now)())),
            },
            Publication::ConfirmedMissing { reason } => State::Failed {
                stage: Stage::Publish,
                error: crate::sanitize_diagnostic_text(&reason),
                pending_uri: Some(pending_uri.clone()),
                cleanup_attempted: false,
            },
        };
        self.checkpoint(id, next);
    }
}

fn journal_error(error: &io::Error) -> State {
    State::Failed {
        stage: Stage::Journal,
        error: crate::sanitize_diagnostic_text(&error.to_string()),
        pending_uri: None,
        cleanup_attempted: false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use miocube_types::files::FileReceipt;
    use std::{collections::VecDeque, sync::atomic::AtomicUsize};

    pub(crate) const CONTENT: &[u8] = &[42; 42];
    pub(crate) const FIRST_URI: &str = "content://media/external_primary/downloads/1";

    pub(crate) struct Profile(pub(crate) PathBuf);

    impl Profile {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "miocube-downloads-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        pub(crate) fn task(&self, id: &str) -> FileTaskStatus {
            let saved_name = format!("private-{id}.txt");
            let path = self.0.join(&saved_name);
            fs::write(&path, CONTENT).unwrap();
            let size = CONTENT.len() as u64;
            FileTaskStatus {
                id: id.into(),
                direction: "receive".into(),
                peer: "peer".into(),
                name: "name.txt".into(),
                directory: false,
                size,
                bytes: size,
                state: FileState::Complete,
                attempts: 1,
                resumed_bytes: 0,
                receipt: Some(FileReceipt {
                    id: id.into(),
                    size,
                    sha256: String::new(),
                    saved_name,
                }),
                local_path: Some(path),
                error: None,
                can_check_saved: false,
                transport: None,
            }
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    pub(crate) enum Readback {
        Transient,
        LostReply,
        Missing,
    }

    #[derive(Default)]
    pub(crate) struct ScriptedStore {
        pub(crate) reservations: usize,
        pub(crate) copies: usize,
        pub(crate) probes: Vec<String>,
        pub(crate) cleanups: Vec<String>,
        pub(crate) kept: Vec<String>,
        pub(crate) public: BTreeMap<String, Vec<u8>>,
        pub(crate) replies: VecDeque<Readback>,
        pub(crate) reserve_error: Option<PreparationError>,
        pub(crate) copy_error: Option<PreparationError>,
        pending: BTreeMap<String, Vec<u8>>,
    }

    impl MediaStore for ScriptedStore {
        fn reconcile(&mut self, keep: &[&str]) -> Result<(), String> {
            self.kept = keep.iter().map(|uri| uri.to_string()).collect();
            self.pending.retain(|uri, _| keep.contains(&uri.as_str()));
            Ok(())
        }

        fn reserve(&mut self, _: &str, name: &str) -> Result<(String, String), PreparationError> {
            if let Some(error) = self.reserve_error.take() {
                return Err(error);
            }
            self.reservations += 1;
            let uri = format!(
                "content://media/external_primary/downloads/{}",
                self.reservations
            );
            self.pending.insert(uri.clone(), Vec::new());
            Ok((uri, name.into()))
        }

        fn copy(&mut self, uri: &str, path: &Path, _: u64) -> Result<u64, PreparationError> {
            self.copies += 1;
            if let Some(error) = self.copy_error.take() {
                return Err(error);
            }
            let bytes = self
                .pending
                .get_mut(uri)
                .expect("copy only into a pending row");
            *bytes = fs::read(path).unwrap();
            Ok(bytes.len() as u64)
        }

        fn publish(&mut self, uri: &str) -> Publication {
            self.probes.push(uri.into());
            // IS_PENDING -> 0 commits independently of the readback or JNI reply.
            if let Some(bytes) = self.pending.remove(uri) {
                assert!(self.public.insert(uri.into(), bytes).is_none());
            }
            assert!(self.public.contains_key(uri));
            let reply = match self.replies.pop_front() {
                Some(Readback::LostReply) => Err("JNI reply lost".into()),
                Some(Readback::Transient) => Ok(json!({
                    "ok": false, "outcome": "pending_confirmation", "error": "readback unavailable"
                })),
                Some(Readback::Missing) => {
                    self.public.remove(uri);
                    Ok(json!({
                        "ok": false, "outcome": "confirmed_missing", "error": "row missing"
                    }))
                }
                None => Ok(json!({
                    "ok": true, "outcome": "published", "uri": uri,
                    "display_name": "name (2).txt", "relative_path": "Download/MioCube/"
                })),
            };
            Publication::from_reply(uri, reply)
        }

        fn cleanup_pending(&mut self, uri: &str) {
            assert!(!self.public.contains_key(uri));
            self.cleanups.push(uri.into());
            self.pending.remove(uri);
        }
    }

    #[test]
    fn lost_reply_retries_only_the_same_uri_until_absence_is_confirmed() {
        let profile = Profile::new();
        let tasks = [profile.task("a"), profile.task("b")];
        let mut store = ScriptedStore::default();
        store.replies.push_back(Readback::LostReply);
        let views = ExportViews::default();
        let shutdown = AtomicBool::new(false);
        let time = std::cell::Cell::new(100);
        let now = || time.get();
        let mut worker =
            ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
        worker.poll(&mut store, &tasks[..1]);
        assert!(matches!(&snapshot(&views, &tasks)["a"], State::Copied {
            pending_uri, confirmation: Some(retry), ..
        } if pending_uri == FIRST_URI && retry.reason == "JNI reply lost"));

        time.set(101);
        worker.poll(&mut store, &tasks);
        assert!(matches!(
            snapshot(&views, &tasks)["b"],
            State::Published { .. }
        ));
        assert_eq!(store.probes.len(), 2);

        // A missing private task must not prevent recovery of a durable copy.
        time.set(102);
        store.replies.push_back(Readback::Transient);
        worker.poll(&mut store, &[]);
        assert_eq!(store.probes[2], FIRST_URI);
        drop(worker);

        let views = ExportViews::default();
        let mut worker =
            ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
        time.set(105);
        worker.poll(&mut store, &tasks);
        assert_eq!(store.probes.len(), 3);
        assert_eq!(store.kept, [FIRST_URI]);
        time.set(106);
        store.replies.push_back(Readback::Missing);
        worker.poll(&mut store, &tasks);
        assert!(matches!(&snapshot(&views, &tasks)["a"], State::Failed {
            stage: Stage::Publish, cleanup_attempted: false, error, ..
        } if error == "row missing"));
        drop(worker);
        time.set(500);
        ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now)
            .poll(&mut store, &tasks);
        assert_eq!(store.probes.len(), 4);
        assert_eq!(store.probes[3], FIRST_URI);
        assert_eq!((store.reservations, store.copies), (2, 2));
        assert!(store.cleanups.is_empty());
        assert_eq!(store.public.len(), 1);
    }

    #[test]
    fn old_unconfirmed_publish_failure_is_reconciled_without_a_private_task() {
        let profile = Profile::new();
        let journal = profile.0.join("android-download-exports.json");
        let old = json!({"transfer": {
            "state": "failed", "stage": "publish", "pending_uri": FIRST_URI,
            "cleanup_attempted": true, "error": "Cannot confirm published Downloads item"
        }});
        fs::write(&journal, old.to_string()).unwrap();
        let views = ExportViews::default();
        let mut store = ScriptedStore::default();
        store.public.insert(FIRST_URI.into(), CONTENT.to_vec());
        let shutdown = AtomicBool::new(false);
        let now = || 100;
        let mut worker = ExportWorker::new(&profile.0, None, views, &shutdown, &now);
        worker.poll(&mut store, &[]);
        assert!(
            matches!(&read_export_journal(&journal).unwrap()["transfer"],
            State::Published { uri, display_name, .. } if uri == FIRST_URI && display_name == "name (2).txt")
        );
        assert_eq!(store.kept, [FIRST_URI]);
        assert_eq!(store.probes, [FIRST_URI]);
        assert_eq!((store.reservations, store.copies), (0, 0));
        assert!(store.cleanups.is_empty());
    }

    #[test]
    fn incomplete_or_unrelated_readback_is_not_a_public_receipt() {
        for reply in [
            json!({"ok": false, "error": "provider exception"}),
            json!({"ok": true, "outcome": "published", "uri": FIRST_URI, "display_name": "name.txt"}),
            json!({"ok": true, "outcome": "published", "uri": FIRST_URI, "relative_path": "Download/"}),
            json!({"ok": true, "outcome": "published", "uri": "content://media/external/downloads/9",
                "display_name": "other.txt", "relative_path": "Download/"}),
        ] {
            assert!(matches!(
                Publication::from_reply(FIRST_URI, Ok(reply)),
                Publication::PendingConfirmation { .. }
            ));
        }
    }

    #[test]
    fn retry_intervals_are_capped_and_survive_serialization() {
        let mut now = 100;
        let mut retry = None;
        for delay in [2, 4, 8, 16, 32, 60, 60] {
            let next = Retry::next(retry.as_ref(), "busy", now);
            retry = Retry::from_json(&next.to_json());
            assert_eq!(retry.as_ref(), Some(&next));
            now += delay;
            assert!(next.waiting(now - 1));
            assert!(!next.waiting(now));
        }
    }
}
