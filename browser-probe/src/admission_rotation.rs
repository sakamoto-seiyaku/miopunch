//! IndexedDB adapter for the shared admission-secret rotation protocol.
use super::*;
use crate::admission_rotation_wire::{
    ADMISSION_ROTATION_ALPN, COMPLETION_QUERY, CommitConsent, CommitDecision, CompletionQuery,
    MAX_QUERY_PROPOSALS, PROPOSAL_DOMAIN, ProbeOutcome, Proposal, ROTATION_DELIVERY_ALPN,
    Reconciliation, RotationExchange, RotationHistory, RotationProgress, RotationStage,
    SavedRotation, Signed, TakeoverSearch, decode, encode, retained_members, rotation_deadline,
    send_history, verify_ack, verify_proposal, wire_io,
};
use crate::node_control_backup::NativeRotationState;
use crate::recovery_card::RecoveryCard;
use iroh_base::EndpointId;
use n0_future::time::{Instant, sleep};
use p2panda_core::{Signature, SigningKey};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use tokio::sync::Notify;

pub(super) use crate::rotation_contract::RotationState;
use crate::rotation_contract::{is_predecessor, next_generation};

impl RotationState {
    pub(super) fn from_portable(
        ledger: &NativeRotationState,
        anchor: NetworkAnchor,
        generation: u64,
    ) -> Result<Option<Self>, JsValue> {
        Self::restore(ledger, anchor, generation).map_err(error)
    }
}

impl SavedNode {
    pub(super) fn admissions_open(&self) -> Result<(), JsValue> {
        if self
            .rotation
            .as_ref()
            .is_some_and(|state| state.completion.is_none())
        {
            return Err(error(
                "admission and approved-material delivery are paused for secret rotation",
            ));
        }
        Ok(())
    }

    pub(super) fn portable_rotation(&self) -> Result<NativeRotationState, JsValue> {
        self.admissions_open()?;
        RotationState::portable(
            self.rotation.as_ref(),
            self.native_rotation.clone(),
            self.invitation()?.anchor,
            self.generation,
            self.secret,
        )
        .map_err(error)
    }

    fn retained(&self, auth: &ManagementAuth) -> Result<Vec<[u8; 32]>, JsValue> {
        let root = self.invitation()?.anchor.root;
        Ok(retained_members(auth, root))
    }

    fn local_membership(&self, auth: &ManagementAuth) -> bool {
        self.authorization
            .is_some_and(|id| auth.membership_authorization_valid(id, self.identity()))
    }

    fn rotation_auth(&self) -> Result<Arc<ManagementAuth>, JsValue> {
        let auth = self.verify()?.ok_or_else(rejected)?;
        if !self.local_membership(&auth) {
            return Err(rejected());
        }
        Ok(auth)
    }

    pub(super) fn rotation_member_pair(&self, peer: EndpointId) -> bool {
        self.rotation_auth().is_ok_and(|auth| {
            auth.nodes()
                .into_iter()
                .any(|(id, _)| id.as_bytes() == peer.as_bytes())
        })
    }

    pub(super) fn rotation_credential(
        &self,
        generation: u64,
    ) -> Option<(AdmissionScope, AdmissionSecret)> {
        let anchor = self.invitation().ok()?.anchor;
        let secret = if self.generation == generation {
            self.secret?
        } else {
            if generation <= self.generation {
                return None;
            }
            self.rotation
                .as_ref()?
                .staged_credential(anchor, generation)
                .ok()?
                .0
        };
        Some((
            AdmissionScope::new(*anchor.root.as_bytes(), generation),
            AdmissionSecret::from_saved(secret),
        ))
    }

    fn pending_rotation_profile(&self, peer: VerifyingKey) -> Option<u8> {
        let auth = self.rotation_auth().ok()?;
        self.pending_profile_for(&auth, peer)
    }

    fn pending_profile_for(&self, auth: &ManagementAuth, peer: VerifyingKey) -> Option<u8> {
        if self.admission.approvals.iter().any(|approval| {
            approval.applicant == peer
                && !approval.complete
                && approval
                    .authorization
                    .is_some_and(|grant| auth.membership_authorization_valid(grant, peer))
        }) {
            return Some(1);
        }
        self.served_recoveries
            .iter()
            .any(|recovery| {
                recovery.target == peer
                    && recovery.phase < 3
                    && recovery
                        .authorization
                        .is_some_and(|grant| auth.administrator_authorization_valid(grant, peer))
            })
            .then_some(2)
    }

    fn is_original_provider(&self, profile: u8, peer: EndpointId) -> bool {
        match profile {
            1 => {
                self.creator_seed.is_none()
                    && self
                        .invitation()
                        .is_ok_and(|invitation| invitation.contact == peer)
            }
            2 => self
                .recovery
                .as_ref()
                .is_some_and(|intent| intent.contact == peer),
            _ => false,
        }
    }

    pub(super) fn rotation_contact(&self, peer: EndpointId, alpn: &[u8], client: bool) -> bool {
        if self.replacement_source.is_some()
            || self.restored.as_ref().is_some_and(|r| r.receipt.is_none())
            || self.creator_seed.is_some() && !self.recovery_saved
        {
            return false;
        }
        if alpn == ADMISSION_ROTATION_ALPN {
            return self.rotation_member_pair(peer);
        }
        if self.rotation_member_pair(peer) {
            return true; // Profile 3 checks the exact round before releasing history.
        }
        if client {
            VerifyingKey::from_bytes(peer.as_bytes())
                .is_ok_and(|peer| self.pending_rotation_profile(peer).is_some())
        } else {
            self.is_original_provider(1, peer) || self.is_original_provider(2, peer)
        }
    }

    fn adopt_rotation_grant(&mut self) -> Result<(), JsValue> {
        if self.authorization.is_none() && !self.manual_retry_stopped() && self.guest.is_none() {
            let auth = self.verify()?.ok_or_else(rejected)?;
            let target = self.identity();
            let grant = auth
                .authorization_origin_at(target, &auth.tips(), false)
                .filter(|grant| auth.membership_authorization_valid(*grant, target))
                .ok_or_else(rejected)?;
            // This signed grant proves local membership. The admission wire
            // continues to track the individual request and its receipt.
            self.authorization = Some(grant);
        }
        Ok(())
    }

