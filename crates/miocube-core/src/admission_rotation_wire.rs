//! Signed rotation statements and control framing shared by both SDK runtimes.
use crate::{
    control_protocol::AuthenticatedControl,
    management_auth::{GenesisConfirmation, NetworkAnchor},
};
use iroh::endpoint::{ControlExchange, ControlMessageFormat};
use n0_future::time::{Duration, Instant, timeout};
use p2panda_core::{Hash, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("rotation identity, generation, signature or current membership rejected")]
    Rejected,
    #[error("rotation connection failed; saved progress remains retryable")]
    PathUnavailable,
}

pub const ADMISSION_ROTATION_ALPN: &[u8] = b"miocube/admission-rotation/1";
/// Existing approved-material delivery exception, limited to a current
/// durable pending grant and this root-authorized retained replacement.
pub const ROTATION_DELIVERY_ALPN: &[u8] = b"miocube/admission-rotation-delivery/1";
const MAX_FRAME: usize = 16 * 1024 * 1024;
pub(crate) const MAX_MEMBERS: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(15);
pub const PROPOSAL_DOMAIN: &[u8] = b"miocube/admission-rotation/proposal/1\0";
pub const ACK_DOMAIN: &[u8] = b"miocube/admission-rotation/durable-ack/1\0";
pub const COMMIT_DOMAIN: &[u8] = b"miocube/admission-rotation/commit/1\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationStage {
    Distributing,
    Complete,
}

/// Local confirmation for the current round, independent of receipt progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RotationInitiatorConfirmation {
    NotApplicable,
    Unavailable,
    Required([u8; 16]),
    Confirmed([u8; 16]),
}

/// Local durable progress, not a claim of global propagation or convergence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RotationProgress {
    pub id: [u8; 16],
    pub generation: u64,
    pub initiator: VerifyingKey,
    pub retained: Vec<VerifyingKey>,
    pub acknowledged: Vec<VerifyingKey>,
    pub stage: RotationStage,
}

impl RotationProgress {
    pub fn waiting_members(&self) -> impl Iterator<Item = VerifyingKey> + '_ {
        self.retained
            .iter()
            .copied()
            .filter(|peer| !self.acknowledged.contains(peer))
    }

    pub fn forwarding_pending(&self, local: VerifyingKey) -> bool {
        self.stage == RotationStage::Distributing
            && self.acknowledged.len() != self.retained.len()
            && self.acknowledged.contains(&local)
    }

    /// Use alongside independent receipt collection: an already staged peer
    /// may still hold forwarded receipts for a different retained member.
    pub fn material_recipients(
        &self,
        rotation: &SavedRotation,
        local: VerifyingKey,
        is_member: impl Fn(VerifyingKey) -> bool,
        pending: impl Fn(VerifyingKey) -> bool,
    ) -> Result<std::collections::BTreeMap<iroh_base::EndpointId, &'static [u8]>, WireError> {
        if self.id != rotation.proposal.id
            || self.generation != rotation.proposal.generation
            || self.initiator.as_bytes() != &rotation.proposal.initiator
            || self.stage != rotation.stage()
        {
            return Err(WireError::Rejected);
        }
        self.recipients(
            rotation,
            local,
            |peer| {
                (self.stage == RotationStage::Complete || !self.acknowledged.contains(&peer))
                    && is_member(peer)
            },
            pending,
        )
    }

    pub fn recipients(
        &self,
        rotation: &SavedRotation,
        local: VerifyingKey,
        is_member: impl Fn(VerifyingKey) -> bool,
        pending: impl Fn(VerifyingKey) -> bool,
    ) -> Result<std::collections::BTreeMap<iroh_base::EndpointId, &'static [u8]>, WireError> {
        let forwarding = self.forwarding_pending(local);
        let announce = local == self.initiator
            && (self.stage == RotationStage::Complete
                || self.acknowledged.len() != self.retained.len());
        let mut peers = std::collections::BTreeMap::new();
        for &peer in &self.retained {
            if peer == local
                || !is_member(peer)
                || rotation
                    .proposal
                    .retained
                    .binary_search(peer.as_bytes())
                    .is_err()
            {
                continue;
            }
            // A pending recipient can use its original provider only for the
            // replacement material. Its durable acknowledgement settles that route.
            let alpn = if forwarding && pending(peer) {
                if self.acknowledged.contains(&peer) {
                    continue;
                }
                ROTATION_DELIVERY_ALPN
            } else if announce {
                ADMISSION_ROTATION_ALPN
            } else {
                continue;
            };
            peers.insert(
                iroh_base::EndpointId::from_bytes(peer.as_bytes())
                    .map_err(|_| WireError::Rejected)?,
                alpn,
            );
        }
        Ok(peers)
    }

    pub fn public_json(&self) -> serde_json::Value {
        serde_json::json!({"id":hex::encode(self.id), "generation":self.generation,
            "initiator":self.initiator.to_string(), "stage":format!("{:?}",self.stage),
            "retained":self.retained.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "acknowledged":self.acknowledged.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "waiting":self.waiting_members().map(|peer| peer.to_string()).collect::<Vec<_>>()})
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    pub(crate) statement: Vec<u8>,
    pub signature: Vec<u8>,
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    p2panda_core::cbor::encode_cbor(value).map_err(|_| WireError::Rejected)
}

pub fn decode<T: for<'de> Deserialize<'de>>(value: &[u8]) -> Result<T, WireError> {
    p2panda_core::cbor::decode_cbor_strict(value).map_err(|_| WireError::Rejected)
}

impl Signed {
    pub fn sign<T: Serialize>(
        domain: &[u8],
        value: &T,
        key: &SigningKey,
    ) -> Result<Self, WireError> {
        let mut statement = domain.to_vec();
        statement.extend(encode(value)?);
        Ok(Self {
            signature: key.sign(&statement).to_bytes().to_vec(),
            statement,
        })
    }

