use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{StreamExt, stream};
use iroh::EndpointAddr;
use tokio::sync::{Mutex, Notify};

use crate::{
    admission_rotation::{
        ROTATION_DELIVERY_ALPN, RotationError, RotationProgress, RotationStage, RotationStatus,
    },
    admission_rotation_wire::ProbeOutcome,
    control_protocol::AuthenticatedControl,
    daily_management::{ManagementError, ManagementSession},
    genesis_recovery::GenesisCredential,
    native_client::{ClientError, NativeClient},
    native_network::NativeNetwork,
    recovery_card::RecoveryCard,
    resources::{ContactClass, ResourceEndpoint},
    service_protocol::next_member_sync_peer,
};

/// The worker holds one proposal-bound commit confirmation. A poll or network
/// retry does not expire it; closing the client drops the in-memory consent,
/// while the signed proposal and its acknowledgements survive reopen.
#[derive(Default)]
pub(crate) struct RotationConfirmation {
    pending: Mutex<Option<([u8; 16], ManagementSession)>>,
    wake: Notify,
}

impl RotationConfirmation {
    async fn arm(&self, id: [u8; 16], session: ManagementSession) {
        *self.pending.lock().await = Some((id, session));
        self.wake.notify_one();
    }

    pub(crate) async fn clear(&self) {
        *self.pending.lock().await = None;
    }
}

impl NativeClient {
    pub async fn rotation_progress(&self) -> Result<Option<RotationProgress>, RotationError> {
        let client_runtime = self.runtime();
        client_runtime.node.lock().await.rotation_progress().await
    }

    pub async fn rotation_status(&self) -> Result<Option<RotationStatus>, RotationError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let pending = runtime.rotation_confirmation.pending.lock().await;
        node.rotation_status_with_consent(
            pending
                .as_ref()
                .and_then(|(_, session)| session.rotation.as_ref()),
        )
        .await
    }

    /// Confirm only the currently pending proposal originally issued by this
    /// node, using its saved genesis credential.
    pub async fn confirm_pending_admission_rotation(
        &self,
        id: [u8; 16],
    ) -> Result<RotationProgress, ClientError> {
        let _transition = self.migration.transition.lock().await;
        let runtime = self.runtime();
        runtime.require_ready()?;
        let mut node = runtime.node.lock().await;
        let credential = confirmed_credential(&node, None)?;
        let mut pending = runtime.rotation_confirmation.pending.lock().await;
        let progress =
            if let Some((_, session)) = pending.as_mut().filter(|(current, _)| *current == id) {
                node.confirm_pending_initiator_rotation(session, credential, id)
                    .await?
            } else {
                let mut session = node.begin_management_session();
                let progress = node
                    .confirm_pending_initiator_rotation(&mut session, credential, id)
                    .await?;
                *pending = Some((id, session));
                progress
            };
        runtime.rotation_confirmation.wake.notify_one();
        Ok(progress)
    }

    /// Start a rotation explicitly confirmed for this network. With no recovery
    /// card, use the verified credential already held by this device.
    pub async fn begin_admission_rotation(
        &self,
        card: Option<&RecoveryCard>,
    ) -> Result<RotationProgress, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let mut node = client_runtime.node.lock().await;
        let credential = confirmed_credential(&node, card)?;
        let mut session = node.begin_management_session();
        let progress = node
            .begin_admission_rotation(&mut session, credential)
            .await?;
        client_runtime
            .rotation_confirmation
            .arm(progress.id, session)
            .await;
        Ok(progress)
    }

    /// Confirm this pending rotation by ID. With the root credential, a
    /// current member can take over, or the initiator can renew a round whose
    /// retained set expanded. If a peer already committed it, recover that
    /// decision instead of publishing a takeover.
    pub async fn confirm_admission_rotation(
        &self,
        id: [u8; 16],
        card: Option<&RecoveryCard>,
    ) -> Result<RotationProgress, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let (credential, mut search) = {
            let mut node = client_runtime.node.lock().await;
            node.resume_rotation_activation().await?;
            let progress = node
                .rotation_progress()
                .await?
                .ok_or(RotationError::Rejected)?;
            if progress.id != id {
                return Err(RotationError::Rejected.into());
            }
            if progress.stage == RotationStage::Complete {
                return Ok(progress);
            }
            let credential = confirmed_credential(&node, card)?;
            if credential.anchor() != node.anchor {
                return Err(RotationError::Management(ManagementError::InvalidCredential).into());
            }
            let search = if progress.initiator != node.node_key.verifying_key() {
                Some(node.takeover_search(id, &progress.retained).await?)
            } else {
                None
            };
            (credential, search)
        };
        if let Some(search) = &mut search {
            let peers = search.peers().to_vec();
            let proposals = [search.binding()];
            let mut probes = stream::iter(peers)
                .map(|peer| {
                    let proposals = &proposals;
                    let runtime = &client_runtime;
                    async move {
                        let endpoint = iroh::EndpointId::from_bytes(peer.as_bytes())
                            .map_err(|_| RotationError::Rejected)?;
                        let outcome = reconcile_peer(
                            &runtime.node,
                            &runtime.resources,
                            endpoint,
                            proposals,
                            ContactClass::Foreground,
                        )
                        .await?;
                        Ok::<_, RotationError>((peer, outcome))
                    }
                })
                .buffer_unordered(4);
            let mut failure = None;
            while let Some(result) = probes.next().await {
                match result {
                    Ok((peer, outcome)) => {
                        if search.record(peer, outcome) {
                            break;
                        }
                    }
                    Err(error) => failure = Some(error),
                }
            }
            if let Some(error) = failure
                && !client_runtime
                    .node
                    .lock()
                    .await
                    .rotation_progress()
                    .await?
                    .is_some_and(|p| p.id == id && p.stage == RotationStage::Complete)
            {
                return Err(error.into());
            }
        }
        let mut node = client_runtime.node.lock().await;
        let mut session = node.begin_management_session();
        let progress = node
            .confirm_rotation(&mut session, credential, Some(id), false, search.as_ref())
            .await?;
        if progress.stage == RotationStage::Complete {
            client_runtime.rotation_confirmation.clear().await;
        } else {
            client_runtime
                .rotation_confirmation
                .arm(progress.id, session)
                .await;
        }
        Ok(progress)
    }
}