    fn reconciliation(&self) -> Result<Reconciliation, JsValue> {
        self.rotation
            .as_ref()
            .ok_or_else(rejected)?
            .reconciliation(
                self.invitation()?.anchor,
                self.generation,
                self.identity(),
                self.native_rotation.high_water,
            )
            .map_err(error)
    }

    fn current_rotation(&self) -> Result<Option<SavedRotation>, JsValue> {
        self.rotation
            .as_ref()
            .map(|state| state.verify(self.invitation()?.anchor).map_err(error))
            .transpose()
    }

    pub(super) fn validate_rotation(&self) -> Result<(), JsValue> {
        if let Some(checkpoint) = &self.rotation_history {
            if checkpoint.binding.anchor != self.invitation()?.anchor {
                return Err(rejected());
            }
            checkpoint.prepare().map_err(error)?;
        }
        if let Some(rotation) = self.current_rotation()? {
            self.rotation
                .as_ref()
                .unwrap()
                .validate_staged(self.invitation()?.anchor, &rotation)
                .map_err(error)?;
            self.rotation_progress()?;
        }
        Ok(())
    }

    pub(super) fn rotation_progress(&self) -> Result<Option<RotationProgress>, JsValue> {
        let Some(rotation) = self.current_rotation()? else {
            return Ok(None);
        };
        let anchor = self.invitation()?.anchor;
        if let Some(progress) = rotation.completed_progress(anchor.root).map_err(error)? {
            return Ok(Some(progress));
        }
        let retained = self.retained(self.management_view()?.ok_or_else(rejected)?.as_ref())?;
        let mut acknowledged = Vec::new();
        for (key, signed) in &self.rotation.as_ref().unwrap().acknowledgements {
            let peer = verify_ack(signed, &rotation).map_err(error)?;
            if key.as_bytes() != &peer {
                return Err(rejected());
            }
            acknowledged.push(peer);
        }
        Ok(Some(
            rotation.progress(&retained, acknowledged).map_err(error)?,
        ))
    }

    fn genesis_key(&self, card: Option<&RecoveryCard>) -> Result<SigningKey, JsValue> {
        let anchor = self.invitation()?.anchor;
        let seed = match card {
            Some(card) if card.anchor() == anchor => card.credential().0,
            Some(_) => return Err(error("card belongs to another network")),
            None => self
                .creator_seed
                .ok_or_else(|| error("this node does not hold the genesis credential"))?,
        };
        let root = SigningKey::from_bytes(&seed);
        if root.verifying_key() != anchor.root {
            return Err(rejected());
        }
        Ok(root)
    }

    fn confirm_rotation(
        &mut self,
        root: &SigningKey,
        expected: Option<[u8; 16]>,
        search: Option<&TakeoverSearch>,
    ) -> Result<RotationProgress, JsValue> {
        let auth = self.rotation_auth()?;
        if self.stage() != "Complete" {
            return Err(rejected());
        }
        let retained = self.retained(&auth)?;
        let existing = self.current_rotation()?;
        match (&existing, expected) {
            (Some(current), Some(id)) if current.proposal.id == id => {
                if current.completion.is_some() {
                    return self.rotation_progress()?.ok_or_else(rejected);
                }
                if !is_predecessor(&current.proposal, self.generation) {
                    return Err(rejected());
                }
                if current.proposal.can_resume(
                    self.identity().as_bytes(),
                    &retained,
                    self.rotation
                        .as_ref()
                        .is_some_and(|state| state.staged.is_some()),
                ) {
                    return self.rotation_progress()?.ok_or_else(rejected);
                }
                if current.proposal.initiator != *self.identity().as_bytes() {
                    let progress = self.rotation_progress()?.ok_or_else(rejected)?;
                    search
                        .ok_or_else(rejected)?
                        .check_replacement(current, self.identity(), &progress.retained)
                        .map_err(error)?;
                }
            }
            (_, Some(_)) => return Err(rejected()),
            (Some(current), None) if current.completion.is_none() => {
                return Err(error("confirm the pending rotation by its ID"));
            }
            _ => {}
        }
        let anchor = self.invitation()?.anchor;
        let allocated = self.generation.max(self.native_rotation.high_water);
        let generation = match &existing {
            Some(old) => self
                .rotation
                .as_ref()
                .unwrap()
                .next_generation(allocated, &old.proposal),
            None => next_generation(allocated, None),
        }
        .ok_or_else(rejected)?;
        let scope = AdmissionScope::new(*anchor.root.as_bytes(), generation);
        let secret = AdmissionSecret::generate();
        let proposal = Proposal {
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            id: rand::random(),
            initiator: *self.identity().as_bytes(),
            previous_generation: self.generation,
            generation,
            retained,
            fingerprint: secret.fingerprint(&scope),
        };
        let signed = Signed::sign(PROPOSAL_DOMAIN, &proposal, root).map_err(error)?;
        verify_proposal(anchor, &signed).map_err(error)?;
        self.install_rotation(signed, &proposal, existing)?;
        self.save_rotation_material(*secret.saved_bytes())?;
        self.rotation_progress()?.ok_or_else(rejected)
    }

    /// Supersede distribution, preserving only the old material needed to
    /// reconcile a completion. Receipts and history prefixes do not transfer.
    fn install_rotation(
        &mut self,
        signed: Signed,
        proposal: &Proposal,
        existing: Option<SavedRotation>,
    ) -> Result<(), JsValue> {
        let local = self.identity();
        if let Some(old) = existing {
            if old.signed == signed {
                return Ok(());
            }
            self.rotation
                .as_mut()
                .unwrap()
                .replace(local, old, signed, proposal)
                .map_err(error)?;
        } else {
            self.rotation = Some(RotationState::new(signed, None));
        }
        self.rotation_history = None;
        Ok(())
    }

    fn current_rotation_initiator(&self, proposal: &Proposal) -> bool {
        self.management_view().ok().flatten().is_some_and(|auth| {
            auth.nodes()
                .iter()
                .any(|(id, _)| id.as_bytes() == &proposal.initiator)
        })
    }

