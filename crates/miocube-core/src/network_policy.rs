//! Genesis-signed, AdmissionSecret-encrypted network access policy register.
//!
//! All network-wide relay, signaling, observation, and custom node credentials
//! travel encrypted under a key derived from `(network_id, secret_generation,
//! admission_secret)` and signed by the Genesis root key (`Encrypt-then-Sign`).
//! Guests, non-members, and relays without the current `AdmissionSecret` cannot
//! decrypt custom node `auth_token`s or network topology rules.

use std::collections::{BTreeMap, BTreeSet};

use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use miocube_types::{
    NetworkId, VerifyingKeyId,
    network_policy::{
        CustomNodeProbeResult, NetworkAccessPolicy, NetworkPolicySnapshotDto,
        NetworkPolicyValidationError, RedactedCustomNodeDto,
    },
};
use p2panda_core::{Signature, SigningKey, VerifyingKey};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::admission_proof::AdmissionSecret;

const POLICY_KEY_CONTEXT: &str = "miocube/network-policy/v1";
const POLICY_AAD_DOMAIN: &[u8] = b"miocube/network-policy/aad/v1\0";
const POLICY_SIGNING_DOMAIN: &[u8] = b"miocube/network-policy/sig/v1\0";
const TAG_LEN: usize = 16;
const SIGNATURE_LEN: usize = 64;

/// Maximum serialized ciphertext accepted for a single signed network policy.
pub const MAX_POLICY_CIPHERTEXT_BYTES: usize = 64 * 1024;

#[derive(Debug, Error, Eq, PartialEq)]
pub enum NetworkPolicyError {
    #[error("network access policy failed validation: {0}")]
    Validation(#[from] NetworkPolicyValidationError),
    #[error("signer does not match network genesis root")]
    NonGenesisSigner,
    #[error("signed policy network_id does not match expected network")]
    NetworkMismatch,
    #[error("signed policy secret_generation {actual} does not match expected {expected}")]
    SecretGenerationMismatch { expected: u64, actual: u64 },
    #[error("policy revision {incoming} is not newer than current revision {current}")]
    StaleRevision { current: u64, incoming: u64 },
    #[error("policy revision overflow")]
    RevisionOverflow,
    #[error("policy payload exceeds maximum allowed size")]
    PayloadTooLarge,
    #[error("invalid genesis signature length or encoding")]
    MalformedSignature,
    #[error("genesis signature verification failed")]
    InvalidSignature,
    #[error("network policy decryption failed (wrong admission secret or corrupted ciphertext)")]
    DecryptionFailed,
    #[error("network policy serialization failed")]
    SerializationFailed,
    #[error("decrypted policy payload does not match outer signed envelope metadata")]
    EnvelopeMetadataMismatch,
    #[error("OS CSPRNG unavailable for nonce generation")]
    RandomUnavailable,
    #[error("invalid custom node probe input: {0}")]
    InvalidProbeInput(String),
}

/// Wire and persistence container for an encrypted, Genesis-signed
/// [`NetworkAccessPolicy`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedNetworkPolicy {
    pub network_id: NetworkId,
    pub genesis_signer: VerifyingKeyId,
    pub revision: u64,
    pub secret_generation: u64,
    #[serde(with = "b64_nonce_24")]
    pub nonce: [u8; 24],
    #[serde(with = "b64_bytes")]
    pub ciphertext: Vec<u8>,
    #[serde(with = "b64_bytes")]
    pub signature: Vec<u8>,
}

mod b64_bytes {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let max_encoded = (super::MAX_POLICY_CIPHERTEXT_BYTES + 64).div_ceil(3) * 4;
        if encoded.len() > max_encoded {
            return Err(D::Error::custom("encoded policy field exceeds maximum length"));
        }
        URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .map_err(D::Error::custom)
    }
}