fn confirmed_credential(
    node: &NativeNetwork,
    card: Option<&RecoveryCard>,
) -> Result<GenesisCredential, ClientError> {
    Ok(match card {
        Some(card) => GenesisCredential::from_saved(card.credential().0, card.anchor().genesis),
        None => node.saved_genesis_credential()?,
    })
}

pub(crate) async fn maintain(
    node: Arc<Mutex<NativeNetwork>>,
    resources: Arc<ResourceEndpoint>,
    recovery_saved: Arc<AtomicBool>,
    replacement_ready: Arc<AtomicBool>,
) {
    tokio::join!(
        push_rotations(&node, &resources, &recovery_saved, &replacement_ready),
        reconcile_rotations(&node, &resources, &recovery_saved, &replacement_ready),
    );
}

async fn push_rotations(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    recovery_saved: &AtomicBool,
    replacement_ready: &AtomicBool,
) {
    let mut ticks = rotation_ticks(resources);
    let mut changes = node.lock().await.store.changes.subscribe();
    let mut rotation = None;
    let mut completed = BTreeSet::new();
    let mut last = None;
    let mut last_collector = None;
    let mut collection_due = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut retry = true;
    loop {
        tokio::select! {
            _ = ticks.tick(), if retry => {},
            changed = changes.changed() => if changed.is_err() { break },
        }
        retry = true;
        if !recovery_saved.load(Ordering::Acquire) || !replacement_ready.load(Ordering::Acquire) {
            retry = false;
            continue;
        }
        let collect = tokio::time::Instant::now() >= collection_due;
        let plan = node.lock().await.rotation_targets(collect).await;
        let (hash, progress, candidates) = match plan {
            Err(_) => continue,
            Ok(None) => {
                retry = false;
                continue;
            }
            Ok(Some(plan)) => plan,
        };
        if rotation != Some(hash) {
            rotation = Some(hash);
            completed.clear();
            last = None;
            last_collector = None;
            collection_due = tokio::time::Instant::now() + Duration::from_secs(60);
        }
        if collect {
            collection_due = tokio::time::Instant::now() + Duration::from_secs(60);
        } else {
            retry = candidates.keys().any(|peer| !completed.contains(peer));
        }
        let peers = candidates.keys().copied().filter(|peer| {
            !completed.contains(peer) && resources.contact_ready(*peer, ContactClass::Rotation)
        });
        let cursor = if collect {
            &mut last_collector
        } else {
            &mut last
        };
        let Some(peer) = next_member_sync_peer(peers, *cursor) else {
            continue;
        };
        *cursor = Some(peer);
        let alpn = candidates[&peer];
        let Ok((connection, attempt)) = resources
            .connect_control_attempt(EndpointAddr::new(peer), alpn, ContactClass::Rotation)
            .await
        else {
            continue;
        };
        let result =
            NativeNetwork::deliver_current_rotation(node, &connection, progress.id, progress.stage)
                .await;
        connection.close(0u32.into(), b"rotation exchange ended");
        match result {
            Ok(delivered) => {
                attempt.succeeded();
                if delivered.stage == RotationStage::Complete {
                    completed.insert(peer);
                }
            }
            Err(error) => {
                attempt.failed(error.to_string());
            }
        }
    }
}