    pub(crate) fn verify<T: for<'de> Deserialize<'de>>(
        &self,
        domain: &[u8],
        key: VerifyingKey,
    ) -> Result<T, WireError> {
        let signature = Signature::from_bytes(
            &self
                .signature
                .as_slice()
                .try_into()
                .map_err(|_| WireError::Rejected)?,
        );
        if !self.statement.starts_with(domain) || !key.verify(&self.statement, &signature) {
            return Err(WireError::Rejected);
        }
        decode(&self.statement[domain.len()..])
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub network: [u8; 32],
    pub genesis: [u8; 32],
    pub id: [u8; 16],
    pub initiator: [u8; 32],
    pub previous_generation: u64,
    pub generation: u64,
    pub retained: Vec<[u8; 32]>,
    pub fingerprint: [u8; 32],
}

impl Proposal {
    fn covers_retained(&self, retained: &[[u8; 32]]) -> bool {
        retained
            .iter()
            .all(|member| self.retained.binary_search(member).is_ok())
    }

    pub fn can_resume(&self, local: &[u8; 32], retained: &[[u8; 32]], staged: bool) -> bool {
        self.initiator == *local && staged && self.covers_retained(retained)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Acknowledgement {
    pub proposal: [u8; 32],
    pub member: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Completion {
    pub proposal: [u8; 32],
    pub retained: Vec<[u8; 32]>,
    pub acknowledgements: Vec<Signed>,
}

pub struct SavedRotation {
    pub signed: Signed,
    pub proposal: Proposal,
    pub completion: Option<Signed>,
    pub proposal_hash: [u8; 32],
}

impl SavedRotation {
    pub fn new(
        signed: Signed,
        proposal: Proposal,
        completion: Option<Signed>,
    ) -> Result<Self, WireError> {
        let proposal_hash = *Hash::digest(encode(&signed)?).as_bytes();
        Ok(Self {
            signed,
            proposal,
            completion,
            proposal_hash,
        })
    }

    pub fn stage(&self) -> RotationStage {
        if self.completion.is_some() {
            RotationStage::Complete
        } else {
            RotationStage::Distributing
        }
    }

    /// Project the original initiator's same-round action from a single
    /// runtime snapshot. Pass the current sorted retained members and whether
    /// the matching staged secret is available. A durable completion is not
    /// confirmable, even while local activation is still pending.
    pub fn initiator_confirmation(
        &self,
        local: VerifyingKey,
        active_generation: u64,
        retained: &[[u8; 32]],
        staged: bool,
        consent: Option<&CommitConsent>,
    ) -> RotationInitiatorConfirmation {
        use RotationInitiatorConfirmation::*;
        if self.completion.is_some() || self.proposal.initiator != *local.as_bytes() {
            return NotApplicable;
        }
        if self.proposal.previous_generation != active_generation
            || retained.binary_search(local.as_bytes()).is_err()
            || !self.proposal.can_resume(local.as_bytes(), retained, staged)
        {
            return Unavailable;
        }
        match consent.filter(|consent| consent.matches(self)) {
            Some(consent) => match &consent.state {
                ConsentState::Signed {
                    retained: signed_for,
                    ..
                } if signed_for.as_slice() != retained => Unavailable,
                _ => Confirmed(self.proposal.id),
            },
            None => Required(self.proposal.id),
        }
    }

    pub fn completed_progress(
        &self,
        root: VerifyingKey,
    ) -> Result<Option<RotationProgress>, WireError> {
        self.completion
            .as_ref()
            .map(|signed| {
                let complete = verify_completion(self, root, signed)?;
                self.progress(&complete.retained, complete.retained.iter().copied())
            })
            .transpose()
    }

    pub fn progress(
        &self,
        retained: &[[u8; 32]],
        acknowledged: impl IntoIterator<Item = [u8; 32]>,
    ) -> Result<RotationProgress, WireError> {
        let mut seen = std::collections::BTreeSet::new();
        let acknowledged: Vec<_> = acknowledged
            .into_iter()
            .filter(|peer| retained.binary_search(peer).is_ok() && seen.insert(*peer))
            .collect();
        Ok(RotationProgress {
            id: self.proposal.id,
            generation: self.proposal.generation,
            initiator: VerifyingKey::from_bytes(&self.proposal.initiator)
                .map_err(|_| WireError::Rejected)?,
            retained: keys(retained)?,
            acknowledged: keys(&acknowledged)?,
            stage: self.stage(),
        })
    }

    pub fn sign_ack(&self, key: &SigningKey) -> Result<Signed, WireError> {
        Signed::sign(
            ACK_DOMAIN,
            &Acknowledgement {
                proposal: self.proposal_hash,
                member: *key.verifying_key().as_bytes(),
            },
            key,
        )
    }
}

pub const COMPLETION_QUERY: u8 = 3;
pub const MAX_QUERY_PROPOSALS: usize = 8;

/// Persist with each staged secret, including when another proposal takes
/// over. A durable local ACK is distinct from receiving the proposal.
#[derive(Clone, Serialize, Deserialize)]
pub struct RoundEvidence {
    pub proposal: Signed,
    pub local_ack: Option<Signed>,
}

/// Rebuilt under the adapter's write lock before committing a query hit.
/// The active generation owns all outstanding sibling rounds.
pub struct Reconciliation {
    anchor: NetworkAnchor,
    local: VerifyingKey,
    rounds: std::collections::BTreeMap<u64, (SavedRotation, bool)>,
    high_water: u64,
}

pub struct RotationSettlement {
    pub winner: SavedRotation,
    pub retire: Vec<u64>,
    pub high_water: u64,
}

pub fn next_generation(active: u64, high_water: u64) -> Result<u64, WireError> {
    active
        .max(high_water)
        .checked_add(1)
        .filter(|generation| *generation <= i64::MAX as u64)
        .ok_or(WireError::Rejected)
}

impl Reconciliation {
    /// Include the latest allocation in high_water even if it has no ACK yet.
    pub fn from_staged<'a>(
        anchor: NetworkAnchor,
        active: u64,
        local: VerifyingKey,
        high_water: u64,
        staged: impl IntoIterator<Item = &'a RoundEvidence>,
    ) -> Result<Self, WireError> {
        let mut rounds = std::collections::BTreeMap::new();
        let mut high_water = high_water.max(active);
        if high_water > i64::MAX as u64 {
            return Err(WireError::Rejected);
        }
        for evidence in staged {
            let proposal = verify_proposal(anchor, &evidence.proposal)?;
            if proposal.previous_generation != active {
                return Err(WireError::Rejected);
            }
            let generation = proposal.generation;
            let round = SavedRotation::new(evidence.proposal.clone(), proposal, None)?;
            let ack = evidence
                .local_ack
                .as_ref()
                .map(|ack| verify_ack(ack, &round))
                .transpose()?;
            if ack.is_some_and(|id| id != *local.as_bytes())
                || rounds.insert(generation, (round, ack.is_some())).is_some()
            {
                return Err(WireError::Rejected);
            }
            high_water = high_water.max(generation);
        }
        Ok(Self {
            anchor,
            local,
            rounds,
            high_water,
        })
    }

    /// Issue each nonempty chunk as one CompletionQuery. No match means
    /// retain all staged material and continue using the active generation.
    pub fn queries(
        &self,
        auth: &crate::management_auth::ManagementAuth,
    ) -> Result<std::collections::BTreeMap<VerifyingKey, Vec<[u8; 32]>>, WireError> {
        if auth.anchor() != self.anchor {
            return Err(WireError::Rejected);
        }
        let live = retained_members(auth, self.anchor.root);
        let mut queries = std::collections::BTreeMap::<_, Vec<_>>::new();
        if live.contains(self.local.as_bytes()) {
            for (round, confirmed) in self.rounds.values() {
                if !confirmed {
                    continue;
                }
                for peer in keys(&round.proposal.retained)? {
                    if peer != self.local && live.binary_search(peer.as_bytes()).is_ok() {
                        queries.entry(peer).or_default().push(round.proposal_hash);
                    }
                }
            }
        }
        Ok(queries)
    }

    /// Resolve the selected staged generation *before* proving possession.
    pub fn selected(
        &self,
        auth: &crate::management_auth::ManagementAuth,
        peer: VerifyingKey,
        query: &CompletionQuery<'_>,
        binding: [u8; 32],
    ) -> Result<&SavedRotation, WireError> {
        query.check_binding(binding)?;
        if auth.anchor() != self.anchor || peer == self.local {
            return Err(WireError::Rejected);
        }
        let live = retained_members(auth, self.anchor.root);
        if !live.contains(self.local.as_bytes()) || !live.contains(peer.as_bytes()) {
            return Err(WireError::Rejected);
        }
        self.rounds
            .values()
            .find_map(|(round, confirmed)| {
                (*confirmed
                    && round.proposal_hash == binding
                    && round.proposal.retained.contains(peer.as_bytes()))
                .then_some(round)
            })
            .ok_or(WireError::Rejected)
    }

    /// Recheck current membership and the exact batch sent to the peer.
    /// Activate only the winner's fingerprint-checked staged secret and
    /// retire all siblings in the same commit, including unacknowledged ones.
    pub fn settle(
        self,
        auth: &crate::management_auth::ManagementAuth,
        peer: VerifyingKey,
        query: &CompletionQuery<'_>,
        binding: [u8; 32],
        decision: Signed,
        staged: &crate::admission_proof::AdmissionSecret,
    ) -> Result<RotationSettlement, WireError> {
        let generation = self
            .selected(auth, peer, query, binding)?
            .proposal
            .generation;
        let mut rounds = self.rounds;
        let (mut winner, _) = rounds.remove(&generation).ok_or(WireError::Rejected)?;
        let completion = verify_completion(&winner, self.anchor.root, &decision)?;
        let scope =
            crate::admission_proof::AdmissionScope::new(winner.proposal.network, generation);
        if staged.fingerprint(&scope) != winner.proposal.fingerprint
            || !completion.retained.contains(self.local.as_bytes())
            || !completion.retained.contains(peer.as_bytes())
        {
            return Err(WireError::Rejected);
        }
        winner.completion = Some(decision);
        Ok(RotationSettlement {
            winner,
            retire: rounds.into_keys().collect(),
            high_water: self.high_water,
        })
    }
}

/// Profile 3 names exact signed proposals, never just generation numbers.
pub struct CompletionQuery<'a>(&'a [[u8; 32]]);

impl<'a> CompletionQuery<'a> {
    pub fn count(count: usize) -> Result<u8, WireError> {
        if (1..=MAX_QUERY_PROPOSALS).contains(&count) {
            Ok(count as u8)
        } else {
            Err(WireError::Rejected)
        }
    }

