//! Small atomic records in the owning node profile. Received bytes remain in
//! the original staging object; settled sends retain no source path.
use super::{FileError, FileIdentity, tree_fs};
use crate::file_transfer::{
    self, FileFuture, ReceiptJournal, ReceiveCheckpoint, SendCheckpoint, SettledSend, TaskRecord,
    TreeEntry,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Location {
    Companion {
        directory: StoredPath,
    },
    File {
        path: StoredPath,
        identity: FileIdentity,
    },
    Tree {
        path: StoredPath,
        identity: FileIdentity,
    },
}

impl Location {
    pub fn path(&self) -> &Path {
        match self {
            Self::Companion { directory } => &directory.0,
            Self::File { path, .. } | Self::Tree { path, .. } => &path.0,
        }
    }

    // Pure path validation also runs when Session 0 opens only the journal.
    fn matches_publication_path(&self, destination: &Path, saved_name: &str) -> bool {
        destination.parent() == self.path().parent()
            && destination.file_name().and_then(|name| name.to_str()) == Some(saved_name)
    }

    fn is_staging_path(&self) -> bool {
        if matches!(self, Self::Companion { .. }) {
            return self.path().is_absolute();
        }
        self.is_native_staging()
    }

    fn owns_staging(&self) -> bool {
        let expected = match self {
            Self::File { identity, .. } | Self::Tree { identity, .. } => *identity,
            Self::Companion { .. } => return false,
        };
        tree_fs::open_root(self.path(), false)
            .and_then(|file| super::file_identity(&file))
            .is_ok_and(|id| id == expected)
    }

    fn is_native_staging(&self) -> bool {
        if matches!(self, Self::Companion { .. }) {
            return false;
        }
        self.path().is_absolute()
            && self
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(".miocube-")?.strip_suffix(".partial"))
                .is_some_and(|token| file_transfer::is_lowercase_hex(token, 32))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Source {
    pub path: Option<StoredPath>,
    #[serde(with = "crate::client_invitation::contact_addr")]
    pub address: iroh::EndpointAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<[u8; 32]>,
}

pub(super) type Record = TaskRecord<Source, Location, StoredPath>;

/// File names on the wire use Unicode. Local parent directories and paths do
/// not have that restriction and must reopen using their original OS values.
#[derive(Clone, Debug)]
pub(super) struct StoredPath(pub PathBuf);

#[cfg(unix)]
type OsUnit = u8;
#[cfg(windows)]
type OsUnit = u16;

#[derive(Deserialize)]
#[serde(untagged)]
enum PathEncoding {
    Text(PathBuf),
    Native(Vec<OsUnit>),
}

impl Serialize for StoredPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(path) = self.0.to_str() {
            return serializer.serialize_str(path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            self.0.as_os_str().as_bytes().serialize(serializer)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            self.0
                .as_os_str()
                .encode_wide()
                .collect::<Vec<_>>()
                .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for StoredPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use std::ffi::OsString;
        Ok(Self(match PathEncoding::deserialize(deserializer)? {
            PathEncoding::Text(path) => path,
            PathEncoding::Native(units) => {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt;
                    PathBuf::from(OsString::from_vec(units))
                }
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStringExt;
                    PathBuf::from(OsString::from_wide(&units))
                }
            }
        }))
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Default)]
pub(super) struct SettlementProbe {
    pub fail: Option<&'static str>,
    pub diagnostic: Option<(String, &'static str)>,
    pub source_opens: usize,
}

#[derive(Default)]
struct Probes {
    due: BTreeSet<(tokio::time::Instant, String, String, u8)>,
    by_peer: BTreeMap<(String, String), (tokio::time::Instant, u8)>,
}

impl Probes {
    fn schedule(&mut self, at: tokio::time::Instant, peer: String, id: String, attempts: u8) {
        self.by_peer
            .insert((peer.clone(), id.clone()), (at, attempts));
        self.due.insert((at, peer, id, attempts));
    }

    fn remove(&mut self, peer: String, id: String) {
        let key = (peer, id);
        if let Some((at, attempts)) = self.by_peer.remove(&key) {
            self.due.remove(&(at, key.0, key.1, attempts));
        }
    }
}

struct Store {
    #[cfg(feature = "nat-lab-test-hooks")]
    probe: Mutex<SettlementProbe>,
    directory: PathBuf,
    owner: crate::native_files::PrivateFileOwner,
    writer: Mutex<()>,
    cleared: Mutex<Probes>,
    probe_changed: tokio::sync::Notify,
    records: Mutex<BTreeMap<String, (SystemTime, Record)>>,
    quarantined: BTreeSet<String>,
    // Rebuild acknowledgements on each open from the independent Downloads
    // journal. An empty set after a crash only retains more receipts.
    #[cfg(any(target_os = "android", test))]
    exported: Mutex<BTreeSet<String>>,
}

#[derive(Clone)]
pub(super) struct Journal(Arc<Store>);

impl Journal {
    #[cfg(test)]
    pub fn open(profile: &Path) -> io::Result<Self> {
        Self::open_with_mode(profile, false)
    }