mod b64_nonce_24 {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(nonce: &[u8; 24], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(nonce))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 24], D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .map_err(D::Error::custom)?;
        decoded
            .try_into()
            .map_err(|_| D::Error::custom("nonce must be 24 bytes"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyPlaintextPayload {
    network_id: NetworkId,
    revision: u64,
    secret_generation: u64,
    policy: NetworkAccessPolicy,
}

/// Local register holding the latest verified [`SignedNetworkPolicy`] and its
/// decrypted [`NetworkAccessPolicy`] for one network.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkPolicyRegister {
    network_id: NetworkId,
    expected_genesis_root: VerifyingKeyId,
    signed: Option<SignedNetworkPolicy>,
    policy: NetworkAccessPolicy,
}

impl NetworkPolicyRegister {
    /// Creates a new register starting from the validated initial policy
    /// (revision 0 unless already sealed).
    pub fn new(
        network_id: NetworkId,
        expected_genesis_root: VerifyingKeyId,
        initial_policy: NetworkAccessPolicy,
    ) -> Result<Self, NetworkPolicyError> {
        if network_id.root != expected_genesis_root {
            return Err(NetworkPolicyError::NonGenesisSigner);
        }
        initial_policy.validate()?;
        Ok(Self {
            network_id,
            expected_genesis_root,
            signed: None,
            policy: initial_policy,
        })
    }

    pub fn network_id(&self) -> NetworkId {
        self.network_id
    }

    pub fn expected_genesis_root(&self) -> VerifyingKeyId {
        self.expected_genesis_root
    }

    pub fn current_revision(&self) -> u64 {
        self.signed
            .as_ref()
            .map_or(self.policy.revision, |s| s.revision)
    }

    pub fn signed(&self) -> Option<&SignedNetworkPolicy> {
        self.signed.as_ref()
    }

    pub fn policy(&self) -> &NetworkAccessPolicy {
        &self.policy
    }

    /// Verifies, decrypts, and atomically replaces the active policy only if
    /// `incoming.revision` is strictly greater than the currently stored
    /// signed revision (or accepts any valid signed revision >= 1 when no
    /// signed policy has been applied yet, and revision 0 if current is 0 and
    /// unsigned).
    pub fn apply_if_newer(
        &mut self,
        incoming: SignedNetworkPolicy,
        expected_secret_generation: u64,
        admission_secret: &AdmissionSecret,
    ) -> Result<bool, NetworkPolicyError> {
        let decrypted = incoming.verify_and_decrypt(
            self.network_id,
            self.expected_genesis_root,
            expected_secret_generation,
            admission_secret,
        )?;
        if let Some(current) = &self.signed {
            if incoming.revision <= current.revision {
                return Err(NetworkPolicyError::StaleRevision {
                    current: current.revision,
                    incoming: incoming.revision,
                });
            }
        } else if incoming.revision < self.policy.revision {
            return Err(NetworkPolicyError::StaleRevision {
                current: self.policy.revision,
                incoming: incoming.revision,
            });
        }
        self.signed = Some(incoming);
        self.policy = decrypted;
        Ok(true)
    }

    /// Projects a UI-safe snapshot with all custom node `auth_token`s redacted.
    pub fn snapshot_dto(
        &self,
        can_edit: bool,
        probe_statuses: Option<&BTreeMap<String, CustomNodeProbeResult>>,
    ) -> NetworkPolicySnapshotDto {
        project_snapshot_dto(&self.policy, self.current_revision(), can_edit, probe_statuses)
    }
}

impl SignedNetworkPolicy {
    /// Encrypts `policy` with the key derived from `(network_id,
    /// secret_generation, admission_secret)` and signs the resulting ciphertext
    /// envelope with `genesis_key` (Encrypt-then-Sign).
    pub fn seal(
        network_id: NetworkId,
        genesis_key: &SigningKey,
        revision: u64,
        secret_generation: u64,
        admission_secret: &AdmissionSecret,
        policy: &NetworkAccessPolicy,
    ) -> Result<Self, NetworkPolicyError> {
        let mut nonce = [0u8; 24];
        SysRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| NetworkPolicyError::RandomUnavailable)?;
        Self::seal_with_nonce(
            network_id,
            genesis_key,
            revision,
            secret_generation,
            admission_secret,
            policy,
            nonce,
        )
    }

    /// Deterministic sealing helper with an explicit 24-byte nonce (used by
    /// tests and [`Self::seal`]).
    pub(crate) fn seal_with_nonce(
        network_id: NetworkId,
        genesis_key: &SigningKey,
        revision: u64,
        secret_generation: u64,
        admission_secret: &AdmissionSecret,
        policy: &NetworkAccessPolicy,
        nonce: [u8; 24],
    ) -> Result<Self, NetworkPolicyError> {
        let genesis_signer = VerifyingKeyId::from_bytes(*genesis_key.verifying_key().as_bytes());
        if genesis_signer != network_id.root {
            return Err(NetworkPolicyError::NonGenesisSigner);
        }
        policy.validate()?;

        let mut normalized_policy = policy.clone();
        normalized_policy.revision = revision;

        let payload = PolicyPlaintextPayload {
            network_id,
            revision,
            secret_generation,
            policy: normalized_policy,
        };
        let mut buffer = Zeroizing::new(
            serde_json::to_vec(&payload).map_err(|_| NetworkPolicyError::SerializationFailed)?,
        );
        if buffer.len().saturating_add(TAG_LEN) > MAX_POLICY_CIPHERTEXT_BYTES {
            return Err(NetworkPolicyError::PayloadTooLarge);
        }

        let key = derive_policy_key(network_id, secret_generation, admission_secret);
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let aad = build_aad(network_id, genesis_signer, revision, secret_generation);
        let tag = cipher
            .encrypt_in_place_detached(XNonce::from_slice(&nonce), &aad, &mut buffer)
            .map_err(|_| NetworkPolicyError::SerializationFailed)?;

        let mut ciphertext = Vec::with_capacity(buffer.len() + TAG_LEN);
        ciphertext.extend_from_slice(&buffer);
        ciphertext.extend_from_slice(tag.as_slice());

        let transcript = build_signing_transcript(
            network_id,
            genesis_signer,
            revision,
            secret_generation,
            &nonce,
            &ciphertext,
        );
        let signature = genesis_key.sign(&transcript).to_bytes().to_vec();

        Ok(Self {
            network_id,
            genesis_signer,
            revision,
            secret_generation,
            nonce,
            ciphertext,
            signature,
        })
    }

    /// Verifies the Genesis Ed25519 signature before attempting decryption.
    pub fn verify_signature(
        &self,
        expected_network_id: NetworkId,
        expected_genesis_root: VerifyingKeyId,
    ) -> Result<(), NetworkPolicyError> {
        if self.network_id != expected_network_id {
            return Err(NetworkPolicyError::NetworkMismatch);
        }
        if self.genesis_signer != expected_genesis_root
            || self.network_id.root != expected_genesis_root
        {
            return Err(NetworkPolicyError::NonGenesisSigner);
        }
        if self.ciphertext.len() < TAG_LEN || self.ciphertext.len() > MAX_POLICY_CIPHERTEXT_BYTES {
            return Err(NetworkPolicyError::PayloadTooLarge);
        }
        let sig_bytes: [u8; SIGNATURE_LEN] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| NetworkPolicyError::MalformedSignature)?;
        let verifying_key = VerifyingKey::from_bytes(expected_genesis_root.as_bytes())
            .map_err(|_| NetworkPolicyError::NonGenesisSigner)?;
        let signature = Signature::from_bytes(&sig_bytes);
        let transcript = build_signing_transcript(
            self.network_id,
            self.genesis_signer,
            self.revision,
            self.secret_generation,
            &self.nonce,
            &self.ciphertext,
        );
        if !verifying_key.verify(&transcript, &signature) {
            return Err(NetworkPolicyError::InvalidSignature);
        }
        Ok(())
    }

    /// Verifies the Genesis Ed25519 signature, confirms `secret_generation`,
    /// decrypts with `admission_secret`, checks inner/outer metadata equality,
    /// and validates the decrypted [`NetworkAccessPolicy`].
    pub fn verify_and_decrypt(
        &self,
        expected_network_id: NetworkId,
        expected_genesis_root: VerifyingKeyId,
        expected_secret_generation: u64,
        admission_secret: &AdmissionSecret,
    ) -> Result<NetworkAccessPolicy, NetworkPolicyError> {
        self.verify_signature(expected_network_id, expected_genesis_root)?;
        if self.secret_generation != expected_secret_generation {
            return Err(NetworkPolicyError::SecretGenerationMismatch {
                expected: expected_secret_generation,
                actual: self.secret_generation,
            });
        }

        let split_at = self.ciphertext.len() - TAG_LEN;
        let mut plaintext = Zeroizing::new(self.ciphertext[..split_at].to_vec());
        let tag = Tag::from_slice(&self.ciphertext[split_at..]);

        let key = derive_policy_key(self.network_id, self.secret_generation, admission_secret);
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let aad = build_aad(
            self.network_id,
            self.genesis_signer,
            self.revision,
            self.secret_generation,
        );
        cipher
            .decrypt_in_place_detached(XNonce::from_slice(&self.nonce), &aad, &mut plaintext, tag)
            .map_err(|_| NetworkPolicyError::DecryptionFailed)?;

        let payload: PolicyPlaintextPayload = serde_json::from_slice(&plaintext)
            .map_err(|_| NetworkPolicyError::SerializationFailed)?;
        if payload.network_id != self.network_id
            || payload.revision != self.revision
            || payload.secret_generation != self.secret_generation
            || payload.policy.revision != self.revision
        {
            return Err(NetworkPolicyError::EnvelopeMetadataMismatch);
        }
        payload.policy.validate()?;
        Ok(payload.policy)
    }

    /// Re-encrypts and re-signs the policy at `self.revision + 1` under a
    /// rotated `(new_secret_generation, new_admission_secret)`.
    ///
    /// Returns [`NetworkPolicyError::NonGenesisSigner`] if `genesis_key` does
    /// not match `self.network_id.root`.
    pub fn reseal_for_secret_rotation(
        &self,
        genesis_key: &SigningKey,
        old_admission_secret: &AdmissionSecret,
        new_secret_generation: u64,
        new_admission_secret: &AdmissionSecret,
    ) -> Result<Self, NetworkPolicyError> {
        let signer_id = VerifyingKeyId::from_bytes(*genesis_key.verifying_key().as_bytes());
        if signer_id != self.network_id.root {
            return Err(NetworkPolicyError::NonGenesisSigner);
        }
        let policy = self.verify_and_decrypt(
            self.network_id,
            self.network_id.root,
            self.secret_generation,
            old_admission_secret,
        )?;
        let next_revision = self
            .revision
            .checked_add(1)
            .ok_or(NetworkPolicyError::RevisionOverflow)?;
        Self::seal(
            self.network_id,
            genesis_key,
            next_revision,
            new_secret_generation,
            new_admission_secret,
            &policy,
        )
    }
}