async fn reconcile_rotations(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    recovery_saved: &AtomicBool,
    replacement_ready: &AtomicBool,
) {
    let mut ticks = rotation_ticks(resources);
    let mut changes = node.lock().await.store.changes.subscribe();
    let mut last = None;
    let mut retry = true;
    loop {
        tokio::select! {
            _ = ticks.tick(), if retry => {},
            changed = changes.changed() => if changed.is_err() { break },
        }
        if !recovery_saved.load(Ordering::Acquire) || !replacement_ready.load(Ordering::Acquire) {
            retry = false;
            continue;
        }
        retry = true;
        let Ok(plan) = node.lock().await.rotation_reconciliation_plan().await else {
            continue;
        };
        retry = !plan.is_empty();
        let peers = plan
            .keys()
            .copied()
            .filter(|peer| resources.contact_ready(*peer, ContactClass::Rotation));
        if let Some(peer) = next_member_sync_peer(peers, last) {
            last = Some(peer);
            for batch in plan[&peer].chunks(crate::admission_rotation_wire::MAX_QUERY_PROPOSALS) {
                if !matches!(
                    reconcile_peer(node, resources, peer, batch, ContactClass::Rotation).await,
                    Ok(ProbeOutcome::Miss)
                ) {
                    break;
                }
            }
        }
    }
}

async fn reconcile_peer(
    node: &Mutex<NativeNetwork>,
    resources: &ResourceEndpoint,
    peer: iroh::EndpointId,
    proposals: &[[u8; 32]],
    class: ContactClass,
) -> Result<ProbeOutcome, RotationError> {
    if !resources.contact_ready(peer, class) {
        return Err(RotationError::PathUnavailable);
    }
    let (connection, attempt) = match resources
        .connect_control_attempt(EndpointAddr::new(peer), ROTATION_DELIVERY_ALPN, class)
        .await
    {
        Ok(contact) => contact,
        // This contact API retains the dial cause as text. A busy quota,
        // local rejection or protocol failure is not an offline member.
        Err(crate::resources::ResourceContactError::TemporarilyUnreachable {
            cause: Some(cause),
            ..
        }) if matches!(
            cause.as_str(),
            "bounded contact attempt timed out"
                | "Restricted connection attempt deadline elapsed"
                | "timed out"
                | "No addressing information available"
        ) =>
        {
            return Ok(ProbeOutcome::Unreachable);
        }
        Err(_) => return Err(RotationError::PathUnavailable),
    };
    let result = NativeNetwork::query_rotation_completion(node, &connection, proposals).await;
    connection.close(0u32.into(), b"rotation reconciliation ended");
    match result {
        Ok(reconciled) => {
            attempt.succeeded();
            Ok(if reconciled {
                ProbeOutcome::Adopted
            } else {
                ProbeOutcome::Miss
            })
        }
        Err(error) => {
            attempt.failed(error.to_string());
            Err(error)
        }
    }
}

