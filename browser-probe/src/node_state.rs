//! The browser node's strict IndexedDB commit and runtime publication.
use super::*;
use std::rc::Rc;

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = saveNode)]
    async fn save_with_receipt(
        token: u32,
        previous: JsValue,
        next: String,
        receipt: &str,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = checkNode)]
    async fn check_node(token: u32, expected: &str) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch, js_name = saveReplica)]
    async fn save_replica(
        token: u32,
        previous: &str,
        added: &str,
        pending: &str,
    ) -> Result<String, JsValue>;
}

/// An optimistic edit stays bound to the disk version and lease it read.
pub(in crate::network) struct NodeVersion<'a> {
    gate: &'a BrowserGate,
    previous: Arc<str>,
    other_state_bytes: usize,
    version_is_snapshot: bool,
    pub(in crate::network) lease: u32,
}

/// Keep the writer only through local state validation and IndexedDB commits,
/// never while waiting on network I/O.
pub(in crate::network) struct NodeWrite<'a> {
    version: NodeVersion<'a>,
    _writer: tokio::sync::MutexGuard<'a, ()>,
}

impl BrowserGate {
    async fn read_version(&self) -> Result<(Box<SavedNode>, NodeVersion<'_>), JsValue> {
        let (saved, raw, token, migration_owner, other_state_bytes, version_is_snapshot) = {
            let state = self.0.lock().unwrap();
            (
                Box::new(state.saved.as_ref().ok_or_else(rejected)?.as_ref().clone()),
                state.installed_raw.clone().ok_or_else(rejected)?,
                state.lease.ok_or_else(rejected)?,
                state.migration_owner.clone(),
                state.other_state_bytes,
                state.version_is_snapshot,
            )
        };
        let expected = if let Some(owner) = migration_owner {
            let owner = owner.upgrade().ok_or_else(rejected)?;
            let state = owner.lock().unwrap();
            let active = state.saved.as_ref().ok_or_else(rejected)?;
            let inactive = &active.migration.as_ref().ok_or_else(rejected)?.inactive;
            if serde_json::to_string(inactive).map_err(error)? != raw.as_ref() {
                return Err(error("browser migration context changed"));
            }
            state.installed_raw.clone().ok_or_else(rejected)?
        } else {
            raw.clone()
        };
        if !check_node(token, &expected).await? {
            return Err(error("browser service state changed or storage cleared"));
        }
        Ok((
            saved,
            NodeVersion {
                gate: self,
                previous: raw,
                other_state_bytes,
                version_is_snapshot,
                lease: token,
            },
        ))
    }

    pub(in crate::network) async fn snapshot(
        &self,
    ) -> Result<(SavedNode, NodeVersion<'_>), JsValue> {
        let _writer = self.2.lock().await;
        let (saved, version) = self.read_version().await?;
        Ok((*saved, version))
    }

    pub(in crate::network) async fn installed(&self) -> Result<Box<SavedNode>, JsValue> {
        // Admission polls this future inside the WASM handshake. Keep the full
        // node out of the nested protocol frames.
        let _writer = self.2.lock().await;
        Ok(self.read_version().await?.0)
    }

    pub(in crate::network) async fn write_node(
        &self,
    ) -> Result<(SavedNode, NodeWrite<'_>), JsValue> {
        let guard = self.2.lock().await;
        let (saved, version) = self.read_version().await?;
        Ok((
            *saved,
            NodeWrite {
                version,
                _writer: guard,
            },
        ))
    }

    pub(in crate::network) async fn update_saved<T>(
        &self,
        edit: impl FnOnce(&mut SavedNode) -> Result<T, JsValue>,
    ) -> Result<T, JsValue> {
        let (mut saved, mut write) = self.write_node().await?;
        let before = (!write.version.version_is_snapshot).then(|| saved.clone());
        let result = edit(&mut saved)?;
        let raw = encode_saved(&saved)?;
        let changed = match before {
            Some(before) => raw != serde_json::to_string(&before).map_err(error)?,
            None => raw != write.version.previous.as_ref(),
        };
        if changed {
            write.version.persist(&saved, raw, None, None).await?;
        }
        Ok(result)
    }