    pub fn open_with_mode(profile: &Path, metadata_only: bool) -> io::Result<Self> {
        let directory = profile.join("file-tasks-v1");
        fs::create_dir_all(&directory)?;
        let mut records = BTreeMap::new();
        // A crash or failed unlink can leave both files. Read receipts first:
        // never even deserialize a superseded source checkpoint.
        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("sent") => paths.push((true, path)),
                Some("json") => paths.push((false, path)),
                _ => {}
            }
        }
        paths.sort_unstable_by_key(|(terminal, _)| !*terminal);
        let mut stale = Vec::new();
        let mut quarantined = BTreeSet::new();
        for (terminal, path) in paths {
            let stem = path.file_stem().and_then(|name| name.to_str());
            if !terminal
                && let Some(id) = stem
                && matches!(records.get(id), Some((_, Record::Sent(_))))
            {
                stale.push(id.to_owned());
                continue;
            }
            let key = stem
                .filter(|id| file_transfer::is_lowercase_hex(id, 32))
                .ok_or_else(|| io::Error::other("invalid file task record name"))?;
            if quarantined.contains(key) {
                continue;
            }
            let bytes = fs::read(&path)?;
            let decoded = serde_json::from_slice::<Record>(&bytes)
                .ok()
                .filter(|record| {
                    record.identity().offer.id == key
                        && terminal == matches!(record, Record::Sent(_))
                        && record.validate().is_ok()
                });
            let Some(mut record) = decoded else {
                // A damaged .sent may supersede a perfectly readable .json.
                // Neither file may be pruned, overwritten or used as proof of absence.
                tracing::warn!(id = key, "file task quarantined until journal repair");
                quarantined.insert(key.to_owned());
                continue;
            };
            let id = key.to_owned();
            let valid_location = match &record {
                Record::Sent(_) => true,
                Record::Send {
                    checkpoint, source, ..
                } => {
                    source.address.id.to_string() == checkpoint.identity.peer
                        && source.path.as_ref().is_none_or(|path| path.0.is_absolute())
                }
                Record::Receive { location, .. } => location.is_staging_path(),
                Record::Cleared { staging, .. } => staging
                    .as_ref()
                    .is_none_or(|(_, location)| location.is_staging_path()),
                Record::Publishing {
                    location,
                    receipt,
                    destination,
                    ..
                } => {
                    location.is_staging_path()
                        && location.matches_publication_path(&destination.0, &receipt.saved_name)
                }
                Record::Saved {
                    receipt, location, ..
                } => {
                    location.0.is_absolute()
                        && location.0.file_name().and_then(|name| name.to_str())
                            == Some(&receipt.saved_name)
                }
            };
            if !valid_location {
                return Err(io::Error::other("invalid file task location"));
            }
            if !metadata_only
                && let Record::Publishing {
                    checkpoint,
                    location,
                    receipt,
                    destination,
                } = record
            {
                let evidence = recover_publication(&location, &destination.0, receipt.size);
                record = match evidence {
                    Ok(PublicationEvidence::Published) => {
                        let saved = Record::Saved {
                            identity: checkpoint.identity.clone(),
                            receipt: receipt.clone(),
                            location: destination.clone(),
                        };
                        match crate::native_files::write_private_atomic(
                            &path,
                            &serde_json::to_vec(&saved)?,
                        ) {
                            Ok(()) => {
                                cleanup_terminal_manifest(&directory, &id);
                                saved
                            }
                            Err(error) => {
                                tracing::warn!(%error, "file receipt recovery deferred");
                                Record::Publishing {
                                    checkpoint,
                                    location,
                                    receipt,
                                    destination,
                                }
                            }
                        }
                    }
                    Ok(PublicationEvidence::InsufficientEvidence) if location.owns_staging() => {
                        // Only a still-owned staging object can resume.
                        Record::Receive {
                            checkpoint,
                            location,
                        }
                    }
                    _ => Record::Publishing {
                        checkpoint,
                        location,
                        receipt,
                        destination,
                    },
                };
            }
            if !metadata_only
                && let Record::Cleared {
                    identity,
                    staging: Some((checkpoint, location)),
                } = &record
            {
                let cleared = Record::Cleared {
                    identity: identity.clone(),
                    staging: None,
                };
                let saved = !matches!(location, Location::Companion { .. })
                    && remove_staging(&directory, checkpoint, location).is_ok()
                    && remove_manifest(&directory, &id).is_ok()
                    && crate::native_files::write_private_atomic(
                        &path,
                        &serde_json::to_vec(&cleared)?,
                    )
                    .is_ok();
                if saved {
                    record = cleared;
                }
            }
            records.insert(id, (fs::metadata(&path)?.modified()?, record));
        }
        let now = tokio::time::Instant::now();
        let mut cleared = Probes::default();
        for (_, record) in records.values() {
            if let Record::Cleared {
                identity,
                staging: None,
            } = record
            {
                cleared.schedule(now, identity.peer.clone(), identity.offer.id.clone(), 0);
            }
        }
        let journal = Self(Arc::new(Store {
            owner: Default::default(),
            writer: Default::default(),
            cleared: Mutex::new(cleared),
            probe_changed: Default::default(),
            directory,
            records: Mutex::new(records),
            quarantined,
            #[cfg(any(target_os = "android", test))]
            exported: Mutex::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            probe: Mutex::default(),
        }));
        for id in stale {
            if let Err(error) = journal.unlink(&journal.path(&id)) {
                journal.diagnostic(&id, "prune checkpoint", error);
            }
        }
        Ok(journal)
    }

    #[cfg(test)]
    pub fn records(&self) -> Vec<Record> {
        self.sorted_records(true)
    }

    pub(super) fn quarantined(&self) -> impl Iterator<Item = String> + '_ {
        self.0.quarantined.iter().cloned()
    }

    #[cfg(any(target_os = "android", test))]
    pub(super) fn pending_exports(&self) -> Vec<file_transfer::ReceivedFile<PathBuf>> {
        let records = self.0.records.lock().unwrap();
        let exported = self.0.exported.lock().unwrap();
        records
            .iter()
            .filter(|(id, _)| !exported.contains(*id))
            .filter_map(|(_, (_, record))| {
                let file = record.received_file()?;
                Some(file_transfer::ReceivedFile {
                    identity: file.identity,
                    receipt: file.receipt,
                    location: file.location.0,
                })
            })
            .collect()
    }

    #[cfg(any(target_os = "android", test))]
    pub(super) fn acknowledge_export(
        &self,
        file: &file_transfer::ReceivedFile<PathBuf>,
    ) -> Result<(), FileError> {
        let id = &file.identity.offer.id;
        let records = self.0.records.lock().unwrap();
        let Some((
            _,
            Record::Saved {
                identity,
                receipt,
                location,
            },
        )) = records.get(id)
        else {
            return Err(FileError::UnknownTask);
        };
        if identity.offer.tree_entries.is_some()
            || identity != &file.identity
            || receipt != &file.receipt
            || location.0 != file.location
        {
            return Err(FileError::IntegrityMismatch);
        }
        self.0.exported.lock().unwrap().insert(id.clone());
        Ok(())
    }

    #[cfg(any(target_os = "android", test))]
    fn evictable_after_export(&self, record: &Record) -> bool {
        record.evictable_after_export(|identity| {
            self.0.exported.lock().unwrap().contains(&identity.offer.id)
        })
    }

    fn evictable(&self, record: &Record) -> bool {
        #[cfg(target_os = "android")]
        return self.evictable_after_export(record);
        #[cfg(not(target_os = "android"))]
        record.evictable()
    }

    pub fn restorable(&self) -> Vec<Record> {
        self.sorted_records(false)
    }

    fn sorted_records(&self, include_cleared: bool) -> Vec<Record> {
        let records = self.0.records.lock().unwrap();
        let mut sorted: Vec<_> = records
            .values()
            .filter(|(_, record)| {
                include_cleared || !matches!(record, Record::Cleared { staging: None, .. })
            })
            .collect();
        sorted.sort_unstable_by_key(|(modified, record)| (!record.evictable(), *modified));
        sorted
            .into_iter()
            .map(|(_, record)| record.clone())
            .collect()
    }

    pub fn publishing(&self, id: &str) -> Option<Record> {
        let records = self.0.records.lock().unwrap();
        let record = &records.get(id)?.1;
        matches!(record, Record::Publishing { .. }).then(|| record.clone())
    }

    pub fn receive(&self, id: &str) -> Option<(ReceiveCheckpoint, Location)> {
        let records = self.0.records.lock().unwrap();
        match &records.get(id)?.1 {
            Record::Publishing {
                checkpoint,
                location,
                ..
            }
            | Record::Receive {
                checkpoint,
                location,
            } => Some((checkpoint.clone(), location.clone())),
            _ => None,
        }
    }

    pub fn cleanup(
        &self,
        offer: &file_transfer::FileOffer,
        peer: &str,
        guest_grant: Option<p2panda_core::Hash>,
    ) -> file_transfer::ReceiveCleanup {
        use file_transfer::ReceiveCleanup;
        match self.0.records.lock().unwrap().get(&offer.id) {
            Some((
                _,
                Record::Saved {
                    identity, receipt, ..
                },
            )) => ReceiveCleanup::Saved {
                identity: identity.clone(),
                receipt: receipt.clone(),
            },
            Some((_, Record::Publishing { checkpoint, .. }))
                if checkpoint.identity.offer == *offer
                    && checkpoint.identity.peer == peer
                    && checkpoint.identity.guest_grant == guest_grant =>
            {
                ReceiveCleanup::Publishing
            }
            Some((_, Record::Cleared { identity, staging }))
                if identity.offer == *offer
                    && identity.peer == peer
                    && identity.guest_grant == guest_grant =>
            {
                if staging.is_some() {
                    ReceiveCleanup::Clearing
                } else {
                    ReceiveCleanup::Cleared
                }
            }
            _ => ReceiveCleanup::Untracked,
        }
    }

    pub async fn wait_for_probe(&self) {
        loop {
            let at = self.0.cleared.lock().unwrap().due.first().map(|key| key.0);
            let Some(at) = at else {
                self.0.probe_changed.notified().await;
                continue;
            };
            tokio::select! {
                _ = self.0.probe_changed.notified() => {}
                _ = tokio::time::sleep_until(at) => return,
            }
        }
    }

    pub fn retry_peer(&self, peer: &str) {
        let mut probes = self.0.cleared.lock().unwrap();
        let now = tokio::time::Instant::now();
        let keys: Vec<_> = probes
            .by_peer
            .range((peer.to_owned(), String::new())..)
            .take_while(|((key, _), _)| key == peer)
            .filter(|(_, (at, _))| *at > now)
            .take(32)
            .map(|((_, id), _)| id.clone())
            .collect();
        if !keys.is_empty() {
            for id in keys {
                probes.remove(peer.to_owned(), id.clone());
                probes.schedule(now, peer.to_owned(), id, 0);
            }
            self.0.probe_changed.notify_one();
        }
    }

    pub fn cleared_tasks(&self) -> Vec<file_transfer::TaskIdentity> {
        use tokio::time::{Duration, Instant};
        let now = Instant::now();
        let mut due = self.0.cleared.lock().unwrap();
        let mut page = Vec::new();
        for _ in 0..32 {
            if due.due.first().is_none_or(|key| key.0 > now) {
                break;
            }
            let (_, peer, id, attempts) = due.due.pop_first().unwrap();
            due.by_peer.remove(&(peer.clone(), id.clone()));
            if let Some((
                _,
                Record::Cleared {
                    identity,
                    staging: None,
                },
            )) = self.0.records.lock().unwrap().get(&id)
                && identity.peer == peer
            {
                page.push(identity.clone());
                let delay = Duration::from_secs(10 << attempts.min(5));
                due.schedule(now + delay, peer, id, attempts.saturating_add(1));
            }
        }
        page
    }

    pub fn legacy_intents(&self) -> Vec<String> {
        self.restorable()
            .into_iter()
            .filter_map(|record| match record {
                Record::Publishing { checkpoint, .. } => Some(checkpoint.identity.offer.id),
                Record::Cleared {
                    identity,
                    staging: Some((_, Location::File { .. } | Location::Tree { .. })),
                } => Some(identity.offer.id),
                _ => None,
            })
            .collect()
    }

    pub fn begin_legacy_cleanup(&self, id: &str) -> Result<(), FileError> {
        let record = self
            .0
            .records
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, record)| record.clone());
        if let Some(Record::Receive {
            checkpoint,
            location: location @ (Location::File { .. } | Location::Tree { .. }),
        }) = record
        {
            self.write(Record::Cleared {
                identity: checkpoint.identity.clone(),
                staging: Some((checkpoint, location)),
            })?;
        }
        Ok(())
    }

    pub fn legacy_recovery_data(
        &self,
        id: &str,
    ) -> Result<Option<(Record, Vec<serde_json::Value>)>, FileError> {
        let record = self
            .0
            .records
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, record)| record.clone());
        let Some(record) = record.filter(|record| {
            matches!(
                record,
                Record::Publishing {
                    location: Location::File { .. } | Location::Tree { .. },
                    ..
                } | Record::Cleared {
                    staging: Some((_, Location::File { .. } | Location::Tree { .. })),
                    ..
                }
            )
        }) else {
            return Ok(None);
        };
        let mut entries = Vec::new();
        if let Record::Cleared {
            staging: Some((checkpoint, Location::Tree { .. })),
            ..
        } = &record
        {
            let manifest = self.tree(id);
            let mut read = manifest.reader();
            for index in 1..=checkpoint.next_entry {
                if let Some(entry) = read(index)? {
                    entries.push(serde_json::to_value(entry).map_err(|_| FileError::SaveFailed)?);
                } else if index <= checkpoint.entries() {
                    return Err(FileError::SaveFailed);
                }
            }
        }
        Ok(Some((record, entries)))
    }

    pub fn completed_companion_checkpoint(&self, id: &str) -> Option<(ReceiveCheckpoint, PathBuf)> {
        let (checkpoint, location) = self.receive(id)?;
        if let Location::Companion { directory } = location
            && checkpoint.offset == checkpoint.identity.offer.size
            && checkpoint.current_offset.is_none()
            && checkpoint
                .identity
                .offer
                .tree_entries
                .is_none_or(|count| checkpoint.entries() == count)
        {
            return Some((checkpoint, directory.0));
        }
        None
    }

    pub fn pending_companion_cleanup(&self) -> Vec<String> {
        self.restorable()
            .into_iter()
            .filter_map(|record| match record {
                Record::Cleared {
                    identity,
                    staging: Some((_, Location::Companion { .. })),
                } => Some(identity.offer.id),
                _ => None,
            })
            .collect()
    }

    pub fn begin_companion_cleanup(
        &self,
        id: &str,
    ) -> Result<Option<(ReceiveCheckpoint, PathBuf)>, FileError> {
        let record = self
            .0
            .records
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, record)| record.clone());
        match record {
            Some(Record::Receive {
                checkpoint,
                location: location @ Location::Companion { .. },
            }) => {
                self.write(Record::Cleared {
                    identity: checkpoint.identity.clone(),
                    staging: Some((checkpoint.clone(), location.clone())),
                })?;
                Ok(Some((checkpoint, location.path().to_owned())))
            }
            Some(Record::Cleared {
                staging: Some((checkpoint, Location::Companion { directory })),
                ..
            }) => Ok(Some((checkpoint, directory.0))),
            Some(Record::Cleared { staging: None, .. }) | None => Ok(None),
            Some(Record::Receive { .. } | Record::Publishing { .. } | Record::Cleared { .. }) => {
                Ok(None)
            }
            _ => Err(FileError::UnknownTask),
        }
    }

    pub fn companion_cleanup_pending(&self, id: &str) -> bool {
        matches!(
            self.0.records.lock().unwrap().get(id),
            Some((
                _,
                Record::Cleared {
                    staging: Some((_, Location::Companion { .. })),
                    ..
                }
            ))
        )
    }

    pub fn clear_partial(&self, id: &str) -> Result<(), FileError> {
        let current = self
            .0
            .records
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, record)| record.clone());
        let (checkpoint, location) = match current {
            Some(Record::Receive {
                checkpoint,
                location,
            }) => {
                self.write(Record::Cleared {
                    identity: checkpoint.identity.clone(),
                    staging: Some((checkpoint.clone(), location.clone())),
                })?;
                (checkpoint, location)
            }
            Some(Record::Cleared {
                staging: Some(staging),
                ..
            }) => staging,
            Some(Record::Cleared { staging: None, .. }) => return Ok(()),
            _ => return Err(FileError::UnknownTask),
        };
        #[cfg(feature = "nat-lab-test-hooks")]
        commit_fence("clear-intent", &checkpoint.identity.offer.name);
        remove_staging(&self.0.directory, &checkpoint, &location)?;
        remove_manifest(&self.0.directory, id).map_err(|_| FileError::SaveFailed)?;
        self.write(Record::Cleared {
            identity: checkpoint.identity,
            staging: None,
        })
    }

    pub async fn ordered<T: Send + 'static>(
        &self,
        job: impl FnOnce(Journal) -> Result<T, FileError> + Send + 'static,
    ) -> Result<T, FileError> {
        let journal = self.clone();
        self.0
            .owner
            .run(move || job(journal))
            .await
            .map_err(|_| FileError::SaveFailed)?
    }

    pub async fn commit(&self, record: Record) -> Result<(), FileError> {
        self.ordered(move |journal| journal.write(record)).await
    }

    pub async fn remove_async(&self, id: &str) -> Result<(), FileError> {
        let id = id.to_owned();
        self.ordered(move |journal| journal.remove(&id)).await
    }

    pub fn write(&self, record: Record) -> Result<(), FileError> {
        if matches!(record, Record::Saved { .. }) {
            record.validate()?;
        }
        let _writer = self.0.writer.lock().unwrap();
        let records = self.0.records.lock().unwrap();
        let id = record.identity().offer.id.clone();
        if self.0.quarantined.contains(&id) {
            return Err(FileError::SaveFailed);
        }
        #[cfg(target_os = "android")]
        if let Some((_, saved @ Record::Saved { .. })) = records.get(&id)
            && !self.evictable(saved)
        {
            return Err(FileError::Busy);
        }
        if !records.contains_key(&id)
            && records
                .values()
                .filter(|(_, record)| !matches!(record, Record::Cleared { staging: None, .. }))
                .count()
                >= file_transfer::TASK_HISTORY
        {
            let oldest = records
                .iter()
                .filter(|(_, (_, record))| self.evictable(record))
                .min_by_key(|(_, (modified, _))| *modified)
                .map(|(key, _)| key.clone())
                .ok_or(FileError::Busy)?;
            let old = records[&oldest].1.clone();
            drop(records);
            self.remove_file(&oldest, &old)?;
            self.0.records.lock().unwrap().remove(&oldest);
            #[cfg(any(target_os = "android", test))]
            self.0.exported.lock().unwrap().remove(&oldest);
        } else {
            drop(records);
        }
        let bytes = serde_json::to_vec(&record).map_err(|_| FileError::SaveFailed)?;
        let path = if matches!(record, Record::Sent(_)) {
            self.path(&id).with_extension("sent")
        } else {
            self.path(&id)
        };
        crate::native_files::write_private_atomic(&path, &bytes)
            .map_err(|_| FileError::SaveFailed)?;
        let discard_manifest = matches!(
            record,
            Record::Saved { .. } | Record::Cleared { staging: None, .. }
        );
        let probe = match &record {
            Record::Cleared {
                identity,
                staging: None,
            } => Some(identity.peer.clone()),
            _ => None,
        };
        let old = {
            let mut records = self.0.records.lock().unwrap();
            #[cfg(any(target_os = "android", test))]
            self.0.exported.lock().unwrap().remove(&id);
            records.insert(id.clone(), (SystemTime::now(), record))
        };
        if let Some(peer) = probe
            && !matches!(old, Some((_, Record::Cleared { staging: None, .. })))
        {
            self.0.cleared.lock().unwrap().schedule(
                tokio::time::Instant::now(),
                peer,
                id.clone(),
                0,
            );
            self.0.probe_changed.notify_one();
        }
        if discard_manifest {
            cleanup_terminal_manifest(&self.0.directory, &id);
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), FileError> {
        if self.0.quarantined.contains(id) {
            return Err(FileError::SaveFailed);
        }
        let _writer = self.0.writer.lock().unwrap();
        let record = self.0.records.lock().unwrap().get(id).cloned();
        if let Some((_, record)) = record {
            #[cfg(target_os = "android")]
            if matches!(record, Record::Saved { .. }) && !self.evictable(&record) {
                return Err(FileError::Busy);
            }
            self.remove_file(id, &record)?;
            self.0.records.lock().unwrap().remove(id);
            #[cfg(any(target_os = "android", test))]
            self.0.exported.lock().unwrap().remove(id);
            if let Record::Cleared {
                identity,
                staging: None,
            } = record
            {
                self.0
                    .cleared
                    .lock()
                    .unwrap()
                    .remove(identity.peer, id.to_owned());
                self.0.probe_changed.notify_one();
            }
        }
        remove_manifest(&self.0.directory, id).map_err(|_| FileError::SaveFailed)?;
        Ok(())
    }

    pub fn forget_cleared(&self, id: &str) -> Result<(), FileError> {
        let _writer = self.0.writer.lock().unwrap();
        let record = self.0.records.lock().unwrap().get(id).cloned();
        if let Some((_, record @ Record::Cleared { staging: None, .. })) = record {
            self.remove_file(id, &record)?;
            self.0.records.lock().unwrap().remove(id);
            self.0
                .cleared
                .lock()
                .unwrap()
                .remove(record.identity().peer.clone(), id.to_owned());
            self.0.probe_changed.notify_one();
        }
        Ok(())
    }

    fn remove_file(&self, id: &str, record: &Record) -> Result<(), FileError> {
        // Never evict the receipt first: that could resurrect an old checkpoint.
        let path = self.path(id);
        self.unlink(&path)?;
        if matches!(record, Record::Sent(_)) {
            self.unlink(&path.with_extension("sent"))?;
        }
        Ok(())
    }

    fn unlink(&self, path: &Path) -> Result<(), FileError> {
        match fs::remove_file(path) {
            Ok(()) => crate::native_files::sync_directory(&self.0.directory)
                .map_err(|_| FileError::SaveFailed),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(FileError::SaveFailed),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.0.directory.join(format!("{id}.json"))
    }

    pub fn tree(&self, id: &str) -> TreeManifest {
        TreeManifest(self.0.directory.join(format!("{id}.tree")))
    }

    pub fn before_publish(
        &self,
        checkpoint: &ReceiveCheckpoint,
        location: Location,
        destination: &Path,
    ) -> Result<(), FileError> {
        let name = destination
            .file_name()
            .and_then(|part| part.to_str())
            .ok_or(FileError::SaveFailed)?;
        self.write(Record::Publishing {
            checkpoint: checkpoint.clone(),
            location,
            receipt: checkpoint.receipt(name.to_owned()),
            destination: StoredPath(destination.to_owned()),
        })
    }
}

fn remove_staging(
    directory: &Path,
    checkpoint: &ReceiveCheckpoint,
    location: &Location,
) -> Result<(), FileError> {
    if matches!(location, Location::Companion { .. }) {
        return Err(FileError::ServiceDisabled);
    }
    let manifest = TreeManifest(directory.join(format!("{}.tree", checkpoint.identity.offer.id)));
    remove_staging_with(location, checkpoint, manifest.reader())
}

fn remove_staging_with(
    location: &Location,
    checkpoint: &ReceiveCheckpoint,
    read_entry: impl FnMut(u64) -> Result<Option<ManifestEntry>, FileError>,
) -> Result<(), FileError> {
    let path = location.path();
    let parent = path.parent().ok_or(FileError::SaveFailed)?;
    match fs::symlink_metadata(parent) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(FileError::SaveFailed),
        Ok(_) => (),
    }
    match location {
        Location::Companion { .. } => unreachable!("checked above"),
        Location::File { identity, .. } => {
            let directory = tree_fs::open_root(parent, true).map_err(|_| FileError::SaveFailed)?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("validated staging name");
            match tree_fs::remove_owned(&directory, name, false, *identity) {
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(_) => return Err(FileError::SaveFailed),
            }
        }
        Location::Tree { identity, .. } => {
            super::tree::TreeSink::clear_staging_with(path, *identity, checkpoint, read_entry)?
        }
    }
    crate::native_files::sync_directory(parent).map_err(|_| FileError::SaveFailed)
}

