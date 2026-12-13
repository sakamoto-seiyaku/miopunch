//! Task metadata and permitted handles share the browser node's storage lease.
use super::{FileError, FileFuture, Hash, SendCheckpoint, TaskRecord};
use crate::file_transfer::{ReceiptJournal, SettledSend};
use std::cell::{Cell, RefCell};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = readFileTasks)]
    async fn read_file_tasks(token: u32, scope: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = readFileTask)]
    async fn read_file_task(token: u32, scope: &str, id: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = saveFileTask)]
    async fn save_file_task(
        token: u32,
        scope: &str,
        id: &str,
        record: &str,
        handle: &JsValue,
        saved: bool,
        cleared: bool,
        limit: u32,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = removeFileTask)]
    async fn remove_file_task(
        token: u32,
        scope: &str,
        id: &str,
        only_cleared: bool,
    ) -> Result<(), JsValue>;
}

pub(super) type Record = TaskRecord<(), String, String>;

#[derive(Clone)]
pub(super) struct Journal {
    token: u32,
    scope: String,
}

impl Journal {
    pub fn new(token: u32, namespace: &str, network: Option<Hash>) -> Self {
        let genesis = network.map_or_else(String::new, |hash| hash.to_string());
        Self {
            token,
            scope: format!("{namespace}:{genesis}"),
        }
    }

    pub fn for_network(&self, namespace: &str, network: Hash) -> Self {
        Self::new(self.token, namespace, Some(network))
    }

    pub async fn records(&self) -> Result<(Vec<(Record, JsValue)>, Vec<String>), JsValue> {
        let entries = read_file_tasks(self.token, &self.scope).await?;
        let mut records = Vec::new();
        let mut quarantined = Vec::new();
        for entry in js_sys::Array::from(&entries).iter() {
            // Taken from getAllKeys in the same transaction, not from the body.
            let id = js_sys::Reflect::get(&entry, &"storageId".into())?
                .as_string()
                .ok_or_else(|| crate::error("invalid file task storage key"))?;
            match decode(entry, &id) {
                Ok(row) => records.push(row),
                Err(_) => {
                    log_quarantined(&id, "invalid journal record or mismatched task key");
                    quarantined.push(id);
                }
            }
        }
        Ok((records, quarantined))
    }

    pub async fn record(&self, id: &str) -> Result<Option<(Record, JsValue)>, FileError> {
        let value = read_file_task(self.token, &self.scope, id)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        if value.is_null() {
            return Ok(None);
        }
        decode(value, id)
            .map(Some)
            .map_err(|_| FileError::SaveFailed)
    }

    pub async fn write(&self, record: Record, handle: &JsValue) -> Result<(), FileError> {
        let bytes = serde_json::to_string(&record).map_err(|_| FileError::SaveFailed)?;
        let cleared = matches!(record, Record::Cleared { staging: None, .. });
        save_file_task(
            self.token,
            &self.scope,
            &record.identity().offer.id,
            &bytes,
            handle,
            record.evictable(),
            cleared,
            crate::file_transfer::TASK_HISTORY as u32,
        )
        .await
        .map_err(|_| FileError::SaveFailed)
    }

    /// Reconcile while the caller owns this receive (startup, follow-up or
    /// removal). A successful return always describes the committed row.
    pub async fn reconcile(
        &self,
        namespace: &str,
        record: &Record,
        handle: &JsValue,
        clear: bool,
    ) -> Result<Record, FileError> {
        let (checkpoint, location) = match record {
            Record::Publishing {
                checkpoint,
                location,
                ..
            }
            | Record::Receive {
                checkpoint,
                location,
            }
            | Record::Cleared {
                staging: Some((checkpoint, location)),
                ..
            } => (checkpoint, location),
            _ => return Ok(record.clone()),
        };
        let identity = &checkpoint.identity;
        let id = &identity.offer.id;
        if *location != super::opfs_partial_path(namespace, id)
            || identity.offer.tree_entries.is_some()
            || handle.is_null()
            || handle.is_undefined()
        {
            return Err(FileError::SaveFailed);
        }
        let deleting = matches!(record, Record::Cleared { .. });
        let sink = super::sink_reopen(namespace, id, handle, deleting)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        // The full prefix proves initial ownership. After commit, some (or
        // all) segments may already be gone: use the saved capabilities only.
        let claim = if clear && !deleting && !sink.is_null() {
            super::sink_claim(&sink)
                .await
                .map_err(|_| FileError::SaveFailed)?
        } else {
            handle.clone()
        };
        if !sink.is_null() && !deleting && (clear || matches!(record, Record::Publishing { .. })) {
            super::verify_staging(&sink, checkpoint).await?;
        }
        if let Record::Publishing {
            receipt,
            destination,
            ..
        } = record
        {
            if destination != &receipt.saved_name {
                return Err(FileError::SaveFailed);
            }
            if super::verified_publication(namespace, receipt).await? {
                discard_staging(&sink).await?;
                let saved = Record::Saved {
                    identity: identity.clone(),
                    receipt: receipt.clone(),
                    location: destination.clone(),
                };
                self.write(saved.clone(), &JsValue::NULL).await?;
                return Ok(saved);
            }
            if sink.is_null() {
                return Err(FileError::SaveFailed);
            }
        }
        let receive = Record::Receive {
            checkpoint: checkpoint.clone(),
            location: location.clone(),
        };
        if matches!(record, Record::Publishing { .. }) {
            self.write(receive.clone(), handle).await?;
        }
        if !clear && !deleting {
            return if sink.is_null() {
                Err(FileError::SaveFailed)
            } else {
                Ok(receive)
            };
        }
        if !deleting {
            // Staging is a deletion intent, not the cleared acknowledgement.
            self.write(
                Record::Cleared {
                    identity: identity.clone(),
                    staging: Some((checkpoint.clone(), location.clone())),
                },
                &claim,
            )
            .await?;
        }
        let owned = if deleting || sink.is_null() {
            sink
        } else {
            super::sink_reopen(namespace, id, &claim, true)
                .await
                .map_err(|_| FileError::SaveFailed)?
        };
        discard_staging(&owned).await?;
        let cleared = Record::Cleared {
            identity: identity.clone(),
            staging: None,
        };
        self.write(cleared.clone(), &JsValue::NULL).await?;
        Ok(cleared)
    }