    /// The caller only changes management originals and pending predecessors.
    pub(in crate::network) async fn update_history(
        &self,
        edit: impl FnOnce(&mut SavedNode) -> Result<(), JsValue>,
    ) -> Result<(), JsValue> {
        let (saved, mut write) = self.write_node().await?;
        let mut next = saved.clone();
        edit(&mut next)?;
        if next.records.len() != saved.records.len() || next.pending != saved.pending {
            write.version.persist_replica(&saved, &next).await?;
        }
        Ok(())
    }

    /// Once a verified page enters IndexedDB, publish that commit even when the
    /// exchange reaches its deadline and drops the waiting receiver.
    pub(in crate::network) async fn update_saved_owned<T: 'static>(
        &self,
        edit: impl FnOnce(&mut SavedNode) -> Result<T, JsValue> + 'static,
    ) -> Result<T, JsValue> {
        let gate = self.clone();
        let (done, result) = tokio::sync::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = done.send(gate.update_saved(edit).await);
        });
        result.await.map_err(error)?
    }

    /// Retain the writer until both the incremental strict commit and its live
    /// authorization publication finish, even if a caller deadline drops the waiter.
    pub(in crate::network) async fn ingest_replica_owned(
        &self,
        header: Vec<u8>,
        body: Option<Vec<u8>>,
    ) -> Result<Hash, JsValue> {
        let gate = self.clone();
        let (done, result) = tokio::sync::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let commit = async {
                let (saved, mut write) = gate.write_node().await?;
                let anchor = saved.invitation()?.anchor;
                let id = crate::management_auth::decode_complete(&header, body.as_deref(), anchor)
                    .map_err(error)?
                    .hash();
                let next = saved.merge_records(vec![(header, body)])?;
                if next.records.len() != saved.records.len() || next.pending != saved.pending {
                    write.version.persist_replica(&saved, &next).await?;
                }
                if !next
                    .records
                    .verified(anchor)
                    .map_err(error)?
                    .contains_operation(id)
                    && !next
                        .pending
                        .iter()
                        .any(|record| Hash::digest(&record.0) == id)
                {
                    return Err(error("management record rejected by causal authorization"));
                }
                Ok(id)
            }
            .await;
            let _ = done.send(commit);
        });
        result.await.map_err(error)?
    }
}

impl NodeVersion<'_> {
    // Once IndexedDB starts, await settlement and publish under the same
    // writer guard. Callers must bound the wire phase, not this commit.
    async fn persist(
        &mut self,
        next: &SavedNode,
        raw: String,
        receipt: Option<&str>,
        retire: Option<&Rc<files::BrowserFiles>>,
    ) -> Result<(), JsValue> {
        let file_network = retire
            .map(|_| {
                next.invitation()
                    .map(|invitation| invitation.anchor.genesis)
            })
            .transpose()?;
        let other_state_bytes = next.other_state_bytes(raw.len());
        let previous = JsValue::from_str(&self.previous);
        if let Some(receipt) = receipt {
            save_with_receipt(self.lease, previous, raw.clone(), receipt).await?;
        } else {
            save_node(self.lease, previous, raw.clone()).await?;
        }
        if let Some((files, network)) = retire.zip(file_network) {
            files.reset_for_network(network);
        }
        self.other_state_bytes = other_state_bytes;
        self.previous = raw.into();
        self.version_is_snapshot = true;
        self.gate
            .install_version(next, self.previous.clone(), self.other_state_bytes, true);
        Ok(())
    }

    async fn persist_replica(
        &mut self,
        previous: &SavedNode,
        next: &SavedNode,
    ) -> Result<(), JsValue> {
        // Originals were settled against the previous validated node. Prepare
        // its changed permission projection before committing; unrelated saved
        // journals and already checked pending originals are unchanged.
        next.service_access()?;
        let previous_pending = serde_json::to_string(&previous.pending).map_err(error)?;
        let pending = serde_json::to_string(&next.pending).map_err(error)?;
        let added = next
            .records
            .delta_json(previous.records.len())
            .map_err(error)?;
        let additions = next.records.len() - previous.records.len();
        // Record tuple bytes are exempt from the existing other-state budget;
        // the array delimiters and bounded pending set keep their exact sizes.
        let commas = additions.saturating_sub(usize::from(previous.records.is_empty()));
        let other_state_bytes =
            self.other_state_bytes - previous_pending.len() + pending.len() + commas;
        SavedNode::check_other_state_size(other_state_bytes)?;
        let version = save_replica(self.lease, &self.previous, &added, &pending).await?;
        self.previous = version.into();
        self.other_state_bytes = other_state_bytes;
        self.version_is_snapshot = false;
        self.gate
            .install_version(next, self.previous.clone(), other_state_bytes, false);
        Ok(())
    }

    pub(in crate::network) async fn commit(mut self, next: &SavedNode) -> Result<(), JsValue> {
        let _guard = self.gate.2.lock().await;
        self.persist(next, encode_saved(next)?, None, None).await
    }
}