    fn save_rotation_material(
        &mut self,
        bytes: [u8; 32],
    ) -> Result<(Signed, Vec<Signed>), JsValue> {
        let rotation = self.current_rotation()?.ok_or_else(rejected)?;
        let scope = AdmissionScope::new(rotation.proposal.network, rotation.proposal.generation);
        if rotation.completion.is_some()
            || AdmissionSecret::from_saved(bytes).fingerprint(&scope)
                != rotation.proposal.fingerprint
        {
            return Err(rejected());
        }
        let key = SigningKey::from_bytes(&self.key);
        let ack = rotation.sign_ack(&key).map_err(error)?;
        let retained = self.retained(self.rotation_auth()?.as_ref())?;
        let state = self.rotation.as_mut().unwrap();
        state.staged = Some(bytes);
        state
            .acknowledgements
            .insert(key.verifying_key(), ack.clone());
        let forwarded = state
            .acknowledgements
            .iter()
            .filter(|(id, _)| **id != key.verifying_key() && retained.contains(id.as_bytes()))
            .map(|(_, ack)| ack.clone())
            .collect();
        Ok((ack, forwarded))
    }

    fn complete_rotation(
        &mut self,
        proposal: &Signed,
        decision: Signed,
        required_generation: Option<u64>,
    ) -> Result<(), JsValue> {
        let anchor = self.invitation()?.anchor;
        let identity = self.identity();
        let activated = self
            .rotation
            .as_mut()
            .ok_or_else(rejected)?
            .complete(
                anchor,
                self.generation,
                identity.as_bytes(),
                proposal,
                decision,
                required_generation,
            )
            .map_err(error)?;
        self.rotation_history = None;
        if let Some((generation, secret)) = activated {
            self.secret = Some(secret);
            self.generation = generation;
            if let Some(recovery) = &mut self.recovery {
                if !recovery.complete {
                    let proof = self
                        .served_recoveries
                        .iter_mut()
                        .find(|proof| {
                            proof.target == identity
                                && proof.attempt == recovery.attempt
                                && proof.authorization == self.authorization
                                && proof.authorization.is_some()
                        })
                        .ok_or_else(rejected)?;
                    proof.phase = 3;
                    recovery.complete = true;
                }
            }
        }
        Ok(())
    }
}

impl BrowserGate {
    fn check_rotation_contact(
        &self,
        saved: &SavedNode,
        connection: &ControlOwner,
        peer: VerifyingKey,
        profile: Option<u8>,
    ) -> Result<(), JsValue> {
        if !saved.rotation_member_pair(connection.remote_id()) {
            return Err(rejected());
        }
        match profile {
            Some(profile) if connection.side().is_client() => {
                if saved.pending_rotation_profile(peer) != Some(profile) {
                    return Err(rejected());
                }
            }
            Some(profile) => {
                if !saved.is_original_provider(profile, connection.remote_id()) {
                    return Err(rejected());
                }
            }
            None => {}
        }
        self.check_rotation_session(saved, connection)
    }
}

fn is_same_rotation(saved: &SavedNode, expected: &SavedRotation) -> Result<(), JsValue> {
    let present = saved.current_rotation()?.ok_or_else(rejected)?;
    if present.signed != expected.signed || present.stage() != expected.stage() {
        return Err(rejected());
    }
    Ok(())
}

async fn receive_rotation(
    accepting: iroh::endpoint::RestrictedAccepting,
    deadline: Instant,
    gate: &BrowserGate,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), JsValue> {
    let connection = n0_future::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        accepting.with_caller_deadline(deadline).into_control(),
    )
    .await
    .map_err(error)?
    .map_err(error)?;
    let connection = Arc::new(connection).retain_control();
    let _connection = RequestConnection(Some(connection.clone()));
    let deadline = rotation_deadline(&connection);
    let exchange = RotationExchange {
        control: wire_io(deadline, connection.accept_control_exchange())
            .await
            .map_err(error)?,
        deadline,
    };
    let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let profile = if connection.alpn() == ROTATION_DELIVERY_ALPN {
        let mut profile = [0; 1];
        exchange.read_fixed(&mut profile).await.map_err(error)?;
        if profile[0] == COMPLETION_QUERY {
            serve_completion_query(gate, &connection, &exchange, peer).await?;
            // Let the requester consume the miss before the owner closes TLS.
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = connection.revocation_handle().closed() => {}
                _ = sleep(deadline.saturating_duration_since(Instant::now())) => {}
            }
            return Ok(());
        }
        let saved = gate.service_snapshot()?;
        if !saved.is_original_provider(profile[0], connection.remote_id()) {
            return Err(rejected());
        }
        if profile[0] == 2 {
            let anchor = saved.invitation()?.anchor;
            let proof = crate::management_recovery_wire::proof_statement(
                &connection,
                anchor,
                SecretKey::from_bytes(&saved.key).public(),
                connection.remote_id(),
            )
            .map_err(error)?;
            let signature = saved.genesis_key(None)?.sign(&proof).to_bytes();
            exchange.write_fixed(&signature).await.map_err(error)?;
        }
        Some(profile[0])
    } else {
        None
    };

    receive_payload(gate, &connection, &exchange, peer, profile, None).await?;
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = connection.revocation_handle().closed() => {}
        _ = sleep(deadline.saturating_duration_since(Instant::now())) => {}
    }
    Ok(())
}

