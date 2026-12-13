//! Logical admission ledgers and retained Native rotation metadata for complete
//! cross-runtime backups. Private code tokens/materials have no Debug output.
use std::collections::{BTreeMap, BTreeSet};
use std::io;

use miocube_types::{
    DigestId,
    host_ipc::{LocalApiErrorCode, NodeRunId, PrecodePage, PrecodeQuery, PrecodeSummary},
};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

use crate::{encrypted_envelope, management_auth::NetworkAnchor};

const PURPOSE: &str = "miocube.control_backup.v2";
const MAX_PLAINTEXT_LEN: usize = 80 * 1024 * 1024;

/// A separate encrypted control archive, distinct from a complete NodeBackup.
pub struct ControlBackup {
    pub admission: AdmissionLedger,
    pub rotation: NativeRotationState,
}

#[derive(Serialize, Deserialize)]
struct ControlBackupPayload<A, R> {
    network: NetworkAnchor,
    admission: A,
    rotation: R,
}

impl ControlBackup {
    pub fn export_encrypted(&self, network: NetworkAnchor, passphrase: &str) -> io::Result<String> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        self.admission.verify_network(network)?;
        self.rotation.verify_cryptographic(network)?;
        encrypted_envelope::seal_json(
            PURPOSE,
            passphrase,
            &ControlBackupPayload {
                network,
                admission: &self.admission,
                rotation: &self.rotation,
            },
            MAX_PLAINTEXT_LEN,
        )
    }

    pub fn import_encrypted(
        text: &str,
        network: NetworkAnchor,
        passphrase: &str,
    ) -> io::Result<Self> {
        let payload = encrypted_envelope::open(PURPOSE, passphrase, text, MAX_PLAINTEXT_LEN)?;
        let ControlBackupPayload {
            network: saved_network,
            admission,
            rotation,
        }: ControlBackupPayload<AdmissionLedger, NativeRotationState> =
            serde_json::from_slice(&payload)?;
        if saved_network != network {
            return Err(invalid());
        }
        admission.verify_network(network)?;
        rotation.verify_cryptographic(network)?;
        Ok(Self {
            admission,
            rotation,
        })
    }
}

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct SavedCode {
    pub token: [u8; 32],
    #[zeroize(skip)]
    pub origin: Hash,
    #[zeroize(skip)]
    pub expires: u64,
    #[zeroize(skip)]
    pub limit: Option<u64>,
    #[zeroize(skip)]
    pub used: u64,
    #[zeroize(skip)]
    pub revoked: bool,
    #[serde(default)]
    #[zeroize(skip)]
    pub stopped: bool,
}
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct SavedApproval {
    #[zeroize(skip)]
    pub applicant: VerifyingKey,
    #[zeroize(skip)]
    pub request: [u8; 16],
    #[zeroize(skip)]
    pub authorization: Option<Hash>,
    pub code: Option<[u8; 32]>,
    #[zeroize(skip)]
    pub complete: bool,
    #[serde(default)]
    #[zeroize(skip)]
    pub rejected: bool,
    #[serde(default)]
    #[zeroize(skip)]
    pub delivery_phase: Option<u8>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct MaterialGeneration {
    pub request: [u8; 16],
    pub generation: u64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    pub contact: iroh_base::EndpointId,
    pub request: [u8; 16],
}

/// Bind the cursor to the precise visible inventory (including notes), not
/// the admission retention window. Never include a bearer token in this view.
pub fn precode_page(
    query: PrecodeQuery,
    run: NodeRunId,
    rows: &[PrecodeSummary],
) -> Result<PrecodePage, LocalApiErrorCode> {
    let mut revision = blake3::Hasher::new_derive_key("miocube precode inventory v1");
    serde_json::to_writer(&mut revision, rows).map_err(|_| LocalApiErrorCode::Internal)?;
    query.page(
        run,
        DigestId::from_bytes(*revision.finalize().as_bytes()),
        rows,
    )
}

/// Independent oldest-first budgets for codes, deliveries and completion evidence.
pub const ADMISSION_RETENTION: usize = 1024;

/// Provider-side evidence only. Never a source of approvals or redemptions.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct CompletionReceipt {
    pub applicant: VerifyingKey,
    pub request: [u8; 16],
    pub authorization: Hash,
}