    pub fn new(proposals: &'a [[u8; 32]]) -> Result<Self, WireError> {
        Self::count(proposals.len())?;
        Ok(Self(proposals))
    }

    pub fn header(&self) -> [u8; 2] {
        [COMPLETION_QUERY, self.0.len() as u8]
    }

    pub fn check_binding(&self, binding: [u8; 32]) -> Result<(), WireError> {
        if self.0.contains(&binding) {
            Ok(())
        } else {
            Err(WireError::Rejected)
        }
    }

    /// The adapter supplies the saved round for its active proof generation.
    /// No history or signed decision can be sent until that proof succeeds.
    pub fn answer(
        &self,
        active: Option<SavedRotation>,
        root: VerifyingKey,
        requester: VerifyingKey,
    ) -> Result<Option<SavedRotation>, WireError> {
        let Some(rotation) = active.filter(|r| self.0.contains(&r.proposal_hash)) else {
            return Ok(None);
        };
        let Some(signed) = &rotation.completion else {
            return Ok(None);
        };
        let completion = verify_completion(&rotation, root, signed)?;
        if !completion.retained.contains(requester.as_bytes()) {
            return Err(WireError::Rejected);
        }
        Ok(Some(rotation))
    }

    pub fn available(byte: u8) -> Result<bool, WireError> {
        match byte {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireError::Rejected),
        }
    }
}

pub enum ProbeOutcome {
    Unreachable,
    Miss,
    Adopted,
}

/// A replacement needs a settled lookup for each still-relevant member.
/// A failed exchange with a reachable member leaves that lookup unresolved.
pub struct TakeoverSearch {
    proposal: [u8; 32],
    peers: Vec<VerifyingKey>,
    settled: std::collections::BTreeSet<VerifyingKey>,
    adopted: bool,
}

impl TakeoverSearch {
    pub fn new(rotation: &SavedRotation, local: VerifyingKey, retained: &[VerifyingKey]) -> Self {
        let mut peers: Vec<_> = retained
            .iter()
            .copied()
            .filter(|peer| {
                *peer != local
                    && rotation
                        .proposal
                        .retained
                        .binary_search(peer.as_bytes())
                        .is_ok()
            })
            .collect();
        peers.sort_by_key(|peer| (peer.as_bytes() != &rotation.proposal.initiator, *peer));
        Self {
            proposal: rotation.proposal_hash,
            peers,
            settled: Default::default(),
            adopted: false,
        }
    }