async fn receive_payload(
    gate: &BrowserGate,
    connection: &ControlOwner,
    exchange: &RotationExchange,
    peer: VerifyingKey,
    profile: Option<u8>,
    queried: Option<(&CompletionQuery<'_>, [u8; 32])>,
) -> Result<(), JsValue> {
    let deadline = exchange.deadline;
    let offer =
        RotationHistory::decode(&exchange.read_frame().await.map_err(error)?).map_err(error)?;
    let (binding, expected, base_generation) = gate
        .update_saved(|saved| {
            let anchor = saved.invitation()?.anchor;
            if let Some((query, binding)) = queried {
                gate.check_rotation_contact(saved, connection, peer, None)?;
                offer.check_query_hit(anchor, binding).map_err(error)?;
                saved
                    .reconciliation()?
                    .selected(saved.rotation_auth()?.as_ref(), peer, query, binding)
                    .map_err(error)?;
            }
            let proposal = verify_proposal(anchor, &offer.proposal).map_err(error)?;
            if !proposal.retained.contains(peer.as_bytes())
                || !proposal.retained.contains(saved.identity().as_bytes())
            {
                return Err(rejected());
            }
            if let Some(profile) = profile
                && !saved.is_original_provider(profile, connection.remote_id())
            {
                return Err(rejected());
            }
            // Only an applicable root proposal between currently proved members
            // pauses admission. An incomplete, separately saved history prefix has
            // no authority to create a rotation on its own.
            if offer.completion.is_none()
                && proposal.previous_generation == saved.generation
                && saved.rotation_member_pair(connection.remote_id())
                && saved.current_rotation_initiator(&proposal)
            {
                gate.check_rotation_contact(saved, connection, peer, profile)?;
                let existing = saved.current_rotation()?;
                saved.install_rotation(offer.proposal.clone(), &proposal, existing)?;
            }
            let (binding, expected) = offer
                .binding(anchor, *connection.remote_id().as_bytes())
                .map_err(error)?;
            Ok((binding, expected, proposal.previous_generation))
        })
        .await?;
    let (history, verified) = if let Some(history) = offer.inline {
        (history, None)
    } else {
        let previous = gate.service_snapshot()?.rotation_history.clone();
        // A newer pending round normally prevents older/conflicting prefixes.
        // A signed decision for our retained staged material can settle that
        // round, either directly or as the predecessor of this proposal.
        let reconcile = if let Some(decision) = &offer.completion {
            profile
                .is_none()
                .then(|| (offer.proposal.clone(), decision.clone(), None))
        } else {
            offer.predecessor.as_ref().map(|(proposal, decision)| {
                (proposal.clone(), decision.clone(), Some(base_generation))
            })
        };
        let (authorization, records, verified) = wire_io(
            deadline,
            crate::admission_history_wire::receive(
                &exchange.control,
                crate::admission_history_wire::PAGED_HISTORY,
                binding,
                previous,
                |checkpoint| {
                    let gate = gate.clone();
                    let reconcile = reconcile.clone();
                    async move {
                        if checkpoint.authorization != expected {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        gate.update_saved_owned(move |saved| {
                            if saved.invitation()?.anchor != binding.anchor {
                                return Err(rejected());
                            }
                            if let Some(current) = saved.current_rotation()?
                                && (current.proposal.generation > binding.generation
                                    || current.proposal.generation == binding.generation
                                        && current.proposal_hash != *expected.as_bytes())
                            {
                                let (proposal, decision, required) =
                                    reconcile.ok_or_else(rejected)?;
                                let (_, activation) = saved
                                    .rotation
                                    .as_ref()
                                    .unwrap()
                                    .check_completion(
                                        binding.anchor,
                                        saved.generation,
                                        saved.identity().as_bytes(),
                                        &proposal,
                                        &decision,
                                        required,
                                    )
                                    .map_err(error)?;
                                if activation.is_none() {
                                    return Err(rejected());
                                }
                            }
                            saved.rotation_history = Some(checkpoint);
                            Ok(())
                        })
                        .await
                        .map_err(|cause| std::io::Error::other(format!("{cause:?}")))
                    }
                },
            ),
        )
        .await
        .map_err(error)?;
        if authorization != expected {
            return Err(rejected());
        }
        (records, verified)
    };
    let signed = offer.proposal;
    let completion = offer.completion;
    let predecessor = offer.predecessor;
    let pending = gate
        .update_saved(|saved| {
            let proposal = verify_proposal(saved.invitation()?.anchor, &signed).map_err(error)?;
            if !proposal.retained.contains(peer.as_bytes())
                || !proposal.retained.contains(saved.identity().as_bytes())
            {
                return Err(rejected());
            }
            *saved = saved.with_verified_management_history(history, verified, binding.anchor)?;
            if profile == Some(1) {
                saved.adopt_rotation_grant()?;
            }
            gate.check_rotation_contact(saved, connection, peer, profile)?;

            let existing = saved.current_rotation()?;
            if let Some((query, binding)) = queried {
                let reconciliation = saved.reconciliation()?;
                let auth = saved.rotation_auth()?;
                let selected = reconciliation
                    .selected(&auth, peer, query, binding)
                    .map_err(error)?;
                if selected.signed != signed {
                    return Err(rejected());
                }
                let (_, staged) = saved
                    .rotation_credential(selected.proposal.generation)
                    .ok_or_else(rejected)?;
                let settled = reconciliation
                    .settle(
                        &auth,
                        peer,
                        query,
                        binding,
                        completion.ok_or_else(rejected)?,
                        &staged,
                    )
                    .map_err(error)?;
                saved.native_rotation.high_water = settled.high_water;
                // All remaining staged slots are siblings of this winner.
                saved.complete_rotation(
                    &settled.winner.signed,
                    settled.winner.completion.ok_or_else(rejected)?,
                    None,
                )?;
                return Ok(None);
            }
            if let Some(completion) = completion {
                if profile.is_some() {
                    return Err(rejected());
                }
                saved.complete_rotation(&signed, completion, None)?;
                Ok(None)
            } else {
                if saved.generation < proposal.previous_generation
                    && existing.as_ref().is_some_and(|current| {
                        saved
                            .rotation
                            .as_ref()
                            .unwrap()
                            .has_pending_generation(current, proposal.previous_generation)
                    })
                {
                    let (precursor, decision) = predecessor.ok_or_else(rejected)?;
                    saved.complete_rotation(
                        &precursor,
                        decision,
                        Some(proposal.previous_generation),
                    )?;
                }
                let current = saved.current_rotation()?;
                if !saved.current_rotation_initiator(&proposal)
                    || profile.is_none() && !is_predecessor(&proposal, saved.generation)
                    || profile.is_some() && proposal.generation <= saved.generation
                    || current
                        .as_ref()
                        .is_some_and(|old| old.signed == signed && old.completion.is_some())
                {
                    return Err(rejected());
                }
                let rotation = SavedRotation::new(signed, proposal, None).map_err(error)?;
                saved.install_rotation(rotation.signed.clone(), &rotation.proposal, current)?;
                Ok(Some(rotation))
            }
        })
        .await?;

    if let Some(rotation) = pending {
        let mut bytes = [0; 32];
        exchange.read_fixed(&mut bytes).await.map_err(error)?;
        let acks = gate
            .update_saved(|saved| {
                is_same_rotation(saved, &rotation)?;
                gate.check_rotation_contact(saved, connection, peer, profile)?;
                saved.save_rotation_material(bytes)
            })
            .await?;
        // The same strict transaction saved our staged key and signed ACK.
        exchange
            .write_frame(&encode(&acks).map_err(error)?)
            .await
            .map_err(error)?;
    } else {
        exchange.write_fixed(b"DONE").await.map_err(error)?;
    }
    let mut saved = [0; 4];
    exchange.read_fixed(&mut saved).await.map_err(error)?;
    if &saved != b"SAVE" {
        return Err(rejected());
    }
    exchange.write_fixed(b"RCVD").await.map_err(error)?;
    exchange.finish_send().await.map_err(error)?;
    Ok(())
}

async fn serve_completion_query(
    gate: &BrowserGate,
    connection: &ControlOwner,
    wire: &RotationExchange,
    peer: VerifyingKey,
) -> Result<(), JsValue> {
    let mut count = [0];
    wire.read_fixed(&mut count).await.map_err(error)?;
    CompletionQuery::count(usize::from(count[0])).map_err(error)?;
    let mut proposals = vec![[0; 32]; usize::from(count[0])];
    for proposal in &mut proposals {
        wire.read_fixed(proposal).await.map_err(error)?;
    }
    let query = CompletionQuery::new(&proposals).map_err(error)?;
    let saved = gate.installed().await?;
    gate.check_rotation_contact(&saved, connection, peer, None)?;
    let anchor = saved.invitation()?.anchor;
    let active = saved
        .rotation
        .as_ref()
        .map(|r| r.active_decision(anchor, saved.generation))
        .transpose()
        .map_err(error)?
        .flatten();
    let Some(rotation) = query.answer(active, anchor.root, peer).map_err(error)? else {
        wire.write_fixed(&[0]).await.map_err(error)?;
        return wire.finish_send().await.map_err(error);
    };
    let (scope, secret) = saved
        .rotation_credential(saved.generation)
        .ok_or_else(rejected)?;
    wire.write_fixed(&[1]).await.map_err(error)?;
    wire.write_fixed(&rotation.proposal_hash)
        .await
        .map_err(error)?;
    let proof = crate::admission_proof::prove_server(connection, &scope, &secret)
        .await
        .map_err(error)?;
    let current = gate.installed().await?;
    gate.check_rotation_contact(&current, connection, peer, None)?;
    let (scope, secret) = current
        .rotation_credential(current.generation)
        .ok_or_else(rejected)?;
    if !proof.applies_to(connection, &scope)
        || proof.credential_fingerprint() != &secret.fingerprint(&scope)
        || !rotation
            .proposal
            .retained
            .contains(current.identity().as_bytes())
    {
        return Err(rejected());
    }
    let predecessor = current
        .rotation
        .as_ref()
        .filter(|r| r.proposal == rotation.signed)
        .and_then(|r| r.predecessor.clone());
    send_history(wire, &rotation, predecessor, &current.records.to_vec())
        .await
        .map_err(error)?;
    finish_delivery(wire, true).await
}

async fn query_completion(
    gate: &BrowserGate,
    connection: &ControlOwner,
    peer: VerifyingKey,
    proposals: &[[u8; 32]],
) -> Result<ProbeOutcome, JsValue> {
    let query = CompletionQuery::new(proposals).map_err(error)?;
    gate.check_rotation_contact(gate.installed().await?.as_ref(), connection, peer, None)?;
    let deadline = rotation_deadline(connection);
    let wire = RotationExchange {
        control: wire_io(deadline, connection.open_control_exchange())
            .await
            .map_err(error)?,
        deadline,
    };
    wire.write_fixed(&query.header()).await.map_err(error)?;
    for binding in proposals {
        wire.write_fixed(binding).await.map_err(error)?;
    }
    let mut available = [0];
    wire.read_fixed(&mut available).await.map_err(error)?;
    if !CompletionQuery::available(available[0]).map_err(error)? {
        return Ok(ProbeOutcome::Miss);
    }
    let mut selected = [0; 32];
    wire.read_fixed(&mut selected).await.map_err(error)?;
    query.check_binding(selected).map_err(error)?;
    let saved = gate.installed().await?;
    gate.check_rotation_contact(&saved, connection, peer, None)?;
    let reconciliation = saved.reconciliation()?;
    let rotation = reconciliation
        .selected(saved.rotation_auth()?.as_ref(), peer, &query, selected)
        .map_err(error)?;
    let (scope, secret) = saved
        .rotation_credential(rotation.proposal.generation)
        .ok_or_else(rejected)?;
    let _proof = crate::admission_proof::prove_client(connection, &scope, &secret)
        .await
        .map_err(error)?;
    receive_payload(
        gate,
        connection,
        &wire,
        peer,
        None,
        Some((&query, selected)),
    )
    .await?;
    let _ = n0_future::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        connection.revocation_handle().closed(),
    )
    .await;
    Ok(ProbeOutcome::Adopted)
}

async fn send_rotation(
    gate: &BrowserGate,
    connection: &ControlOwner,
    expected: ([u8; 32], RotationStage),
) -> Result<(), JsValue> {
    let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes()).map_err(error)?;
    let saved = gate.installed().await?;
    let rotation = saved.current_rotation()?.ok_or_else(rejected)?;
    if (rotation.proposal_hash, rotation.stage()) != expected
        || !rotation.proposal.retained.contains(peer.as_bytes())
        || !rotation
            .proposal
            .retained
            .contains(saved.identity().as_bytes())
        || rotation.completion.is_some() && saved.generation != rotation.proposal.generation
    {
        return Err(rejected());
    }
    let profile = if connection.alpn() == ROTATION_DELIVERY_ALPN {
        if rotation.completion.is_some() {
            return Err(rejected());
        }
        Some(saved.pending_rotation_profile(peer).ok_or_else(rejected)?)
    } else {
        None
    };
    gate.check_rotation_contact(&saved, connection, peer, profile)?;
    let deadline = rotation_deadline(connection);
    let wire = RotationExchange {
        control: wire_io(deadline, connection.open_control_exchange())
            .await
            .map_err(error)?,
        deadline,
    };
    if let Some(profile) = profile {
        wire.write_fixed(&[profile]).await.map_err(error)?;
        if profile == 2 {
            let anchor = saved.invitation()?.anchor;
            let statement = crate::management_recovery_wire::proof_statement(
                connection,
                anchor,
                connection.remote_id(),
                SecretKey::from_bytes(&saved.key).public(),
            )
            .map_err(error)?;
            let mut signature = [0; 64];
            wire.read_fixed(&mut signature).await.map_err(error)?;
            if !anchor
                .root
                .verify(&statement, &Signature::from_bytes(&signature))
            {
                return Err(rejected());
            }
        }
    }
    // Recovery proof awaits the peer, so refresh authorization before history
    // or private material is released.
    let (history, predecessor) = {
        let current = gate.installed().await?;
        is_same_rotation(&current, &rotation)?;
        gate.check_rotation_contact(&current, connection, peer, profile)?;
        (
            current.records.to_vec(),
            current.rotation.unwrap().predecessor,
        )
    };
    send_history(&wire, &rotation, predecessor, &history)
        .await
        .map_err(error)?;
    if rotation.completion.is_none() {
        let staged = {
            let (current, _write) = gate.write_node().await?;
            is_same_rotation(&current, &rotation)?;
            gate.check_rotation_contact(&current, connection, peer, profile)?;
            current.rotation.unwrap().staged.ok_or_else(rejected)?
        };
        wire.write_fixed(&staged).await.map_err(error)?;
        let (ack, forwarded): (Signed, Vec<Signed>) =
            decode(&wire.read_frame().await.map_err(error)?).map_err(error)?;
        gate.update_saved(|saved| {
            is_same_rotation(saved, &rotation)?;
            gate.check_rotation_contact(saved, connection, peer, profile)?;
            if saved.rotation.as_ref().and_then(|state| state.staged) != Some(staged) {
                return Err(rejected());
            }
            let retained = saved.retained(saved.rotation_auth()?.as_ref())?;
            let receipts = crate::admission_rotation_wire::verify_delivery_acks(
                &rotation, peer, &retained, ack, forwarded,
            )
            .map_err(error)?;
            let state = saved.rotation.as_mut().unwrap();
            for (member, ack) in receipts {
                if state
                    .acknowledgements
                    .get(&member)
                    .is_some_and(|previous| previous != &ack)
                {
                    return Err(rejected());
                }
                state.acknowledgements.insert(member, ack);
            }
            Ok(())
        })
        .await?;
    }
    finish_delivery(&wire, rotation.completion.is_some()).await
}

