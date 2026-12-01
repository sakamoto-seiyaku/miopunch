//! Task metadata and permitted handles share the browser node's storage lease.
use super::{FileError, FileFuture, SendCheckpoint, TaskRecord};
use std::cell::Cell;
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
    async fn remove_file_task(token: u32, scope: &str, id: &str, only_cleared: bool) -> Result<(), JsValue>;
}

pub(super) type Record = TaskRecord<(), String, String>;

#[derive(Clone)]
pub(super) struct Journal {
    token: u32,
    scope: String,
}

impl Journal {
    pub fn new(token: u32, scope: String) -> Self {
        Self { token, scope }
    }

    pub fn scoped(&self, scope: String) -> Self {
        Self::new(self.token, scope)
    }

    pub async fn records(&self) -> Result<Vec<(Record, JsValue)>, JsValue> {
        let records = read_file_tasks(self.token, &self.scope).await?;
        js_sys::Array::from(&records)
            .iter()
            .map(decode)
            .collect()
    }

    pub async fn record(&self, id: &str) -> Result<Option<(Record, JsValue)>, FileError> {
        let value = read_file_task(self.token, &self.scope, id).await.map_err(|_| FileError::SaveFailed)?;
        (!value.is_null()).then(|| decode(value)).transpose().map_err(|_| FileError::SaveFailed)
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
            matches!(record, Record::Saved { .. }),
            cleared,
            crate::file_transfer::TASK_HISTORY as u32,
        )
        .await
        .map_err(|_| FileError::SaveFailed)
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

fn decode(value: JsValue) -> Result<(Record, JsValue), JsValue> {
    let item = js_sys::Reflect::get(&value, &"record".into())?;
    let record: Record = serde_json::from_str(
        &item.as_string().ok_or_else(|| JsValue::from_str("invalid file task record"))?,
    ).map_err(crate::error)?;
    record.validate().map_err(crate::error)?;
    let handle = js_sys::Reflect::get(&value, &"handle".into())?;
    Ok((record, handle))
}

pub(super) struct Sending<'a> {
    pub journal: &'a Journal,
    pub handle: &'a JsValue,
    pub durable: Cell<bool>,
    pub commit_possible: Cell<bool>,
}

impl crate::file_transfer::SendJournal for Sending<'_> {
    fn save(&self, checkpoint: SendCheckpoint) -> FileFuture<'_, ()> {
        Box::pin(async move {
            self.durable.set(true);
            let commit_possible = checkpoint.commit_possible;
            self.journal
                .write(
                    Record::Send {
                        checkpoint,
                        source: (),
                    },
                    self.handle,
                )
                .await?;
            self.commit_possible.set(commit_possible);
            Ok(())
        })
    }
}