    pub fn binding(&self) -> [u8; 32] {
        self.proposal
    }

    pub fn peers(&self) -> &[VerifyingKey] {
        &self.peers
    }

    pub fn record(&mut self, peer: VerifyingKey, outcome: ProbeOutcome) -> bool {
        match outcome {
            ProbeOutcome::Adopted => self.adopted = true,
            ProbeOutcome::Miss | ProbeOutcome::Unreachable => {
                self.settled.insert(peer);
            }
        }
        self.adopted
    }

    pub fn check_replacement(
        &self,
        rotation: &SavedRotation,
        local: VerifyingKey,
        retained: &[VerifyingKey],
    ) -> Result<(), WireError> {
        let current = Self::new(rotation, local, retained);
        if rotation.completion.is_none()
            && !self.adopted
            && self.proposal == current.proposal
            && self.peers == current.peers
            && self.peers.iter().all(|peer| self.settled.contains(peer))
        {
            Ok(())
        } else {
            Err(WireError::Rejected)
        }
    }
}

/// One in-memory consent for the completion of a verified proposal. Keep it
/// across storage failures; drop it once the signed decision is durable.
pub struct CommitConsent {
    anchor: NetworkAnchor,
    proposal: [u8; 32],
    state: ConsentState,
}

enum ConsentState {
    Confirmed(Option<GenesisConfirmation>),
    Signed {
        retained: Vec<[u8; 32]>,
        decision: Signed,
    },
}

pub enum CommitDecision {
    Waiting,
    RetainedChanged,
    Ready(Signed),
}

impl CommitConsent {
    pub fn new(anchor: NetworkAnchor, proposal: [u8; 32], root: SigningKey) -> Option<Self> {
        let confirmation = GenesisConfirmation::new(anchor, Hash::from_bytes(proposal), root)?;
        Some(Self {
            anchor,
            proposal,
            state: ConsentState::Confirmed(Some(confirmation)),
        })
    }

    pub fn matches(&self, rotation: &SavedRotation) -> bool {
        rotation.completion.is_none()
            && self.proposal == rotation.proposal_hash
            && rotation.proposal.network == *self.anchor.root.as_bytes()
            && rotation.proposal.genesis == *self.anchor.genesis.as_bytes()
            && !matches!(self.state, ConsentState::Confirmed(None))
    }

    /// Supply the current sorted membership from `retained_members` and the
    /// receipts read from durable storage for this proposal.
    /// No confirmation is spent waiting for members; no root key survives signing.
    pub fn decide<'a>(
        &mut self,
        rotation: &SavedRotation,
        retained: Vec<[u8; 32]>,
        receipts: impl IntoIterator<Item = &'a Signed>,
    ) -> Result<CommitDecision, WireError> {
        if !self.matches(rotation) {
            return Err(WireError::Rejected);
        }
        if retained
            .binary_search(&rotation.proposal.initiator)
            .is_err()
        {
            return Err(WireError::Rejected);
        }
        if !rotation.proposal.covers_retained(&retained) {
            return Ok(CommitDecision::RetainedChanged);
        }
        if !ordered_members(&retained) {
            return Err(WireError::Rejected);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut acknowledgements = Vec::new();
        for receipt in receipts {
            let member = verify_ack(receipt, rotation)?;
            if retained.binary_search(&member).is_ok() {
                if !seen.insert(member) {
                    return Err(WireError::Rejected);
                }
                acknowledgements.push(receipt);
            }
        }
        if acknowledgements.len() != retained.len() {
            return Ok(CommitDecision::Waiting);
        }

        match &mut self.state {
            ConsentState::Signed {
                retained: signed_for,
                decision,
            } => {
                if *signed_for == retained {
                    Ok(CommitDecision::Ready(decision.clone()))
                } else {
                    Ok(CommitDecision::RetainedChanged)
                }
            }
            ConsentState::Confirmed(confirmation) => {
                let root = confirmation
                    .take()
                    .and_then(|consent| {
                        consent.consume(self.anchor, Hash::from_bytes(rotation.proposal_hash))
                    })
                    .ok_or(WireError::Rejected)?;
                let completion = Completion {
                    proposal: rotation.proposal_hash,
                    retained,
                    acknowledgements: acknowledgements.into_iter().cloned().collect(),
                };
                let decision = Signed::sign(COMMIT_DOMAIN, &completion, &root)?;
                self.state = ConsentState::Signed {
                    retained: completion.retained,
                    decision: decision.clone(),
                };
                Ok(CommitDecision::Ready(decision))
            }
        }
    }
}

pub(crate) type HistoryFrame = (
    Signed,
    Option<Signed>,
    Vec<(Vec<u8>, Option<Vec<u8>>)>,
    Option<(Signed, Signed)>,
);

/// A distinct CBOR map keeps an old single-frame reader from mistaking the
/// page offer for completed history or the following bytes for a secret.
#[derive(Serialize, Deserialize)]
struct PagedHistoryFrame {
    version: u8,
    proposal: Signed,
    completion: Option<Signed>,
    predecessor: Option<(Signed, Signed)>,
}

pub struct RotationHistory {
    pub proposal: Signed,
    pub completion: Option<Signed>,
    pub predecessor: Option<(Signed, Signed)>,
    pub inline: Option<crate::admission_history_wire::Records>,
}

impl RotationHistory {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if let Ok((proposal, completion, history, predecessor)) = decode::<HistoryFrame>(bytes) {
            if history.len() > MAX_MEMBERS {
                return Err(WireError::Rejected);
            }
            return Ok(Self {
                proposal,
                completion,
                predecessor,
                inline: Some(history),
            });
        }
        let frame: PagedHistoryFrame = decode(bytes)?;
        if frame.version != 1 {
            return Err(WireError::Rejected);
        }
        Ok(Self {
            proposal: frame.proposal,
            completion: frame.completion,
            predecessor: frame.predecessor,
            inline: None,
        })
    }

    pub fn check_query_hit(
        &self,
        anchor: NetworkAnchor,
        binding: [u8; 32],
    ) -> Result<(), WireError> {
        let proposal = verify_proposal(anchor, &self.proposal)?;
        let rotation = SavedRotation::new(self.proposal.clone(), proposal, None)?;
        if rotation.proposal_hash != binding {
            return Err(WireError::Rejected);
        }
        verify_completion(
            &rotation,
            anchor.root,
            self.completion.as_ref().ok_or(WireError::Rejected)?,
        )?;
        Ok(())
    }