#[derive(PartialEq, Eq)]
enum PublicationEvidence {
    Published,
    InsufficientEvidence,
}

pub(super) fn confirm_publication(
    location: &Location,
    destination: &Path,
    size: u64,
) -> Result<(), FileError> {
    match recover_publication(location, destination, size) {
        Ok(PublicationEvidence::Published) => Ok(()),
        _ => Err(FileError::SaveFailed),
    }
}

/// All callers have checked the journal paths. Only user-side recovery may
/// inspect the destination or remove a surviving staging link.
fn recover_publication(
    location: &Location,
    destination: &Path,
    size: u64,
) -> io::Result<PublicationEvidence> {
    use PublicationEvidence::{InsufficientEvidence, Published};
    let expected = match location {
        Location::File { identity, .. } | Location::Tree { identity, .. } => *identity,
        Location::Companion { .. } => return Ok(InsufficientEvidence),
    };
    if destination == location.path() {
        return Ok(InsufficientEvidence);
    }
    let metadata = match fs::symlink_metadata(destination) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(InsufficientEvidence),
        Err(error) => return Err(error),
    };
    let single_file = matches!(location, Location::File { .. });
    // Identity and size must describe the same object, even if the name is replaced.
    #[cfg(unix)]
    let actual = {
        use std::os::unix::fs::MetadataExt;
        FileIdentity(metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let (actual, metadata) = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(InsufficientEvidence);
        }
        let file = tree_fs::open_root(destination, false)?;
        (super::file_identity(&file)?, file.metadata()?)
    };
    let matches_kind_and_size = if single_file {
        metadata.is_file() && metadata.len() == size
    } else {
        metadata.is_dir()
    };
    if actual != expected || !matches_kind_and_size {
        return Ok(InsufficientEvidence);
    }
    if single_file {
        remove_old_staging_link(location.path(), expected)?;
    }
    crate::native_files::sync_directory(destination.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    Ok(Published)
}