/// Magic prefix for local node-key-sealed blobs (`client.invitation`,
/// `services.guest-invitation`, `bootstrap.secrets`).
const LOCAL_BLOB_MAGIC: &[u8; 8] = b"MCSEAL1\0";

/// Encrypts a local-on-disk secret payload under a key derived from the node's
/// 32-byte identity key and a domain `purpose` string (`XChaCha20Poly1305`).
pub fn seal_local_blob(
    node_key: &[u8; 32],
    purpose: &str,
    plaintext: &[u8],
) -> std::io::Result<Vec<u8>> {
    let context = format!("miocube/local-sealed-file/v1/{purpose}");
    let key = Zeroizing::new(blake3::derive_key(&context, node_key));
    let mut nonce = [0u8; 24];
    SysRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| std::io::Error::other("OS CSPRNG unavailable for local blob nonce"))?;
    let cipher = XChaCha20Poly1305::new(key.as_slice().into());
    let mut buffer = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), context.as_bytes(), &mut buffer)
        .map_err(|_| std::io::Error::other("local blob encryption failed"))?;
    let mut out = Vec::with_capacity(LOCAL_BLOB_MAGIC.len() + nonce.len() + buffer.len() + TAG_LEN);
    out.extend_from_slice(LOCAL_BLOB_MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&buffer);
    out.extend_from_slice(tag.as_slice());
    Ok(out)
}

