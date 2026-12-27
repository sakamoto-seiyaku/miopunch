//! Decisions shared by browser rotation persistence and host tests.
use miocube_core::{
    admission_proof::{AdmissionScope, AdmissionSecret},
    admission_rotation_wire::{
        Proposal, Reconciliation, RoundEvidence, SavedRotation, Signed, WireError, decode, encode,
        verify_completion, verify_proposal,
    },
    management_auth::NetworkAnchor,
    node_control_backup::{NativeRotationState, RetainedRotation, RetainedRotationMaterial},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) fn next_generation(active: u64, latest: Option<u64>) -> Option<u64> {
    miocube_core::admission_rotation_wire::next_generation(active, latest.unwrap_or(active)).ok()
}

pub(crate) fn can_replace_pending(previous: &Proposal, next: &Proposal) -> bool {
    previous.previous_generation == next.previous_generation
        && previous.generation < next.generation
}

pub(crate) fn is_predecessor(proposal: &Proposal, generation: u64) -> bool {
    proposal.previous_generation == generation
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct RotationState {
    pub(crate) proposal: Signed,
    pub(crate) completion: Option<Signed>,
    pub(crate) staged: Option<[u8; 32]>,
    pub(crate) acknowledgements: BTreeMap<VerifyingKey, Signed>,
    pub(crate) predecessor: Option<(Signed, Signed)>,
    // A replacement is not evidence that an earlier ACK could not commit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    superseded: BTreeMap<u64, StagedRound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_discarded_generation: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StagedRound {
    evidence: RoundEvidence,
    secret: [u8; 32],
}

impl RotationState {
    pub(crate) fn restore(
        ledger: &NativeRotationState,
        anchor: NetworkAnchor,
        generation: u64,
    ) -> Result<Option<Self>, WireError> {
        ledger.verify_shape().map_err(|_| WireError::Rejected)?;
        if generation > ledger.high_water {
            return Err(WireError::Rejected);
        }
        let Some(row) = ledger.rotations.iter().max_by_key(|row| row.generation) else {
            return Ok(None);
        };
        let (signed, completion) = portable_decision(row, anchor)?;
        let proposal = verify_proposal(anchor, &signed)?;
        if row.generation > generation {
            return Err(WireError::Rejected);
        }
        let previous = ledger
            .rotations
            .iter()
            .find(|prior| is_predecessor(&proposal, prior.generation))
            .map(|prior| portable_decision(prior, anchor))
            .transpose()?;
        let mut state = Self::new(signed, previous);
        state.completion = Some(completion);
        state.last_discarded_generation =
            (ledger.high_water > row.generation).then_some(ledger.high_water);
        Ok(Some(state))
    }
}

fn portable_decision(
    row: &RetainedRotation,
    anchor: NetworkAnchor,
) -> Result<(Signed, Signed), WireError> {
    let signed = decode(&row.proposal)?;
    let proposal = verify_proposal(anchor, &signed)?;
    let completion = decode(&row.completion)?;
    if proposal.generation != row.generation {
        return Err(WireError::Rejected);
    }
    let rotation = SavedRotation::new(signed, proposal, None)?;
    verify_completion(&rotation, anchor.root, &completion)?;
    Ok((rotation.signed, completion))
}

impl RotationState {
    pub(crate) fn portable(
        state: Option<&Self>,
        mut ledger: NativeRotationState,
        anchor: NetworkAnchor,
        active: u64,
        secret: Option<[u8; 32]>,
    ) -> Result<NativeRotationState, WireError> {
        ledger.high_water = ledger.high_water.max(active);
        let Some(state) = state else {
            return Ok(ledger);
        };
        let rotation = state.verify(anchor)?;
        ledger.high_water = ledger.high_water.max(state.high_water(&rotation.proposal));
        if rotation.proposal.generation == active && secret.is_none() {
            return Ok(ledger);
        }
        let decisions = state
            .predecessor
            .iter()
            .map(|(proposal, completion)| (proposal, completion))
            .chain(
                state
                    .completion
                    .iter()
                    .map(|completion| (&state.proposal, completion)),
            );
        for (signed, completion) in decisions {
            let generation = verify_proposal(anchor, signed)?.generation;
            ledger.rotations.retain(|row| row.generation != generation);
            ledger.rotations.push(RetainedRotation {
                generation,
                proposal: encode(signed)?,
                completion: encode(completion)?,
            });
        }
        if let Some(secret) = secret
            && rotation.proposal.generation == active
        {
            // Portable verification checks the bytes against the signed fingerprint.
            ledger.materials.retain(|row| row.generation != active);
            ledger.materials.push(RetainedRotationMaterial {
                generation: active,
                bytes: secret.to_vec(),
            });
        }
        Ok(ledger)
    }

    pub(crate) fn new(proposal: Signed, predecessor: Option<(Signed, Signed)>) -> Self {
        Self {
            proposal,
            completion: None,
            staged: None,
            acknowledgements: BTreeMap::new(),
            predecessor,
            superseded: BTreeMap::new(),
            last_discarded_generation: None,
        }
    }

    pub(crate) fn verify(&self, anchor: NetworkAnchor) -> Result<SavedRotation, WireError> {
        SavedRotation::new(
            self.proposal.clone(),
            verify_proposal(anchor, &self.proposal)?,
            self.completion.clone(),
        )
    }

    /// A newer pending proposal may already occupy the current slot while
    /// the device still proves the completed predecessor's generation.
    pub(crate) fn active_decision(
        &self,
        anchor: NetworkAnchor,
        active: u64,
    ) -> Result<Option<SavedRotation>, WireError> {
        let pair = self
            .completion
            .as_ref()
            .map(|done| (&self.proposal, done))
            .or_else(|| {
                self.predecessor
                    .as_ref()
                    .map(|(proposal, done)| (proposal, done))
            });
        let Some((signed, done)) = pair else {
            return Ok(None);
        };
        let proposal = verify_proposal(anchor, signed)?;
        if proposal.generation != active {
            return Ok(None);
        }
        Ok(Some(SavedRotation::new(
            signed.clone(),
            proposal,
            Some(done.clone()),
        )?))
    }

    pub(crate) fn replace(
        &mut self,
        local: VerifyingKey,
        old: SavedRotation,
        signed: Signed,
        proposal: &Proposal,
    ) -> Result<(), WireError> {
        if old.proposal.generation >= proposal.generation
            || old.completion.is_none() && !can_replace_pending(&old.proposal, proposal)
        {
            return Err(WireError::Rejected);
        }
        let staged = self.staged.take();
        if let Some(completion) = old.completion {
            if is_predecessor(proposal, old.proposal.generation) {
                self.predecessor = Some((old.signed, completion));
            }
        } else if let Some(secret) = staged {
            self.superseded.insert(
                old.proposal.generation,
                StagedRound {
                    evidence: RoundEvidence {
                        proposal: old.signed,
                        local_ack: self.acknowledgements.remove(&local),
                    },
                    secret,
                },
            );
        }
        self.proposal = signed;
        self.completion = None;
        self.acknowledgements.clear();
        Ok(())
    }

    pub(crate) fn reconciliation(
        &self,
        anchor: NetworkAnchor,
        active: u64,
        local: VerifyingKey,
        high_water: u64,
    ) -> Result<Reconciliation, WireError> {
        if self.completion.is_some() {
            return Err(WireError::Rejected);
        }
        let current = RoundEvidence {
            proposal: self.proposal.clone(),
            local_ack: self.acknowledgements.get(&local).cloned(),
        };
        Reconciliation::from_staged(
            anchor,
            active,
            local,
            high_water.max(self.last_discarded_generation.unwrap_or(0)),
            self.superseded
                .values()
                .map(|round| &round.evidence)
                .chain(std::iter::once(&current)),
        )
    }

    fn high_water(&self, current: &Proposal) -> u64 {
        current
            .generation
            .max(self.last_discarded_generation.unwrap_or(0))
    }

    pub(crate) fn next_generation(&self, active: u64, current: &Proposal) -> Option<u64> {
        next_generation(active, Some(self.high_water(current)))
    }

    pub(crate) fn has_pending_generation(&self, current: &SavedRotation, generation: u64) -> bool {
        current.completion.is_none()
            && (current.proposal.generation == generation
                || self.superseded.contains_key(&generation))
    }

    pub(crate) fn staged_credential(
        &self,
        anchor: NetworkAnchor,
        generation: u64,
    ) -> Result<([u8; 32], Proposal), WireError> {
        if self.completion.is_none() {
            let (secret, proposal) = if let Some(round) = self.superseded.get(&generation) {
                (Some(round.secret), &round.evidence.proposal)
            } else {
                (self.staged, &self.proposal)
            };
            let proposal = verify_proposal(anchor, proposal)?;
            if proposal.generation == generation
                && let Some(secret) = secret
                && Self::matches_fingerprint(&proposal, secret)
            {
                return Ok((secret, proposal));
            }
        }
        Err(WireError::Rejected)
    }

    fn matches_fingerprint(proposal: &Proposal, secret: [u8; 32]) -> bool {
        let scope = AdmissionScope::new(proposal.network, proposal.generation);
        AdmissionSecret::from_saved(secret).fingerprint(&scope) == proposal.fingerprint
    }

    pub(crate) fn validate_staged(
        &self,
        anchor: NetworkAnchor,
        current: &SavedRotation,
    ) -> Result<(), WireError> {
        let proposal = &current.proposal;
        if self
            .staged
            .is_some_and(|secret| !Self::matches_fingerprint(proposal, secret))
            || self.completion.is_some() && !self.superseded.is_empty()
        {
            return Err(WireError::Rejected);
        }
        for &generation in self.superseded.keys() {
            let (_, prior) = self.staged_credential(anchor, generation)?;
            if !can_replace_pending(&prior, proposal) {
                return Err(WireError::Rejected);
            }
        }
        Ok(())
    }

    /// Resolve a decision only against the exact locally known proposal, not
    /// the newest proposal's secret or a receipt from a different round.
    pub(crate) fn check_completion(
        &self,
        anchor: NetworkAnchor,
        active: u64,
        member: &[u8; 32],
        signed: &Signed,
        decision: &Signed,
        required_generation: Option<u64>,
    ) -> Result<(SavedRotation, Option<[u8; 32]>), WireError> {
        let proposal = verify_proposal(anchor, signed)?;
        let generation = proposal.generation;
        if generation < active || required_generation.is_some_and(|required| required != generation)
        {
            return Err(WireError::Rejected);
        }
        let is_current = self.proposal == *signed;
        if is_current {
            if self
                .completion
                .as_ref()
                .is_some_and(|previous| previous != decision)
            {
                return Err(WireError::Rejected);
            }
        } else if proposal.previous_generation != active
            || !self
                .superseded
                .get(&generation)
                .is_some_and(|round| round.evidence.proposal == *signed)
        {
            return Err(WireError::Rejected);
        }
        let rotation = SavedRotation::new(signed.clone(), proposal, None)?;
        let completion = verify_completion(&rotation, anchor.root, decision)?;
        if !completion.retained.contains(member) {
            return Err(WireError::Rejected);
        }
        let activated = if generation > active {
            Some(self.staged_credential(anchor, generation)?.0)
        } else {
            None
        };
        Ok((rotation, activated))
    }

    pub(crate) fn complete(
        &mut self,
        anchor: NetworkAnchor,
        active: u64,
        member: &[u8; 32],
        signed: &Signed,
        decision: Signed,
        required_generation: Option<u64>,
    ) -> Result<Option<(u64, [u8; 32])>, WireError> {
        let (rotation, activated) = self.check_completion(
            anchor,
            active,
            member,
            signed,
            &decision,
            required_generation,
        )?;
        if self.proposal != rotation.signed {
            // The takeover signed against the old generation cannot be
            // carried forward. The next root confirmation must sign anew
            // against this committed generation, without reusing its number.
            let discarded = self.verify(anchor)?.proposal.generation;
            self.last_discarded_generation =
                Some(discarded.max(self.last_discarded_generation.unwrap_or(0)));
            self.proposal = rotation.signed;
        }
        self.completion = Some(decision);
        self.staged = None;
        self.superseded.clear();
        self.acknowledgements.clear();
        Ok(activated.map(|secret| (rotation.proposal.generation, secret)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_core::admission_rotation_wire::{
        COMMIT_DOMAIN, Completion, PROPOSAL_DOMAIN, verify_ack,
    };
    use p2panda_core::{Hash, SigningKey};

    fn proposal() -> Proposal {
        Proposal {
            id: [1; 16],
            network: [2; 32],
            genesis: [3; 32],
            previous_generation: 2,
            generation: 3,
            retained: vec![[4; 32], [5; 32]],
            initiator: [4; 32],
            fingerprint: [6; 32],
        }
    }

    #[test]
    fn retained_expansion_and_takeover_require_a_new_round_without_removing_members() {
        let first = proposal();
        assert!(first.can_resume(&[4; 32], &first.retained, true));
        assert!(!first.can_resume(&[4; 32], &first.retained, false));
        assert!(!first.can_resume(&[5; 32], &first.retained, true));
        let retained = vec![[4; 32], [5; 32], [7; 32]];
        assert!(!first.can_resume(&[4; 32], &retained, true));
        let replacement = Proposal {
            id: [2; 16],
            generation: next_generation(first.previous_generation, Some(first.generation)).unwrap(),
            initiator: [5; 32],
            retained,
            ..first.clone()
        };
        assert!(can_replace_pending(&first, &replacement));
        assert!(!can_replace_pending(&replacement, &first));
        assert!(!can_replace_pending(&replacement, &replacement));
        assert!(replacement.retained.contains(&first.initiator));
    }

    #[test]
    fn replacement_round_rejects_receipts_from_the_superseded_proposal() {
        let root = SigningKey::from_bytes(&[9; 32]);
        let member = SigningKey::from_bytes(&[10; 32]);
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes([3; 32]),
        };
        let first = Proposal {
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            initiator: *member.verifying_key().as_bytes(),
            retained: vec![*member.verifying_key().as_bytes()],
            ..proposal()
        };
        let replacement = Proposal {
            generation: 4,
            id: [2; 16],
            ..first.clone()
        };
        let round = |p: Proposal| {
            let signed = Signed::sign(PROPOSAL_DOMAIN, &p, &root).unwrap();
            let checked = verify_proposal(anchor, &signed).unwrap();
            SavedRotation::new(signed, checked, None).unwrap()
        };
        let first = round(first);
        let replacement = round(replacement);
        let receipt = first.sign_ack(&member).unwrap();
        assert!(verify_ack(&receipt, &first).is_ok());
        assert!(verify_ack(&receipt, &replacement).is_err());
    }

    #[test]
    fn takeover_recovers_the_missed_completion_then_rebases_on_the_committed_generation() {
        let root = SigningKey::from_bytes(&[9; 32]);
        let a = SigningKey::from_bytes(&[10; 32]);
        let b = SigningKey::from_bytes(&[11; 32]);
        use miocube_core::{
            management_auth::ManagementRecord,
            node_backup::{
                NodeBackup, PortableNode, PortableSettings, ReplacementPackage, SourceRuntime,
            },
        };
        let (anchor, create) = ManagementRecord::create(&root, b.verifying_key()).unwrap();
        let b_id = *b.verifying_key().as_bytes();
        let mut retained = vec![*a.verifying_key().as_bytes(), b_id];
        retained.sort();
        let g = 0;
        let first_secret = [6; 32];
        let first_scope = AdmissionScope::new(*anchor.root.as_bytes(), g + 1);
        let first = Proposal {
            previous_generation: g,
            generation: g + 1,
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            initiator: *a.verifying_key().as_bytes(),
            retained,
            fingerprint: AdmissionSecret::from_saved(first_secret).fingerprint(&first_scope),
            ..proposal()
        };
        let sign = |p: &Proposal| Signed::sign(PROPOSAL_DOMAIN, p, &root).unwrap();
        let signed_first = sign(&first);
        let mut state = RotationState::new(signed_first.clone(), None);
        state.staged = Some(first_secret);
        let original = state.verify(anchor).unwrap();
        state
            .acknowledgements
            .insert(b.verifying_key(), original.sign_ack(&b).unwrap());
        let decision = Signed::sign(
            COMMIT_DOMAIN,
            &Completion {
                proposal: original.proposal_hash,
                retained: first.retained.clone(),
                acknowledgements: vec![
                    original.sign_ack(&a).unwrap(),
                    original.sign_ack(&b).unwrap(),
                ],
            },
            &root,
        )
        .unwrap();
        // A browser with staged material but no decision returns a miss.
        // On a hit the requester activates the original bytes instead of signing.
        use miocube_core::admission_rotation_wire::{
            CompletionQuery, ProbeOutcome, TakeoverSearch,
        };
        let bindings = [original.proposal_hash];
        let query = CompletionQuery::new(&bindings).unwrap();
        let reply = |state: &RotationState, active| {
            query
                .answer(
                    state.active_decision(anchor, active).unwrap(),
                    anchor.root,
                    b.verifying_key(),
                )
                .unwrap()
        };
        assert!(reply(&state, g).is_none());
        let peers = [a.verifying_key(), b.verifying_key()];
        let mut lookup = TakeoverSearch::new(&original, b.verifying_key(), &peers);
        assert!(
            lookup
                .check_replacement(&original, b.verifying_key(), &peers)
                .is_err()
        );
        let mut witness = state.clone();
        witness
            .complete(
                anchor,
                g,
                a.verifying_key().as_bytes(),
                &signed_first,
                decision.clone(),
                None,
            )
            .unwrap();
        let hit = reply(&witness, g + 1).unwrap();
        let mut requester = state.clone();
        let adopted = requester
            .complete(anchor, g, &b_id, &hit.signed, hit.completion.unwrap(), None)
            .unwrap();
        assert_eq!(adopted, Some((g + 1, first_secret)));
        assert!(lookup.record(a.verifying_key(), ProbeOutcome::Adopted));
        assert!(
            lookup
                .check_replacement(&original, b.verifying_key(), &peers)
                .is_err()
        );
        let mut lookup = TakeoverSearch::new(&original, b.verifying_key(), &peers);
        lookup.record(a.verifying_key(), ProbeOutcome::Miss);
        lookup
            .check_replacement(&original, b.verifying_key(), &peers)
            .unwrap();
        let takeover_secret = [7; 32];
        let takeover = Proposal {
            id: [2; 16],
            initiator: b_id,
            generation: g + 2,
            fingerprint: AdmissionSecret::from_saved(takeover_secret)
                .fingerprint(&AdmissionScope::new(first.network, g + 2)),
            ..first
        };
        let signed_takeover = sign(&takeover);
        state
            .replace(
                b.verifying_key(),
                original,
                signed_takeover.clone(),
                &takeover,
            )
            .unwrap();
        state.staged = Some(takeover_secret);
        let mut state: RotationState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();

        // The only surviving witness never pushes. Query the actual batch
        // rebuilt from the reopened ledger, including the superseded ACK.
        use miocube_core::{management_action::ManagementAction, management_auth::ManagementAuth};
        let mut auth = ManagementAuth::new(anchor);
        auth.accept_record(create.header(), None).unwrap();
        let add = ManagementRecord::author(
            &auth,
            &b,
            ManagementAction::AddMember(a.verifying_key()),
            None,
        )
        .unwrap();
        auth.accept_record(add.header(), None).unwrap();
        let plan = state
            .reconciliation(anchor, g, b.verifying_key(), g + 2)
            .unwrap();
        let batches = plan.queries(&auth).unwrap();
        let batch = CompletionQuery::new(&batches[&a.verifying_key()]).unwrap();
        let hit = batch
            .answer(
                witness.active_decision(anchor, g + 1).unwrap(),
                anchor.root,
                b.verifying_key(),
            )
            .unwrap()
            .unwrap();
        let settlement = plan
            .settle(
                &auth,
                a.verifying_key(),
                &batch,
                hit.proposal_hash,
                hit.completion.unwrap(),
                &AdmissionSecret::from_saved(first_secret),
            )
            .unwrap();
        assert_eq!(settlement.retire, vec![g + 2]);
        assert_eq!(settlement.high_water, g + 2);
        let winner = settlement.winner;
        // A is active at G+1, while B still has G and is distributing G+2.
        // B can prove G+1 to A and accept that exact round's delayed decision.
        assert_eq!(
            state.staged_credential(anchor, g + 1).unwrap().0,
            first_secret
        );
        assert!(
            state
                .complete(anchor, g, &b_id, &signed_takeover, decision.clone(), None)
                .is_err()
        );
        let (active, secret) = state
            .complete(
                anchor,
                g,
                &b_id,
                &winner.signed,
                winner.completion.unwrap(),
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!((active, secret), (g + 1, first_secret));
        assert!(state.staged_credential(anchor, g + 2).is_err());
        let export = |state: Option<&RotationState>, ledger, secret| {
            RotationState::portable(state, ledger, anchor, active, secret).unwrap()
        };
        let empty =
            RotationState::portable(None, NativeRotationState::default(), anchor, 0, None).unwrap();
        assert_eq!(empty.high_water, 0);
        assert!(RotationState::restore(&empty, anchor, 0).unwrap().is_none());
        let suspended = export(Some(&state), NativeRotationState::default(), None);
        assert!(suspended.rotations.is_empty());
        assert_eq!(export(None, suspended, None).high_water, g + 2);
        let transfer = |source, native_rotation| {
            let backup = NodeBackup {
                package: ReplacementPackage::new(b.verifying_key(), anchor),
                node: PortableNode {
                    key: *b.as_bytes(),
                    network: anchor,
                    history: miocube_core::device_operation::PortableHistory {
                        records: vec![(create.header().to_vec(), None)],
                        operations: Default::default(),
                    },
                    pending_records: Vec::new(),
                    authorization: Some(anchor.genesis),
                    generation: active,
                    secret: Some(secret),
                    device_naming: Default::default(),
                    genesis_seed: None,
                    recovery_exported: false,
                    recovery_saved: false,
                    complete_invitation: None,
                    services: Vec::new(),
                    guest: None,
                    custody: Default::default(),
                    recovery: None,
                    recoveries: Vec::new(),
                    admission: Default::default(),
                    native_rotation,
                    signed_network_policy: None,
                    settings: PortableSettings {
                        source,
                        native: None,
                        browser: None,
                        contact: Default::default(),
                        transport: Default::default(),
                        path_selection: Default::default(),
                        maintenance: serde_json::Value::Null,
                    },
                },
            };
            let passphrase = "browser rotation backup test";
            let encrypted = backup.export_encrypted(passphrase).unwrap();
            NodeBackup::import_encrypted(&encrypted, passphrase)
                .unwrap()
                .node
                .native_rotation
                .clone()
        };
        let native = transfer(
            SourceRuntime::Browser,
            export(Some(&state), NativeRotationState::default(), Some(secret)),
        );
        assert!(native.acknowledgements.is_empty());
        native.verify_cryptographic(anchor).unwrap();
        assert_eq!(native.high_water, g + 2);
        assert_eq!(native.rotations.len(), 1);
        assert_eq!(native.materials.len(), 1);
        assert_eq!(native.materials[0].generation, active);
        let native = transfer(SourceRuntime::Native, native);
        let mut state = RotationState::restore(&native, anchor, active)
            .unwrap()
            .unwrap();
        let returned = transfer(
            SourceRuntime::Browser,
            export(Some(&state), native, Some(secret)),
        );
        assert_eq!(returned.high_water, g + 2);
        assert_eq!(returned.rotations.len(), 1);
        assert!(returned.acknowledgements.is_empty());
        assert_eq!(returned.materials.len(), 1);
        assert_eq!(returned.materials[0].generation, active);
        let committed = state.verify(anchor).unwrap();
        let rebased = Proposal {
            id: [3; 16],
            previous_generation: active,
            generation: state.next_generation(active, &committed.proposal).unwrap(),
            fingerprint: AdmissionSecret::from_saved(takeover_secret)
                .fingerprint(&AdmissionScope::new(takeover.network, g + 3)),
            ..takeover
        };
        assert_eq!(rebased.generation, g + 3);
        state
            .replace(b.verifying_key(), committed, sign(&rebased), &rebased)
            .unwrap();
        assert!(reply(&state, active).unwrap().signed == signed_first);
        state.staged = Some(takeover_secret);
        let current = state.verify(anchor).unwrap();
        let final_decision = Signed::sign(
            COMMIT_DOMAIN,
            &Completion {
                proposal: current.proposal_hash,
                retained: rebased.retained.clone(),
                acknowledgements: vec![
                    current.sign_ack(&a).unwrap(),
                    current.sign_ack(&b).unwrap(),
                ],
            },
            &root,
        )
        .unwrap();
        let (generation, material) = state
            .complete(anchor, active, &b_id, &current.signed, final_decision, None)
            .unwrap()
            .unwrap();
        let gapped =
            RotationState::portable(Some(&state), returned, anchor, generation, Some(material))
                .unwrap();
        gapped.verify_cryptographic(anchor).unwrap();
        assert_eq!(gapped.high_water, 3);
        assert_eq!(
            gapped
                .rotations
                .iter()
                .map(|r| r.generation)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        let reopened = RotationState::restore(&gapped, anchor, generation)
            .unwrap()
            .unwrap();
        assert!(
            reopened
                .predecessor
                .is_some_and(|(proposal, _)| proposal == signed_first)
        );
    }

    #[test]
    fn portable_predecessor_uses_signed_active_generation_across_gaps() {
        let latest = Proposal {
            generation: 8,
            ..proposal()
        };
        assert!(is_predecessor(&latest, 2));
        assert!(!is_predecessor(&latest, 7));
        assert_eq!(next_generation(8, Some(11)), Some(12));
        assert_eq!(next_generation(i64::MAX as u64, None), None);
        assert_eq!(next_generation(1, Some(i64::MAX as u64)), None);
    }
}
