//! Credential-copy custody is independent of network roles. Offers and saved
//! receipts contain public proofs; private credential bytes travel only during
//! the explicitly confirmed delivery over an authenticated member connection.
use std::io;

use p2panda_core::{Hash, Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::management_auth::{ManagementAuth, NetworkAnchor};

/// Addressable devices, not a registry of who holds the genesis credential.
/// Only the selected host can check actual custody for this one operation.
pub fn confirmation_peers(auth: &ManagementAuth, local: VerifyingKey) -> Vec<VerifyingKey> {
    let mut peers = auth
        .effective_members()
        .map(|member| member.id)
        .filter(|id| *id != local)
        .collect::<Vec<_>>();
    peers.sort_by_key(|id| *id.as_bytes());
    peers
}

pub const CUSTODY_ALPN: &[u8] = b"miocube/credential-custody/1";
pub const MAX_CUSTODY_OFFERS: usize = 4096;
pub const CUSTODY_CHECK_SECONDS: u64 = 60;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustodyDescription {
    pub network: NetworkAnchor,
    pub source: VerifyingKey,
    pub source_authorization: Hash,
    pub recipient: VerifyingKey,
    pub recipient_authorization: Hash,
    pub nonce: [u8; 16],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustodyOffer {
    pub id: Hash,
    pub description: CustodyDescription,
    pub signature: Vec<u8>,
}
impl CustodyOffer {
    pub fn new(
        network: NetworkAnchor,
        auth: &ManagementAuth,
        source: VerifyingKey,
        recipient: VerifyingKey,
        root: &SigningKey,
    ) -> io::Result<Self> {
        if root.verifying_key() != network.root || source == recipient {
            return Err(rejected());
        }
        let description = CustodyDescription {
            network,
            source,
            source_authorization: auth
                .authorization_origin_at(source, &auth.tips(), false)
                .ok_or_else(rejected)?,
            recipient,
            recipient_authorization: auth
                .authorization_origin_at(recipient, &auth.tips(), false)
                .ok_or_else(rejected)?,
            nonce: rand::random(),
        };
        let statement = statement(b"offer", &description)?;
        let offer = Self {
            id: Hash::digest(&statement),
            description,
            signature: root.sign(&statement).to_bytes().to_vec(),
        };
        offer.check_current(network, auth)?;
        Ok(offer)
    }
    pub fn verify(&self, network: NetworkAnchor) -> io::Result<()> {
        let bytes = statement(b"offer", &self.description)?;
        if self.description.network != network
            || self.description.source == self.description.recipient
            || self.id != Hash::digest(&bytes)
            || !verify(network.root, &bytes, &self.signature)
        {
            return Err(rejected());
        }
        Ok(())
    }
    pub fn check_current(&self, network: NetworkAnchor, auth: &ManagementAuth) -> io::Result<()> {
        self.verify(network)?;
        let d = &self.description;
        if auth.authorization_origin_at(d.source, &auth.tips(), false)
            != Some(d.source_authorization)
            || auth.authorization_origin_at(d.recipient, &auth.tips(), false)
                != Some(d.recipient_authorization)
        {
            return Err(rejected());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustodyReceipt {
    pub offer: Hash,
    pub root_signature: Vec<u8>,
    pub recipient_signature: Vec<u8>,
}
impl CustodyReceipt {
    /// Adapters call this only after durable save and independent readback of
    /// the complete root plus canonical Create, never merely after receipt.
    pub fn saved(
        offer: &CustodyOffer,
        root: &SigningKey,
        recipient: &SigningKey,
    ) -> io::Result<Self> {
        if root.verifying_key() != offer.description.network.root
            || recipient.verifying_key() != offer.description.recipient
        {
            return Err(rejected());
        }
        let bytes = statement(b"saved", offer)?;
        Ok(Self {
            offer: offer.id,
            root_signature: root.sign(&bytes).to_bytes().to_vec(),
            recipient_signature: recipient.sign(&bytes).to_bytes().to_vec(),
        })
    }
    pub fn verify(&self, offer: &CustodyOffer) -> io::Result<()> {
        let bytes = statement(b"saved", offer)?;
        if self.offer != offer.id
            || !verify(offer.description.network.root, &bytes, &self.root_signature)
            || !verify(
                offer.description.recipient,
                &bytes,
                &self.recipient_signature,
            )
        {
            return Err(rejected());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustodyEntry {
    pub offer: CustodyOffer,
    pub accepted: bool,
    pub receipt: Option<CustodyReceipt>,
    /// Local recipient decision; retained across reopen and node backups.
    #[serde(default)]
    pub stopped: bool,
}
impl CustodyEntry {
    pub fn accept(&mut self) -> io::Result<()> {
        if self.stopped {
            return Err(rejected());
        }
        self.accepted = true;
        Ok(())
    }

    /// Completed offers are historical evidence, never another save request.
    pub fn delivery(&self) -> io::Result<Option<&CustodyReceipt>> {
        if let Some(receipt) = &self.receipt {
            return Ok(Some(receipt));
        }
        if !self.accepted || self.stopped {
            return Err(rejected());
        }
        Ok(None)
    }

    pub fn recipient_confirmed(&self) -> bool {
        self.accepted && (!self.stopped || self.receipt.is_some())
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct CustodyJournal {
    pub entries: Vec<CustodyEntry>,
}
impl CustodyJournal {
    /// Stopping custody cancels every outstanding incoming consent. A new
    /// offer can be accepted independently; old saved receipts remain evidence.
    pub fn stop_received(&mut self, recipient: VerifyingKey) {
        for entry in &mut self.entries {
            if entry.offer.description.recipient == recipient {
                entry.stopped = true;
            }
        }
    }
    pub fn verify(&self, network: NetworkAnchor) -> io::Result<()> {
        if self.entries.len() > MAX_CUSTODY_OFFERS {
            return Err(rejected());
        }
        let mut ids = std::collections::BTreeSet::new();
        for entry in &self.entries {
            entry.offer.verify(network)?;
            if !ids.insert(entry.offer.id) {
                return Err(rejected());
            }
            if let Some(receipt) = &entry.receipt {
                if !entry.accepted {
                    return Err(rejected());
                }
                receipt.verify(&entry.offer)?;
            }
        }
        Ok(())
    }
    pub fn get(&self, id: Hash) -> io::Result<&CustodyEntry> {
        self.entries
            .iter()
            .find(|e| e.offer.id == id)
            .ok_or_else(rejected)
    }
    pub fn get_mut(&mut self, id: Hash) -> io::Result<&mut CustodyEntry> {
        self.entries
            .iter_mut()
            .find(|e| e.offer.id == id)
            .ok_or_else(rejected)
    }
    pub fn retain(&mut self, offer: CustodyOffer) -> io::Result<()> {
        if let Ok(existing) = self.get(offer.id) {
            return if existing.offer == offer {
                Ok(())
            } else {
                Err(rejected())
            };
        }
        if self.entries.len() >= MAX_CUSTODY_OFFERS {
            return Err(rejected());
        }
        self.entries.push(CustodyEntry {
            offer,
            accepted: false,
            receipt: None,
            stopped: false,
        });
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustodyProbe {
    pub network: NetworkAnchor,
    pub member: VerifyingKey,
    pub member_authorization: Hash,
    pub challenge: [u8; 32],
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustodyProof {
    pub probe: CustodyProbe,
    pub signature: Vec<u8>,
}
impl CustodyProof {
    pub fn sign(probe: CustodyProbe, root: &SigningKey) -> io::Result<Self> {
        if root.verifying_key() != probe.network.root {
            return Err(rejected());
        }
        Ok(Self {
            signature: root
                .sign(&statement(b"possession", &probe)?)
                .to_bytes()
                .to_vec(),
            probe,
        })
    }
    pub fn verify(&self, probe: &CustodyProbe) -> io::Result<()> {
        if serde_json::to_vec(&self.probe)? != serde_json::to_vec(probe)?
            || !verify(
                probe.network.root,
                &statement(b"possession", probe)?,
                &self.signature,
            )
        {
            return Err(rejected());
        }
        Ok(())
    }
}

/// Result of authorizing a single stop. The host must durably consume the
/// check before (or atomically with) retiring the local copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustodyStop {
    ConfirmedOtherMember,
    ForcedWithoutConfirmation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustodyCheck {
    pub id: Hash,
    network: NetworkAnchor,
    local: VerifyingKey,
    checked_at: u64,
    proofs: Vec<CustodyProof>,
    observations: Vec<Value>,
}

impl CustodyCheck {
    pub fn new(
        network: NetworkAnchor,
        local: VerifyingKey,
        checked_at: u64,
        proofs: Vec<CustodyProof>,
        observations: Vec<Value>,
    ) -> Self {
        Self {
            id: Hash::digest(rand::random::<[u8; 32]>()),
            network,
            local,
            checked_at,
            proofs,
            observations,
        }
    }

    pub fn view(&self) -> Value {
        json!({"check":self.id,"network":self.network,"observations":self.observations,
            "confirmed_other_member":!self.proofs.is_empty(),"valid_for_seconds":CUSTODY_CHECK_SECONDS,
            "warning":"unconfirmed or offline members may still retain a copy; deletion can permanently lose genesis recovery if all copies are gone; an external card is not confirmed member custody"})
    }

    pub fn authorize_stop(
        &self,
        id: Hash,
        network: NetworkAnchor,
        local: VerifyingKey,
        now: u64,
        auth: &ManagementAuth,
        force_without_confirmed_copy: bool,
    ) -> io::Result<CustodyStop> {
        if self.id != id || self.network != network || self.local != local {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "custody check belongs to another operation",
            ));
        }
        if now
            .checked_sub(self.checked_at)
            .is_none_or(|age| age > CUSTODY_CHECK_SECONDS)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "custody check expired; check again before confirming deletion",
            ));
        }
        let tips = auth.tips();
        if self.proofs.iter().any(|proof| {
            let probe = &proof.probe;
            probe.network == network
                && probe.member != local
                && auth.authorization_origin_at(probe.member, &tips, false)
                    == Some(probe.member_authorization)
                && proof.verify(probe).is_ok()
        }) {
            Ok(CustodyStop::ConfirmedOtherMember)
        } else if force_without_confirmed_copy {
            Ok(CustodyStop::ForcedWithoutConfirmation)
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no recent confirmed member copy; explicit risk force-delete required",
            ))
        }
    }
}

fn statement(domain: &[u8], value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = b"miocube/credential-custody/1\0".to_vec();
    bytes.extend_from_slice(domain);
    bytes.push(0);
    bytes.extend(serde_json::to_vec(value)?);
    Ok(bytes)
}
fn verify(author: VerifyingKey, statement: &[u8], signature: &[u8]) -> bool {
    let Ok(bytes) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    author.verify(statement, &Signature::from_bytes(&bytes))
}
fn rejected() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "credential custody request is invalid or no longer current",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::group::{GroupAction, GroupMember};
    use p2panda_auth::{Access, GroupsExtensionArgs};
    use p2panda_core::Header;

    fn signed(
        signer: &SigningKey,
        root: VerifyingKey,
        action: GroupAction<VerifyingKey>,
        dependencies: Vec<Hash>,
    ) -> Vec<u8> {
        Header::<ManagementExtension>::builder()
            .build(
                signer,
                ManagementExtension {
                    version: 1,
                    log_id: rand::random(),
                    group: GroupsExtensionArgs {
                        group_id: root,
                        action,
                        dependencies,
                    },
                },
            )
            .encode()
    }

    fn checked_copy() -> (CustodyCheck, ManagementAuth, SigningKey, SigningKey) {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let local = admin.verifying_key();
        let member = SigningKey::generate().verifying_key();
        let create = signed(
            &root,
            root.verifying_key(),
            GroupAction::Create {
                initial_members: vec![
                    (
                        GroupMember::Individual(root.verifying_key()),
                        Access::manage(),
                    ),
                    (GroupMember::Individual(local), Access::manage()),
                ],
            },
            vec![],
        );
        let network = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&create),
        };
        let mut auth = ManagementAuth::replay(network, &[create]).unwrap();
        let add = signed(
            &admin,
            network.root,
            GroupAction::Add {
                member: GroupMember::Individual(member),
                access: Access::read(),
            },
            auth.tips(),
        );
        let probe = CustodyProbe {
            network,
            member,
            member_authorization: auth.accept(&add).unwrap(),
            challenge: [1; 32],
        };
        let proof = CustodyProof::sign(probe, &root).unwrap();
        (
            CustodyCheck::new(network, local, 100, vec![proof], vec![]),
            auth,
            root,
            admin,
        )
    }

    #[test]
    fn only_a_fresh_matching_check_can_authorize_stop_even_with_force() {
        let (check, auth, _, _) = checked_copy();
        for force in [false, true] {
            for now in [100, 160] {
                assert_eq!(
                    check
                        .authorize_stop(check.id, check.network, check.local, now, &auth, force)
                        .unwrap(),
                    CustodyStop::ConfirmedOtherMember
                );
            }
            for now in [99, 161] {
                assert!(
                    check
                        .authorize_stop(check.id, check.network, check.local, now, &auth, force)
                        .is_err()
                );
            }
        }
        let other_network = NetworkAnchor {
            genesis: Hash::digest(b"another Create"),
            ..check.network
        };
        for (id, network, local) in [
            (Hash::digest(b"another check"), check.network, check.local),
            (check.id, other_network, check.local),
            (check.id, check.network, check.proofs[0].probe.member),
        ] {
            assert!(
                check
                    .authorize_stop(id, network, local, 100, &auth, true)
                    .is_err()
            );
        }
    }

    #[test]
    fn unconfirmed_observations_require_explicit_force_and_a_fresh_check() {
        let (mut check, auth, _, _) = checked_copy();
        check.proofs.clear();
        check
            .observations
            .push(json!({"status":"unconfirmed_unreachable"}));
        let stop = |now, force| {
            check.authorize_stop(check.id, check.network, check.local, now, &auth, force)
        };
        assert!(stop(160, false).is_err());
        assert_eq!(
            stop(160, true).unwrap(),
            CustodyStop::ForcedWithoutConfirmation
        );
        assert!(stop(161, true).is_err());
        assert!(stop(99, true).is_err());
    }

    #[test]
    fn confirmation_rechecks_signature_other_member_and_current_grant() {
        let (mut check, mut auth, root, admin) = checked_copy();
        let original = check.proofs[0].clone();
        let confirmed = |check: &CustodyCheck, auth: &ManagementAuth| {
            check
                .authorize_stop(check.id, check.network, check.local, 100, auth, false)
                .is_ok()
        };
        check.proofs[0].signature[0] ^= 1;
        assert!(!confirmed(&check, &auth));
        let local_probe = CustodyProbe {
            member: check.local,
            member_authorization: check.network.genesis,
            ..original.probe.clone()
        };
        check.proofs[0] = CustodyProof::sign(local_probe, &root).unwrap();
        assert!(!confirmed(&check, &auth));

        let member = GroupMember::Individual(original.probe.member);
        check.proofs[0] = original;
        for action in [
            GroupAction::Remove { member },
            GroupAction::Add {
                member,
                access: Access::read(),
            },
        ] {
            let record = signed(&admin, check.network.root, action, auth.tips());
            auth.accept(&record).unwrap();
            assert!(!confirmed(&check, &auth));
        }
    }
}