/// Decrypts a local-on-disk secret payload previously produced by [`seal_local_blob`].
pub fn open_local_blob(
    node_key: &[u8; 32],
    purpose: &str,
    stored: &[u8],
) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let min_len = LOCAL_BLOB_MAGIC.len() + 24 + TAG_LEN;
    if stored.len() < min_len || &stored[..LOCAL_BLOB_MAGIC.len()] != LOCAL_BLOB_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid or unsealed local secret blob",
        ));
    }
    let context = format!("miocube/local-sealed-file/v1/{purpose}");
    let key = Zeroizing::new(blake3::derive_key(&context, node_key));
    let nonce = &stored[LOCAL_BLOB_MAGIC.len()..LOCAL_BLOB_MAGIC.len() + 24];
    let body_and_tag = &stored[LOCAL_BLOB_MAGIC.len() + 24..];
    let (body, tag_bytes) = body_and_tag.split_at(body_and_tag.len() - TAG_LEN);
    let cipher = XChaCha20Poly1305::new(key.as_slice().into());
    let mut buffer = Zeroizing::new(body.to_vec());
    let tag = Tag::from_slice(tag_bytes);
    cipher
        .decrypt_in_place_detached(XNonce::from_slice(nonce), context.as_bytes(), &mut buffer, tag)
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local secret blob decryption failed",
            )
        })?;
    Ok(buffer)
}

