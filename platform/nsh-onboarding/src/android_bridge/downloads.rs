//! One worker owns the Downloads checkpoints for a host lease. Only MediaStore
//! operations cross the JNI boundary; a private receipt never proves publication.
#[cfg(feature = "host-runtime")]
use miocube_native::file_transfer::{FileState, FileTaskStatus};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::host_ipc::{FileStateDto as FileState, FileTaskStatusDto as FileTaskStatus};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs, io,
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
    Checkpoint,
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
        bytes: u64,
        confirmation: Option<Retry>,
    },
    PublicationUnknown {
        last_confirmed_uri: Option<String>,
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
            Self::Checkpoint => "checkpoint",
        }
    }

    fn parse(value: &Value) -> Result<Self, String> {
        for stage in [
            Self::ReadSource,
            Self::Reserve,
            Self::Copy,
            Self::Publish,
            Self::Checkpoint,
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
                bytes,
                confirmation,
            } => {
                json!({"state": "copied", "pending_uri": pending_uri,
                    "bytes": bytes, "confirmation": confirmation.as_ref().map(Retry::to_json)})
            }
            Self::PublicationUnknown { .. } => unreachable!("never overwrite a quarantined task"),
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
                bytes: value["bytes"].as_u64().ok_or("missing copied byte count")?,
            }),
            Some("published") => Ok(Self::Published {
                uri: media_uri(&value["uri"])?,
                display_name: media_text(&value["display_name"])?,
                relative_path: media_text(&value["relative_path"])?,
            }),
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
            _ => Err("invalid export checkpoint".into()),
        }
    }

    fn unfinished_uri(&self) -> Option<&str> {
        match self {
            Self::Failed {
                stage: Stage::Checkpoint,
                pending_uri: Some(pending_uri),
                ..
            }
            | Self::Reserved { pending_uri, .. }
            | Self::Copied { pending_uri, .. } => Some(pending_uri),
            _ => None,
        }
    }
}

// The task directory itself witnesses an earlier export attempt. A missing
// state file inside it is not equivalent to a task we've never seen.
struct Checkpoints(PathBuf);

impl Checkpoints {
    fn new(profile: &Path) -> Self {
        Self(profile.join("android-download-exports"))
    }

    // Retire confirmed directories by atomic rename, keeping both the
    // confirmation witness and exact display metadata out of the startup scan.
    fn archive(&self) -> PathBuf {
        self.0.with_file_name("android-download-confirmed")
    }

    fn retire(&self, id: &str) -> io::Result<()> {
        let archive = self.archive();
        fs::create_dir_all(&archive)?;
        #[cfg(unix)]
        fs::File::open(archive.parent().unwrap())?.sync_all()?;
        fs::rename(self.0.join(id), archive.join(id))?;
        #[cfg(unix)]
        {
            fs::File::open(archive)?.sync_all()?;
            fs::File::open(&self.0)?.sync_all()?;
        }
        Ok(())
    }