fn remove_old_staging_link(staging: &Path, expected: FileIdentity) -> io::Result<()> {
    // A rename leaves no second link and needs no directory handle for cleanup.
    match fs::symlink_metadata(staging) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => (),
    }
    let parent = staging.parent().expect("validated staging parent");
    let dir = tree_fs::open_root(parent, false)?;
    let name = staging
        .file_name()
        .and_then(|name| name.to_str())
        .expect("validated staging name");
    // Windows removes by verified handle. Unix checks identity relative
    // to the held directory before unlinking the name, not atomically.
    match tree_fs::remove_owned(&dir, name, false, expected) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn recover_legacy_storage(
    task: &str,
    record: serde_json::Value,
    manifest: Vec<serde_json::Value>,
) -> io::Result<bool> {
    let record: Record = serde_json::from_value(record)?;
    record.validate().map_err(io::Error::other)?;
    if record.identity().offer.id != task {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "legacy file task identity mismatch",
        ));
    }
    match record {
        Record::Cleared {
            staging: Some((checkpoint, location)),
            ..
        } if location.is_native_staging() => {
            remove_staging_with(&location, &checkpoint, |index| {
                manifest
                    .get(index as usize - 1)
                    .map(|value| {
                        serde_json::from_value(value.clone()).map_err(|_| FileError::SaveFailed)
                    })
                    .transpose()
            })
            .map_err(io::Error::other)?;
            Ok(true)
        }
        Record::Publishing {
            location,
            receipt,
            destination,
            ..
        } if location.is_native_staging()
            && location.matches_publication_path(&destination.0, &receipt.saved_name) =>
        {
            let evidence = recover_publication(&location, &destination.0, receipt.size)?;
            Ok(evidence == PublicationEvidence::Published)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid legacy recovery operation",
        )),
    }
}