/// Projects a [`NetworkAccessPolicy`] into a UI/CLI-safe
/// [`NetworkPolicySnapshotDto`], redacting all custom node `auth_token` values
/// into `has_auth_token: bool` and optionally enriching node capabilities from
/// recent [`CustomNodeProbeResult`] entries keyed by custom node ID or
/// canonical URL.
pub fn project_snapshot_dto(
    policy: &NetworkAccessPolicy,
    revision: u64,
    can_edit: bool,
    probe_statuses: Option<&BTreeMap<String, CustomNodeProbeResult>>,
) -> NetworkPolicySnapshotDto {
    let custom_nodes = policy
        .custom_nodes
        .iter()
        .map(|node| {
            let mut capabilities: BTreeSet<_> = node.capabilities.clone();
            if let Some(statuses) = probe_statuses {
                let probe = statuses.get(&node.id).or_else(|| {
                    let canonical = node.url.trim().trim_end_matches('/');
                    statuses.get(canonical).or_else(|| {
                        statuses.values().find(|entry| {
                            entry
                                .canonical_url
                                .trim()
                                .trim_end_matches('/')
                                .eq_ignore_ascii_case(canonical)
                        })
                    })
                });
                if let Some(result) = probe {
                    capabilities.extend(result.detected_capabilities.iter().copied());
                }
            }
            RedactedCustomNodeDto {
                id: node.id.clone(),
                url: node.url.clone(),
                label: node.label.clone(),
                has_auth_token: node.auth_token.is_some(),
                capabilities,
            }
        })
        .collect();

    NetworkPolicySnapshotDto {
        revision,
        updated_at_ms: policy.updated_at_ms,
        editable_by_local: can_edit,
        custom_nodes,
        data_relays: policy.data_relays.clone(),
        signaling: policy.signaling.clone(),
        observation: policy.observation.clone(),
        relay_auth_error: None,
    }
}

fn derive_policy_key(
    network_id: NetworkId,
    secret_generation: u64,
    admission_secret: &AdmissionSecret,
) -> Zeroizing<[u8; 32]> {
    // Input layout: network_id.root (32) || network_id.genesis (32)
    //               || secret_generation (8 LE) || admission_secret (32) = 104 bytes.
    let mut material = Zeroizing::new([0u8; 104]);
    material[0..32].copy_from_slice(network_id.root.as_bytes());
    material[32..64].copy_from_slice(network_id.genesis.as_bytes());
    material[64..72].copy_from_slice(&secret_generation.to_le_bytes());
    material[72..104].copy_from_slice(admission_secret.saved_bytes());
    Zeroizing::new(blake3::derive_key(POLICY_KEY_CONTEXT, material.as_slice()))
}

fn build_aad(
    network_id: NetworkId,
    genesis_signer: VerifyingKeyId,
    revision: u64,
    secret_generation: u64,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(POLICY_AAD_DOMAIN.len() + 32 + 32 + 32 + 8 + 8);
    aad.extend_from_slice(POLICY_AAD_DOMAIN);
    aad.extend_from_slice(network_id.root.as_bytes());
    aad.extend_from_slice(network_id.genesis.as_bytes());
    aad.extend_from_slice(genesis_signer.as_bytes());
    aad.extend_from_slice(&revision.to_le_bytes());
    aad.extend_from_slice(&secret_generation.to_le_bytes());
    aad
}