/// A durable ACK can authorize the switch while the delivery task is still
/// waiting for the peer's final transport confirmation.
pub(crate) async fn commit_when_ready(
    node: Arc<Mutex<NativeNetwork>>,
    resources: Arc<ResourceEndpoint>,
    confirmation: Arc<RotationConfirmation>,
) {
    let mut ticks = rotation_ticks(&resources);
    let mut changes = node.lock().await.store.changes.subscribe();
    let mut retry = true;
    loop {
        tokio::select! {
            _ = ticks.tick(), if retry => {},
            changed = changes.changed() => if changed.is_err() { break },
            _ = confirmation.wake.notified() => {},
        }
        let mut node = node.lock().await;
        let mut pending = confirmation.pending.lock().await;
        retry = commit_pending(&mut node, &mut pending).await;
    }
}

async fn commit_pending(
    node: &mut NativeNetwork,
    pending: &mut Option<([u8; 16], ManagementSession)>,
) -> bool {
    // Recipients retry a failed activation without a second confirmation.
    if node.resume_rotation_activation().await.is_err() {
        return true;
    }
    let Some((id, session)) = pending.as_mut() else {
        return false;
    };
    let Ok(Some(progress)) = node.rotation_progress().await else {
        return true;
    };
    if *id != progress.id || progress.stage == RotationStage::Complete {
        *pending = None;
        return false;
    }
    if progress.retained.len() != progress.acknowledged.len() {
        return false;
    }
    if node.finish_admission_rotation(session).await.is_err() {
        return true;
    }
    *pending = None;
    false
}