async fn finish_delivery(wire: &RotationExchange, completed: bool) -> Result<(), JsValue> {
    if completed {
        let mut done = [0; 4];
        wire.read_fixed(&mut done).await.map_err(error)?;
        if &done != b"DONE" {
            return Err(rejected());
        }
    }
    wire.write_fixed(b"SAVE").await.map_err(error)?;
    wire.finish_send().await.map_err(error)?;
    let mut receipt = [0; 4];
    wire.read_fixed(&mut receipt).await.map_err(error)?;
    if &receipt != b"RCVD" {
        return Err(rejected());
    }
    Ok(())
}

struct DeliveryPlan {
    hash: [u8; 32],
    stage: RotationStage,
    material: BTreeMap<EndpointId, &'static [u8]>,
    receipts: BTreeMap<EndpointId, &'static [u8]>,
}

impl SavedNode {
    fn delivery_plan(&self) -> Result<Option<DeliveryPlan>, JsValue> {
        let Some(progress) = self.rotation_progress()? else {
            return Ok(None);
        };
        let local = self.identity();
        let Ok(auth) = self.rotation_auth() else {
            return Ok(None);
        };
        if !matches!(self.stage(), "Complete" | "AwaitingManagementRecovery")
            || !progress.retained.contains(&local)
            || progress.stage == RotationStage::Complete && self.generation != progress.generation
        {
            return Ok(None);
        }
        let current_members: BTreeSet<_> = auth.nodes().into_iter().map(|(id, _)| id).collect();
        let rotation = self.current_rotation()?.ok_or_else(rejected)?;
        let material = progress
            .material_recipients(
                &rotation,
                local,
                |peer| current_members.contains(&peer),
                |peer| self.pending_profile_for(&auth, peer).is_some(),
            )
            .map_err(error)?;
        // Until a receipt-only exchange is negotiated, retain the legacy
        // forwarding route at a much lower cadence, not every delivery tick.
        let mut receipts = progress
            .recipients(
                &rotation,
                local,
                |peer| current_members.contains(&peer),
                |peer| {
                    !progress.acknowledged.contains(&peer)
                        && self.pending_profile_for(&auth, peer).is_some()
                },
            )
            .map_err(error)?;
        receipts.retain(|peer, _| !material.contains_key(peer));
        Ok(Some(DeliveryPlan {
            hash: rotation.proposal_hash,
            stage: progress.stage,
            material,
            receipts,
        }))
    }