impl CompletionReceipt {
    pub fn retain(self, receipts: &mut Vec<Self>) {
        // A retry must not refresh the original completion's position.
        if !receipts.contains(&self) {
            if receipts.len() == ADMISSION_RETENTION {
                receipts.remove(0);
            }
            receipts.push(self);
        }
    }
}

/// Both stores supply insertion-ordered rows. A code and its redemptions
/// leave together, and only after the last in-flight delivery has finished.
#[derive(Default)]
pub struct AdmissionEvictions {
    pub codes: BTreeSet<usize>,
    pub deliveries: BTreeSet<usize>,
}

fn admission_evictions<K: Copy + Ord>(
    codes: &[(K, bool)],
    deliveries: &[(Option<K>, bool)],
) -> AdmissionEvictions {
    let mut evict = AdmissionEvictions::default();
    let mut terminal = BTreeMap::new();
    for (index, &(key, retired)) in codes.iter().enumerate() {
        if retired {
            terminal.insert(key, (index, Vec::new()));
        }
    }
    for (index, &(token, finished)) in deliveries.iter().enumerate() {
        if let Some(key) = token {
            if !finished {
                terminal.remove(&key);
            } else if let Some((_, group)) = terminal.get_mut(&key) {
                group.push(index);
            }
        }
    }
    // Code pressure follows issue order; delivery pressure follows request order.
    for &(key, _) in codes {
        if codes.len() - evict.codes.len() <= ADMISSION_RETENTION {
            break;
        }
        if let Some((index, group)) = terminal.remove(&key) {
            evict.codes.insert(index);
            evict.deliveries.extend(group);
        }
    }
    for (index, &(token, finished)) in deliveries.iter().enumerate() {
        if deliveries.len() - evict.deliveries.len() <= ADMISSION_RETENTION {
            break;
        }
        if let Some(key) = token {
            if let Some((code, group)) = terminal.remove(&key) {
                evict.codes.insert(code);
                evict.deliveries.extend(group);
            }
        } else if finished {
            evict.deliveries.insert(index);
        }
    }
    evict
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("no admission slot is available")]
pub struct AdmissionFull;

