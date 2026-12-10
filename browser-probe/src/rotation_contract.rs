//! Decisions shared by browser rotation persistence and host tests.
use miocube_core::{
    admission_proof::{AdmissionScope, AdmissionSecret},
    admission_rotation_wire::{
        COMMIT_DOMAIN, Completion, Proposal, SavedRotation, Signed, WireError, verify_completion,
        verify_proposal,
    },
    management_auth::{GenesisConfirmation, NetworkAnchor},
};
use p2panda_core::{Hash, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) fn next_generation(active: u64, latest: Option<u64>) -> Option<u64> {
    active
        .max(latest.unwrap_or(active))
        .checked_add(1)
        .filter(|generation| *generation <= i64::MAX as u64)
}

pub(crate) fn covers_retained(proposal: &Proposal, retained: &[[u8; 32]]) -> bool {
    retained
        .iter()
        .all(|member| proposal.retained.binary_search(member).is_ok())
}

pub(crate) fn can_resume(
    proposal: &Proposal,
    local: &[u8; 32],
    retained: &[[u8; 32]],
    staged: bool,
) -> bool {
    proposal.initiator == *local && staged && covers_retained(proposal, retained)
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
    proposal: Signed,
    secret: [u8; 32],
}

impl RotationState {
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

    pub(crate) fn replace(
        &mut self,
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
                    proposal: old.signed,
                    secret,
                },
            );
        }
        self.proposal = signed;
        self.completion = None;
        self.acknowledgements.clear();
        Ok(())
    }

    pub(crate) fn next_generation(&self, active: u64, current: &Proposal) -> Option<u64> {
        next_generation(
            active,
            Some(
                current
                    .generation
                    .max(self.last_discarded_generation.unwrap_or(0)),
            ),
        )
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
                (Some(round.secret), &round.proposal)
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
                .is_some_and(|round| round.proposal == *signed)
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
        let (rotation, activated) =
            self.check_completion(anchor, active, member, signed, &decision, required_generation)?;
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

/// A storage retry may persist the same signed decision, but it never signs
/// another decision after spending this root confirmation.
pub(crate) struct CommitConsent {
    proposal: [u8; 32],
    state: ConsentState,
}

enum ConsentState {
    Confirmed(GenesisConfirmation),
    Signed {
        retained: Vec<[u8; 32]>,
        decision: Signed,
    },
    Spent,
}

impl CommitConsent {
    pub(crate) fn new(anchor: NetworkAnchor, proposal: [u8; 32], root: SigningKey) -> Option<Self> {
        Some(Self {
            proposal,
            state: ConsentState::Confirmed(GenesisConfirmation::new(
                anchor,
                Hash::from_bytes(proposal),
                root,
            )?),
        })
    }

    pub(crate) fn matches(&self, rotation: &SavedRotation) -> bool {
        self.proposal == rotation.proposal_hash && rotation.completion.is_none()
    }

    pub(crate) fn decision(
        &mut self,
        anchor: NetworkAnchor,
        retained: Vec<[u8; 32]>,
        acknowledgements: Vec<Signed>,
    ) -> Result<Option<Signed>, WireError> {
        if let ConsentState::Signed {
            retained: signed_for,
            decision,
        } = &self.state
        {
            return Ok((signed_for == &retained).then(|| decision.clone()));
        }
        let ConsentState::Confirmed(confirmation) =
            std::mem::replace(&mut self.state, ConsentState::Spent)
        else {
            return Err(WireError::Rejected);
        };
        let root = confirmation
            .consume(anchor, Hash::from_bytes(self.proposal))
            .ok_or(WireError::Rejected)?;
        let completion = Completion {
            proposal: self.proposal,
            retained,
            acknowledgements,
        };
        let decision = Signed::sign(COMMIT_DOMAIN, &completion, &root)?;
        self.state = ConsentState::Signed {
            retained: completion.retained,
            decision: decision.clone(),
        };
        Ok(Some(decision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_core::admission_rotation_wire::{PROPOSAL_DOMAIN, verify_ack};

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
        assert!(can_resume(&first, &[4; 32], &first.retained, true));
        assert!(!can_resume(&first, &[4; 32], &first.retained, false));
        assert!(!can_resume(&first, &[5; 32], &first.retained, true));
        let retained = vec![[4; 32], [5; 32], [7; 32]];
        assert!(!can_resume(&first, &[4; 32], &retained, true));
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
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes([3; 32]),
        };
        let b_id = *b.verifying_key().as_bytes();
        let mut retained = vec![*a.verifying_key().as_bytes(), b_id];
        retained.sort();
        let g = 2;
        let first_secret = [6; 32];
        let first_scope = AdmissionScope::new(*anchor.root.as_bytes(), g + 1);
        let first = Proposal {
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
            .replace(original, signed_takeover.clone(), &takeover)
            .unwrap();
        state.staged = Some(takeover_secret);
        let mut state: RotationState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();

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
            .complete(anchor, g, &b_id, &signed_first, decision, None)
            .unwrap()
            .unwrap();
        assert_eq!((active, secret), (g + 1, first_secret));
        assert!(state.staged_credential(anchor, g + 2).is_err());
        let committed = state.verify(anchor).unwrap();
        let rebased = Proposal {
            id: [3; 16],
            previous_generation: active,
            generation: state.next_generation(active, &committed.proposal).unwrap(),
            ..takeover
        };
        assert_eq!(rebased.generation, g + 3);
        state.replace(committed, sign(&rebased), &rebased).unwrap();
        assert!(state.predecessor.is_some_and(|(proposal, _)| proposal == signed_first));
    }

    #[test]
    fn one_confirmation_retries_only_the_same_signed_decision() {
        let root = SigningKey::from_bytes(&[9; 32]);
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes([3; 32]),
        };
        let proposal = proposal();
        let signed = Signed::sign(PROPOSAL_DOMAIN, &proposal, &root).unwrap();
        let rotation = SavedRotation::new(signed, proposal.clone(), None).unwrap();
        let mut consent = CommitConsent::new(anchor, rotation.proposal_hash, root).unwrap();
        assert!(consent.matches(&rotation));
        let decision = consent
            .decision(anchor, proposal.retained.clone(), vec![])
            .unwrap()
            .unwrap();
        let mut other = proposal.retained.clone();
        other.pop();
        assert!(consent.decision(anchor, other, vec![]).unwrap().is_none());
        assert!(
            consent.decision(anchor, proposal.retained, vec![]).unwrap() == Some(decision.clone()),
        );
        let completed =
            SavedRotation::new(rotation.signed, rotation.proposal, Some(decision)).unwrap();
        assert!(!consent.matches(&completed));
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
    }
}