fn rotation_ticks(resources: &ResourceEndpoint) -> tokio::time::Interval {
    let interval = Duration::from_millis(resources.maintenance_policy().exploration_interval_ms);
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission_rotation::RotationInitiatorConfirmation;
    use crate::daily_management::ManagementAction;
    use p2panda_core::SigningKey;

    #[tokio::test]
    async fn reopened_initiator_can_arm_only_its_original_round() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let mut node = NativeNetwork::create(&path).await.unwrap();
        let mut session = node.begin_management_session();
        let credential = node.saved_genesis_credential().unwrap();
        let started = node
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        assert_eq!(
            node.rotation_status_with_consent(session.rotation.as_ref())
                .await
                .unwrap()
                .unwrap()
                .confirmation,
            RotationInitiatorConfirmation::Confirmed(started.id)
        );
        node.close().await;

        let mut node = NativeNetwork::open(&path).await.unwrap();
        let status = node
            .rotation_status_with_consent(None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.progress.id, started.id);
        assert_eq!(status.progress.waiting_members().count(), 0);
        assert_eq!(
            status.confirmation,
            RotationInitiatorConfirmation::Required(started.id)
        );
        assert!(!commit_pending(&mut node, &mut None).await);
        let mut session = node.begin_management_session();
        let mut wrong = started.id;
        wrong[0] ^= 1;
        let credential = node.saved_genesis_credential().unwrap();
        assert!(matches!(
            node.confirm_pending_initiator_rotation(&mut session, credential, wrong)
                .await,
            Err(RotationError::Rejected)
        ));
        let credential = node.saved_genesis_credential().unwrap();
        let resumed = node
            .confirm_pending_initiator_rotation(&mut session, credential, started.id)
            .await
            .unwrap();
        assert_eq!(resumed, started);
        assert!(!commit_pending(&mut node, &mut Some((started.id, session))).await);
        let complete = node
            .rotation_status_with_consent(None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(complete.progress.id, started.id);
        assert_eq!(complete.progress.stage, RotationStage::Complete);
        assert_eq!(
            complete.confirmation,
            RotationInitiatorConfirmation::NotApplicable
        );
        node.close().await;
    }

    #[tokio::test]
    async fn failed_publication_and_final_clear_retry_without_new_consent() {
        use crate::management_store::StoreError;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let mut node = NativeNetwork::create(&path).await.unwrap();
        let mut session = node.begin_management_session();
        let credential = node.saved_genesis_credential().unwrap();
        let start = node
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        let mut pending = Some((start.id, session));
        let target = path.join("admission.material");
        std::fs::create_dir(&target).unwrap();
        commit_pending(&mut node, &mut pending).await;
        assert!(pending.is_some());
        assert_eq!(node.scope.secret_generation(), 0);
        let decision: Vec<u8> = sqlx::query_scalar("SELECT completion FROM admission_rotations")
            .fetch_one(&node.store.pool)
            .await
            .unwrap();
        let status = node
            .rotation_status_with_consent(None)
            .await
            .unwrap()
            .unwrap();
        assert!(status.activation_pending);
        assert_eq!(
            status.confirmation,
            RotationInitiatorConfirmation::NotApplicable
        );
        assert_eq!(
            node.rotation_progress().await.unwrap().unwrap().stage,
            RotationStage::Distributing
        );
        let mut daily = node.begin_management_session();
        let add = ManagementAction::AddMember(SigningKey::generate().verifying_key());
        assert!(matches!(
            node.manage(&mut daily, add).await,
            Err(ManagementError::Store(StoreError::AdmissionPaused))
        ));

        std::fs::remove_dir(&target).unwrap();
        sqlx::query(
            "CREATE TRIGGER interrupt_clear BEFORE DELETE ON admission_rotation_activation
                     BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
        )
        .execute(&node.store.pool)
        .await
        .unwrap();
        commit_pending(&mut node, &mut pending).await;
        assert!(pending.is_some());
        assert_eq!(node.scope.secret_generation(), start.generation);
        assert!(matches!(
            node.store.ensure_admissions_open().await,
            Err(StoreError::AdmissionPaused)
        ));
        sqlx::query("DROP TRIGGER interrupt_clear")
            .execute(&node.store.pool)
            .await
            .unwrap();
        commit_pending(&mut node, &mut pending).await;
        assert!(pending.is_none());
        assert_eq!(
            node.rotation_progress().await.unwrap().unwrap().stage,
            RotationStage::Complete
        );
        let retried: Vec<u8> = sqlx::query_scalar("SELECT completion FROM admission_rotations")
            .fetch_one(&node.store.pool)
            .await
            .unwrap();
        assert_eq!(retried, decision);
        node.manage(&mut daily, add).await.unwrap();
        node.close().await;
    }

    #[tokio::test]
    async fn confirmed_rotation_can_commit_after_more_than_sixty_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let mut session = node.begin_management_session();
        let offline = SigningKey::generate().verifying_key();
        node.manage(&mut session, ManagementAction::AddMember(offline))
            .await
            .unwrap();
        let credential = node.saved_genesis_credential().unwrap();
        let started = node
            .begin_admission_rotation(&mut session, credential)
            .await
            .unwrap();
        let mut pending = Some((started.id, session));

        commit_pending(&mut node, &mut pending).await;
        assert!(pending.is_some());
        tokio::time::sleep(Duration::from_secs(61)).await;
        commit_pending(&mut node, &mut pending).await;
        assert!(pending.is_some());
        let waiting = node.rotation_progress().await.unwrap().unwrap();
        assert_eq!(waiting.id, started.id);
        assert_eq!(waiting.stage, RotationStage::Distributing);

        let mut daily = node.begin_management_session();
        node.manage(&mut daily, ManagementAction::RemoveMember(offline))
            .await
            .unwrap();
        commit_pending(&mut node, &mut pending).await;
        let completed = node.rotation_progress().await.unwrap().unwrap();
        assert_eq!(completed.id, started.id);
        assert_eq!(completed.stage, RotationStage::Complete);
        assert!(pending.is_none());
        node.close().await;
    }
}