    pub async fn remove(&self, id: &str) -> Result<(), FileError> {
        remove_file_task(self.token, &self.scope, id, false)
            .await
            .map_err(|_| FileError::SaveFailed)
    }

    pub async fn forget_cleared(&self, id: &str) -> Result<(), FileError> {
        remove_file_task(self.token, &self.scope, id, true)
            .await
            .map_err(|_| FileError::SaveFailed)
    }
}

async fn discard_staging(sink: &JsValue) -> Result<(), FileError> {
    if !sink.is_null() {
        super::sink_abort(sink)
            .await
            .map_err(|_| FileError::SaveFailed)?;
    }
    Ok(())
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = warn)]
    fn warn(message: &str);
}

pub(super) fn log_quarantined(task: &str, reason: &str) {
    warn(&format!(
        "MioCube file task recovery skipped {task}: {reason}"
    ));
}

fn decode(value: JsValue, id: &str) -> Result<(Record, JsValue), JsValue> {
    let item = js_sys::Reflect::get(&value, &"record".into())?;
    let record = decode_record(
        id,
        &item
            .as_string()
            .ok_or_else(|| JsValue::from_str("invalid file task record"))?,
    )
    .map_err(crate::error)?;
    let handle = js_sys::Reflect::get(&value, &"handle".into())?;
    Ok((record, handle))
}

fn decode_record(id: &str, raw: &str) -> Result<Record, FileError> {
    let record: Record = serde_json::from_str(raw).map_err(|_| FileError::SaveFailed)?;
    record.validate()?;
    if record.identity().offer.id != id {
        return Err(FileError::SaveFailed);
    }
    if let Record::Saved {
        location, receipt, ..
    } = &record
        && *location != receipt.saved_name
    {
        return Err(FileError::SaveFailed);
    }
    Ok(record)
}

/// The terminal row supersedes the checkpoint in one transaction. A leftover
/// handle is only a pending cleanup marker, never a resumable source.
pub(super) struct Settlement<'a> {
    pub journal: &'a Journal,
    pub handle: &'a JsValue,
}

impl ReceiptJournal for Settlement<'_> {
    fn persist<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()> {
        Box::pin(self.journal.write(Record::Sent(sent.clone()), self.handle))
    }

    fn prune<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()> {
        Box::pin(async move {
            if !self.handle.is_null() {
                self.journal
                    .write(Record::Sent(sent.clone()), &JsValue::NULL)
                    .await?;
            }
            Ok(())
        })
    }

    fn diagnostic(&self, id: &str, operation: &'static str, error: FileError) {
        warn(&format!(
            "MioCube file sender {id}: {operation} failed: {error:?}"
        ));
    }
}

pub(super) struct Sending<'a> {
    pub journal: &'a Journal,
    pub handle: &'a JsValue,
    pub durable: Cell<bool>,
    pub commit_possible: Cell<bool>,
    pub pending: RefCell<Option<FileFuture<'a, bool>>>,
}

impl Sending<'_> {
    // Dropping the upload future does not cancel IndexedDB. Keep ownership
    // of the write until its transaction commits or aborts, even on close.
    pub async fn flush(&self) -> Result<(), FileError> {
        let result = std::future::poll_fn(|cx| {
            let mut slot = self.pending.borrow_mut();
            let Some(write) = slot.as_mut() else {
                return std::task::Poll::Ready(None);
            };
            let result = std::task::ready!(write.as_mut().poll(cx));
            *slot = None;
            std::task::Poll::Ready(Some(result))
        })
        .await;
        if let Some(result) = result {
            self.commit_possible.set(result?);
            self.durable.set(true);
        }
        Ok(())
    }
}

impl crate::file_transfer::SendJournal for Sending<'_> {
    fn save(&self, checkpoint: SendCheckpoint) -> FileFuture<'_, ()> {
        let journal = self.journal;
        let handle = self.handle;
        self.pending.replace(Some(Box::pin(async move {
            let commit_possible = checkpoint.commit_possible;
            journal
                .write(
                    Record::Send {
                        checkpoint,
                        source: (),
                    },
                    handle,
                )
                .await?;
            Ok(commit_possible)
        })));
        Box::pin(self.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_row_does_not_invalidate_other_records() {
        let record = Record::Cleared {
            identity: crate::file_transfer::TaskIdentity {
                offer: crate::file_transfer::FileOffer {
                    selected_destination: false,
                    id: "01".repeat(16),
                    name: "test.txt".into(),
                    size: 0,
                    sha256: "00".repeat(32),
                    tree_entries: None,
                },
                peer: iroh::SecretKey::from_bytes(&[7; 32]).public().to_string(),
                attempts: 1,
                guest_grant: None,
            },
            staging: None,
        };
        let raw = serde_json::to_string(&record).unwrap();
        let id = &record.identity().offer.id;
        assert!(decode_record(&"02".repeat(16), &raw).is_err());
        let recovered: Vec<_> = ["{broken", raw.as_str(), "{}"]
            .into_iter()
            .filter_map(|row| decode_record(id, row).ok())
            .collect();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].identity(), record.identity());
    }
}