/// Call on the private post-write ledger (including the new unfinished row).
/// Reject the whole transaction on failure. Active codes are never discarded
/// to make room; issuance and delivery have independent budgets.
pub fn admission_commit<K: Copy + Ord>(
    codes: &[(K, bool)],
    deliveries: &[(Option<K>, bool)],
) -> Result<AdmissionEvictions, AdmissionFull> {
    let plan = admission_evictions(codes, deliveries);
    if codes.len() - plan.codes.len() > ADMISSION_RETENTION
        || deliveries.len() - plan.deliveries.len() > ADMISSION_RETENTION
    {
        return Err(AdmissionFull);
    }
    Ok(plan)
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AdmissionLedger {
    pub pending_receipts: Vec<PendingAdmissionReceipt>,
    pub codes: Vec<SavedCode>,
    pub approvals: Vec<SavedApproval>,
    pub completion_receipts: Vec<CompletionReceipt>,
    pub material_generations: Vec<MaterialGeneration>,
    pub own_request: Option<JoinRequest>,
}
impl AdmissionLedger {
    pub fn verify_results(
        codes: &[SavedCode],
        approvals: &[SavedApproval],
        receipts: &[CompletionReceipt],
    ) -> io::Result<()> {
        if codes.len() > ADMISSION_RETENTION
            || approvals.len() > ADMISSION_RETENTION
            || receipts.len() > ADMISSION_RETENTION
            || receipts.iter().collect::<BTreeSet<_>>().len() != receipts.len()
        {
            return Err(invalid());
        }
        let mut uses = BTreeMap::new();
        for code in codes {
            if uses.insert(&code.token, code.used).is_some()
                || code.expires > i64::MAX as u64
                || code
                    .limit
                    .is_some_and(|limit| limit == 0 || limit > i64::MAX as u64 || code.used > limit)
            {
                return Err(invalid());
            }
        }
        let mut requests = BTreeSet::new();
        for approval in approvals {
            if !requests.insert((approval.applicant, approval.request))
                || (approval.complete || approval.code.is_some())
                    && approval.authorization.is_none()
                || approval.rejected && approval.authorization.is_some()
                || approval.delivery_phase.is_none_or(|phase| {
                    phase > 3
                        || (phase == 0) != approval.authorization.is_none()
                        || (phase == 3) != approval.complete
                })
            {
                return Err(invalid());
            }
            if let Some(token) = approval.code.as_ref() {
                let remaining = uses.get_mut(&token).ok_or_else(invalid)?;
                *remaining = remaining.checked_sub(1).ok_or_else(invalid)?;
            }
        }
        if uses.values().any(|remaining| *remaining != 0) {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn register_receipt(
        &mut self,
        receipt: crate::admission_progress::AdmissionReceipt,
        contact: iroh::EndpointAddr,
    ) -> io::Result<()> {
        let bytes = receipt.encode();
        if let Some(old) = self
            .pending_receipts
            .iter_mut()
            .find(|row| row.receipt == bytes)
        {
            if old.contact.id != contact.id {
                return Err(invalid());
            }
            old.contact = contact;
        } else {
            if self.pending_receipts.len() >= 4096 {
                return Err(invalid());
            }
            self.pending_receipts.push(PendingAdmissionReceipt {
                receipt: bytes.to_vec(),
                contact,
            });
        }
        Ok(())
    }

    /// Only after DONE, authenticated STOP, or local loss of eligibility.
    pub fn settle_receipt(&mut self, receipt: crate::admission_progress::AdmissionReceipt) {
        self.pending_receipts
            .retain(|row| row.receipt != receipt.encode());
    }

    fn verify_network(&self, network: NetworkAnchor) -> io::Result<()> {
        self.verify_shape()?;
        for entry in &self.pending_receipts {
            if entry.decode()?.genesis != network.genesis {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn verify_shape(&self) -> io::Result<()> {
        let mut receipts = BTreeSet::new();
        if self.pending_receipts.len() > 4096
            || self
                .pending_receipts
                .iter()
                .any(|entry| entry.receipt.len() != 80 || !receipts.insert(&entry.receipt))
        {
            return Err(invalid());
        }
        Self::verify_results(&self.codes, &self.approvals, &self.completion_receipts)?;
        if self.material_generations.len() > 4096 {
            return Err(invalid());
        }
        let mut generations = BTreeSet::new();
        for row in &self.material_generations {
            if row.generation > i64::MAX as u64 || !generations.insert(row.request) {
                return Err(invalid());
            }
        }
        Ok(())
    }
    pub fn stop_restored_codes(&mut self) {
        for code in &mut self.codes {
            code.stopped = true;
        }
    }
    pub fn verify_history(
        &self,
        owner: VerifyingKey,
        auth: &crate::management_auth::ManagementAuth,
    ) -> io::Result<()> {
        self.verify_network(auth.anchor())?;
        for code in &self.codes {
            if auth.authorization_origin_at(owner, &[code.origin], true) != Some(code.origin) {
                return Err(invalid());
            }
        }
        // Verify historical origin, not current eligibility: a later removal
        // must still allow backup, but must prevent a fresh DONE.
        let grants = self
            .approvals
            .iter()
            .filter_map(|a| a.authorization.map(|id| (a.applicant, id)))
            .chain(
                self.completion_receipts
                    .iter()
                    .map(|r| (r.applicant, r.authorization)),
            )
            .collect::<BTreeSet<_>>();
        for (applicant, id) in grants {
            if auth.authorization_origin_at(applicant, &[id], false) != Some(id) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RetainedRotation {
    pub generation: u64,
    pub proposal: Vec<u8>,
    pub completion: Vec<u8>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct RetainedRotationAck {
    pub rotation: [u8; 16],
    pub member: [u8; 32],
    pub acknowledgement: Vec<u8>,
}
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct RetainedRotationMaterial {
    #[zeroize(skip)]
    pub generation: u64,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingAdmissionReceipt {
    pub receipt: Vec<u8>,
    #[serde(with = "crate::client_invitation::contact_addr")]
    pub contact: iroh::EndpointAddr,
}
impl PendingAdmissionReceipt {
    pub fn decode(&self) -> io::Result<crate::admission_progress::AdmissionReceipt> {
        Ok(crate::admission_progress::AdmissionReceipt::decode(
            self.receipt.as_slice().try_into().map_err(|_| invalid())?,
        ))
    }

    pub fn eligible(
        &self,
        owner: VerifyingKey,
        auth: &crate::management_auth::ManagementAuth,
    ) -> io::Result<bool> {
        let receipt = self.decode()?;
        let provider =
            VerifyingKey::from_bytes(self.contact.id.as_bytes()).map_err(|_| invalid())?;
        Ok(receipt.genesis == auth.anchor().genesis
            && auth.is_daily_administrator(provider)
            && auth.membership_authorization_valid(receipt.authorization, owner))
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct NativeRotationState {
    /// Highest generation allocated, including discarded takeover rounds.
    pub high_water: u64,
    pub rotations: Vec<RetainedRotation>,
    pub acknowledgements: Vec<RetainedRotationAck>,
    pub materials: Vec<RetainedRotationMaterial>,
}
impl NativeRotationState {
    pub fn verify_shape(&self) -> io::Result<()> {
        if self.high_water > i64::MAX as u64
            || self.rotations.len() > 4096
            || self.acknowledgements.len() > 4096
            || self.materials.len() > 4096
        {
            return Err(invalid());
        }
        let mut generations = std::collections::BTreeSet::new();
        for rotation in &self.rotations {
            if rotation.generation == 0
                || rotation.generation > self.high_water
                || !generations.insert(rotation.generation)
                || rotation.proposal.is_empty()
                || rotation.proposal.len() > 1024 * 1024
                || rotation.completion.is_empty()
                || rotation.completion.len() > 1024 * 1024
            {
                return Err(invalid());
            }
        }
        let mut acknowledgements = std::collections::BTreeSet::new();
        for ack in &self.acknowledgements {
            if !acknowledgements.insert((ack.rotation, ack.member))
                || ack.acknowledgement.is_empty()
                || ack.acknowledgement.len() > 1024 * 1024
            {
                return Err(invalid());
            }
        }
        let mut materials = std::collections::BTreeSet::new();
        for material in &self.materials {
            if material.generation > i64::MAX as u64
                || !generations.contains(&material.generation)
                || !materials.insert(material.generation)
                || material.bytes.is_empty()
                || material.bytes.len() > 1024 * 1024
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// Cryptographically verify every retained rotation proposal, completion,
    /// acknowledgement and staged material fingerprint before any portable import touches local storage.
    pub fn verify_cryptographic(
        &self,
        anchor: crate::management_auth::NetworkAnchor,
    ) -> io::Result<()> {
        use crate::admission_proof::{AdmissionScope, AdmissionSecret};
        use crate::admission_rotation_wire::{
            SavedRotation, Signed, decode, verify_ack, verify_completion, verify_proposal,
        };

        self.verify_shape()?;
        let mut by_id = std::collections::BTreeMap::new();
        let mut by_generation = std::collections::BTreeMap::new();
        for rotation in &self.rotations {
            let signed_proposal: Signed = decode(&rotation.proposal).map_err(|_| invalid())?;
            let proposal = verify_proposal(anchor, &signed_proposal).map_err(|_| invalid())?;
            if proposal.generation != rotation.generation {
                return Err(invalid());
            }
            let signed_completion: Signed = decode(&rotation.completion).map_err(|_| invalid())?;
            let saved =
                SavedRotation::new(signed_proposal, proposal, Some(signed_completion.clone()))
                    .map_err(|_| invalid())?;
            verify_completion(&saved, anchor.root, &signed_completion).map_err(|_| invalid())?;
            let proposal_id = saved.proposal.id;
            let generation = saved.proposal.generation;
            if by_id.insert(proposal_id, generation).is_some() {
                return Err(invalid());
            }
            by_generation.insert(generation, saved);
        }
        for ack in &self.acknowledgements {
            let Some(generation) = by_id.get(&ack.rotation) else {
                return Err(invalid());
            };
            let saved = by_generation.get(generation).ok_or_else(invalid)?;
            let signed_ack: Signed = decode(&ack.acknowledgement).map_err(|_| invalid())?;
            let member = verify_ack(&signed_ack, saved).map_err(|_| invalid())?;
            if member != ack.member {
                return Err(invalid());
            }
        }
        for material in &self.materials {
            let bytes: &[u8; 32] = material
                .bytes
                .as_slice()
                .try_into()
                .map_err(|_| invalid())?;
            let Some(saved) = by_generation.get(&material.generation) else {
                return Err(invalid());
            };
            let scope = AdmissionScope::new(saved.proposal.network, saved.proposal.generation);
            let secret = AdmissionSecret::from_saved(*bytes);
            if secret.fingerprint(&scope) != saved.proposal.fingerprint {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "inconsistent portable node control ledger",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission_progress::AdmissionReceipt,
        admission_proof::{AdmissionScope, AdmissionSecret},
        admission_rotation_wire::{
            ACK_DOMAIN, Acknowledgement, COMMIT_DOMAIN, Completion, PROPOSAL_DOMAIN, Proposal,
            SavedRotation, Signed, encode,
        },
        management_auth::NetworkAnchor,
    };
    use p2panda_core::SigningKey;

    #[test]
    fn completion_window_is_independent_ordered_and_deduplicated() {
        let applicant = SigningKey::generate().verifying_key();
        let receipt = |n: u128| CompletionReceipt {
            applicant,
            request: n.to_be_bytes(),
            authorization: Hash::digest(b"grant"),
        };
        let mut ledger = AdmissionLedger::default();
        for n in 0..1024 {
            receipt(n).retain(&mut ledger.completion_receipts);
        }
        receipt(0).retain(&mut ledger.completion_receipts);
        receipt(1024).retain(&mut ledger.completion_receipts);
        ledger.verify_shape().unwrap();
        assert!(ledger.approvals.is_empty() && ledger.codes.is_empty());
        assert!(
            ledger
                .completion_receipts
                .iter()
                .copied()
                .eq((1..=1024).map(receipt))
        );
        ledger.completion_receipts.push(receipt(1025));
        assert!(ledger.verify_shape().is_err());
        ledger.completion_receipts.pop();
        ledger.completion_receipts[0] = receipt(2);
        assert!(ledger.verify_shape().is_err());
    }

    #[test]
    fn inventory_keeps_all_rows_and_rejects_a_changed_continuation() {
        use miocube_types::{NodeId, host_ipc::PrecodeState};
        let run = NodeRunId([1; 16]);
        let mut rows = (0..16_384u64)
            .map(|id| PrecodeSummary {
                id: DigestId::from_bytes(*Hash::digest(id.to_be_bytes()).as_bytes()),
                redeemer: NodeId::from_bytes([7; 32]),
                note: Some("\\".repeat(256)),
                expires_at_unix_ms: 10,
                max_uses: None,
                saved_uses: Some(0),
                count_trusted: true,
                state: PrecodeState::Active,
            })
            .collect::<Vec<_>>();
        let query = PrecodeQuery {
            run_id: run,
            cursor: None,
        };
        let page = precode_page(query, run, &rows).unwrap();
        let next = page.next_query().unwrap();
        assert_eq!(next.cursor.unwrap().offset, page.entries.len());
        rows.last_mut().unwrap().note = None;
        assert!(matches!(
            precode_page(next, run, &rows),
            Err(LocalApiErrorCode::Conflict)
        ));
    }

    #[test]
    fn pressure_skips_active_entries_and_retires_only_whole_redemption_groups() {
        let mut codes = (0..=1024).map(|id| (id, false)).collect::<Vec<_>>();
        let mut deliveries = vec![(None, false); 1025];
        assert!(admission_commit(&codes, &deliveries).is_err());
        let mut staged = vec![(None, false); ADMISSION_RETENTION];
        staged.push((Some(0), false));
        assert!(admission_commit(&codes[..1], &staged).is_err());
        staged[1].1 = true;
        let accepted = admission_commit(&codes[..1], &staged).unwrap();
        assert_eq!(accepted.deliveries, BTreeSet::from([1]));

        codes[0].1 = true;
        deliveries[0] = (Some(0), true);
        deliveries[1] = (Some(0), false);
        codes[2].1 = true;
        codes[3].1 = true;
        deliveries[2] = (Some(1), true); // active code: still needed for quota
        deliveries[3] = (Some(2), true);
        deliveries[4] = (Some(2), true);
        deliveries[5] = (None, true);
        let plan = admission_evictions(&codes, &deliveries);
        assert_eq!(plan.codes, BTreeSet::from([2]));
        assert_eq!(plan.deliveries, BTreeSet::from([3, 4]));

        let manual = admission_evictions(&codes[..2], &[(None::<i32>, true); 1025]);
        assert_eq!(manual.deliveries, BTreeSet::from([0]));
    }

    #[test]
    fn control_archive_is_encrypted_and_bound_to_its_network_and_purpose() {
        let (network, rotation) = sample_rotation_state();
        let archive = ControlBackup {
            admission: sample_receipts(network),
            rotation,
        };
        let passphrase = "test control passphrase";
        assert!(archive.export_encrypted(network, "").is_err());
        let envelope = archive.export_encrypted(network, passphrase).unwrap();
        let restored = ControlBackup::import_encrypted(&envelope, network, passphrase).unwrap();
        assert!(restored.admission.codes.is_empty());
        assert!(restored.admission.pending_receipts == archive.admission.pending_receipts);
        let pending = &restored.admission.pending_receipts[0];
        assert_eq!(
            serde_json::to_value(pending).unwrap()["contact"],
            serde_json::json!({
                "node": hex::encode(pending.contact.id.as_bytes()),
                "relays": [], "ips": ["192.0.2.1:443"], "custom": []
            })
        );
        let other_network = NetworkAnchor {
            genesis: Hash::digest(b"other Create"),
            ..network
        };
        assert!(ControlBackup::import_encrypted(&envelope, other_network, passphrase).is_err());
        assert!(crate::node_backup::NodeBackup::import_encrypted(&envelope, passphrase).is_err());
    }

    fn sample_rotation_state() -> (NetworkAnchor, NativeRotationState) {
        let root = SigningKey::generate();
        let member = SigningKey::generate();
        let genesis = Hash::digest(b"node-control-backup-genesis");
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis,
        };
        let secret = AdmissionSecret::generate();
        let scope = AdmissionScope::new(*anchor.root.as_bytes(), 1);
        let proposal = Proposal {
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            id: [9u8; 16],
            initiator: *member.verifying_key().as_bytes(),
            previous_generation: 0,
            generation: 1,
            retained: vec![*member.verifying_key().as_bytes()],
            fingerprint: secret.fingerprint(&scope),
        };
        let signed_proposal = Signed::sign(PROPOSAL_DOMAIN, &proposal, &root).unwrap();
        let saved = SavedRotation::new(signed_proposal.clone(), proposal.clone(), None).unwrap();
        let ack = Acknowledgement {
            proposal: saved.proposal_hash,
            member: *member.verifying_key().as_bytes(),
        };
        let signed_ack = Signed::sign(ACK_DOMAIN, &ack, &member).unwrap();
        let completion = Completion {
            proposal: saved.proposal_hash,
            retained: proposal.retained.clone(),
            acknowledgements: vec![signed_ack.clone()],
        };
        let signed_completion = Signed::sign(COMMIT_DOMAIN, &completion, &root).unwrap();
        let state = NativeRotationState {
            high_water: 2,
            rotations: vec![RetainedRotation {
                generation: 1,
                proposal: encode(&signed_proposal).unwrap(),
                completion: encode(&signed_completion).unwrap(),
            }],
            acknowledgements: vec![RetainedRotationAck {
                rotation: proposal.id,
                member: *member.verifying_key().as_bytes(),
                acknowledgement: encode(&signed_ack).unwrap(),
            }],
            materials: vec![RetainedRotationMaterial {
                generation: 1,
                bytes: secret.saved_bytes().to_vec(),
            }],
        };
        (anchor, state)
    }

    fn sample_receipts(anchor: NetworkAnchor) -> AdmissionLedger {
        let receipt = AdmissionReceipt {
            genesis: anchor.genesis,
            request_id: [3u8; 16],
            authorization: Hash::digest(b"grant"),
        };
        let contact = iroh::EndpointAddr::new(iroh_base::SecretKey::generate().public())
            .with_ip_addr("192.0.2.1:443".parse().unwrap());
        let mut ledger = AdmissionLedger::default();
        ledger.register_receipt(receipt, contact.clone()).unwrap();
        ledger.register_receipt(receipt, contact).unwrap();
        assert_eq!(ledger.pending_receipts.len(), 1);
        ledger
    }

    fn tamper_signature(raw: &[u8]) -> Vec<u8> {
        let mut signed: Signed = crate::admission_rotation_wire::decode(raw).unwrap();
        signed.signature[0] ^= 0xff;
        encode(&signed).unwrap()
    }

    #[test]
    fn native_rotation_verify_cryptographic_rejects_tampered_proposal_and_completion() {
        let (anchor, state) = sample_rotation_state();
        assert!(state.verify_cryptographic(anchor).is_ok());

        let mut bad_proposal = state.clone();
        bad_proposal.rotations[0].proposal = tamper_signature(&bad_proposal.rotations[0].proposal);
        assert!(bad_proposal.verify_cryptographic(anchor).is_err());

        let mut bad_completion = state.clone();
        bad_completion.rotations[0].completion =
            tamper_signature(&bad_completion.rotations[0].completion);
        assert!(bad_completion.verify_cryptographic(anchor).is_err());

        let mut bad_ack = state.clone();
        bad_ack.acknowledgements[0].acknowledgement =
            tamper_signature(&bad_ack.acknowledgements[0].acknowledgement);
        assert!(bad_ack.verify_cryptographic(anchor).is_err());

        let mut bad_material = state.clone();
        bad_material.materials[0].bytes[0] ^= 0xff;
        assert!(bad_material.verify_cryptographic(anchor).is_err());

        let mut bad_receipt = sample_receipts(anchor);
        bad_receipt.pending_receipts[0].receipt[0] ^= 0xff;
        assert!(bad_receipt.verify_network(anchor).is_err());
    }

    #[test]
    fn native_rotation_verify_rejects_orphan_material() {
        let (anchor, state) = sample_rotation_state();
        let mut extra_orphan = state.clone();
        extra_orphan.materials.push(RetainedRotationMaterial {
            generation: 2,
            bytes: AdmissionSecret::generate().saved_bytes().to_vec(),
        });
        assert!(extra_orphan.verify_shape().is_err());
        assert!(extra_orphan.verify_cryptographic(anchor).is_err());

        let only_orphan = NativeRotationState {
            high_water: 1,
            rotations: Vec::new(),
            acknowledgements: Vec::new(),
            materials: vec![RetainedRotationMaterial {
                generation: 1,
                bytes: AdmissionSecret::generate().saved_bytes().to_vec(),
            }],
        };
        assert!(only_orphan.verify_shape().is_err());
        assert!(only_orphan.verify_cryptographic(anchor).is_err());
    }

    #[test]
    fn rotation_fence_is_required_even_without_retained_decisions() {
        let empty = NativeRotationState::default();
        let mut payload = serde_json::to_value(&empty).unwrap();
        let decoded: NativeRotationState = serde_json::from_value(payload.clone()).unwrap();
        decoded.verify_shape().unwrap();
        assert_eq!(decoded.high_water, 0);
        payload.as_object_mut().unwrap().remove("high_water");
        assert!(serde_json::from_value::<NativeRotationState>(payload).is_err());

        let (anchor, mut state) = sample_rotation_state();
        state.high_water = 0;
        assert!(state.verify_cryptographic(anchor).is_err());
        state.high_water = i64::MAX as u64;
        state.verify_cryptographic(anchor).unwrap();
        state.high_water += 1;
        assert!(state.verify_shape().is_err());
    }
}