    fn commit_rotation(&mut self, confirmation: &mut CommitConsent) -> Result<bool, JsValue> {
        let Some(rotation) = self.current_rotation()? else {
            return Ok(true);
        };
        if !confirmation.matches(&rotation) || self.stage() != "Complete" {
            return Ok(true);
        }
        if !is_predecessor(&rotation.proposal, self.generation) || self.secret.is_none() {
            return Err(rejected());
        }
        let retained = self.retained(self.rotation_auth()?.as_ref())?;
        let state = self.rotation.as_ref().unwrap();
        if rotation.proposal.initiator != *self.identity().as_bytes() || state.staged.is_none() {
            return Ok(false);
        }
        match confirmation
            .decide(&rotation, retained, state.acknowledgements.values())
            .map_err(error)?
        {
            CommitDecision::Waiting | CommitDecision::RetainedChanged => return Ok(false),
            CommitDecision::Ready(signed) => {
                self.complete_rotation(&rotation.signed, signed, None)?
            }
        }
        Ok(true)
    }
}

#[derive(Default)]
struct ConfirmationSlot {
    pending: std::cell::RefCell<Option<Rc<std::cell::RefCell<CommitConsent>>>>,
    ready: Notify,
}

#[derive(Default)]
pub(super) struct RotationRuntime {
    confirmation: Rc<ConfirmationSlot>,
    workers: std::cell::RefCell<Vec<tokio::sync::oneshot::Receiver<()>>>,
}

impl RotationRuntime {
    fn authorize(&self, confirmation: CommitConsent) {
        *self.confirmation.pending.borrow_mut() =
            Some(Rc::new(std::cell::RefCell::new(confirmation)));
        self.confirmation.ready.notify_one();
    }

    pub(super) async fn stopped(&self) {
        self.confirmation.pending.borrow_mut().take();
        let workers = std::mem::take(&mut *self.workers.borrow_mut());
        for worker in workers {
            let _ = worker.await;
        }
    }

    fn spawn(&self, work: impl Future<Output = ()> + 'static) {
        let (stopped, receiver) = tokio::sync::oneshot::channel();
        self.workers.borrow_mut().push(receiver);
        wasm_bindgen_futures::spawn_local(async move {
            work.await;
            let _ = stopped.send(());
        });
    }