impl NodeWrite<'_> {
    pub(in crate::network) async fn commit(&mut self, next: &SavedNode) -> Result<(), JsValue> {
        self.version
            .persist(next, encode_saved(next)?, None, None)
            .await
    }

    pub(in crate::network) async fn switch(
        &mut self,
        next: &SavedNode,
        receipt: Option<&str>,
        files: &Rc<files::BrowserFiles>,
    ) -> Result<(), JsValue> {
        self.version
            .persist(next, encode_saved(next)?, receipt, Some(files))
            .await
    }
}

impl BrowserNetwork {
    pub(in crate::network) async fn refresh_service_snapshot(&mut self) -> Result<(), JsValue> {
        self.lease.as_ref().ok_or_else(rejected)?;
        let (saved, version) = self.gate.snapshot().await?;
        self.saved = saved;
        self.committed = version.previous;
        Ok(())
    }

    pub(in crate::network) async fn commit(&mut self, next: SavedNode) -> Result<(), JsValue> {
        self.commit_node(next, None).await
    }

    pub(in crate::network) async fn commit_node(
        &mut self,
        next: SavedNode,
        receipt: Option<&str>,
    ) -> Result<(), JsValue> {
        let lease = self.lease.as_ref().ok_or_else(rejected)?.0;
        let _guard = self.gate.2.lock().await;
        let (other_state_bytes, version_is_snapshot) = {
            let state = self.gate.0.lock().unwrap();
            (state.other_state_bytes, state.version_is_snapshot)
        };
        let mut version = NodeVersion {
            gate: &self.gate,
            lease,
            previous: self.committed.clone(),
            other_state_bytes,
            version_is_snapshot,
        };
        version
            .persist(&next, encode_saved(&next)?, receipt, None)
            .await?;
        self.committed = version.previous;
        self.saved = next;
        Ok(())
    }
}

fn encode_saved(next: &SavedNode) -> Result<String, JsValue> {
    next.verify()?;
    next.validate_migration()?;
    let raw = serde_json::to_string(next).map_err(error)?;
    next.check_snapshot_size(raw.len())?;
    Ok(raw)
}

impl SavedNode {
    /// Applied signed history can span many exchange pages. Keep the previous
    /// local limit on the rest of the snapshot, including unresolved records.
    pub(in crate::network) fn check_snapshot_size(
        &self,
        serialized_len: usize,
    ) -> Result<(), JsValue> {
        const OTHER_STATE_LIMIT: usize = 80 * 1024 * 1024;
        if serialized_len <= OTHER_STATE_LIMIT {
            return Ok(());
        }
        Self::check_other_state_size(self.other_state_bytes(serialized_len))
    }

    pub(in crate::network) fn other_state_bytes(&self, serialized_len: usize) -> usize {
        let mut remaining = serialized_len;
        for node in std::iter::once(self).chain(self.migration.iter().map(|m| m.inactive.as_ref()))
        {
            let staged = node
                .admission_history
                .iter()
                .chain(node.rotation_history.iter())
                .flat_map(|page| page.records.iter());
            for record in node.records.iter().chain(staged) {
                remaining = remaining
                    .saturating_sub(crate::management_record::stored_records::json_size(record));
            }
        }
        remaining
    }

    fn check_other_state_size(bytes: usize) -> Result<(), JsValue> {
        if bytes <= 80 * 1024 * 1024 {
            return Ok(());
        }
        Err(error(
            "browser state outside management history is too large",
        ))
    }
}
