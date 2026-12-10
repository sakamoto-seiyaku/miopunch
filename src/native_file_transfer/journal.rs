//! Small atomic records in the owning node profile. Received bytes remain in
//! the original staging object; outgoing entries contain only a source path.
use super::{FileError, FileIdentity, file_identity, path_identity, tree_fs};
use crate::file_transfer::{self, ReceiveCheckpoint, SendCheckpoint, TaskRecord, TreeEntry};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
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

    fn owns(&self, path: &Path) -> io::Result<bool> {
        match self {
            Self::Companion { .. } => Err(io::Error::other("companion-owned staging")),
            Self::File { identity, .. } => Ok(path_identity(path)? == Some(*identity)),
            Self::Tree { identity, .. } => match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() => {
                    Ok(file_identity(&tree_fs::open_root(path, false)?)? == *identity)
                }
                Ok(_) => Ok(false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            },
        }
    }

    fn is_staging_path(&self) -> bool {
        if matches!(self, Self::Companion { .. }) {
            return self.path().is_absolute();
        }
        self.is_native_staging()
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
                .and_then(|name| name.strip_prefix(".miopunch-")?.strip_suffix(".partial"))
                .is_some_and(|token| file_transfer::is_lowercase_hex(token, 32))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Source {
    pub path: Option<StoredPath>,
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

struct Store {
    directory: PathBuf,
    records: Mutex<BTreeMap<String, (SystemTime, Record)>>,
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
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let mut record: Record = serde_json::from_slice(&fs::read(&path)?)?;
            record.validate().map_err(io::Error::other)?;
            let id = record.identity().offer.id.clone();
            if path.file_stem().and_then(|name| name.to_str()) != Some(&id)
                || records.contains_key(&id)
            {
                return Err(io::Error::other("invalid file task record name"));
            }
            let valid_location = match &record {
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
                        && destination.0.parent() == location.path().parent()
                        && destination.0.file_name().and_then(|name| name.to_str())
                            == Some(&receipt.saved_name)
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
                if !matches!(location, Location::Companion { .. })
                    && location.owns(&destination.0)?
                    && (matches!(location, Location::Tree { .. })
                        || fs::metadata(&destination.0)?.len() == receipt.size)
                {
                    // Unix publication can leave a second link at the old
                    // staging name. Only remove that known inode.
                    if matches!(location, Location::File { .. })
                        && location.owns(location.path())?
                    {
                        fs::remove_file(location.path())?;
                        crate::native_files::sync_directory(
                            destination
                                .0
                                .parent()
                                .expect("validated destination parent"),
                        )?;
                    }
                    record = Record::Saved {
                        identity: checkpoint.identity,
                        receipt,
                        location: destination,
                    };
                    crate::native_files::write_private_atomic(
                        &path,
                        &serde_json::to_vec(&record)?,
                    )?;
                    cleanup_terminal_manifest(&directory, &id);
                } else {
                    // The intent alone grants no saved receipt. A still-owned
                    // staging object can be reopened only on explicit Resume.
                    record = Record::Receive {
                        checkpoint,
                        location,
                    };
                }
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
        Ok(Self(Arc::new(Store {
            directory,
            records: Mutex::new(records),
        })))
    }

    pub fn records(&self) -> Vec<Record> {
        let records = self.0.records.lock().unwrap();
        let mut sorted: Vec<_> = records.values().collect();
        sorted.sort_unstable_by_key(|(modified, record)| {
            (!matches!(record, Record::Saved { .. }), *modified)
        });
        sorted
            .into_iter()
            .map(|(_, record)| record.clone())
            .collect()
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

    pub fn cleared_tasks(&self) -> Vec<file_transfer::TaskIdentity> {
        self.0
            .records
            .lock()
            .unwrap()
            .values()
            .filter_map(|(_, record)| match record {
                Record::Cleared {
                    identity,
                    staging: None,
                } => Some(identity.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn legacy_intents(&self) -> Vec<String> {
        self.records()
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
            for index in 1..=checkpoint.next_entry {
                if let Some(entry) = manifest.read(index)? {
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
        self.records()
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

    pub fn write(&self, record: Record) -> Result<(), FileError> {
        let mut records = self.0.records.lock().unwrap();
        let id = record.identity().offer.id.clone();
        if !records.contains_key(&id)
            && records
                .values()
                .filter(|(_, record)| !matches!(record, Record::Cleared { staging: None, .. }))
                .count()
                >= file_transfer::TASK_HISTORY
        {
            let oldest = records
                .iter()
                .filter(|(_, (_, record))| matches!(record, Record::Saved { .. }))
                .min_by_key(|(_, (modified, _))| *modified)
                .map(|(key, _)| key.clone())
                .ok_or(FileError::Busy)?;
            self.remove_file(&oldest)?;
            records.remove(&oldest);
        }
        let bytes = serde_json::to_vec(&record).map_err(|_| FileError::SaveFailed)?;
        crate::native_files::write_private_atomic(&self.path(&id), &bytes)
            .map_err(|_| FileError::SaveFailed)?;
        let discard_manifest = matches!(
            record,
            Record::Saved { .. } | Record::Cleared { staging: None, .. }
        );
        records.insert(id.clone(), (SystemTime::now(), record));
        if discard_manifest {
            cleanup_terminal_manifest(&self.0.directory, &id);
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), FileError> {
        let mut records = self.0.records.lock().unwrap();
        if records.contains_key(id) {
            self.remove_file(id)?;
            records.remove(id);
        }
        remove_manifest(&self.0.directory, id).map_err(|_| FileError::SaveFailed)?;
        Ok(())
    }

    pub fn forget_cleared(&self, id: &str) -> Result<(), FileError> {
        let mut records = self.0.records.lock().unwrap();
        if matches!(
            records.get(id),
            Some((_, Record::Cleared { staging: None, .. }))
        ) {
            self.remove_file(id)?;
            records.remove(id);
        }
        Ok(())
    }

    fn remove_file(&self, id: &str) -> Result<(), FileError> {
        match fs::remove_file(self.path(id)) {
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
    remove_staging_with(location, checkpoint, |index| {
        TreeManifest(directory.join(format!("{}.tree", checkpoint.identity.offer.id))).read(index)
    })
}

fn remove_staging_with(
    location: &Location,
    checkpoint: &ReceiveCheckpoint,
    read_entry: impl Fn(u64) -> Result<Option<ManifestEntry>, FileError>,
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
            && destination.0.parent() == location.path().parent()
            && destination.0.file_name().and_then(|name| name.to_str())
                == Some(&receipt.saved_name) =>
        {
            if !location.owns(&destination.0)?
                || matches!(location, Location::File { .. })
                    && fs::metadata(&destination.0)?.len() != receipt.size
            {
                return Ok(false);
            }
            if let Location::File { identity, .. } = &location {
                let parent = destination.0.parent().expect("validated staging parent");
                let dir = tree_fs::open_root(parent, true)?;
                let name = location
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("validated staging name");
                match tree_fs::remove_owned(&dir, name, false, *identity) {
                    Ok(_) => crate::native_files::sync_directory(parent)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
            }
            Ok(true)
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

pub(super) struct TreeManifest(PathBuf);

#[derive(Serialize, Deserialize)]
pub(super) struct ManifestEntry {
    pub entry: TreeEntry,
    pub identity: Option<FileIdentity>,
}

impl TreeManifest {
    pub fn read(&self, index: u64) -> Result<Option<ManifestEntry>, FileError> {
        match fs::read(self.0.join(format!("{index}.json"))) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| FileError::SaveFailed),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(FileError::SaveFailed),
        }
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
        let bytes = serde_json::to_vec(&entry).map_err(|_| FileError::SaveFailed)?;
        crate::native_files::write_private_atomic(
            &self.0.join(format!("{}.json", entry.entry.id)),
            &bytes,
        )
        .map_err(|_| FileError::SaveFailed)
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
pub(super) fn commit_fence(phase: &str, name: &str) {
    let Ok(selected) = std::env::var("MIOPUNCH_TEST_FILE_FENCE") else {
        return;
    };
    if selected.split_once(':') != Some((phase, name)) {
        return;
    }
    let marker =
        std::env::var_os("MIOPUNCH_TEST_FILE_FENCE_MARKER").expect("owned fence marker path");
    fs::write(marker, phase).expect("announce actual file transition");
    loop {
        std::thread::park();
    }
}

pub(super) struct Sending<'a> {
    pub journal: &'a Journal,
    pub source: &'a Source,
    pub durable: AtomicBool,
    pub commit_possible: AtomicBool,
}

impl file_transfer::SendJournal for Sending<'_> {
    fn save(&self, checkpoint: SendCheckpoint) -> file_transfer::FileFuture<'_, ()> {
        Box::pin(async move {
            let commit_possible = checkpoint.commit_possible;
            self.journal.write(Record::Send {
                checkpoint,
                source: self.source.clone(),
            })?;
            self.durable.store(true, Ordering::Release);
            self.commit_possible
                .store(commit_possible, Ordering::Release);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::{FileOffer, FileReceipt, TaskIdentity};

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
            peer: "peer".into(),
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
                    path: StoredPath(dir.path().join(format!(".miopunch-{id}.partial"))),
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