    pub(super) fn start(&self, network: &BrowserNetwork) {
        let budget = network.caller_budget;
        let gate = network.gate.clone();
        let cancel = network.incoming.cancellation();
        for alpn in [ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN] {
            let gate = gate.clone();
            let cancel = cancel.clone();
            network.incoming.install_active(
                alpn,
                2,
                move || budget,
                move |accepting, deadline| {
                    let gate = gate.clone();
                    let cancel = cancel.clone();
                    async move {
                        let _ = receive_rotation(accepting, deadline, &gate, &cancel).await;
                    }
                },
            );
        }
        let policy = network
            .saved
            .resources
            .as_ref()
            .map(|resources| resources.maintenance.clone())
            .unwrap_or_default();
        let interval = Duration::from_millis(policy.exploration_interval_ms);
        let mut changes = gate.subscribe();
        let confirmation = self.confirmation.clone();
        let commit_gate = gate.clone();
        let commit_cancel = cancel.clone();
        self.spawn(async move {
            loop {
                let pending = confirmation.pending.borrow().clone();
                let mut retry = false;
                if let Some(pending) = &pending {
                    let result = commit_gate
                        .update_saved(|saved| saved.commit_rotation(&mut pending.borrow_mut()))
                        .await;
                    retry = result.is_err();
                    if matches!(result, Ok(true))
                        && confirmation
                            .pending
                            .borrow()
                            .as_ref()
                            .is_some_and(|current| Rc::ptr_eq(current, pending))
                    {
                        confirmation.pending.borrow_mut().take();
                    }
                }
                tokio::select! {
                    biased;
                    _ = commit_cancel.cancelled() => break,
                    _ = confirmation.ready.notified() => {},
                    result = changes.changed() => if result.is_err() { break; },
                    _ = sleep(interval), if retry => {},
                }
            }
        });
        // Reopening must resume lookup even if nobody pushes a decision.
        // Rotate through bounded batches independently of material deliveries.
        let query_gate = gate.clone();
        let query_endpoint = network.endpoint.clone();
        let query_cancel = cancel.clone();
        let mut query_changes = gate.subscribe();
        self.spawn(async move {
            let mut cursor = 0usize;
            loop {
                query_changes.borrow_and_update();
                let batches = query_gate.service_snapshot().and_then(|saved| {
                    if saved.replacement_pending() || saved.rotation.as_ref()
                        .is_none_or(|state| state.completion.is_some())
                    {
                        return Ok(Vec::new());
                    }
                    let queries = saved.reconciliation()?
                        .queries(saved.rotation_auth()?.as_ref()).map_err(error)?;
                    let mut batches = Vec::new();
                    for (peer, bindings) in queries {
                        for chunk in bindings.chunks(MAX_QUERY_PROPOSALS) {
                            batches.push((peer, chunk.to_vec()));
                        }
                    }
                    Ok(batches)
                }).unwrap_or_default();
                if batches.is_empty() {
                    tokio::select! {
                        _ = query_cancel.cancelled() => break,
                        result = query_changes.changed() => if result.is_err() { break; },
                    }
                    continue;
                }
                let (peer, bindings) = &batches[cursor % batches.len()];
                cursor = cursor.wrapping_add(1);
                tokio::select! {
                    _ = query_cancel.cancelled() => break,
                    _ = probe_takeover_peer(&query_gate, &query_endpoint, budget, *peer, bindings) => {},
                }
                tokio::select! {
                    _ = query_cancel.cancelled() => break,
                    _ = sleep(interval) => {},
                }
            }
        });
        let endpoint = network.endpoint.clone();
        let mut changes = gate.subscribe();
        self.spawn(async move {
            let delay = Duration::from_millis(policy.path_retry_base_ms);
            let mut operation = None;
            let mut revision = None;
            let mut plan = None;
            let mut receipt_at = BTreeMap::new();
            let mut delivered = BTreeSet::new();
            let mut retry_at = BTreeMap::new();
            let mut last = None;
            loop {
                let start = Instant::now();
                let current_revision = *changes.borrow_and_update();
                if revision != Some(current_revision) {
                    revision = Some(current_revision);
                    plan = gate.service_snapshot().and_then(|saved| saved.delivery_plan()).ok().flatten();
                }
                if let Some(plan) = &plan {
                    let expected = (plan.hash, plan.stage);
                    if operation != Some(expected) {
                        operation = Some(expected);
                        last = None;
                        delivered.clear();
                        receipt_at.clear();
                        retry_at.clear();
                    }
                    retry_at.retain(|peer, due| *due > start && plan.material.contains_key(peer));
                    receipt_at.retain(|peer, _| plan.receipts.contains_key(peer));
                    for peer in plan.receipts.keys() {
                        receipt_at.entry(*peer).or_insert(start + Duration::from_secs(60));
                    }
                    let due = receipt_at.iter().filter(|(_, at)| **at <= start).map(|(peer, _)| *peer);
                    let material = plan.material.keys().copied()
                        .filter(|peer| !delivered.contains(peer) && !retry_at.contains_key(peer));
                    if let Some(peer) = crate::service_protocol::next_member_sync_peer(material.chain(due), last) {
                        let alpn = if let Some(alpn) = plan.material.get(&peer) {
                            *alpn
                        } else {
                            receipt_at.insert(peer, start + Duration::from_secs(60));
                            plan.receipts[&peer]
                        };
                        last = Some(peer);
                        let deadline = start + budget;
                        let open = async {
                            let address = gate.service_snapshot()?.address_for(peer)?;
                            let connecting = endpoint.connect_control_with_opts(
                                address, alpn,
                                iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline),
                            ).await.map_err(error)?;
                            Ok::<_, JsValue>(Arc::new(connecting.await.map_err(error)?).retain_control())
                        };
                        let connection = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            result = n0_future::time::timeout(budget, open) => result.ok().and_then(Result::ok),
                        };
                        if let Some(connection) = connection {
                            let _close = RequestConnection(Some(connection.clone()));
                            // Stop transport on close while allowing any already
                            // validated IndexedDB write to finish and install.
                            let _ = tokio::join!(
                                async {
                                    if send_rotation(&gate, &connection, expected).await.is_ok()
                                        && plan.stage == RotationStage::Complete
                                    {
                                        delivered.insert(peer);
                                    }
                                    connection.close(0u32.into(), b"rotation exchange ended");
                                },
                                async {
                                    tokio::select! {
                                        _ = cancel.cancelled() => connection.close(0u32.into(), b"node closing"),
                                        _ = connection.revocation_handle().closed() => {},
                                    }
                                }
                            );
                        }
                        retry_at.insert(peer, Instant::now() + delay);
                    }
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = changes.changed() => {},
                    _ = sleep((start + interval).saturating_duration_since(Instant::now())) => {},
                }
            }
        });
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn rotation_progress(&self) -> Result<String, JsValue> {
        let progress = self.gate.service_snapshot()?.rotation_progress()?;
        Ok(serde_json::json!(progress.map(|progress| progress.public_json())).to_string())
    }

    pub async fn begin_admission_rotation(
        &mut self,
        recovery_card: Option<String>,
        passphrase: Option<String>,
        paper_confirmed: Option<bool>,
    ) -> Result<String, JsValue> {
        self.activate_rotation_confirmation(None, recovery_card, passphrase, paper_confirmed)
            .await
    }

    pub async fn confirm_admission_rotation(
        &mut self,
        rotation: String,
        recovery_card: Option<String>,
        passphrase: Option<String>,
        paper_confirmed: Option<bool>,
    ) -> Result<String, JsValue> {
        let mut id = [0; 16];
        hex::decode_to_slice(rotation, &mut id).map_err(error)?;
        self.activate_rotation_confirmation(Some(id), recovery_card, passphrase, paper_confirmed)
            .await
    }
}

