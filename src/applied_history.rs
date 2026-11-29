//! Immutable signed-history chunks shared by node snapshots. Appending a
//! replica record retains the old chunks without cloning their original bodies.
use std::{
    collections::HashMap,
    ops::{Deref, Index},
    sync::{Arc, OnceLock},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use p2panda_core::Hash;

use crate::management_auth::{AuthError, ManagementAuth, NetworkAnchor};
use crate::management_record::stored_records;
use crate::service_protocol::ManagementRecords;

type Record = (Vec<u8>, Option<Vec<u8>>);

#[derive(Default)]
struct RecordsChunk {
    prefix: Option<Arc<RecordsChunk>>,
    records: Vec<Arc<Record>>,
    first: Option<Arc<Record>>,
    len: usize,
}

#[derive(Default)]
struct History {
    records: Arc<RecordsChunk>,
    flattened: OnceLock<ManagementRecords>,
    verified: OnceLock<(NetworkAnchor, Arc<ManagementAuth>)>,
}

// A long append history must not recursively drop one stack frame per record.
impl Drop for RecordsChunk {
    fn drop(&mut self) {
        let mut prefix = self.prefix.take();
        while let Some(previous) = prefix {
            match Arc::try_unwrap(previous) {
                Ok(mut previous) => prefix = previous.prefix.take(),
                Err(_) => break,
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct AppliedHistory(Arc<History>);

/// An exchange owns its original references even while receipt publishes a new
/// history. Building the index visits each retained chunk once.
pub(crate) struct OriginalIndex {
    pub(crate) records: HashMap<Hash, Arc<Record>>,
    pub(crate) chunks: usize,
}

impl From<ManagementRecords> for AppliedHistory {
    fn from(records: ManagementRecords) -> Self {
        let records: Vec<_> = records.into_iter().map(Arc::new).collect();
        Self(Arc::new(History {
            records: Arc::new(RecordsChunk {
                first: records.first().cloned(),
                len: records.len(),
                records,
                prefix: None,
            }),
            flattened: OnceLock::new(),
            verified: OnceLock::new(),
        }))
    }
}

impl AppliedHistory {
    pub(crate) fn len(&self) -> usize {
        self.0.records.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn same_version(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn original_index(&self) -> OriginalIndex {
        let mut records = HashMap::with_capacity(self.len());
        let mut chunks = 0;
        let mut current = Some(self.0.records.as_ref());
        while let Some(chunk) = current {
            chunks += 1;
            for record in &chunk.records {
                records.insert(Hash::digest(&record.0), record.clone());
            }
            current = chunk.prefix.as_deref();
        }
        OriginalIndex { records, chunks }
    }

    fn suffix(&self, start: usize) -> impl DoubleEndedIterator<Item = &Record> {
        let mut chunks = Vec::new();
        let mut current = self.0.records.as_ref();
        while current.len > start {
            let prefix_len = current.prefix.as_ref().map_or(0, |prefix| prefix.len);
            chunks.push(&current.records[start.saturating_sub(prefix_len)..]);
            if prefix_len <= start {
                break;
            }
            current = current.prefix.as_deref().expect("history prefix");
        }
        chunks.into_iter().rev().flatten().map(Arc::as_ref)
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = &Record> {
        self.suffix(0)
    }

    pub(crate) fn to_vec(&self) -> ManagementRecords {
        self.iter().cloned().collect()
    }

    pub(crate) fn starts_with(&self, records: &[Record]) -> bool {
        self.len() >= records.len() && self.iter().zip(records).all(|(left, right)| left == right)
    }

    /// Only new originals cross the Rust/JS persistence seam during replica receipt.
    pub(crate) fn delta_json(&self, start: usize) -> Result<String, serde_json::Error> {
        let encoded: Vec<_> = self.suffix(start).map(encode_record).collect();
        serde_json::to_string(&encoded)
    }

    pub(crate) fn verified(&self, anchor: NetworkAnchor) -> Result<&ManagementAuth, AuthError> {
        Ok(self.verified_arc(anchor)?.as_ref())
    }

    pub(crate) fn verified_arc(&self, anchor: NetworkAnchor) -> Result<&Arc<ManagementAuth>, AuthError> {
        let verified = &self.0.verified;
        let view = match verified.get() {
            Some(view) => view,
            None => {
                let mut auth = ManagementAuth::new(anchor);
                for (header, body) in self.iter() {
                    auth.accept_record(header, body.as_deref())?;
                }
                verified.get_or_init(|| (anchor, Arc::new(auth)))
            }
        };
        if view.0 != anchor {
            return Err(AuthError::InvalidEnvelope);
        }
        Ok(&view.1)
    }

    pub(crate) fn push(&mut self, record: Record) {
        self.extend(vec![record]);
    }

    pub(crate) fn extend(&mut self, records: ManagementRecords) {
        if records.is_empty() { return; }
        let records: Vec<_> = records.into_iter().map(Arc::new).collect();
        self.0 = Arc::new(History {
            records: Arc::new(RecordsChunk {
                prefix: Some(self.0.records.clone()),
                first: self.0.records.first.clone().or_else(|| records.first().cloned()),
                len: self.len() + records.len(),
                records,
            }),
            flattened: OnceLock::new(),
            verified: OnceLock::new(),
        });
    }

    /// The merge applied each appended record before publishing this immutable view.
    pub(crate) fn remember_verified(&self, anchor: NetworkAnchor, auth: ManagementAuth) {
        self.0.verified.get_or_init(|| (anchor, Arc::new(auth)));
    }
}

impl Index<usize> for AppliedHistory {
    type Output = Record;

    fn index(&self, index: usize) -> &Self::Output {
        if index == 0 {
            return self.0.records.first.as_deref().expect("history index");
        }
        let mut current = self.0.records.as_ref();
        loop {
            let prefix_len = current.prefix.as_ref().map_or(0, |prefix| prefix.len);
            if index >= prefix_len {
                return &current.records[index - prefix_len];
            }
            current = current.prefix.as_deref().expect("history prefix");
        }
    }
}

// Existing wire and backup consumers can explicitly request one contiguous
// history. Ordinary iteration, validation and replica append do not flatten it.
impl Deref for AppliedHistory {
    type Target = ManagementRecords;

    fn deref(&self) -> &Self::Target {
        self.0.flattened.get_or_init(|| self.to_vec())
    }
}

fn encode_record((header, body): &Record) -> (String, Option<String>) {
    (STANDARD.encode(header), body.as_ref().map(|body| STANDARD.encode(body)))
}

impl Serialize for AppliedHistory {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter().map(encode_record))
    }
}

impl<'de> Deserialize<'de> for AppliedHistory {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(stored_records::deserialize(deserializer)?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::{Hash, SigningKey};

    #[test]
    fn appended_snapshots_preserve_old_originals_and_the_existing_wire_format() {
        #[derive(Serialize)]
        struct Originals(#[serde(with = "stored_records")] ManagementRecords);

        let initial = vec![(vec![1, 2], None), (vec![3], Some(vec![]))];
        let before = AppliedHistory::from(initial.clone());
        let mut after = before.clone();
        let added = (vec![4, 5], Some(vec![6; 1024]));
        after.push(added.clone());
        assert_eq!(before.to_vec(), initial);
        assert_eq!(after.iter().rev().next(), Some(&added));
        assert_eq!(after[0], initial[0]);
        let expected: ManagementRecords = initial.iter().cloned().chain([added.clone()]).collect();
        let wire = serde_json::to_string(&after).unwrap();
        assert_eq!(wire, serde_json::to_string(&Originals(expected.clone())).unwrap());
        assert_eq!(serde_json::from_str::<AppliedHistory>(&wire).unwrap().to_vec(), expected);
        assert_eq!(after.delta_json(initial.len()).unwrap(), serde_json::to_string(&Originals(vec![added])).unwrap());
        assert_eq!(after.as_slice(), expected.as_slice());
    }

    #[test]
    fn discarded_snapshot_caches_do_not_follow_shared_original_chunks() {
        let original = AppliedHistory::from(vec![(vec![1], Some(vec![2; 1024]))]);
        let anchor = NetworkAnchor {
            root: SigningKey::from_bytes(&[1; 32]).verifying_key(),
            genesis: Hash::from_bytes([2; 32]),
        };
        original.remember_verified(anchor, ManagementAuth::new(anchor));
        let view = Arc::downgrade(&original.0);
        let verifier = Arc::downgrade(&original.0.verified.get().unwrap().1);
        assert_eq!(original.as_slice().len(), 1);
        let mut next = original.clone();
        next.push((vec![3], None));
        drop(original);
        assert!(view.upgrade().is_none());
        assert!(verifier.upgrade().is_none());
        assert_eq!(next[0], (vec![1], Some(vec![2; 1024])));
    }

    #[test]
    fn a_long_append_history_releases_without_recursive_drop() {
        let mut history = AppliedHistory::default();
        for index in 0u32..50_000 {
            history.push((index.to_be_bytes().to_vec(), None));
        }
        assert_eq!(history.iter().count(), 50_000);
        assert_eq!(history[49_999].0, 49_999u32.to_be_bytes());
        drop(history);
    }

    #[test]
    fn original_index_retains_records_with_one_visit_per_chunk() {
        let mut history = AppliedHistory::default();
        for count in [128u32, 256] {
            for index in history.len() as u32..count {
                history.push((index.to_be_bytes().to_vec(), Some(vec![7; 4096])));
            }
            let index = history.original_index();
            assert_eq!(index.records.len(), count as usize);
            assert_eq!(index.chunks, count as usize + 1);
            for record in history.iter() {
                let indexed = &index.records[&Hash::digest(&record.0)];
                assert!(std::ptr::eq(record, indexed.as_ref()));
            }
            drop(history.clone());
            assert_eq!(index.records[&Hash::digest(&0u32.to_be_bytes())].1.as_ref().unwrap().len(), 4096);
        }
    }
}
