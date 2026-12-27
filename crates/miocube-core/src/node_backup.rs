//! Portable complete-node material and explicit replacement receipts.
//!
//! The backup is secret-bearing: only explicit export/import adapters serialize
//! it. Ordinary status and diagnostics use the separate public package/receipt.
use std::io;

use p2panda_core::{Hash, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{
    client_invitation::{ClientInvitation, validate_relays},
    credential_custody::CustodyJournal,
    device_name::DeviceNaming,
    device_operation::PortableHistory,
    encrypted_envelope,
    management_auth::NetworkAnchor,
    service_policy::GuestInvitation,
    service_protocol::{ManagementRecords, ServiceBundle},
};

const PURPOSE: &str = "miocube.node_backup.v2";
const MAX_PLAINTEXT_LEN: usize = 80 * 1024 * 1024;
/// Bound native and browser input before parsing the encrypted JSON.
pub const MAX_NODE_BACKUP_FILE_LEN: usize =
    match encrypted_envelope::max_encoded_len(MAX_PLAINTEXT_LEN) {
        Some(len) => len,
        None => panic!("backup length bound overflows usize"),
    };

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplacementPackage {
    pub version: u8,
    pub id: Hash,
    pub identity: VerifyingKey,
    pub network: NetworkAnchor,
}
impl ReplacementPackage {
    pub fn new(identity: VerifyingKey, network: NetworkAnchor) -> Self {
        Self {
            version: 1,
            id: Hash::digest(rand::random::<[u8; 32]>()),
            identity,
            network,
        }
    }
    pub fn verify(&self) -> io::Result<()> {
        if self.version != 1 || self.identity == self.network.root {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRuntime {
    #[default]
    Native,
    Browser,
}

/// All effective relay grants, not an invitation hint. Platform-only grants
/// and purpose-specific denials remain in the corresponding configuration.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableContact {
    pub relays: Vec<String>,
}

impl PortableContact {
    pub fn validate(&self) -> io::Result<()> {
        validate_relays(&self.relays)
    }

    pub fn for_target(&self, max_relays: usize) -> io::Result<&[String]> {
        self.validate()?;
        if self.relays.len() > max_relays {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "target relay capacity exceeded",
            ));
        }
        Ok(&self.relays)
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableTransport {
    pub business_channel: crate::forwarding::ChannelPolicy,
    pub congestion_control: Option<iroh::endpoint::CongestionControl>,
}

impl PortableTransport {
    /// Apply only explicit target overrides. None on the source means use
    /// the target runtime default, never the older platform snapshot.
    pub fn resolve(
        &self,
        channel: Option<crate::forwarding::ChannelPolicy>,
        controller: Option<iroh::endpoint::CongestionControl>,
    ) -> io::Result<Self> {
        let business_channel = channel.unwrap_or_else(|| self.business_channel.clone());
        business_channel.validate()?;
        Ok(Self {
            business_channel,
            congestion_control: controller.or(self.congestion_control),
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PortableSettings {
    #[serde(default)]
    pub source: SourceRuntime,
    pub native: Option<serde_json::Value>,
    pub browser: Option<serde_json::Value>,
    pub contact: PortableContact,
    pub transport: PortableTransport,
    pub path_selection: crate::path_selection::PathSelectionPolicy,
    pub maintenance: serde_json::Value,
}

// Deliberately no Debug. This contains the same identity and complete root copy
// where held, admission secret, original authorization and service history.
#[derive(Clone, Serialize, Deserialize)]
pub struct PortableNode {
    pub key: [u8; 32],
    pub network: NetworkAnchor,
    pub history: PortableHistory,
    #[serde(with = "crate::management_record::stored_records")]
    pub pending_records: ManagementRecords,
    pub authorization: Option<Hash>,
    pub generation: u64,
    pub secret: Option<[u8; 32]>,
    #[serde(flatten)]
    pub device_naming: DeviceNaming,
    pub genesis_seed: Option<[u8; 32]>,
    pub recovery_exported: bool,
    pub recovery_saved: bool,
    pub complete_invitation: Option<ClientInvitation>,
    pub services: Vec<Vec<u8>>,
    pub guest: Option<GuestInvitation>,
    pub custody: CustodyJournal,
    #[serde(default)]
    pub recovery: Option<crate::management_recovery_wire::RecoveryIntent>,
    #[serde(default)]
    pub recoveries: Vec<crate::management_recovery_wire::RecoveryProof>,
    #[serde(default)]
    pub admission: crate::node_control_backup::AdmissionLedger,
    pub native_rotation: crate::node_control_backup::NativeRotationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_network_policy: Option<crate::network_policy::SignedNetworkPolicy>,
    pub settings: PortableSettings,
}
impl Drop for PortableNode {
    fn drop(&mut self) {
        self.key.zeroize();
        self.secret.zeroize();
        self.genesis_seed.zeroize();
        if let Some(invitation) = &mut self.complete_invitation {
            invitation.precode.zeroize();
        }
        if let Some(guest) = &mut self.guest {
            guest.token.zeroize();
        }
    }
}
impl ZeroizeOnDrop for PortableNode {}

impl PortableNode {
    pub fn identity(&self) -> VerifyingKey {
        SigningKey::from_bytes(&self.key).verifying_key()
    }
    pub fn verify(&self) -> io::Result<()> {
        self.verify_for_restore().map(drop)
    }

    /// Hand this view and history.records to apply_verified_history together.
    /// Only pending_records belongs in the bounded missing-dependency queue.
    fn verify_for_restore(&self) -> io::Result<crate::management_auth::ManagementAuth> {
        let (auth, _) =
            ServiceBundle::verify_parts(self.network, &self.history.records, &self.services)?;
        if self.history.records.first().map(|(h, _)| Hash::digest(h)) != Some(self.network.genesis)
            || self.generation > self.native_rotation.high_water
            || self
                .native_rotation
                .rotations
                .iter()
                .any(|round| round.generation > self.generation)
            || self.recovery_saved && !self.recovery_exported
            || self
                .genesis_seed
                .as_ref()
                .is_some_and(|s| SigningKey::from_bytes(s).verifying_key() != self.network.root)
        {
            return Err(invalid());
        }
        if crate::management_record::history_page(&self.pending_records)?.len()
            != self.pending_records.len()
        {
            return Err(invalid());
        }
        if !self.device_naming.names.is_valid() {
            return Err(invalid());
        }
        for (header, body) in &self.pending_records {
            crate::management_auth::decode_complete(header, body.as_deref(), self.network)
                .map_err(io::Error::other)?;
        }
        self.history.operations.verify(self.network)?;
        self.custody.verify(self.network)?;
        self.admission.verify_history(self.identity(), &auth)?;
        self.native_rotation.verify_cryptographic(self.network)?;
        if self.recoveries.len() > 4096 {
            return Err(invalid());
        }
        let mut recovery_ids = std::collections::BTreeSet::new();
        for proof in &self.recoveries {
            proof.verify(self.network, &self.history.records)?;
            if !recovery_ids.insert((proof.target, proof.attempt)) {
                return Err(invalid());
            }
        }
        if let Some(intent) = &self.recovery {
            intent.verify(
                self.identity(),
                &self.recoveries,
                self.genesis_seed.is_some(),
            )?;
        }
        self.settings.contact.validate()?;
        self.settings.transport.business_channel.validate()?;
        if let Some(invitation) = &self.complete_invitation {
            let _encoded = Zeroizing::new(invitation.encode()?);
            let material = invitation.material_bytes()?;
            if material[..32] != *self.network.root.as_bytes()
                || material[32..64] != *self.network.genesis.as_bytes()
            {
                return Err(invalid());
            }
        }
        if let Some(guest) = &self.guest {
            let _encoded = Zeroizing::new(guest.encode().map_err(io::Error::other)?);
            if guest.anchor != self.network {
                return Err(invalid());
            }
        } else if self.secret.is_none()
            || !self
                .authorization
                .is_some_and(|grant| auth.membership_authorization_valid(grant, self.identity()))
        {
            return Err(invalid());
        }
        Ok(auth)
    }
}

#[derive(Clone)]
pub struct NodeBackup {
    pub package: ReplacementPackage,
    pub node: PortableNode,
}
#[derive(Serialize, Deserialize)]
struct BackupPayload<N> {
    package: ReplacementPackage,
    node: N,
}

impl NodeBackup {
    pub fn verify(&self) -> io::Result<()> {
        self.verify_for_restore().map(drop)
    }

    fn verify_for_restore(&self) -> io::Result<crate::management_auth::ManagementAuth> {
        self.package.verify()?;
        if self.package.identity != self.node.identity()
            || self.package.network != self.node.network
        {
            return Err(invalid());
        }
        self.node.verify_for_restore()
    }

    pub fn export_encrypted(&self, passphrase: &str) -> io::Result<String> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        self.verify()?;
        encrypted_envelope::seal_json(
            PURPOSE,
            passphrase,
            &BackupPayload {
                package: self.package.clone(),
                node: &self.node,
            },
            MAX_PLAINTEXT_LEN,
        )
    }
    pub fn import_encrypted(text: &str, passphrase: &str) -> io::Result<Self> {
        Self::import_for_restore(text, passphrase).map(|(backup, _)| backup)
    }

    /// The view belongs to the exact ordered history in this backup. Pass
    /// both to the same staging transaction before ingesting pending records.
    pub fn import_for_restore(
        text: &str,
        passphrase: &str,
    ) -> io::Result<(Self, crate::management_auth::ManagementAuth)> {
        let plaintext = encrypted_envelope::open(PURPOSE, passphrase, text, MAX_PLAINTEXT_LEN)?;
        let BackupPayload { package, node } = serde_json::from_slice(&plaintext)?;
        let backup = Self { package, node };
        let auth = backup.verify_for_restore()?;
        Ok((backup, auth))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplacementReceipt {
    pub package: ReplacementPackage,
    pub destination: [u8; 16],
    pub qualified_heads: Vec<Hash>,
    pub signature: Vec<u8>,
}
/// The marker must be durable before any deletion, including on retries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Retirement {
    PublishThenClean,
    ResumeCleanup,
}

impl ReplacementReceipt {
    pub fn retirement(
        &self,
        paused: &ReplacementPackage,
        prior: Option<&Self>,
    ) -> io::Result<Retirement> {
        self.verify(paused)?;
        match prior {
            None => Ok(Retirement::PublishThenClean),
            Some(saved) if saved == self => Ok(Retirement::ResumeCleanup),
            Some(_) => Err(invalid()),
        }
    }

    pub fn sign(
        package: ReplacementPackage,
        destination: [u8; 16],
        heads: Vec<Hash>,
        key: &SigningKey,
    ) -> io::Result<Self> {
        package.verify()?;
        if key.verifying_key() != package.identity || heads.is_empty() {
            return Err(invalid());
        }
        let signature = key
            .sign(&receipt_statement(&package, destination, &heads)?)
            .to_bytes()
            .to_vec();
        Ok(Self {
            package,
            destination,
            qualified_heads: heads,
            signature,
        })
    }
    pub fn verify(&self, package: &ReplacementPackage) -> io::Result<()> {
        package.verify()?;
        let bytes: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| invalid())?;
        if &self.package != package
            || self.qualified_heads.is_empty()
            || !package.identity.verify(
                &receipt_statement(package, self.destination, &self.qualified_heads)?,
                &Signature::from_bytes(&bytes),
            )
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoredNode {
    pub package: ReplacementPackage,
    pub destination: [u8; 16],
    pub receipt: Option<ReplacementReceipt>,
}
impl RestoredNode {
    pub fn new(package: ReplacementPackage) -> Self {
        Self {
            package,
            destination: rand::random(),
            receipt: None,
        }
    }
    pub fn qualified_receipt(
        &self,
        identity: VerifyingKey,
        network: NetworkAnchor,
    ) -> io::Result<&ReplacementReceipt> {
        self.verify(identity, network)?;
        self.receipt.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "replacement awaiting qualification",
            )
        })
    }

    pub fn verify(&self, identity: VerifyingKey, network: NetworkAnchor) -> io::Result<()> {
        self.package.verify()?;
        if self.package.identity != identity || self.package.network != network {
            return Err(invalid());
        }
        if let Some(receipt) = &self.receipt {
            receipt.verify(&self.package)?;
            if receipt.destination != self.destination {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
fn receipt_statement(
    package: &ReplacementPackage,
    destination: [u8; 16],
    heads: &[Hash],
) -> io::Result<Vec<u8>> {
    let mut bytes = b"miocube/node-replacement-receipt/1\0".to_vec();
    bytes.extend(serde_json::to_vec(&(package, destination, heads))?);
    Ok(bytes)
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "node backup or replacement receipt is invalid",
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
            SavedRotation, Signed, decode, encode,
        },
        management_auth::ManagementExtension,
        node_control_backup::{
            AdmissionLedger, NativeRotationState, PendingAdmissionReceipt, RetainedRotation,
            RetainedRotationAck, RetainedRotationMaterial,
        },
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::Header;

    fn sample_backup() -> NodeBackup {
        sample_with_root().0
    }

    fn sample_with_root() -> (NodeBackup, SigningKey) {
        let root = SigningKey::generate();
        let member = SigningKey::generate();
        let create = Header::<ManagementExtension>::builder()
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [1u8; 16],
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        action: GroupAction::Create {
                            initial_members: vec![
                                (
                                    GroupMember::Individual(root.verifying_key()),
                                    Access::manage(),
                                ),
                                (
                                    GroupMember::Individual(member.verifying_key()),
                                    Access::manage(),
                                ),
                            ],
                        },
                        dependencies: Vec::new(),
                    },
                },
            )
            .encode();
        let network = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&create),
        };
        let secret = AdmissionSecret::generate();
        let scope = AdmissionScope::new(*network.root.as_bytes(), 1);
        let proposal = Proposal {
            network: *network.root.as_bytes(),
            genesis: *network.genesis.as_bytes(),
            id: [5u8; 16],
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
        let receipt = AdmissionReceipt {
            genesis: network.genesis,
            request_id: [6u8; 16],
            authorization: Hash::digest(b"node-backup-receipt"),
        };
        let contact = iroh::EndpointAddr::new(
            iroh_base::EndpointId::from_bytes(member.verifying_key().as_bytes()).unwrap(),
        );
        let native_rotation = NativeRotationState {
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
        let node = PortableNode {
            key: *member.as_bytes(),
            network,
            history: PortableHistory {
                records: vec![(create, None)],
                ..Default::default()
            },
            pending_records: Vec::new(),
            authorization: Some(network.genesis),
            generation: 1,
            secret: Some(*secret.saved_bytes()),
            device_naming: DeviceNaming::default(),
            genesis_seed: None,
            recovery_exported: false,
            recovery_saved: false,
            complete_invitation: None,
            services: Vec::new(),
            guest: None,
            custody: CustodyJournal::default(),
            recovery: None,
            recoveries: Vec::new(),
            admission: AdmissionLedger {
                pending_receipts: vec![PendingAdmissionReceipt {
                    receipt: receipt.encode().to_vec(),
                    contact,
                }],
                ..Default::default()
            },
            native_rotation,
            signed_network_policy: None,
            settings: PortableSettings {
                source: SourceRuntime::Native,
                native: None,
                browser: None,
                contact: PortableContact::default(),
                transport: PortableTransport::default(),
                path_selection: crate::path_selection::PathSelectionPolicy::default(),
                maintenance: serde_json::Value::Null,
            },
        };
        (
            NodeBackup {
                package: ReplacementPackage::new(member.verifying_key(), network),
                node,
            },
            root,
        )
    }

    fn tamper_signed(raw: &[u8]) -> Vec<u8> {
        let mut signed: Signed = decode(raw).unwrap();
        signed.signature[0] ^= 0xff;
        encode(&signed).unwrap()
    }

    #[test]
    fn node_backup_encrypted_roundtrip_rejects_plaintext() {
        let mut backup = sample_backup();
        let settings = &mut backup.node.settings;
        settings.contact.relays = (20001..=20017)
            .map(|p| format!("http://127.0.0.1:{p}"))
            .collect();
        settings.transport.business_channel.recovery_ms = 1500;
        settings.transport.congestion_control = Some(iroh::endpoint::CongestionControl::Cubic);
        assert!(
            crate::client_invitation::BootstrapContact::from_relay_urls(
                settings.contact.relays.clone()
            )
            .validate()
            .is_err()
        );
        let passphrase = "test backup passphrase";
        assert!(backup.export_encrypted("").is_err());
        let encoded = backup.export_encrypted(passphrase).unwrap();
        let (restored, auth) = NodeBackup::import_for_restore(&encoded, passphrase).unwrap();
        assert_eq!(auth.headers()[0], restored.node.history.records[0].0);
        assert_eq!(restored.package, backup.package);
        assert_eq!(restored.node.key, backup.node.key);
        assert_eq!(restored.node.generation, 1);
        let settings = &restored.node.settings;
        assert_eq!(settings.contact.for_target(17).unwrap().len(), 17);
        assert!(settings.contact.for_target(16).is_err());
        let transport = settings.transport.resolve(None, None).unwrap();
        assert_eq!(transport.business_channel.recovery_ms, 1500);
        assert_eq!(
            transport.congestion_control,
            Some(iroh::endpoint::CongestionControl::Cubic)
        );
        assert_eq!(
            settings
                .transport
                .resolve(Some(Default::default()), None)
                .unwrap()
                .business_channel
                .recovery_ms,
            60_000
        );
        assert_eq!(restored.node.admission.pending_receipts.len(), 1);
        assert_eq!(restored.node.native_rotation.high_water, 2);
        let mut payload = serde_json::to_value(&restored.node).unwrap();
        payload.as_object_mut().unwrap().remove("native_rotation");
        assert!(serde_json::from_value::<PortableNode>(payload).is_err());
        let plain = Zeroizing::new(
            serde_json::to_string(&BackupPayload {
                package: backup.package.clone(),
                node: &backup.node,
            })
            .unwrap(),
        );
        assert!(NodeBackup::import_encrypted(&plain, passphrase).is_err());
    }

    #[test]
    fn ordered_backup_history_does_not_consume_missing_record_slots() {
        let (mut backup, root) = sample_with_root();
        let mut previous = backup.package.network.genesis;
        for index in 1..4098u128 {
            let header = Header::<ManagementExtension>::builder()
                .build(
                    &root,
                    ManagementExtension {
                        version: 1,
                        log_id: index.to_be_bytes(),
                        group: GroupsExtensionArgs {
                            group_id: root.verifying_key(),
                            dependencies: vec![previous],
                            action: GroupAction::Promote {
                                member: GroupMember::Individual(backup.package.identity),
                                access: Access::manage(),
                            },
                        },
                    },
                )
                .encode();
            previous = Hash::digest(&header);
            backup.node.history.records.push((header, None));
        }
        let passphrase = "ordered history backup";
        let encrypted = backup.export_encrypted(passphrase).unwrap();
        let (restored, auth) = NodeBackup::import_for_restore(&encrypted, passphrase).unwrap();
        assert_eq!(auth.headers().len(), 4098);
        assert_eq!(auth.tips(), vec![previous]);
        assert_eq!(restored.node.history.records, backup.node.history.records);
        assert!(restored.node.pending_records.is_empty());
        // Remove the first promotion, leaving the rest dependent on the gap.
        backup.node.pending_records = backup.node.history.records.split_off(2);
        let missing = backup.node.history.records.pop().unwrap();
        let mut header = Header::<ManagementExtension>::decode(&missing.0)
            .unwrap()
            .extensions;
        header.log_id = 4098u128.to_be_bytes();
        header.group.dependencies = vec![previous];
        backup
            .node
            .pending_records
            .push((Header::builder().build(&root, header).encode(), None));
        assert_eq!(backup.node.pending_records.len(), 4097);
        assert!(backup.verify().is_err());
    }

    #[test]
    fn large_receipt_prefix_is_stored_once_in_encrypted_backup() {
        use crate::{
            device_operation::{DeviceAction, DeviceOperation},
            management_action::ManagementAction,
            management_auth::fixtures,
        };
        let (mut backup, root) = sample_with_root();
        let admin = SigningKey::from_bytes(&backup.node.key);
        let anchor = backup.node.network;
        let mut auth = backup.verify_for_restore().unwrap();
        let history = &mut backup.node.history;
        let mut targets = Vec::new();
        for index in 0..3 {
            let member = SigningKey::generate().verifying_key();
            let body = vec![index; 6 * 1024 * 1024];
            let record = fixtures::author(
                &auth,
                &admin,
                ManagementAction::AddMember(member),
                None,
                [index; 16],
                Some(&body),
            );
            auth.accept_record(record.header(), record.body()).unwrap();
            history.records.push(record.into_parts());
            targets.push(member);
        }
        for target in targets.into_iter().take(2) {
            let operation = DeviceOperation::propose(
                anchor,
                &auth,
                admin.verifying_key(),
                DeviceAction::AppointAdministrator,
                target,
            )
            .unwrap();
            let approval = operation.approve(anchor, &auth, &root).unwrap();
            auth.accept(&approval.record).unwrap();
            history.records.push((approval.record.clone(), None));
            history.operations.retain(operation).unwrap();
            history
                .operations
                .approve(approval, history.records.clone())
                .unwrap();
        }
        let passphrase = "shared evidence backup";
        let encrypted = backup.export_encrypted(passphrase).unwrap();
        let restored = NodeBackup::import_encrypted(&encrypted, passphrase).unwrap();
        for entry in &backup.node.history.operations.entries {
            let original = restored
                .node
                .history
                .operations
                .get(entry.operation.id)
                .unwrap();
            assert_eq!(original.approval, entry.approval);
            assert_eq!(original.receipt_history(), entry.receipt_history());
        }
    }

    #[test]
    fn only_a_matching_qualified_receipt_resumes_cleanup() {
        let backup = sample_backup();
        let package = backup.package;
        let mut target = RestoredNode::new(package.clone());
        assert_eq!(
            target
                .qualified_receipt(package.identity, package.network)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let key = SigningKey::from_bytes(&backup.node.key);
        let sign = |destination| {
            ReplacementReceipt::sign(
                package.clone(),
                destination,
                vec![package.network.genesis],
                &key,
            )
            .unwrap()
        };
        target.receipt = Some(sign(target.destination));
        let receipt = target
            .qualified_receipt(package.identity, package.network)
            .unwrap();
        assert_eq!(
            receipt.retirement(&package, None).unwrap(),
            Retirement::PublishThenClean
        );
        assert_eq!(
            receipt.retirement(&package, Some(receipt)).unwrap(),
            Retirement::ResumeCleanup
        );
        assert!(receipt.retirement(&package, Some(&sign([0; 16]))).is_err());
        assert!(
            receipt
                .retirement(
                    &ReplacementPackage::new(package.identity, package.network),
                    None
                )
                .is_err()
        );
    }

    #[test]
    fn node_backup_import_and_verify_reject_tampered_native_rotation() {
        let valid = sample_backup();
        let assert_rejected = |mutated: NodeBackup| {
            assert!(mutated.node.verify().is_err());
            assert!(mutated.verify().is_err());
        };

        let mut bad_proposal = valid.clone();
        bad_proposal.node.native_rotation.rotations[0].proposal =
            tamper_signed(&bad_proposal.node.native_rotation.rotations[0].proposal);
        // Simulate authenticated input from another producer, bypassing our
        // exporter. Envelope authentication does not replace state validation.
        let passphrase = "test backup passphrase";
        let encrypted = encrypted_envelope::seal_json(
            PURPOSE,
            passphrase,
            &BackupPayload {
                package: valid.package.clone(),
                node: &bad_proposal.node,
            },
            MAX_PLAINTEXT_LEN,
        )
        .unwrap();
        assert!(NodeBackup::import_encrypted(&encrypted, passphrase).is_err());
        assert_rejected(bad_proposal);

        let mut bad_completion = valid.clone();
        bad_completion.node.native_rotation.rotations[0].completion =
            tamper_signed(&bad_completion.node.native_rotation.rotations[0].completion);
        assert_rejected(bad_completion);

        let mut bad_ack = valid.clone();
        bad_ack.node.native_rotation.acknowledgements[0].acknowledgement =
            tamper_signed(&bad_ack.node.native_rotation.acknowledgements[0].acknowledgement);
        assert_rejected(bad_ack);

        let mut bad_material = valid.clone();
        bad_material.node.native_rotation.materials[0].bytes[0] ^= 0xff;
        assert_rejected(bad_material);

        let mut orphan_material = valid.clone();
        orphan_material
            .node
            .native_rotation
            .materials
            .push(RetainedRotationMaterial {
                generation: 2,
                bytes: AdmissionSecret::generate().saved_bytes().to_vec(),
            });
        assert_rejected(orphan_material);

        let mut bad_receipt = valid.clone();
        bad_receipt.node.admission.pending_receipts[0].receipt[0] ^= 0xff;
        assert_rejected(bad_receipt);
    }
}