    pub fn binding(
        &self,
        anchor: NetworkAnchor,
        provider: [u8; 32],
    ) -> Result<(crate::admission_history_wire::HistoryBinding, Hash), WireError> {
        let proposal = verify_proposal(anchor, &self.proposal)?;
        Ok((
            crate::admission_history_wire::HistoryBinding {
                anchor,
                provider,
                request: proposal.id,
                generation: proposal.generation,
            },
            Hash::digest(encode(&self.proposal)?),
        ))
    }
}

/// Retain the exact original four-tuple for small histories. Longer transfers
/// use the admission history's verified page/cursor protocol unchanged.
pub async fn send_history(
    exchange: &RotationExchange,
    rotation: &SavedRotation,
    predecessor: Option<(Signed, Signed)>,
    records: &crate::admission_history_wire::Records,
) -> Result<(), WireError> {
    if crate::admission_history_wire::fits_single_page(records) {
        return exchange
            .write_frame(&encode(&(
                &rotation.signed,
                &rotation.completion,
                records,
                &predecessor,
            ))?)
            .await;
    }
    let history = crate::admission_history_wire::History::paged(
        Hash::from_bytes(rotation.proposal_hash),
        records,
    )
    .map_err(|_| WireError::Rejected)?;
    let frame = PagedHistoryFrame {
        version: 1,
        proposal: rotation.signed.clone(),
        completion: rotation.completion.clone(),
        predecessor,
    };
    exchange.write_frame(&encode(&frame)?).await?;
    wire_io(exchange.deadline, history.send(&exchange.control)).await
}

/// The dialing side names its active generation on a separate stream before
/// either side attempts SCRAM. Only the listener can select staged material.
pub async fn negotiate_generation(
    connection: &(impl AuthenticatedControl + ?Sized),
    active: u64,
) -> Result<u64, WireError> {
    let deadline =
        Instant::now() + crate::connection_budget::remaining(connection.caller_deadline());
    let exchange = if connection.side().is_client() {
        let wire = RotationExchange {
            control: wire_io(deadline, connection.open_control_exchange()).await?,
            deadline,
        };
        wire.write_fixed(&active.to_be_bytes()).await?;
        wire.finish_send().await?;
        return Ok(active);
    } else {
        wire_io(deadline, connection.accept_control_exchange()).await?
    };
    let wire = RotationExchange {
        control: exchange,
        deadline,
    };
    let mut selected = [0; 8];
    wire.read_fixed(&mut selected).await?;
    wire.finish_send().await?;
    Ok(u64::from_be_bytes(selected))
}

pub fn retained_members(
    auth: &crate::management_auth::ManagementAuth,
    root: VerifyingKey,
) -> Vec<[u8; 32]> {
    let mut retained: Vec<_> = auth
        .nodes()
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| *id != root)
        .map(|id| *id.as_bytes())
        .collect();
    retained.sort();
    retained
}

pub(crate) fn keys(values: &[[u8; 32]]) -> Result<Vec<VerifyingKey>, WireError> {
    values
        .iter()
        .map(|bytes| VerifyingKey::from_bytes(bytes).map_err(|_| WireError::Rejected))
        .collect()
}

fn ordered_members(values: &[[u8; 32]]) -> bool {
    !values.is_empty()
        && values.len() <= MAX_MEMBERS
        && values.windows(2).all(|pair| pair[0] < pair[1])
}

pub fn verify_proposal(anchor: NetworkAnchor, signed: &Signed) -> Result<Proposal, WireError> {
    let proposal: Proposal = signed.verify(PROPOSAL_DOMAIN, anchor.root)?;
    if proposal.network != *anchor.root.as_bytes()
        || proposal.genesis != *anchor.genesis.as_bytes()
        || proposal.generation <= proposal.previous_generation
        || proposal.generation > i64::MAX as u64
        || !ordered_members(&proposal.retained)
        || proposal.retained.contains(anchor.root.as_bytes())
        || !proposal.retained.contains(&proposal.initiator)
    {
        return Err(WireError::Rejected);
    }
    keys(&proposal.retained)?;
    Ok(proposal)
}

pub fn verify_ack(signed: &Signed, rotation: &SavedRotation) -> Result<[u8; 32], WireError> {
    // Decode only to identify the signature key; no fact is counted until the
    // actual Ed25519 signature and exact durable proposal binding verify.
    if !signed.statement.starts_with(ACK_DOMAIN) {
        return Err(WireError::Rejected);
    }
    let claimed: Acknowledgement = decode(&signed.statement[ACK_DOMAIN.len()..])?;
    let key = VerifyingKey::from_bytes(&claimed.member).map_err(|_| WireError::Rejected)?;
    let ack: Acknowledgement = signed.verify(ACK_DOMAIN, key)?;
    if ack.proposal != rotation.proposal_hash
        || rotation
            .proposal
            .retained
            .binary_search(&ack.member)
            .is_err()
    {
        return Err(WireError::Rejected);
    }
    Ok(ack.member)
}

/// Validate all receipts against the same live membership snapshot before the
/// caller persists any of them. Only the first receipt speaks for the TLS peer.
pub fn verify_delivery_acks(
    rotation: &SavedRotation,
    peer: VerifyingKey,
    retained: &[[u8; 32]],
    direct: Signed,
    forwarded: Vec<Signed>,
) -> Result<Vec<(VerifyingKey, Signed)>, WireError> {
    if forwarded.len() > MAX_MEMBERS {
        return Err(WireError::Rejected);
    }
    let mut verified = Vec::new();
    let mut seen = std::collections::BTreeMap::new();
    for (index, signed) in std::iter::once(direct).chain(forwarded).enumerate() {
        let member = verify_ack(&signed, rotation)?;
        if (index == 0 && &member != peer.as_bytes()) || !retained.contains(&member) {
            return Err(WireError::Rejected);
        }
        let key = VerifyingKey::from_bytes(&member).map_err(|_| WireError::Rejected)?;
        if let Some(&previous) = seen.get(&member) {
            if verified[previous] != (key, signed) {
                return Err(WireError::Rejected);
            }
        } else {
            seen.insert(member, verified.len());
            verified.push((key, signed));
        }
    }
    Ok(verified)
}