    fn load(&self, sources: &mut BTreeMap<String, Value>) -> io::Result<ExportRecords> {
        fs::create_dir_all(&self.0)?;
        #[cfg(unix)]
        fs::File::open(self.0.parent().unwrap())?.sync_all()?;

        let mut records = ExportRecords::new();
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let id = entry.file_name().into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Downloads task ID")
            })?;
            let state = Self::read(&entry.path(), &id, sources);
            records.insert(id, state);
        }
        Ok(records)
    }

    fn read(dir: &Path, id: &str, sources: &mut BTreeMap<String, Value>) -> State {
        let read = |name: &str| -> Option<Value> {
            let value: Value = serde_json::from_slice(&fs::read(dir.join(name)).ok()?).ok()?;
            (value["id"] == id).then_some(value)
        };
        // A confirmed URI is never a substitute for state, but it rules out
        // a fresh reservation even if an earlier state was restored by mistake.
        let last_confirmed_uri = read("confirmed.json").and_then(|v| media_uri(&v["uri"]).ok());
        if let Some(record) = read("state.json")
            && let Ok(state) = State::from_json(&record["export"])
            && record["export"] == state.to_json()
            && valid_source(id, &record["source"])
        {
            let publication_uri = match &state {
                State::Published { uri, .. } => Some(uri),
                State::Copied { pending_uri, .. } => Some(pending_uri),
                _ => None,
            };
            if last_confirmed_uri.is_none() || publication_uri == last_confirmed_uri.as_ref() {
                sources.insert(id.to_owned(), record["source"].clone());
                return state;
            }
        }
        State::PublicationUnknown { last_confirmed_uri }
    }

    fn save(&self, id: &str, source: &Value, state: &State) -> io::Result<()> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Downloads task ID",
            ));
        }
        let dir = self.0.join(id);
        if matches!(state, State::PrivateReceived { retry: None }) {
            fs::create_dir(&dir)?;
            #[cfg(unix)]
            fs::File::open(&self.0)?.sync_all()?;
        }

        let write = |name: &str, value: Value| -> io::Result<()> {
            let tmp = dir.join("checkpoint.tmp");
            let mut file = fs::File::create(&tmp)?;
            serde_json::to_writer(&mut file, &value)?;
            file.sync_all()?;
            drop(file);
            fs::rename(tmp, dir.join(name))
        };
        if let State::Published { uri, .. } = state {
            write("confirmed.json", json!({"id": id, "uri": uri}))?;
        }
        write(
            "state.json",
            json!({"id": id, "source": source, "export": state.to_json()}),
        )?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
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
        mime_type: Option<String>,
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
                        mime_type: value["mime_type"].as_str().map(str::to_owned),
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
    fn notify_published(&mut self, uri: &str, display_name: &str, mime_type: Option<&str>);
    fn cleanup_pending(&mut self, uri: &str);
}

fn is_download_task(task: &FileTaskStatus) -> bool {
    task.direction == "receive"
        && !task.directory
        && task.state == FileState::Complete
        && task.receipt.is_some()
}

pub(crate) fn snapshot(views: &ExportViews, tasks: &[FileTaskStatus]) -> ExportRecords {
    let views = views.lock().unwrap();
    tasks
        .iter()
        .filter(|task| is_download_task(task))
        .map(|task| {
            let state = views
                .get(&task.id)
                .cloned()
                .unwrap_or(State::PrivateReceived { retry: None });
            (task.id.clone(), state)
        })
        .collect()
}

// Keep the full Saved identity, not just the visible row. A mismatched
// checkpoint is never authority to publish a different receipt under this ID.
fn valid_source(id: &str, source: &Value) -> bool {
    #[cfg(feature = "host-runtime")]
    if serde_json::from_value::<miocube_native::file_transfer::ReceivedFile<PathBuf>>(
        source.clone(),
    )
    .is_err()
    {
        return false;
    }
    let identity = &source["identity"];
    let offer = &identity["offer"];
    let receipt = &source["receipt"];
    offer["id"] == id
        && receipt["id"] == id
        && identity["attempts"].as_u64().is_some_and(|n| n > 0)
        && identity["peer"].is_string()
        && offer["name"].is_string()
        && offer["tree_entries"].is_null()
        && offer["sha256"].is_string()
        && offer["sha256"] == receipt["sha256"]
        && offer["size"].is_u64()
        && offer["size"] == receipt["size"]
        && receipt["saved_name"].is_string()
        && source["location"].is_string()
}

fn private_source(source: &Value, root: Option<&Path>) -> Result<(PathBuf, u64), String> {
    let receipt = &source["receipt"];
    let bytes = receipt["size"].as_u64().ok_or("Missing receipt size")?;
    if bytes > i64::MAX as u64 {
        return Err("Export size exceeds Android Long".into());
    }
    let name = receipt["saved_name"]
        .as_str()
        .ok_or("Missing receipt name")?;
    #[cfg(feature = "host-runtime")]
    if !miocube_native::file_transfer::is_basename(name) {
        return Err("Invalid receipt file name".into());
    }
    let path = Path::new(
        source["location"]
            .as_str()
            .ok_or("Missing private receipt path")?,
    );
    if path.file_name().and_then(|s| s.to_str()) != Some(name)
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
    Ok((path, bytes))
}