fn cleanup_terminal_manifest(directory: &Path, id: &str) {
    if let Err(error) = remove_manifest(directory, id) {
        tracing::warn!(
            task = %id,
            %error,
            "file transfer manifest cleanup failed after persisting terminal record"
        );
    }
}

fn remove_manifest(directory: &Path, id: &str) -> io::Result<()> {
    match fs::remove_dir_all(directory.join(format!("{id}.tree"))) {
        Ok(()) => crate::native_files::sync_directory(directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Clone)]
pub(super) struct TreeManifest(PathBuf);

const SEGMENT_ENTRIES: u64 = 256;
const MAX_SEGMENT_BYTES: u64 = SEGMENT_ENTRIES * 4096;
type Segment = BTreeMap<u64, ManifestEntry>;

#[derive(Serialize, Deserialize)]
pub(super) struct ManifestEntry {
    pub entry: TreeEntry,
    pub identity: Option<FileIdentity>,
}

impl TreeManifest {
    fn segment(&self, index: u64) -> Result<(PathBuf, Segment), FileError> {
        use io::Read;
        let page = index.checked_sub(1).ok_or(FileError::SaveFailed)? / SEGMENT_ENTRIES;
        let path = self.0.join(format!("{page}.segment"));
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((path, Segment::new()));
            }
            Err(_) => return Err(FileError::SaveFailed),
        };
        let mut bytes = Vec::new();
        file.take(MAX_SEGMENT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| FileError::SaveFailed)?;
        if bytes.len() as u64 > MAX_SEGMENT_BYTES {
            return Err(FileError::SaveFailed);
        }
        let records: Segment = serde_json::from_slice(&bytes).map_err(|_| FileError::SaveFailed)?;
        if records.iter().any(|(&id, record)| {
            id == 0 || id != record.entry.id || (id - 1) / SEGMENT_ENTRIES != page
        }) {
            return Err(FileError::SaveFailed);
        }
        Ok((path, records))
    }

    fn legacy(&self, index: u64) -> Result<Option<ManifestEntry>, FileError> {
        match fs::read(self.0.join(format!("{index}.json"))) {
            Ok(bytes) => {
                let entry: ManifestEntry =
                    serde_json::from_slice(&bytes).map_err(|_| FileError::SaveFailed)?;
                if entry.entry.id != index {
                    return Err(FileError::SaveFailed);
                }
                Ok(Some(entry))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(FileError::SaveFailed),
        }
    }

    // Sequential cleanup consumes each segment once, including the optional
    // pending identity just beyond the last durable checkpoint.
    fn reader(&self) -> impl FnMut(u64) -> Result<Option<ManifestEntry>, FileError> + '_ {
        let mut segment = Segment::new();
        let mut current = None;
        move |index| {
            let page = index.checked_sub(1).ok_or(FileError::SaveFailed)? / SEGMENT_ENTRIES;
            if current != Some(page) {
                segment = self.segment(index)?.1;
                current = Some(page);
            }
            match segment.remove(&index) {
                Some(entry) => Ok(Some(entry)),
                None => self.legacy(index),
            }
        }
    }

    pub fn read(&self, index: u64) -> Result<Option<ManifestEntry>, FileError> {
        self.reader()(index)
    }

    pub async fn page(&self, first: u64, last: u64) -> Result<Vec<ManifestEntry>, FileError> {
        let manifest = self.clone();
        tokio::task::spawn_blocking(move || {
            let (_, mut page) = manifest.segment(first)?;
            let end = last.min(first.div_ceil(SEGMENT_ENTRIES) * SEGMENT_ENTRIES);
            (first..=end)
                .map(|id| match page.remove(&id) {
                    Some(record) => Ok(record),
                    None => manifest.legacy(id)?.ok_or(FileError::UnknownTask),
                })
                .collect()
        })
        .await
        .map_err(|_| FileError::SaveFailed)?
    }

    pub async fn entries(
        &self,
        last: u64,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<TreeEntry>, FileError> {
        if last > file_transfer::MAX_TREE_ENTRIES {
            return Err(FileError::UnknownTask);
        }
        let mut entries = Vec::new();
        while (entries.len() as u64) < last {
            if cancel.is_cancelled() {
                return Err(FileError::Interrupted);
            }
            let page = self.page(entries.len() as u64 + 1, last).await?;
            entries.extend(page.into_iter().map(|record| record.entry));
        }
        Ok(entries)
    }

    pub fn write(
        &self,
        entry: &TreeEntry,
        identity: Option<FileIdentity>,
    ) -> Result<(), FileError> {
        if entry.id == 1 && !self.0.is_dir() {
            fs::create_dir(&self.0).map_err(|_| FileError::SaveFailed)?;
            crate::native_files::sync_directory(
                self.0.parent().expect("manifest profile directory"),
            )
            .map_err(|_| FileError::SaveFailed)?;
        }
        let entry = ManifestEntry {
            entry: entry.clone(),
            identity,
        };
        // Atomic page replacement keeps both the pre-create intent and the
        // later identity fence independently recoverable after a crash.
        let (path, mut records) = self.segment(entry.entry.id)?;
        records.insert(entry.entry.id, entry);
        let bytes = serde_json::to_vec(&records).map_err(|_| FileError::SaveFailed)?;
        if bytes.len() as u64 > MAX_SEGMENT_BYTES {
            return Err(FileError::SaveFailed);
        }
        crate::native_files::write_private_atomic(&path, &bytes).map_err(|_| FileError::SaveFailed)
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
pub(super) fn commit_fence(phase: &str, name: &str) {
    let Ok(selected) = std::env::var("MIOCUBE_TEST_FILE_FENCE") else {
        return;
    };
    if selected.split_once(':') != Some((phase, name)) {
        return;
    }
    let marker =
        std::env::var_os("MIOCUBE_TEST_FILE_FENCE_MARKER").expect("owned fence marker path");
    fs::write(marker, phase).expect("announce actual file transition");
    loop {
        std::thread::park();
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
impl Journal {
    pub fn probe(&self) -> std::sync::MutexGuard<'_, SettlementProbe> {
        self.0.probe.lock().unwrap()
    }
}

impl ReceiptJournal for Journal {
    fn persist<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()> {
        Box::pin(async move {
            #[cfg(feature = "nat-lab-test-hooks")]
            if self.probe().fail == Some("persist receipt") {
                return Err(FileError::SaveFailed);
            }
            self.commit(Record::Sent(sent.clone())).await
        })
    }

    fn prune<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()> {
        Box::pin(async move {
            #[cfg(feature = "nat-lab-test-hooks")]
            if self.probe().fail == Some("prune checkpoint") {
                return Err(FileError::SaveFailed);
            }
            let id = sent.identity.offer.id.clone();
            self.ordered(move |journal| {
                let _writer = journal.0.writer.lock().unwrap();
                journal.unlink(&journal.path(&id))
            })
            .await
        })
    }

    fn diagnostic(&self, id: &str, operation: &'static str, error: FileError) {
        tracing::warn!(
            id,
            operation,
            ?error,
            "file sender journal maintenance failed"
        );
        #[cfg(feature = "nat-lab-test-hooks")]
        {
            self.probe().diagnostic = Some((id.to_owned(), operation));
        }
    }
}

pub(super) struct Sending<'a> {
    pub journal: &'a Journal,
    pub source: &'a Source,
    pub durable: Arc<AtomicBool>,
    pub commit_possible: Arc<AtomicBool>,
}

impl file_transfer::SendJournal for Sending<'_> {
    fn save(&self, checkpoint: SendCheckpoint) -> file_transfer::FileFuture<'_, ()> {
        Box::pin(async move {
            let commit_possible = checkpoint.commit_possible;
            let source = self.source.clone();
            let durable = self.durable.clone();
            let possible = self.commit_possible.clone();
            self.journal
                .ordered(move |journal| {
                    journal.write(Record::Send { checkpoint, source })?;
                    durable.store(true, Ordering::Release);
                    possible.store(commit_possible, Ordering::Release);
                    Ok(())
                })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::file_identity;
    use super::*;
    use crate::file_transfer::{FileOffer, FileReceipt, TaskIdentity};

    const TASK: &str = "0123456789abcdef0123456789abcdef";
    const BODY: &[u8] = b"saved";

    #[tokio::test]
    async fn manifest_replays_segment_boundary_and_rejects_torn_page() {
        let profile = tempfile::tempdir().unwrap();
        let manifest = Journal::open(profile.path()).unwrap().tree(TASK);
        for id in [1, 256, 257] {
            let entry = TreeEntry {
                id,
                parent: 0,
                name: id.to_string(),
                kind: file_transfer::TreeKind::Directory,
            };
            manifest.write(&entry, None).unwrap();
            manifest.write(&entry, Some(FileIdentity(1, id))).unwrap();
        }
        assert_eq!(fs::read_dir(&manifest.0).unwrap().count(), 2);
        assert_eq!(
            manifest.read(256).unwrap().unwrap().identity,
            Some(FileIdentity(1, 256))
        );
        assert_eq!(manifest.page(257, 257).await.unwrap()[0].entry.id, 257);
        fs::write(manifest.0.join("1.segment"), b"{").unwrap();
        assert!(manifest.read(257).is_err());
        assert!(manifest.read(1).unwrap().is_some());
    }

    #[test]
    fn paused_sender_reopens_with_all_hints_but_only_for_its_checkpoint_peer() {
        let profile = tempfile::tempdir().unwrap();
        let path = Journal::open(profile.path()).unwrap().path(TASK);
        let peer = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        // A persisted sender is not limited to the 32 routes of a QR invitation.
        let ips: Vec<_> = (1000..1033)
            .map(|port| format!("192.0.2.1:{port}"))
            .collect();
        let mut wire = serde_json::json!({
            "state": "send",
            "checkpoint": {
                "identity": {
                    "offer": {"id": TASK, "name": "saved.txt", "size": 5, "sha256": "00".repeat(32)},
                    "peer": peer, "attempts": 1
                },
                "bytes": 3, "resumed": 1, "commit_possible": false, "restart_required": false
            },
            "source": {
                "path": null,
                "address": {"node": peer, "relays": [], "ips": ips, "custom": []}
            }
        });
        fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        let journal = Journal::open(profile.path()).unwrap();
        let record = journal.records().pop().unwrap();
        let Record::Send { source, .. } = &record else {
            panic!("expected a paused send");
        };
        assert_eq!(source.address.ip_addrs().count(), 33);
        journal.write(record).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, wire);

        wire["source"]["address"]["node"] = iroh::SecretKey::generate().public().to_string().into();
        fs::write(path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(Journal::open(profile.path()).is_err());
    }

    fn publishing_file(user: &Path) -> (PathBuf, PathBuf, Record) {
        use sha2::{Digest, Sha256};

        let staging = user.join(format!(".miocube-{TASK}.partial"));
        let destination = user.join("saved.txt");
        fs::write(&staging, BODY).unwrap();
        let digest = hex::encode(Sha256::digest(BODY));
        let checkpoint = ReceiveCheckpoint {
            identity: TaskIdentity {
                offer: FileOffer {
                    selected_destination: false,
                    tree_entries: None,
                    id: TASK.into(),
                    name: "saved.txt".into(),
                    size: BODY.len() as u64,
                    sha256: digest.clone(),
                },
                peer: iroh::SecretKey::generate().public().to_string(),
                attempts: 1,
                guest_grant: None,
            },
            offset: BODY.len() as u64,
            prefix: digest,
            next_entry: 1,
            current_offset: None,
        };
        let record = Record::Publishing {
            receipt: checkpoint.receipt("saved.txt".into()),
            checkpoint,
            location: Location::File {
                path: StoredPath(staging.clone()),
                identity: file_identity(&fs::File::open(&staging).unwrap()).unwrap(),
            },
            destination: StoredPath(destination.clone()),
        };
        (staging, destination, record)
    }

    #[test]
    fn broken_receipt_quarantines_its_key_instead_of_reviving_the_checkpoint() {
        let profile = tempfile::tempdir().unwrap();
        let journal = Journal::open(profile.path()).unwrap();
        let (_, _, publication) = publishing_file(profile.path());
        let Record::Publishing { checkpoint, .. } = publication else {
            unreachable!()
        };
        let peer = &checkpoint.identity.peer;
        let paused = Record::Send {
            source: Source {
                address: iroh::EndpointAddr::new(peer.parse().unwrap()),
                path: None,
                blake3: None,
            },
            checkpoint: SendCheckpoint {
                identity: checkpoint.identity.clone(),
                bytes: 0,
                resumed: 0,
                commit_possible: false,
                restart_required: false,
            },
        };
        journal.write(paused.clone()).unwrap();
        let healthy = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut other = paused.clone();
        if let Record::Send { checkpoint, .. } = &mut other {
            checkpoint.identity.offer.id = healthy.into();
        }
        journal.write(other).unwrap();
        let broken = journal.path(TASK).with_extension("sent");
        fs::write(&broken, b"{broken").unwrap();
        drop(journal);

        let journal = Journal::open(profile.path()).unwrap();
        let tasks = file_transfer::FileTasks::with_quarantined_sends(journal.quarantined());
        for record in journal.restorable() {
            tasks.restore(&record, None, true).unwrap();
        }
        assert!(tasks.status_for(TASK).is_none());
        assert_eq!(tasks.retains_send(TASK, peer, None), None);
        assert_eq!(tasks.retains_send(healthy, peer, None), Some(true));
        assert_eq!(
            tasks.retains_send("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", peer, None),
            Some(false)
        );
        assert_eq!(journal.write(paused), Err(FileError::SaveFailed));
        assert_eq!(fs::read(broken).unwrap(), b"{broken");
        assert!(journal.path(TASK).is_file());
    }

    #[test]
    fn private_file_handoff_rechecks_the_exact_saved_source_after_reopen() {
        let profile = tempfile::tempdir().unwrap();
        let journal = Journal::open(profile.path()).unwrap();
        let (staging, saved, publication) = publishing_file(profile.path());
        journal.write(publication).unwrap();
        std::fs::rename(staging, &saved).unwrap();
        drop(journal);
        let reopened = Journal::open(profile.path()).unwrap();
        let file = reopened.pending_exports().pop().unwrap();
        let record = reopened.records().pop().unwrap();
        assert!(!reopened.evictable_after_export(&record));
        assert_eq!(file.location, saved);
        assert_eq!(fs::read(&file.location).unwrap(), BODY);
        let mut wrong = file.clone();
        wrong.location = profile.path().join("other.txt");
        assert_eq!(
            reopened.acknowledge_export(&wrong),
            Err(FileError::IntegrityMismatch)
        );
        assert_eq!(reopened.pending_exports().len(), 1);
        reopened.acknowledge_export(&file).unwrap();
        assert!(reopened.pending_exports().is_empty());
        assert!(reopened.evictable_after_export(&record));
        drop(reopened);
        let reopened = Journal::open(profile.path()).unwrap();
        assert!(!reopened.evictable_after_export(&record));
        assert_eq!(reopened.pending_exports().len(), 1);
        reopened.acknowledge_export(&file).unwrap();
        let result = reopened.cleanup(&file.identity.offer, &file.identity.peer, None);
        assert!(
            matches!(result, file_transfer::ReceiveCleanup::Saved { identity, receipt }
            if identity == file.identity && receipt == file.receipt)
        );
    }

    #[test]
    fn history_evicts_a_settled_send_without_reviving_its_unpruned_checkpoint() {
        let profile = tempfile::tempdir().unwrap();
        let journal = Journal::open(profile.path()).unwrap();
        let (_, _, publication) = publishing_file(profile.path());
        let Record::Publishing {
            checkpoint,
            receipt,
            ..
        } = publication
        else {
            unreachable!();
        };
        let identity = checkpoint.identity;
        let paused = |id: String| {
            let mut original = identity.clone();
            original.offer.id = id;
            Record::Send {
                source: Source {
                    address: iroh::EndpointAddr::new(original.peer.parse().unwrap()),
                    path: None,
                    blake3: None,
                },
                checkpoint: SendCheckpoint {
                    identity: original,
                    bytes: 0,
                    resumed: 0,
                    commit_possible: false,
                    restart_required: false,
                },
            }
        };
        journal.write(paused(TASK.into())).unwrap();
        journal
            .write(Record::Sent(SettledSend {
                identity: identity.clone(),
                resumed: 0,
                receipt,
            }))
            .unwrap();
        // Leave both files on disk. Only the settled send may be evicted.
        assert!(journal.path(TASK).exists());
        for index in 0..file_transfer::TASK_HISTORY {
            journal.write(paused(format!("{index:032x}"))).unwrap();
        }
        drop(journal);
        let records = Journal::open(profile.path()).unwrap().records();
        assert_eq!(records.len(), file_transfer::TASK_HISTORY);
        assert!(
            records
                .iter()
                .all(|record| matches!(record, Record::Send { .. })
                    && record.identity().offer.id != TASK)
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum PublicationCase {
        Matching,
        Missing,
        ForeignDestination,
        WrongLength,
        ReusedStaging,
        Moved,
    }

    #[test]
    fn both_recovery_paths_require_publication_evidence_before_cleanup() {
        use PublicationCase::*;
        for companion in [false, true] {
            for case in [
                Matching,
                Missing,
                ForeignDestination,
                WrongLength,
                ReusedStaging,
                Moved,
            ] {
                let profile = tempfile::tempdir().unwrap();
                let user = tempfile::tempdir().unwrap();
                let (staging, destination, record) = publishing_file(user.path());
                let (saved_body, staging_body): (Option<&[u8]>, Option<&[u8]>) = match case {
                    Missing => (None, Some(BODY)),
                    ForeignDestination => {
                        fs::write(&destination, BODY).unwrap(); // Same bytes, different object.
                        (Some(BODY), Some(BODY))
                    }
                    Moved => {
                        fs::rename(&staging, &destination).unwrap();
                        (Some(BODY), None)
                    }
                    Matching => {
                        fs::hard_link(&staging, &destination).unwrap();
                        (Some(BODY), None)
                    }
                    WrongLength => {
                        fs::hard_link(&staging, &destination).unwrap();
                        fs::write(&destination, b"cut").unwrap();
                        (Some(b"cut"), Some(b"cut"))
                    }
                    ReusedStaging => {
                        fs::rename(&staging, &destination).unwrap();
                        fs::write(&staging, b"other").unwrap();
                        (Some(BODY), Some(b"other"))
                    }
                };
                let published = matches!(case, Matching | ReusedStaging | Moved);
                if companion {
                    let recovered =
                        recover_legacy_storage(TASK, serde_json::to_value(record).unwrap(), vec![])
                            .unwrap();
                    assert_eq!(recovered, published, "{case:?}");
                } else {
                    let journal = Journal::open(profile.path()).unwrap();
                    journal.write(record).unwrap();
                    let reopened = Journal::open(profile.path()).unwrap();
                    let stored: Record =
                        serde_json::from_slice(&fs::read(journal.path(TASK)).unwrap()).unwrap();
                    if published {
                        for record in [reopened.records().pop().unwrap(), stored] {
                            assert!(
                                matches!(record, Record::Saved { location, receipt, .. }
                                if location.0 == destination && receipt.saved_name == "saved.txt"
                                && receipt.size == BODY.len() as u64),
                                "{case:?}"
                            );
                        }
                    } else {
                        assert!(matches!(
                            reopened.records().as_slice(),
                            [Record::Receive { .. }]
                        ));
                        assert!(matches!(stored, Record::Publishing { .. }));
                    }
                }
                for (path, expected) in [(&destination, saved_body), (&staging, staging_body)] {
                    match expected {
                        Some(body) => assert_eq!(fs::read(path).unwrap(), body, "{case:?}"),
                        None => assert_eq!(
                            fs::symlink_metadata(path).unwrap_err().kind(),
                            io::ErrorKind::NotFound,
                            "{case:?}"
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn both_recovery_paths_reject_misbound_destination_before_cleanup() {
        let profile = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (staging, _, intent) = publishing_file(user.path());
        let journal = Journal::open(profile.path()).unwrap();
        for wrong_path in [
            user.path().join("other.txt"),
            other.path().join("saved.txt"),
        ] {
            // Every object check would pass; only the journal path binding differs.
            fs::hard_link(&staging, &wrong_path).unwrap();
            let mut record = intent.clone();
            let Record::Publishing { destination, .. } = &mut record else {
                unreachable!()
            };
            destination.0 = wrong_path.clone();
            let error =
                recover_legacy_storage(TASK, serde_json::to_value(&record).unwrap(), vec![])
                    .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            journal.write(record).unwrap();
            let error = Journal::open(profile.path()).err().unwrap();
            assert_eq!(error.to_string(), "invalid file task location");
            assert_eq!(fs::read(&staging).unwrap(), BODY);
            assert_eq!(fs::read(wrong_path).unwrap(), BODY);
        }
    }

    #[test]
    fn metadata_only_open_leaves_user_paths_and_publication_intent_alone() {
        let profile = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let parent = user.path().join("receives");
        fs::create_dir(&parent).unwrap();
        let (staging, destination, record) = publishing_file(&parent);
        fs::hard_link(&staging, &destination).unwrap();
        Journal::open(profile.path())
            .unwrap()
            .write(record)
            .unwrap();
        let open_metadata = || {
            let journal = Journal::open_with_mode(profile.path(), true).unwrap();
            assert!(matches!(
                journal.records().as_slice(),
                [Record::Publishing { .. }]
            ));
        };
        open_metadata();
        assert_eq!(fs::read(&staging).unwrap(), BODY);
        assert_eq!(fs::read(&destination).unwrap(), BODY);

        // A lookup below a regular file would now fail even for a privileged opener.
        fs::rename(&parent, user.path().join("detached")).unwrap();
        fs::write(parent, b"not a directory").unwrap();
        open_metadata();
    }

    #[test]
    fn saved_record_write_succeeds_when_manifest_cleanup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "0123456789abcdef0123456789abcdef".to_owned();
        // Place a regular file at `{id}.tree` so `remove_dir_all` returns an I/O error.
        fs::write(journal.0.directory.join(format!("{id}.tree")), b"obstacle").unwrap();
        assert!(
            remove_manifest(&journal.0.directory, &id).is_err(),
            "test fixture must trigger manifest cleanup I/O failure"
        );
        let offer = FileOffer {
            selected_destination: false,
            tree_entries: Some(1),
            id: id.clone(),
            name: "folder".into(),
            size: 0,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        };
        let receipt = FileReceipt {
            id: id.clone(),
            size: 0,
            sha256: offer.sha256.clone(),
            saved_name: offer.name.clone(),
        };
        let identity = TaskIdentity {
            offer: offer.clone(),
            peer: iroh::SecretKey::generate().public().to_string(),
            guest_grant: None,
            attempts: 1,
        };
        journal
            .write(Record::Saved {
                identity,
                receipt: receipt.clone(),
                location: StoredPath(dir.path().join("folder")),
            })
            .expect("manifest cleanup failure must not fail an already-Saved write");
        let records = journal.0.records.lock().unwrap();
        match records.get(&id).map(|(_, record)| record) {
            Some(Record::Saved { receipt: saved, .. }) => assert_eq!(saved, &receipt),
            _ => panic!("expected Saved record to be persisted in journal"),
        }
    }

    #[test]
    fn publishing_recovery_keeps_saved_record_when_manifest_cleanup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let destination = dir.path().join("folder");
        fs::create_dir(&destination).unwrap();
        let identity = file_identity(&tree_fs::open_root(&destination, false).unwrap()).unwrap();
        let checkpoint = ReceiveCheckpoint {
            identity: TaskIdentity {
                offer: FileOffer {
                    selected_destination: false,
                    tree_entries: Some(1),
                    id: id.into(),
                    name: "folder".into(),
                    size: 0,
                    sha256: digest.into(),
                },
                peer: iroh::SecretKey::generate().public().to_string(),
                attempts: 1,
                guest_grant: None,
            },
            offset: 0,
            prefix: digest.into(),
            next_entry: 2,
            current_offset: None,
        };
        let receipt = checkpoint.receipt("folder".into());
        journal
            .write(Record::Publishing {
                checkpoint,
                location: Location::Tree {
                    path: StoredPath(dir.path().join(format!(".miocube-{id}.partial"))),
                    identity,
                },
                receipt: receipt.clone(),
                destination: StoredPath(destination.clone()),
            })
            .unwrap();
        fs::write(journal.0.directory.join(format!("{id}.tree")), b"obstacle").unwrap();
        assert!(remove_manifest(&journal.0.directory, id).is_err());

        let reopened = Journal::open(dir.path()).unwrap();
        let on_disk: Record =
            serde_json::from_slice(&fs::read(reopened.path(id)).unwrap()).unwrap();
        assert!(
            matches!(on_disk, Record::Saved { receipt: saved, location, .. }
            if saved == receipt && location.0 == destination)
        );
        assert!(matches!(reopened.0.records.lock().unwrap().get(id),
            Some((_, Record::Saved { receipt: saved, .. })) if saved == &receipt));
    }
}