pub fn verify_completion(
    rotation: &SavedRotation,
    root: VerifyingKey,
    signed: &Signed,
) -> Result<Completion, WireError> {
    let completion: Completion = signed.verify(COMMIT_DOMAIN, root)?;
    if completion.proposal != rotation.proposal_hash
        || !ordered_members(&completion.retained)
        || !completion.retained.contains(&rotation.proposal.initiator)
        || !rotation.proposal.covers_retained(&completion.retained)
        || completion.acknowledgements.len() != completion.retained.len()
    {
        return Err(WireError::Rejected);
    }
    let mut acknowledged = completion
        .acknowledgements
        .iter()
        .map(|ack| verify_ack(ack, rotation))
        .collect::<Result<Vec<_>, _>>()?;
    acknowledged.sort();
    if acknowledged != completion.retained {
        return Err(WireError::Rejected);
    }
    Ok(completion)
}

pub fn rotation_deadline(connection: &(impl AuthenticatedControl + ?Sized)) -> Instant {
    let local = Instant::now() + TIMEOUT;
    connection
        .caller_deadline()
        .map_or(local, |deadline| local.min(deadline))
}
pub async fn wire_io<T>(
    deadline: Instant,
    operation: impl Future<Output = std::io::Result<T>>,
) -> Result<T, WireError> {
    if deadline <= Instant::now() {
        return Err(WireError::PathUnavailable);
    }
    timeout(
        deadline.saturating_duration_since(Instant::now()),
        operation,
    )
    .await
    .map_err(|_| WireError::PathUnavailable)?
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::InvalidData => WireError::Rejected,
        _ => WireError::PathUnavailable,
    })
}
pub struct RotationExchange {
    pub control: ControlExchange,
    pub deadline: Instant,
}
impl RotationExchange {
    pub async fn write_fixed(&self, bytes: &[u8]) -> Result<(), WireError> {
        let format = ControlMessageFormat::Fixed {
            length: bytes.len(),
        };
        wire_io(self.deadline, self.control.send_message(format, bytes)).await
    }

    pub async fn read_fixed<const N: usize>(&self, bytes: &mut [u8; N]) -> Result<(), WireError> {
        let format = ControlMessageFormat::Fixed { length: N };
        let message = wire_io(self.deadline, self.control.recv_message(format)).await?;
        bytes.copy_from_slice(&message);
        Ok(())
    }

    pub async fn write_frame(&self, bytes: &[u8]) -> Result<(), WireError> {
        if bytes.len() > MAX_FRAME {
            return Err(WireError::Rejected);
        }
        let format = ControlMessageFormat::LengthPrefixed32 { maximum: MAX_FRAME };
        wire_io(self.deadline, self.control.send_message(format, bytes)).await
    }

    pub async fn read_frame(&self) -> Result<Vec<u8>, WireError> {
        let format = ControlMessageFormat::LengthPrefixed32 { maximum: MAX_FRAME };
        wire_io(self.deadline, self.control.recv_message(format)).await
    }

    pub async fn finish_send(&self) -> Result<(), WireError> {
        wire_io(self.deadline, self.control.finish_send()).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn pending_round(
        root: &SigningKey,
        members: &[SigningKey],
        id: u8,
    ) -> (SavedRotation, CommitConsent) {
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes([3; 32]),
        };
        let mut retained: Vec<_> = members
            .iter()
            .map(|k| *k.verifying_key().as_bytes())
            .collect();
        retained.sort();
        let proposal = Proposal {
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            id: [id; 16],
            initiator: *members[0].verifying_key().as_bytes(),
            previous_generation: 1,
            generation: 2,
            retained,
            fingerprint: [4; 32],
        };
        let signed = Signed::sign(PROPOSAL_DOMAIN, &proposal, root).unwrap();
        let verified = verify_proposal(anchor, &signed).unwrap();
        let rotation = SavedRotation::new(signed, verified, None).unwrap();
        let consent = CommitConsent::new(anchor, rotation.proposal_hash, root.clone()).unwrap();
        (rotation, consent)
    }

    #[test]
    fn reopened_takeover_can_recover_the_first_decision_without_reusing_a_generation() {
        let (anchor, records, root, admin) =
            crate::admission_history_wire::test_fixtures::signed_history();
        let mut auth =
            crate::management_auth::ManagementAuth::replay_records(anchor, &records).unwrap();
        let local = SigningKey::generate();
        let grant = crate::management_auth::fixtures::author(
            &auth,
            &admin,
            crate::management_action::ManagementAction::AddMember(local.verifying_key()),
            None,
            [91; 16],
            None,
        );
        auth.accept(grant.header()).unwrap();
        let retained = retained_members(&auth, anchor.root);
        let staged = crate::admission_proof::AdmissionSecret::generate();
        let stage = |generation| {
            let proposal = Proposal {
                previous_generation: 1,
                generation,
                id: [generation as u8; 16],
                network: *anchor.root.as_bytes(),
                genesis: *anchor.genesis.as_bytes(),
                initiator: *admin.verifying_key().as_bytes(),
                retained: retained.clone(),
                fingerprint: staged.fingerprint(&crate::admission_proof::AdmissionScope::new(
                    *anchor.root.as_bytes(),
                    generation,
                )),
            };
            let signed = Signed::sign(PROPOSAL_DOMAIN, &proposal, &root).unwrap();
            let round = SavedRotation::new(signed.clone(), proposal, None).unwrap();
            let evidence = RoundEvidence {
                proposal: signed,
                local_ack: Some(round.sign_ack(&local).unwrap()),
            };
            (round, evidence)
        };
        let (first, old) = stage(2);
        let (_, new) = stage(3);
        let bytes = serde_json::to_vec(&[old, new]).unwrap();
        let saved: Vec<RoundEvidence> = serde_json::from_slice(&bytes).unwrap();
        let plan =
            Reconciliation::from_staged(anchor, 1, local.verifying_key(), 3, &saved).unwrap();
        let peer = admin.verifying_key();
        let queries = plan.queries(&auth).unwrap();
        assert_eq!(queries[&peer].len(), 2);
        let query = CompletionQuery::new(&queries[&peer]).unwrap();
        let decision = Signed::sign(
            COMMIT_DOMAIN,
            &Completion {
                proposal: first.proposal_hash,
                retained: retained.clone(),
                acknowledgements: vec![
                    first.sign_ack(&local).unwrap(),
                    first.sign_ack(&admin).unwrap(),
                ],
            },
            &root,
        )
        .unwrap();
        let result = plan
            .settle(&auth, peer, &query, first.proposal_hash, decision, &staged)
            .unwrap();
        assert_eq!(result.winner.proposal.generation, 2);
        assert_eq!(result.retire, vec![3]);
        assert_eq!(next_generation(2, result.high_water).unwrap(), 4);
    }