pub(super) struct CopyJob {
    pub(super) id: String,
    pub(super) uri: String,
    pub(super) path: PathBuf,
    pub(super) bytes: u64,
}

pub(crate) struct ExportWorker<'a, F: Fn() -> u64 + ?Sized = dyn Fn() -> u64 + 'a> {
    checkpoints: Checkpoints,
    private: Option<PathBuf>,
    views: ExportViews,
    records: ExportRecords,
    sources: BTreeMap<String, Value>,
    copying: BTreeMap<String, String>,
    loaded: bool,
    reconciled: bool,
    shutdown: &'a AtomicBool,
    now: &'a F,
}

impl<'a, F: Fn() -> u64 + ?Sized> ExportWorker<'a, F> {
    pub(crate) fn new(
        profile: &Path,
        private: Option<&Path>,
        views: ExportViews,
        shutdown: &'a AtomicBool,
        now: &'a F,
    ) -> Self {
        Self {
            checkpoints: Checkpoints::new(profile),
            private: private.and_then(|path| path.canonicalize().ok()),
            views,
            records: BTreeMap::new(),
            sources: BTreeMap::new(),
            copying: BTreeMap::new(),
            loaded: false,
            reconciled: false,
            shutdown,
            now,
        }
    }

    #[cfg(test)]
    pub(crate) fn poll(&mut self, store: &mut impl MediaStore, tasks: &[FileTaskStatus]) {
        let mut ready = Vec::new();
        self.schedule(store, tasks, &mut ready);
        for job in ready {
            let result = store.copy(&job.uri, &job.path, job.bytes);
            self.complete(store, job, result);
        }
    }

    #[cfg(test)]
    fn schedule(
        &mut self,
        store: &mut impl MediaStore,
        tasks: &[FileTaskStatus],
        ready: &mut Vec<CopyJob>,
    ) {
        let mut incoming = BTreeMap::new();
        for task in tasks.iter().filter(|task| is_download_task(task)) {
            let receipt = task.receipt.as_ref().unwrap();
            let source = json!({
                "location": task.local_path,
                "receipt": receipt,
                "identity": {
                    "peer": task.peer, "attempts": task.attempts,
                    "offer": {"name": task.name, "id": task.id, "size": task.size, "sha256": receipt.sha256}
                }
            });
            incoming.insert(task.id.clone(), source);
        }
        self.dispatch(store, tasks, incoming, |_| {}, ready);
    }

    #[cfg(all(feature = "host-runtime", target_os = "android"))]
    pub(super) fn schedule_exports(
        &mut self,
        store: &mut impl MediaStore,
        client: &miocube_native::native_client::NativeClient,
        ready: &mut Vec<CopyJob>,
    ) -> u64 {
        let (revision, files) = client.pending_file_exports();
        if self.shutdown.load(Ordering::Acquire) {
            return revision;
        }
        let mut incoming = BTreeMap::new();
        let mut unreadable = Vec::new();
        for file in &files {
            match serde_json::to_value(file) {
                Ok(value) => {
                    incoming.insert(file.identity.offer.id.clone(), value);
                }
                Err(error) => {
                    // Without a reopenable location, retain the native Saved
                    // owner. Do not acknowledge or reserve an unusable source.
                    unreadable.push((
                        file.identity.offer.id.clone(),
                        State::Failed {
                            stage: Stage::ReadSource,
                            error: crate::sanitize_diagnostic_text(&error.to_string()),
                            pending_uri: None,
                            cleanup_attempted: false,
                        },
                    ));
                }
            }
        }
        let history = client.received_files().1;
        self.dispatch(
            store,
            &history,
            incoming,
            |id| {
                if let Some(file) = files.iter().find(|f| f.identity.offer.id == id)
                    && let Err(error) = client.acknowledge_file_export(file)
                {
                    eprintln!("MioCube Downloads handoff: {error:?}");
                }
            },
            ready,
        );
        let mut views = self.views.lock().unwrap();
        for (id, failed) in unreadable {
            views.entry(id).or_insert(failed);
        }
        revision
    }