fn build_signing_transcript(
    network_id: NetworkId,
    genesis_signer: VerifyingKeyId,
    revision: u64,
    secret_generation: u64,
    nonce: &[u8; 24],
    ciphertext: &[u8],
) -> Vec<u8> {
    let ct_len = u64::try_from(ciphertext.len()).unwrap_or(u64::MAX);
    let mut transcript =
        Vec::with_capacity(POLICY_SIGNING_DOMAIN.len() + 32 + 32 + 32 + 8 + 8 + 24 + 8 + ciphertext.len());
    transcript.extend_from_slice(POLICY_SIGNING_DOMAIN);
    transcript.extend_from_slice(network_id.root.as_bytes());
    transcript.extend_from_slice(network_id.genesis.as_bytes());
    transcript.extend_from_slice(genesis_signer.as_bytes());
    transcript.extend_from_slice(&revision.to_le_bytes());
    transcript.extend_from_slice(&secret_generation.to_le_bytes());
    transcript.extend_from_slice(nonce);
    transcript.extend_from_slice(&ct_len.to_le_bytes());
    transcript.extend_from_slice(ciphertext);
    transcript
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_types::{
        DigestId,
        host_ipc::LocalApiSecret,
        network_policy::{CustomNodeCapability, CustomNodeSpec, RelayAuthProbeOutcome},
    };

    fn test_fixture() -> (SigningKey, NetworkId, AdmissionSecret, NetworkAccessPolicy) {
        let genesis_key = SigningKey::generate();
        let root = VerifyingKeyId::from_bytes(*genesis_key.verifying_key().as_bytes());
        let genesis = DigestId::from_bytes([0x42; 32]);
        let network_id = NetworkId { root, genesis };
        let secret = AdmissionSecret::from_saved([0xA5; 32]);
        let mut policy = NetworkAccessPolicy::default_official();
        policy.updated_at_ms = 1_735_000_000_000;
        policy.custom_nodes.push(CustomNodeSpec {
            id: "corp-relay".to_owned(),
            url: "https://relay.corp.example".to_owned(),
            label: Some("Corp Relay".to_owned()),
            auth_token: Some(LocalApiSecret::from("super-secret-relay-token-999")),
            capabilities: BTreeSet::from([
                CustomNodeCapability::DataRelay,
                CustomNodeCapability::Signaling,
            ]),
        });
        (genesis_key, network_id, secret, policy)
    }

    #[test]
    fn seal_and_decrypt_roundtrip_hides_tokens_in_ciphertext() {
        let (genesis_key, network_id, secret, policy) = test_fixture();
        let signed = SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
            .expect("seal succeeds");

        // Ciphertext must not contain plaintext relay URL or auth token.
        let raw_wire = serde_json::to_string(&signed).expect("serialize wire");
        assert!(!raw_wire.contains("super-secret-relay-token-999"));
        assert!(!raw_wire.contains("relay.corp.example"));

        let decrypted = signed
            .verify_and_decrypt(network_id, network_id.root, 1, &secret)
            .expect("verify and decrypt");
        assert_eq!(decrypted.revision, 1);
        assert_eq!(decrypted.custom_nodes.len(), 1);
        assert_eq!(
            decrypted.relay_auth_token("https://relay.corp.example/").map(|s| s.as_str()),
            Some("super-secret-relay-token-999")
        );
    }

    #[test]
    fn wrong_admission_secret_fails_decryption() {
        let (genesis_key, network_id, secret, policy) = test_fixture();
        let signed = SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
            .expect("seal");
        let wrong_secret = AdmissionSecret::from_saved([0x5A; 32]);
        let err = signed
            .verify_and_decrypt(network_id, network_id.root, 1, &wrong_secret)
            .unwrap_err();
        assert_eq!(err, NetworkPolicyError::DecryptionFailed);
    }

    #[test]
    fn non_genesis_signer_rejected_on_seal_and_verify() {
        let (genesis_key, network_id, secret, policy) = test_fixture();
        let rogue_key = SigningKey::generate();

        let err = SignedNetworkPolicy::seal(network_id, &rogue_key, 1, 1, &secret, &policy)
            .unwrap_err();
        assert_eq!(err, NetworkPolicyError::NonGenesisSigner);

        let mut signed =
            SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
                .expect("seal");
        // Tamper signature by signing with rogue key.
        let transcript = build_signing_transcript(
            signed.network_id,
            signed.genesis_signer,
            signed.revision,
            signed.secret_generation,
            &signed.nonce,
            &signed.ciphertext,
        );
        signed.signature = rogue_key.sign(&transcript).to_bytes().to_vec();
        let err = signed
            .verify_and_decrypt(network_id, network_id.root, 1, &secret)
            .unwrap_err();
        assert_eq!(err, NetworkPolicyError::InvalidSignature);

        // Claiming a different genesis_signer also fails.
        signed.genesis_signer = VerifyingKeyId::from_bytes(*rogue_key.verifying_key().as_bytes());
        let err = signed
            .verify_and_decrypt(network_id, network_id.root, 1, &secret)
            .unwrap_err();
        assert_eq!(err, NetworkPolicyError::NonGenesisSigner);
    }

    #[test]
    fn register_rejects_stale_and_replayed_revisions() {
        let (genesis_key, network_id, secret, policy) = test_fixture();
        let mut reg = NetworkPolicyRegister::new(
            network_id,
            network_id.root,
            NetworkAccessPolicy::default_official(),
        )
        .expect("register init");

        let rev2 = SignedNetworkPolicy::seal(network_id, &genesis_key, 2, 1, &secret, &policy)
            .expect("rev 2");
        assert_eq!(reg.apply_if_newer(rev2.clone(), 1, &secret), Ok(true));
        assert_eq!(reg.current_revision(), 2);

        // Replaying revision 2 fails.
        assert_eq!(
            reg.apply_if_newer(rev2, 1, &secret),
            Err(NetworkPolicyError::StaleRevision {
                current: 2,
                incoming: 2,
            })
        );

        // Older revision 1 fails.
        let rev1 = SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
            .expect("rev 1");
        assert_eq!(
            reg.apply_if_newer(rev1, 1, &secret),
            Err(NetworkPolicyError::StaleRevision {
                current: 2,
                incoming: 1,
            })
        );
    }

    #[test]
    fn reseal_for_secret_rotation_increments_revision_and_reencrypts() {
        let (genesis_key, network_id, secret1, policy) = test_fixture();
        let rogue_key = SigningKey::generate();
        let secret2 = AdmissionSecret::from_saved([0xBB; 32]);

        let rev3 = SignedNetworkPolicy::seal(network_id, &genesis_key, 3, 1, &secret1, &policy)
            .expect("seal rev3");

        // Non-genesis cannot rotate.
        assert_eq!(
            rev3.reseal_for_secret_rotation(&rogue_key, &secret1, 2, &secret2),
            Err(NetworkPolicyError::NonGenesisSigner)
        );

        let rev4 = rev3
            .reseal_for_secret_rotation(&genesis_key, &secret1, 2, &secret2)
            .expect("reseal");
        assert_eq!(rev4.revision, 4);
        assert_eq!(rev4.secret_generation, 2);

        // Old secret fails on rotated policy.
        assert_eq!(
            rev4.verify_and_decrypt(network_id, network_id.root, 2, &secret1),
            Err(NetworkPolicyError::DecryptionFailed)
        );
        // New secret succeeds.
        let decrypted = rev4
            .verify_and_decrypt(network_id, network_id.root, 2, &secret2)
            .expect("decrypt rotated");
        assert_eq!(decrypted.revision, 4);
        assert_eq!(decrypted.custom_nodes.len(), 1);
    }

    #[test]
    fn project_snapshot_dto_masks_tokens_and_merges_probe_capabilities() {
        let (_, _, _, policy) = test_fixture();
        let mut probes = BTreeMap::new();
        probes.insert(
            "corp-relay".to_owned(),
            CustomNodeProbeResult {
                canonical_url: "https://relay.corp.example".to_owned(),
                token_supplied: true,
                detected_capabilities: BTreeSet::from([CustomNodeCapability::Observation]),
                relay_auth: Some(RelayAuthProbeOutcome::Authenticated),
                rtt_ms: Some(12),
                observed_addr: Some("203.0.113.5:51234".to_owned()),
                detail: None,
            },
        );
        let dto = project_snapshot_dto(&policy, 7, false, Some(&probes));
        assert_eq!(dto.revision, 7);
        assert!(!dto.editable_by_local);
        assert_eq!(dto.custom_nodes.len(), 1);
        assert!(dto.custom_nodes[0].has_auth_token);
        assert!(
            dto.custom_nodes[0]
                .capabilities
                .contains(&CustomNodeCapability::Observation)
        );

        let json = serde_json::to_string(&dto).expect("serialize dto");
        assert!(!json.contains("super-secret-relay-token-999"));
        assert!(json.contains("\"has_auth_token\":true"));
    }

    #[test]
    fn seal_rejects_invalid_policy_with_all_signaling_disabled() {
        let (genesis_key, network_id, secret, mut policy) = test_fixture();
        for rule in &mut policy.signaling {
            rule.enabled = false;
        }
        let err = SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
            .unwrap_err();
        assert_eq!(
            err,
            NetworkPolicyError::Validation(NetworkPolicyValidationError::AllSignalingDisabled)
        );
    }
}