    #[test]
    fn material_targets_only_unstaged_members_and_deduplicates_receipts() {
        let root = SigningKey::generate();
        let members = [
            SigningKey::generate(),
            SigningKey::generate(),
            SigningKey::generate(),
        ];
        let (round, _) = pending_round(&root, &members, 1);
        let [local, peer, missing] = members.each_ref().map(SigningKey::verifying_key);
        let retained = &round.proposal.retained;
        let ack = round.sign_ack(&members[1]).unwrap();
        let receipts =
            verify_delivery_acks(&round, peer, retained, ack.clone(), vec![ack]).unwrap();
        assert_eq!(receipts.len(), 1);
        let progress = round
            .progress(
                retained,
                [*local.as_bytes(), *peer.as_bytes(), *peer.as_bytes()],
            )
            .unwrap();
        let peers = progress
            .material_recipients(&round, local, |_| true, |_| false)
            .unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers.keys().next().unwrap().as_bytes(), missing.as_bytes());
        let (other, _) = pending_round(&root, &members, 2);
        assert!(
            progress
                .material_recipients(&other, local, |_| true, |_| false)
                .is_err()
        );
    }

    #[test]
    fn a_reopened_initiator_needs_fresh_consent_for_the_same_round() {
        use RotationInitiatorConfirmation::*;
        let root = SigningKey::generate();
        let members = [
            SigningKey::generate(),
            SigningKey::generate(),
            SigningKey::generate(),
        ];
        let [local, peer, _] = members.each_ref().map(SigningKey::verifying_key);
        let (round, consent) = pending_round(&root, &members, 1);
        let (wrong_round, _) = pending_round(&root, &members, 2);
        let id = round.proposal.id;
        let generation = round.proposal.previous_generation;
        let retained = &round.proposal.retained;
        assert_eq!(
            round
                .progress(retained, [*local.as_bytes(), *peer.as_bytes()])
                .unwrap()
                .waiting_members()
                .count(),
            1
        );
        assert_eq!(
            round.initiator_confirmation(local, generation, retained, true, Some(&consent)),
            Confirmed(id)
        );

        let offered = decode::<Signed>(&encode(&round.signed).unwrap()).unwrap();
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes(round.proposal.genesis),
        };
        let verified = verify_proposal(anchor, &offered).unwrap();
        let mut round = SavedRotation::new(offered, verified, None).unwrap();
        let receipts = members
            .each_ref()
            .map(|member| round.sign_ack(member).unwrap());
        let progress = round.progress(retained, retained.iter().copied()).unwrap();
        assert_eq!(progress.id, id);
        assert_eq!(progress.stage, RotationStage::Distributing);
        assert_eq!(progress.waiting_members().count(), 0);
        assert_eq!(
            round.initiator_confirmation(local, generation, retained, true, None),
            Required(id)
        );
        assert_eq!(
            wrong_round.initiator_confirmation(local, generation, retained, true, Some(&consent)),
            Required(wrong_round.proposal.id)
        );
        assert_eq!(
            round.initiator_confirmation(peer, generation, retained, true, None),
            NotApplicable
        );
        assert_eq!(
            round.initiator_confirmation(local, generation, retained, false, None),
            Unavailable
        );
        assert_eq!(
            round.initiator_confirmation(local, generation + 1, retained, true, None),
            Unavailable
        );
        let mut expanded = retained.clone();
        expanded.push(*SigningKey::generate().verifying_key().as_bytes());
        expanded.sort();
        assert_eq!(
            round.initiator_confirmation(local, generation, &expanded, true, None),
            Unavailable
        );

        let mut fresh_consent = CommitConsent::new(anchor, round.proposal_hash, root).unwrap();
        assert_eq!(
            round.initiator_confirmation(local, generation, retained, true, Some(&fresh_consent)),
            Confirmed(id)
        );
        let CommitDecision::Ready(signed) = fresh_consent
            .decide(&round, retained.clone(), &receipts)
            .unwrap()
        else {
            panic!("the exact round has consent and all durable receipts");
        };
        assert_eq!(
            round.initiator_confirmation(
                local,
                generation,
                &[*local.as_bytes()],
                true,
                Some(&fresh_consent)
            ),
            Unavailable
        );
        round.completion = Some(signed);
        assert_eq!(
            round.initiator_confirmation(local, generation, retained, true, None),
            NotApplicable
        );
    }

    #[test]
    fn completion_waits_then_retries_only_the_original_decision() {
        let root = SigningKey::from_bytes(&[9; 32]);
        let members = [
            SigningKey::from_bytes(&[10; 32]),
            SigningKey::from_bytes(&[11; 32]),
        ];
        let (mut rotation, mut consent) = pending_round(&root, &members, 1);
        let retained = rotation.proposal.retained.clone();
        let receipts = members.map(|key| rotation.sign_ack(&key).unwrap());
        assert!(matches!(
            consent
                .decide(&rotation, retained.clone(), &receipts[..1])
                .unwrap(),
            CommitDecision::Waiting
        ));
        let CommitDecision::Ready(first) = consent
            .decide(&rotation, retained.clone(), &receipts)
            .unwrap()
        else {
            panic!("complete durable receipts must authorize signing")
        };
        let completion = verify_completion(&rotation, root.verifying_key(), &first).unwrap();
        assert_eq!(completion.retained, retained);
        assert!(completion.acknowledgements == receipts.as_slice());

        // The adapter did not persist the decision. A smaller live set would
        // yield another valid completion; this consent must never sign it.
        assert!(matches!(
            consent
                .decide(&rotation, vec![rotation.proposal.initiator], &receipts)
                .unwrap(),
            CommitDecision::RetainedChanged
        ));
        // Reversing valid receipts would change the bytes if signed again.
        let CommitDecision::Ready(retry) = consent
            .decide(&rotation, retained.clone(), receipts.iter().rev())
            .unwrap()
        else {
            panic!("the same live set may resubmit")
        };
        assert!(first == retry);
        rotation.completion = Some(retry);
        let progress = rotation
            .completed_progress(root.verifying_key())
            .unwrap()
            .unwrap();
        assert_eq!(progress.retained, progress.acknowledged);
        assert_eq!(
            progress
                .material_recipients(&rotation, progress.initiator, |_| true, |_| false)
                .unwrap()
                .len(),
            1
        );
        assert!(!consent.matches(&rotation));
        assert!(consent.decide(&rotation, retained, &receipts).is_err());
    }

    #[test]
    fn only_distinct_receipts_for_the_confirmed_round_cover_live_members() {
        let root = SigningKey::from_bytes(&[9; 32]);
        let members = [
            SigningKey::from_bytes(&[10; 32]),
            SigningKey::from_bytes(&[11; 32]),
        ];
        let (rotation, mut consent) = pending_round(&root, &members, 1);
        let (other, _) = pending_round(&root, &members, 2);
        let retained = rotation.proposal.retained.clone();
        let first = rotation.sign_ack(&members[0]).unwrap();
        let old = other.sign_ack(&members[1]).unwrap();
        assert!(consent.decide(&other, retained.clone(), [&old]).is_err());
        assert!(
            consent
                .decide(&rotation, retained.clone(), [&first, &old])
                .is_err()
        );
        assert!(
            consent
                .decide(&rotation, retained.clone(), [&first, &first])
                .is_err()
        );
        assert!(
            consent
                .decide(
                    &rotation,
                    vec![*members[1].verifying_key().as_bytes()],
                    [&first]
                )
                .is_err()
        );
        let mut expanded = retained;
        expanded.push(*SigningKey::from_bytes(&[12; 32]).verifying_key().as_bytes());
        expanded.sort();
        assert!(matches!(
            consent.decide(&rotation, expanded, [&first]).unwrap(),
            CommitDecision::RetainedChanged
        ));

        // Removal before signing stops requiring that member's durable receipt.
        let live = vec![rotation.proposal.initiator];
        let removed = rotation.sign_ack(&members[1]).unwrap();
        let CommitDecision::Ready(signed) = consent
            .decide(&rotation, live.clone(), [&first, &removed])
            .unwrap()
        else {
            panic!("all current members acknowledged")
        };
        let completion = verify_completion(&rotation, root.verifying_key(), &signed).unwrap();
        assert_eq!(completion.retained, live);
        assert!(completion.acknowledgements == [first]);
    }

    #[test]
    fn replacement_requires_a_lookup_for_this_exact_round_and_each_candidate() {
        let root = SigningKey::generate();
        let members = [
            SigningKey::generate(),
            SigningKey::generate(),
            SigningKey::generate(),
        ];
        let [initiator, local, witness] = members.each_ref().map(SigningKey::verifying_key);
        let retained = [local, witness, initiator];
        let (round, _) = pending_round(&root, &members, 1);
        let (other, _) = pending_round(&root, &members, 2);
        let mut search = TakeoverSearch::new(&round, local, &retained);
        assert_eq!(search.peers(), &[initiator, witness]);
        assert!(!search.record(initiator, ProbeOutcome::Unreachable));
        assert!(search.check_replacement(&round, local, &retained).is_err());
        assert!(!search.record(witness, ProbeOutcome::Miss));
        assert!(search.check_replacement(&round, local, &retained).is_ok());
        assert!(search.check_replacement(&other, local, &retained).is_err());

        let mut hit = TakeoverSearch::new(&round, local, &retained);
        hit.record(initiator, ProbeOutcome::Miss);
        assert!(hit.record(witness, ProbeOutcome::Adopted));
        assert!(hit.check_replacement(&round, local, &retained).is_err());
    }

    #[test]
    fn profile_three_only_answers_with_a_matching_signed_completion() {
        let root = SigningKey::generate();
        let members = [SigningKey::generate(), SigningKey::generate()];
        let requester = members[1].verifying_key();
        let (mut round, mut consent) = pending_round(&root, &members, 1);
        let proposals = [[0; 32], round.proposal_hash];
        let query = CompletionQuery::new(&proposals).unwrap();
        assert_eq!(query.header(), [3, 2]);
        assert!(CompletionQuery::new(&[]).is_err());
        assert!(CompletionQuery::count(8).is_ok());
        assert!(CompletionQuery::count(9).is_err());
        assert!(!CompletionQuery::available(0).unwrap());
        assert!(CompletionQuery::available(1).unwrap());
        assert!(CompletionQuery::available(2).is_err());
        assert!(query.check_binding([99; 32]).is_err());
        let (pending, _) = pending_round(&root, &members, 1);
        assert!(
            query
                .answer(Some(pending), root.verifying_key(), requester)
                .unwrap()
                .is_none()
        );

        let receipts = members
            .each_ref()
            .map(|member| round.sign_ack(member).unwrap());
        let CommitDecision::Ready(signed) = consent
            .decide(&round, round.proposal.retained.clone(), &receipts)
            .unwrap()
        else {
            panic!("both members acknowledged");
        };
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::from_bytes([3; 32]),
        };
        let mut offer = RotationHistory {
            proposal: round.signed.clone(),
            completion: None,
            inline: Some(vec![]),
            predecessor: None,
        };
        assert!(offer.check_query_hit(anchor, round.proposal_hash).is_err());
        offer.completion = Some(signed.clone());
        assert!(offer.check_query_hit(anchor, round.proposal_hash).is_ok());
        assert!(offer.check_query_hit(anchor, [0; 32]).is_err());
        offer.completion.as_mut().unwrap().signature[0] ^= 1;
        assert!(offer.check_query_hit(anchor, round.proposal_hash).is_err());
        round.completion = Some(signed.clone());
        let answer = query
            .answer(Some(round), anchor.root, requester)
            .unwrap()
            .unwrap();
        assert!(answer.completion == Some(signed));
    }

    #[test]
    fn rotation_decoding_remains_canonical() {
        let value = BTreeMap::from([(1u8, 0u8), (2, 0)]);
        let canonical = encode(&value).unwrap();
        assert_eq!(decode::<BTreeMap<u8, u8>>(&canonical).unwrap(), value);
        // The same map with its keys in reverse order is valid but non-canonical CBOR.
        assert!(decode::<BTreeMap<u8, u8>>(&[0xa2, 0x02, 0x00, 0x01, 0x00]).is_err());
    }
}