    fn dispatch(
        &mut self,
        store: &mut impl MediaStore,
        tasks: &[FileTaskStatus],
        incoming: BTreeMap<String, Value>,
        mut acknowledge: impl FnMut(&str),
        ready: &mut Vec<CopyJob>,
    ) {
        let mut visible: std::collections::BTreeSet<_> = tasks
            .iter()
            .filter(|t| is_download_task(t))
            .map(|t| t.id.clone())
            .collect();
        visible.extend(incoming.keys().cloned());
        if !self.loaded {
            match self.checkpoints.load(&mut self.sources) {
                Ok(records) => {
                    self.views.lock().unwrap().clear();
                    self.records = records;
                    self.loaded = true;
                }
                Err(error) => {
                    // A partial inventory proves neither absence nor orphanhood.
                    eprintln!("MioCube Downloads checkpoint inventory: {error}");
                    let mut views = self.views.lock().unwrap();
                    for id in &visible {
                        views.insert(
                            id.clone(),
                            State::PublicationUnknown {
                                last_confirmed_uri: None,
                            },
                        );
                    }
                    return;
                }
            }
        }
        self.records.retain(|id, state| {
            if visible.contains(id) || !matches!(state, State::Published { .. }) {
                return true;
            }
            let active = self.checkpoints.0.join(id);
            active.try_exists().unwrap_or(true) && self.checkpoints.retire(id).is_err()
        });
        self.sources.retain(|id, _| self.records.contains_key(id));
        for id in &visible {
            if self.records.contains_key(id)
                || id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                continue;
            }
            let dir = self.checkpoints.archive().join(id);
            if dir.try_exists().unwrap_or(true) {
                let state = match Checkpoints::read(&dir, id, &mut self.sources) {
                    state @ (State::Published { .. } | State::PublicationUnknown { .. }) => state,
                    _ => State::PublicationUnknown {
                        last_confirmed_uri: None,
                    },
                };
                self.records.insert(id.clone(), state);
            }
        }
        for (id, source) in incoming {
            if !self.records.contains_key(&id) {
                self.sources.insert(id.clone(), source.clone());
                if !self.checkpoint(&id, State::PrivateReceived { retry: None }) {
                    self.sources.remove(&id);
                    continue;
                }
            }
            if self.sources.get(&id) == Some(&source)
                && valid_source(&id, &source)
                && !matches!(self.records[&id], State::PublicationUnknown { .. })
            {
                acknowledge(&id);
            } else if self
                .sources
                .get(&id)
                .is_some_and(|previous| previous != &source)
            {
                self.records.insert(
                    id,
                    State::PublicationUnknown {
                        last_confirmed_uri: None,
                    },
                );
            }
        }
        {
            let mut views = self.views.lock().unwrap();
            views.retain(|id, _| visible.contains(id));
            for id in &visible {
                if let Some(record) = self.records.get(id) {
                    views.insert(id.clone(), record.clone());
                }
            }
        }
        if !self.reconciled {
            match self.reconcile(store) {
                Ok(()) => self.reconciled = true,
                Err(error) => eprintln!("MioCube Downloads startup reconciliation: {error}"),
            }
        }
        // History only controls presentation. All work, including a retry
        // before the first URI, is enumerated from the export journal.
        let jobs: Vec<_> = self.records.keys().cloned().collect();
        // Confirm durable copies first. No copy's data path holds this owner.
        for id in &jobs {
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            if matches!(self.records.get(id), Some(State::Copied { .. })) {
                self.confirm(store, id);
            }
        }
        for id in jobs {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            // Bound queued as well as running jobs, even across task eviction.
            if self.copying.len() >= 64 {
                break;
            }
            if self.copying.contains_key(&id) {
                continue;
            }
            if matches!(
                self.records[&id],
                State::PrivateReceived { .. } | State::Reserved { .. }
            ) {
                self.prepare(store, &id, ready);
            }
        }
    }

    fn reconcile(&self, store: &mut impl MediaStore) -> Result<(), String> {
        let keep: Vec<_> = self
            .records
            .values()
            .filter_map(State::unfinished_uri)
            .collect();
        if self
            .records
            .values()
            .any(|state| matches!(state, State::PublicationUnknown { .. }))
        {
            // The bridge deletes *all* pending rows outside the keep set. With
            // incomplete evidence only retry a known pre-publication cleanup.
            for state in self.records.values() {
                if let State::Failed {
                    stage: Stage::ReadSource | Stage::Copy,
                    pending_uri: Some(uri),
                    cleanup_attempted: true,
                    ..
                } = state
                    && !keep.contains(&uri.as_str())
                {
                    store.cleanup_pending(uri);
                }
            }
            return Ok(());
        }
        store.reconcile(&keep)
    }

    fn checkpoint(&mut self, id: &str, state: State) -> bool {
        let result = self.checkpoints.save(id, &self.sources[id], &state);
        let view = match &result {
            Ok(()) => {
                self.records.insert(id.to_owned(), state.clone());
                state
            }
            Err(error) => {
                // A failed write after publication leaves the durable Copied
                // URI as the only safe retry target.
                if let Some(State::Copied { confirmation, .. }) = self.records.get_mut(id) {
                    *confirmation = Some(Retry::next(
                        confirmation.as_ref(),
                        &error.to_string(),
                        (self.now)(),
                    ));
                    self.records[id].clone()
                } else {
                    // Keep the durable Reserved for crash recovery, but fence
                    // this owner from replaying a completed copy on every wake.
                    let mut failed = checkpoint_error(error);
                    if let State::Failed { pending_uri, .. } = &mut failed {
                        *pending_uri = self
                            .records
                            .get(id)
                            .and_then(State::unfinished_uri)
                            .map(str::to_owned);
                    }
                    self.records.insert(id.to_owned(), failed.clone());
                    failed
                }
            }
        };
        self.views.lock().unwrap().insert(id.to_owned(), view);
        result.is_ok()
    }

    fn prepare(&mut self, store: &mut impl MediaStore, id: &str, ready: &mut Vec<CopyJob>) {
        let (reservation, retry) = match self.records.get(id).cloned() {
            Some(State::Reserved {
                pending_uri,
                candidate_name,
                retry,
            }) => (Some((pending_uri, candidate_name)), retry),
            Some(State::PrivateReceived { retry }) => (None, retry),
            _ => unreachable!("only private or reserved tasks need a copy"),
        };
        if retry.as_ref().is_some_and(|r| r.waiting((self.now)())) {
            return;
        }
        let source = &self.sources[id];
        let (path, bytes) = match private_source(source, self.private.as_deref()) {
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
        let name = source["identity"]["offer"]["name"]
            .as_str()
            .expect("validated offer");
        let (pending_uri, _) = match reservation {
            Some(pair) => pair,
            None => match store.reserve(id, name) {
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
        if self.copying.values().any(|uri| uri == &pending_uri) {
            return;
        }
        self.copying.insert(id.to_owned(), pending_uri.clone());
        ready.push(CopyJob {
            id: id.to_owned(),
            uri: pending_uri,
            path,
            bytes,
        });
    }

    pub(super) fn retry_delay(&self) -> Option<u64> {
        let now = (self.now)();
        let mut delay = (!self.reconciled).then_some(2);
        for (id, state) in &self.records {
            if self.copying.contains_key(id)
                || (self.copying.len() >= 64 && !matches!(state, State::Copied { .. }))
            {
                continue;
            }
            let retry = match state {
                State::PrivateReceived { retry } => retry,
                State::Reserved { retry, .. } => retry,
                State::Copied { confirmation, .. } => confirmation,
                _ => continue,
            };
            if let Some(retry) = retry {
                let wait = if retry.waiting(now) {
                    retry.retry_at - now
                } else {
                    0
                };
                delay = Some(delay.map_or(wait, |old| old.min(wait)));
            } else if matches!(state, State::Reserved { .. }) {
                delay = Some(delay.unwrap_or(2).min(2));
            }
        }
        delay
    }

    pub(super) fn complete(
        &mut self,
        store: &mut impl MediaStore,
        job: CopyJob,
        result: Result<u64, PreparationError>,
    ) {
        let id = job.id.as_str();
        let bytes = job.bytes;
        self.copying.remove(id);
        let Some(State::Reserved {
            pending_uri,
            candidate_name,
            retry,
        }) = self.records.get(id).cloned()
        else {
            return;
        };
        if pending_uri != job.uri {
            return;
        }
        if self.shutdown.load(Ordering::Acquire) && result.is_err() {
            return; // An interrupted stream is truncated on replay of Reserved.
        }
        match result {
            Ok(count) if count == bytes => {
                if self.checkpoint(
                    id,
                    State::Copied {
                        pending_uri,
                        bytes,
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
                mime_type,
            } => {
                if self.checkpoint(
                    id,
                    State::Published {
                        uri: uri.clone(),
                        display_name: display_name.clone(),
                        relative_path,
                    },
                ) {
                    // Best effort, after durable confirmation. A crash here
                    // can lose the alert, but recovery must never replay it.
                    store.notify_published(&uri, &display_name, mime_type.as_deref());
                }
                return;
            }
            Publication::PendingConfirmation { reason } => State::Copied {
                pending_uri: pending_uri.clone(),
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

fn checkpoint_error(error: &io::Error) -> State {
    State::Failed {
        stage: Stage::Checkpoint,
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

        pub(crate) fn checkpoint(&self, id: &str) -> PathBuf {
            let checkpoints = Checkpoints::new(&self.0);
            let dir = checkpoints.0.join(id);
            if dir.exists() {
                dir.join("state.json")
            } else {
                checkpoints.archive().join(id).join("state.json")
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
        pub(crate) reserve_calls: Vec<String>,
        pub(crate) reservations: usize,
        pub(crate) copies: usize,
        pub(crate) probes: Vec<String>,
        notifications: Vec<(String, String, Option<String>)>,
        pub(crate) cleanups: Vec<String>,
        pub(crate) kept: Vec<String>,
        pub(crate) public: BTreeMap<String, Vec<u8>>,
        pub(crate) replies: VecDeque<Readback>,
        pub(crate) reserve_error: Option<PreparationError>,
        pub(crate) copy_error: Option<PreparationError>,
        pub(crate) pending: BTreeMap<String, Vec<u8>>,
        pub(crate) cleanup_unavailable: bool,
    }

    impl MediaStore for ScriptedStore {
        fn reconcile(&mut self, keep: &[&str]) -> Result<(), String> {
            self.kept = keep.iter().map(|uri| uri.to_string()).collect();
            self.pending.retain(|uri, _| keep.contains(&uri.as_str()));
            Ok(())
        }

        fn reserve(&mut self, id: &str, name: &str) -> Result<(String, String), PreparationError> {
            self.reserve_calls.push(id.into());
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
                    "display_name": "name (2).txt", "relative_path": "Download/MioCube/",
                    "mime_type": "text/plain"
                })),
            };
            Publication::from_reply(uri, reply)
        }

        fn notify_published(&mut self, uri: &str, display_name: &str, mime_type: Option<&str>) {
            assert!(self.public.contains_key(uri));
            self.notifications.push((
                uri.into(),
                display_name.into(),
                mime_type.map(str::to_owned),
            ));
        }

        fn cleanup_pending(&mut self, uri: &str) {
            assert!(!self.public.contains_key(uri));
            self.cleanups.push(uri.into());
            if !self.cleanup_unavailable {
                self.pending.remove(uri);
            }
        }
    }

    #[test]
    fn pre_reservation_retries_survive_eviction_and_reopen() {
        for missing in [false, true] {
            let profile = Profile::new();
            let original = profile.task("first");
            let mut store = ScriptedStore {
                reserve_error: Some(PreparationError::Transient("busy".into())),
                ..Default::default()
            };
            let stop = AtomicBool::new(false);
            let mut worker = ExportWorker::new(
                &profile.0,
                Some(&profile.0),
                Default::default(),
                &stop,
                &|| 100,
            );
            worker.poll(&mut store, std::slice::from_ref(&original));
            let others: Vec<_> = (0..64)
                .map(|id| profile.task(&format!("other{id}")))
                .collect();
            worker.poll(&mut store, &others);
            assert_eq!(worker.retry_delay(), Some(2));
            drop(worker);
            if missing {
                fs::remove_file(original.saved_receive_path().unwrap()).unwrap();
            }
            let mut worker = ExportWorker::new(
                &profile.0,
                Some(&profile.0),
                Default::default(),
                &stop,
                &|| 102,
            );
            worker.poll(&mut store, &[]);
            if missing {
                assert!(matches!(
                    worker.records["first"],
                    State::Failed {
                        stage: Stage::ReadSource,
                        ..
                    }
                ));
            } else {
                assert!(matches!(worker.records["first"], State::Published { .. }));
            }
            worker.poll(&mut store, &[]);
            assert_eq!(store.public.len(), if missing { 64 } else { 65 });
            assert_eq!(store.copies, store.public.len());
        }
    }

    #[test]
    fn copied_checkpoint_failure_blocks_dispatch_until_reopen() {
        let profile = Profile::new();
        let tasks = [profile.task("a"), profile.task("b")];
        let mut store = ScriptedStore::default();
        let stop = AtomicBool::new(false);
        let views = ExportViews::default();
        let mut worker =
            ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &stop, &|| 100);
        let mut jobs = vec![];
        worker.schedule(&mut store, &tasks[..1], &mut jobs);
        let job = jobs.pop().unwrap();
        let fault = profile.checkpoint("a").with_file_name("checkpoint.tmp");
        fs::create_dir(&fault).unwrap();
        let result = store.copy(&job.uri, &job.path, job.bytes);
        worker.complete(&mut store, job, result);
        for _ in 0..3 {
            worker.poll(&mut store, &tasks);
        }
        assert!(matches!(
            snapshot(&views, &tasks)["a"],
            State::Failed {
                stage: Stage::Checkpoint,
                ..
            }
        ));
        assert_eq!((store.copies, store.public.len()), (2, 1));
        assert!(!store.probes.iter().any(|u| u == FIRST_URI));
        drop(worker);
        fs::remove_dir(fault).unwrap();
        ExportWorker::new(&profile.0, Some(&profile.0), views, &stop, &|| 101)
            .poll(&mut store, &[]);
        assert_eq!(store.public[FIRST_URI], CONTENT);
        assert_eq!((store.reservations, store.copies), (2, 3));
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
    fn recovered_publication_only_notifies_after_durable_confirmation() {
        let profile = Profile::new();
        let tasks = [profile.task("a")];
        let mut store = ScriptedStore::default();
        store.replies.push_back(Readback::LostReply);
        let views = ExportViews::default();
        let shutdown = AtomicBool::new(false);
        let time = std::cell::Cell::new(100);
        let now = || time.get();
        let worker =
            || ExportWorker::new(&profile.0, Some(&profile.0), views.clone(), &shutdown, &now);
        worker().poll(&mut store, &tasks);
        assert_eq!(store.public[FIRST_URI], CONTENT);
        assert!(store.notifications.is_empty());

        // A successful MediaStore query is not enough if Published cannot be checkpointed.
        let fault = profile.checkpoint("a").with_file_name("checkpoint.tmp");
        fs::create_dir(&fault).unwrap();
        time.set(102);
        let mut active = worker();
        active.poll(&mut store, &tasks);
        assert!(matches!(
            snapshot(&views, &tasks)["a"],
            State::Copied { .. }
        ));
        assert!(store.notifications.is_empty());

        fs::remove_dir(&fault).unwrap();
        time.set(106);
        active.poll(&mut store, &tasks);
        assert!(matches!(
            snapshot(&views, &tasks)["a"],
            State::Published { .. }
        ));
        assert_eq!(
            store.notifications,
            [(
                FIRST_URI.to_owned(),
                "name (2).txt".to_owned(),
                Some("text/plain".to_owned()),
            )]
        );
        drop(active);

        // Clearing the system alert changes neither the journal nor future reads.
        store.notifications.clear();
        worker().poll(&mut store, &tasks);
        assert!(store.notifications.is_empty());
        assert_eq!(store.probes, [FIRST_URI; 3]);
        assert_eq!((store.reservations, store.copies), (1, 1));
    }

    #[test]
    fn complete_inventory_cleans_orphans_and_recovers_copied_without_a_private_task() {
        let profile = Profile::new();
        let mut store = ScriptedStore::default();
        store.replies.push_back(Readback::LostReply);
        let shutdown = AtomicBool::new(false);
        let now = || 100;
        ExportWorker::new(
            &profile.0,
            Some(&profile.0),
            ExportViews::default(),
            &shutdown,
            &now,
        )
        .poll(&mut store, &[profile.task("transfer")]);
        let orphan = "content://media/external_primary/downloads/99";
        store.pending.insert(orphan.into(), Vec::new());

        let views = ExportViews::default();
        let now = || 102;
        let mut worker = ExportWorker::new(&profile.0, None, views.clone(), &shutdown, &now);
        worker.poll(&mut store, &[]);
        assert!(snapshot(&views, &[]).is_empty());
        assert!(matches!(&worker.records["transfer"],
            State::Published { uri, display_name, .. } if uri == FIRST_URI && display_name == "name (2).txt"));
        assert!(!store.pending.contains_key(orphan));
        assert_eq!(store.kept, [FIRST_URI]);
        assert_eq!(store.probes, [FIRST_URI, FIRST_URI]);
        assert_eq!((store.reservations, store.copies), (1, 1));
        assert!(store.cleanups.is_empty());
    }

    #[test]
    fn later_copy_can_publish_while_first_is_still_outstanding() {
        let profile = Profile::new();
        let tasks = [profile.task("a"), profile.task("b")];
        let mut store = ScriptedStore::default();
        let shutdown = AtomicBool::new(false);
        let mut worker = ExportWorker::new(
            &profile.0,
            Some(&profile.0),
            ExportViews::default(),
            &shutdown,
            &|| 1,
        );
        let mut jobs = Vec::new();
        worker.schedule(&mut store, &tasks[..1], &mut jobs);
        worker.schedule(&mut store, &tasks, &mut jobs);
        assert_eq!(jobs.len(), 2);
        let second = jobs.pop().unwrap();
        let result = store.copy(&second.uri, &second.path, second.bytes);
        worker.complete(&mut store, second, result);
        assert!(matches!(worker.records["b"], State::Published { .. }));
        assert!(matches!(worker.records["a"], State::Reserved { .. }));
        assert_eq!(worker.retry_delay(), None);
        assert_eq!(store.reservations, 2);
    }

    #[test]
    fn archived_confirmation_is_loaded_by_id_without_a_second_copy() {
        let profile = Profile::new();
        let tasks = [profile.task("a")];
        let mut store = ScriptedStore::default();
        let shutdown = AtomicBool::new(false);
        let views = ExportViews::default();
        let mut worker = ExportWorker::new(
            &profile.0,
            Some(&profile.0),
            views.clone(),
            &shutdown,
            &|| 1,
        );
        worker.poll(&mut store, &tasks);
        worker.poll(&mut store, &[]);
        assert!(worker.records.is_empty());
        assert_eq!(worker.retry_delay(), None);
        drop(worker);
        ExportWorker::new(
            &profile.0,
            Some(&profile.0),
            views.clone(),
            &shutdown,
            &|| 2,
        )
        .poll(&mut store, &tasks);
        assert!(matches!(
            snapshot(&views, &tasks)["a"],
            State::Published { .. }
        ));
        assert_eq!((store.reservations, store.copies), (1, 1));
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