async fn probe_takeover_peer(
    gate: &BrowserGate,
    endpoint: &RestrictedEndpoint,
    budget: Duration,
    peer: VerifyingKey,
    proposals: &[[u8; 32]],
) -> Result<ProbeOutcome, JsValue> {
    let id = EndpointId::from_bytes(peer.as_bytes()).map_err(error)?;
    let address = gate.service_snapshot()?.service_address_for(id)?;
    if address.addrs.is_empty() {
        return Ok(ProbeOutcome::Unreachable);
    }
    let deadline = Instant::now() + budget;
    let open = async {
        use iroh::endpoint::{ConnectWithOptsError, ConnectingError, ConnectionError};
        let connecting = match endpoint
            .connect_control_with_opts(
                address,
                ROTATION_DELIVERY_ALPN,
                iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline),
            )
            .await
        {
            Ok(connecting) => connecting,
            Err(
                ConnectWithOptsError::NoAddress { .. }
                | ConnectWithOptsError::AttemptTimedOut { .. },
            ) => return Ok(None),
            Err(cause) => return Err(error(cause)),
        };
        match connecting.await {
            Ok(connection) => Ok(Some(Arc::new(connection).retain_control())),
            Err(
                ConnectingError::AttemptTimedOut { .. }
                | ConnectingError::ConnectionError {
                    source: ConnectionError::TimedOut,
                    ..
                },
            ) => Ok(None),
            Err(cause) => Err(error(cause)),
        }
    };
    let connection = match n0_future::time::timeout(budget, open).await {
        Ok(Ok(Some(connection))) => connection,
        Ok(Err(cause)) => return Err(cause),
        Err(_) | Ok(Ok(None)) => return Ok(ProbeOutcome::Unreachable),
    };
    let _close = RequestConnection(Some(connection.clone()));
    query_completion(gate, &connection, peer, proposals).await
}

impl BrowserNetwork {
    async fn activate_rotation_confirmation(
        &mut self,
        expected: Option<[u8; 16]>,
        recovery_card: Option<String>,
        passphrase: Option<String>,
        paper_confirmed: Option<bool>,
    ) -> Result<String, JsValue> {
        self.require_device_ready()?;
        let card = recovery_card
            .as_deref()
            .map(|card| {
                onboarding::import_recovery_card(card, passphrase.as_deref(), paper_confirmed)
            })
            .transpose()?;
        let mut search = None;
        if let Some(id) = expected {
            let saved = self.gate.installed().await?;
            let progress = saved.rotation_progress()?.ok_or_else(rejected)?;
            if progress.id != id {
                return Err(rejected());
            }
            if progress.stage == RotationStage::Complete {
                return Ok(progress.public_json().to_string());
            }
            if progress.initiator != saved.identity() {
                saved.genesis_key(card.as_ref())?;
                saved.rotation_auth()?;
                let rotation = saved.current_rotation()?.ok_or_else(rejected)?;
                if saved.stage() != "Complete"
                    || rotation.proposal.previous_generation != saved.generation
                {
                    return Err(rejected());
                }
                let mut lookup =
                    TakeoverSearch::new(&rotation, saved.identity(), &progress.retained);
                let proposal = lookup.binding();
                use futures_util::{StreamExt, stream};
                let network = &*self;
                let mut probes = stream::iter(lookup.peers().to_vec())
                    .map(|peer| async move {
                        (
                            peer,
                            probe_takeover_peer(
                                &network.gate,
                                &network.endpoint,
                                network.caller_budget,
                                peer,
                                &[proposal],
                            )
                            .await,
                        )
                    })
                    .buffer_unordered(4);
                let mut failure = None;
                while let Some((peer, result)) = probes.next().await {
                    match result {
                        Ok(outcome) => {
                            if lookup.record(peer, outcome) {
                                break;
                            }
                        }
                        Err(cause) => failure = Some(cause),
                    }
                }
                if let Some(cause) = failure
                    && !self
                        .gate
                        .installed()
                        .await?
                        .rotation_progress()?
                        .is_some_and(|p| p.id == id && p.stage == RotationStage::Complete)
                {
                    return Err(cause);
                }
                search = Some(lookup);
            }
        }
        let (progress, confirmation) = self
            .gate
            .update_saved(|saved| {
                if let Some(id) = expected {
                    let progress = saved.rotation_progress()?.ok_or_else(rejected)?;
                    if progress.id != id {
                        return Err(rejected());
                    }
                    if progress.stage == RotationStage::Complete {
                        return Ok((progress, None));
                    }
                }
                let root = saved.genesis_key(card.as_ref())?;
                let progress = saved.confirm_rotation(&root, expected, search.as_ref())?;
                let proposal = saved
                    .current_rotation()?
                    .ok_or_else(rejected)?
                    .proposal_hash;
                let consent = CommitConsent::new(saved.invitation()?.anchor, proposal, root)
                    .ok_or_else(rejected)?;
                Ok((progress, Some(consent)))
            })
            .await?;
        if let Some(confirmation) = confirmation {
            self.rotation.authorize(confirmation);
        }
        Ok(progress.public_json().to_string())
    }
}
