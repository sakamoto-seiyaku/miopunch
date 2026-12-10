//! Browser platform adapter for the native manual-admission wire protocol.
//! Signatures, membership policy, SCRAM and TLS remain the shared implementations.
use crate::applied_history::AppliedHistory;
use crate::connection_coordinator::ControlFailure;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use crate::control_protocol::{AuthenticatedControl, ControlOwner, OwnedControl};
use iroh::endpoint::{
    BeforeConnectOutcome, ControlExchange, ControlHandle, ControlMessageFormat, EndpointHooks,
    RestrictedEndpoint,
};
use iroh::endpoint::{
    CongestionControl, Connection, RecvStream, RelayResourcePolicy, RelayResourceUse, SendStream,
};
use iroh::{Endpoint, EndpointAddr, RelayMode, RelayUrl, endpoint::presets};
use iroh_base::SecretKey;
use p2panda_auth::Access;
use p2panda_core::{Hash, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::admission_progress::{AdmissionAttempt, AdmissionReceipt, ApplicationProgress};
use crate::admission_proof::{AdmissionScope, AdmissionSecret, BootstrapProof};
use crate::admission_rotation_wire::{ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN};
use crate::connection_coordinator::ADMISSION_RECEIPT_ALPN;
use crate::device_name::{DeviceAlias, DeviceNaming, with_display_name};
use crate::device_protocol::{DEPARTURE_ALPN, REMOVAL_ALPN};
use crate::management_auth::{ManagementAuth, NetworkAnchor};

const REPLICA_ALPN: &[u8] = crate::connection_coordinator::REPLICA_ALPN;
const REQUEST_ALPN: &[u8] = crate::connection_coordinator::ADMISSION_REQUEST_ALPN;
const PRECODE_REQUEST_ALPN: &[u8] = crate::connection_coordinator::PRECODE_REQUEST_ALPN;
fn is_request_alpn(alpn: &[u8]) -> bool {
    crate::connection_coordinator::SessionPurpose::from_alpn(alpn)
        == Some(crate::connection_coordinator::SessionPurpose::AdmissionRequest)
}
fn tracks_request_diagnostics(alpn: &[u8]) -> bool {
    matches!(alpn, REQUEST_ALPN | PRECODE_REQUEST_ALPN)
}
fn requires_member_proof(alpn: &[u8]) -> bool {
    !is_request_alpn(alpn)
        && !matches!(
            alpn,
            crate::service_policy::GUEST_ALPN
                | crate::device_operation::DEVICE_RESULT_ALPN
                | DEPARTURE_ALPN
                | REMOVAL_ALPN
                | device_recovery::RECOVERY_ALPN
                | ROTATION_DELIVERY_ALPN
        )
}
fn credential_bound_control(alpn: &[u8]) -> bool {
    // Recovery proves the root on this TLS session. Saving its newly received
    // admission secret must not close the session before SAVE/DONE completes.
    !is_request_alpn(alpn)
        && !matches!(
            alpn,
            crate::management_recovery_wire::RECOVERY_ALPN
                | ADMISSION_ROTATION_ALPN
                | ROTATION_DELIVERY_ALPN
        )
}
const BUSINESS_ALPN: &[u8] = crate::connection_coordinator::MEMBER_ALPN;
const TIMEOUT: Duration = Duration::from_secs(12);
type Records = Vec<(Vec<u8>, Option<Vec<u8>>)>;

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = acquireNode)]
    async fn acquire_node() -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name = releaseNode)]
    fn release_node(token: u32);
    #[wasm_bindgen(catch, js_name = releaseNodeAndWait)]
    async fn release_node_and_wait(token: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = readNode)]
    async fn read_node_parts(token: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = cacheNode)]
    fn cache_node(token: u32, version: &str, raw: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = saveNode)]
    async fn save_node(token: u32, previous: JsValue, next: String) -> Result<JsValue, JsValue>;
}

// Storage journals contain the original baseline plus append-only originals.
// Decode with the same serde types used for ordinary snapshots and backups;
// JavaScript must not round the node's u64 fields while hydrating them.
async fn read_node(token: u32) -> Result<JsValue, JsValue> {
    let stored = read_node_parts(token).await?;
    if stored.is_null() || stored.is_string() {
        return Ok(stored);
    }
    let part = |name: &str| -> Result<String, JsValue> {
        js_sys::Reflect::get(&stored, &JsValue::from_str(name))?
            .as_string()
            .ok_or_else(|| error("browser replica history corrupt"))
    };
    #[derive(Deserialize)]
    struct Originals(#[serde(with = "crate::management_record::stored_records")] Records);
    let mut saved: SavedNode = serde_json::from_str(&part("base")?).map_err(error)?;
    let Originals(records) = serde_json::from_str(&part("records")?).map_err(error)?;
    for record in records {
        saved.records.push(record);
    }
    saved.pending = serde_json::from_str(&part("pending")?).map_err(error)?;
    let raw = serde_json::to_string(&saved).map_err(error)?;
    cache_node(token, &part("version")?, &raw)?;
    Ok(JsValue::from_str(&raw))
}

fn error(value: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&value.to_string())
}
fn rejected() -> JsValue {
    error("admission rejected or materials incomplete")
}
fn admission_timeout() -> JsValue {
    error("admission attempt timed out; durable progress retained")
}

struct Lease(u32);
impl Drop for Lease {
    fn drop(&mut self) {
        release_node(self.0);
    }
}

/// Each strict transaction publishes one coherent node view. Replica receipt
/// appends originals; authorization and secret retain their distinct commits.
#[derive(Clone, Serialize, Deserialize)]
struct SavedNode {
    version: u8,
    key: [u8; 32],
    invitation: Option<Vec<u8>>,
    request: [u8; 16],
    records: AppliedHistory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_history: Option<crate::admission_history_wire::HistoryCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rotation_history: Option<crate::admission_history_wire::HistoryCheckpoint>,
    authorization: Option<Hash>,
    generation: u64,
    secret: Option<[u8; 32]>,
    #[serde(flatten)]
    device_naming: DeviceNaming,
    // Both startup and offline replacement decode through this storage field.
    // The string returned by read_node remains the unmodified CAS token.
    #[serde(default, deserialize_with = "crate::config_contract::decode_saved_configuration")]
    resources: Option<Configuration>,
    #[serde(default)]
    pending: Records,
    #[serde(default)]
    precode: Option<[u8; 32]>,
    #[serde(default)]
    codes: Vec<admission::Code>,
    #[serde(default)]
    approvals: Vec<admission::Approval>,
    #[serde(default)]
    creator_seed: Option<[u8; 32]>,
    #[serde(default)]
    recovery_exported: bool,
    #[serde(default)]
    recovery_saved: bool,
    #[serde(default)]
    manual_rejected: bool,
    #[serde(default)]
    confirmed_admission: Option<AdmissionAttempt>,
    #[serde(default)]
    complete_invitation: Option<crate::client_invitation::ClientInvitation>,
    #[serde(default)]
    services: crate::saved_services::SavedServices,
    #[serde(default)]
    guest: Option<crate::service_policy::GuestInvitation>,
    #[serde(default)]
    operations: device_management::SavedOperations,
    #[serde(default)]
    custody: crate::credential_custody::CustodyJournal,
    #[serde(default)]
    custody_check: Option<device_custody::CustodyCheck>,
    #[serde(default)]
    recovery: Option<device_recovery::BrowserRecovery>,
    #[serde(default)]
    served_recoveries: Vec<device_recovery::ServedRecovery>,
    #[serde(default)]
    replacement_source: Option<node_replacement::SourcePause>,
    #[serde(default)]
    restored: Option<crate::node_backup::RestoredNode>,
    #[serde(default)]
    portable_settings: Option<crate::node_backup::PortableSettings>,
    #[serde(default)]
    material_generations: Vec<crate::node_control_backup::MaterialGeneration>,
    #[serde(default)]
    native_rotation: crate::node_control_backup::NativeRotationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rotation: Option<rotation::RotationState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    migration: Option<migration::SavedMigration>,
}

#[derive(Clone, Copy)]
struct Invitation {
    anchor: NetworkAnchor,
    contact: iroh_base::EndpointId,
}

struct AuthorizedAdmission {
    binding: crate::admission_history_wire::HistoryBinding,
    authorization: Hash,
    records: Records,
    paged: bool,
    verified: Option<ManagementAuth>,
}
impl Invitation {
    fn decode(bytes: &[u8]) -> Result<Self, JsValue> {
        if bytes.len() != 96 {
            return Err(rejected());
        }
        Ok(Self {
            anchor: NetworkAnchor {
                root: VerifyingKey::from_bytes(&bytes[..32].try_into().unwrap()).map_err(error)?,
                genesis: Hash::from_bytes(bytes[32..64].try_into().unwrap()),
            },
            contact: iroh_base::EndpointId::from_bytes(&bytes[64..].try_into().unwrap())
                .map_err(error)?,
        })
    }
}

impl SavedNode {
    fn fresh(key: [u8; 32]) -> Self {
        Self {
            version: 1,
            key,
            invitation: None,
            request: rand::random(),
            records: AppliedHistory::default(),
            admission_history: None,
            rotation_history: None,
            authorization: None,
            generation: 0,
            secret: None,
            device_naming: DeviceNaming::default(),
            resources: None,
            pending: Vec::new(),
            precode: None,
            codes: Vec::new(),
            approvals: Vec::new(),
            creator_seed: None,
            recovery_exported: false,
            recovery_saved: false,
            manual_rejected: false,
            confirmed_admission: None,
            complete_invitation: None,
            services: Default::default(),
            guest: None,
            operations: Default::default(),
            custody: Default::default(),
            custody_check: None,
            recovery: None,
            served_recoveries: Vec::new(),
            replacement_source: None,
            restored: None,
            portable_settings: None,
            material_generations: Vec::new(),
            native_rotation: Default::default(),
            rotation: None,
            migration: None,
        }
    }

    fn admission_request_id(&self) -> [u8; 16] {
        self.precode.map_or(self.request, |token| {
            crate::admission_request_id::precode_request_id(self.request, token)
        })
    }

    fn admission_attempt(&self) -> Option<AdmissionAttempt> {
        if self.invitation.is_none()
            || self.guest.is_some()
            || (self.confirmed_admission.is_none()
                && (self.creator_seed.is_some()
                    || self.recovery.is_some()
                    || self.restored.is_some()))
        {
            return None;
        }
        let request_id = self.admission_request_id();
        let progress = if self.manual_retry_stopped() {
            ApplicationProgress::Rejected
        } else {
            match self.confirmed_admission {
                Some(attempt) if attempt.request_id == request_id => attempt.progress,
                Some(_) => ApplicationProgress::Created,
                None if self.secret.is_some() => ApplicationProgress::Complete,
                None if self.authorization.is_some() => ApplicationProgress::Authorized,
                None => ApplicationProgress::Created,
            }
        };
        Some(AdmissionAttempt {
            request_id,
            progress,
        })
    }

    fn record_admission_progress(&mut self, progress: ApplicationProgress) {
        let request_id = self.admission_request_id();
        let progress = self
            .admission_attempt()
            .map_or(progress, |old| old.progress.max(progress));
        self.confirmed_admission = Some(AdmissionAttempt {
            request_id,
            progress,
        });
    }

    fn reset_admission_progress(&mut self) {
        self.admission_history = None;
        self.confirmed_admission = Some(AdmissionAttempt {
            request_id: self.admission_request_id(),
            progress: ApplicationProgress::Created,
        });
    }

    fn request_alpn(&self) -> &'static [u8] {
        if self.precode.is_some() {
            PRECODE_REQUEST_ALPN
        } else {
            REQUEST_ALPN
        }
    }

    async fn write_admission_request(&self, exchange: &ControlExchange) -> Result<u8, JsValue> {
        let mut binding = self.invitation.clone().ok_or_else(rejected)?;
        binding.extend_from_slice(&self.admission_request_id());
        let binding = binding.try_into().map_err(|_| rejected())?;
        let local = self.identity();
        crate::admission_request_wire::write(
            exchange,
            &binding,
            local,
            self.precode,
            self.device_naming.names.record(local),
        )
        .await
        .map_err(error)?;
        Ok(recv_fixed::<1>(exchange).await?[0])
    }

    async fn authorized_admission<Fut>(
        &self,
        exchange: &ControlExchange,
        status: u8,
        persist: impl FnMut(crate::admission_history_wire::HistoryCheckpoint) -> Fut,
    ) -> Result<AuthorizedAdmission, JsValue>
    where
        Fut: std::future::Future<Output = std::io::Result<()>>,
    {
        let generation = u64::from_be_bytes(recv_fixed::<8>(exchange).await?);
        if generation < self.generation || generation > i64::MAX as u64 {
            return Err(rejected());
        }
        let invitation = self.invitation()?;
        let binding = crate::admission_history_wire::HistoryBinding {
            anchor: invitation.anchor,
            provider: *invitation.contact.as_bytes(),
            request: self.admission_request_id(),
            generation,
        };
        let (authorization, records, verified) = crate::admission_history_wire::receive(
            exchange,
            status,
            binding,
            self.admission_history.clone(),
            persist,
        )
        .await
        .map_err(error)?;
        Ok(AuthorizedAdmission {
            binding,
            authorization,
            records,
            paged: status == crate::admission_history_wire::PAGED_HISTORY,
            verified,
        })
    }

    fn save_admission_history(
        &mut self,
        checkpoint: crate::admission_history_wire::HistoryCheckpoint,
    ) -> Result<(), JsValue> {
        let invitation = self.invitation()?;
        if checkpoint.binding.anchor != invitation.anchor
            || checkpoint.binding.provider != *invitation.contact.as_bytes()
            || checkpoint.binding.request != self.admission_request_id()
            || checkpoint.binding.generation < self.generation
        {
            return Err(rejected());
        }
        self.admission_history = Some(checkpoint);
        Ok(())
    }

    fn with_verified_management_history(
        &self,
        records: Records,
        verified: Option<ManagementAuth>,
        anchor: NetworkAnchor,
    ) -> Result<Self, JsValue> {
        if self.records.starts_with(&records) && self.pending.is_empty() {
            return Ok(self.clone());
        }
        if let Some(verified) = verified.filter(|_| records.starts_with(self.records.as_slice())) {
            let mut next = self.clone();
            next.records = records.into();
            next.records.remember_verified(anchor, verified);
            if next.pending.is_empty() {
                Ok(next)
            } else {
                next.merge_records(Vec::new())
            }
        } else {
            self.merge_records(records)
        }
    }

    fn with_authorized_admission(&self, history: AuthorizedAdmission) -> Result<Self, JsValue> {
        let invitation = self.invitation()?;
        if history.binding.anchor != invitation.anchor
            || history.binding.provider != *invitation.contact.as_bytes()
            || history.binding.request != self.admission_request_id()
            || history.binding.generation < self.generation
        {
            return Err(rejected());
        }
        let AuthorizedAdmission {
            binding,
            authorization,
            records,
            paged,
            verified,
        } = history;
        let generation = binding.generation;
        let checkpoint = if paged {
            Some(
                self.admission_history
                    .clone()
                    .filter(|saved| {
                        saved.binding == binding
                            && saved.authorization == authorization
                            && saved.complete
                            && saved.records.len() == records.len()
                    })
                    .ok_or_else(rejected)?,
            )
        } else {
            None
        };
        let mut next =
            self.with_verified_management_history(records, verified, invitation.anchor)?;
        next.admission_history = checkpoint;
        next.authorization = Some(authorization);
        next.generation = generation;
        if self.authorization != next.authorization || self.generation != generation {
            next.secret = None;
        }
        let auth = next.verify()?.ok_or_else(rejected)?;
        let provider =
            VerifyingKey::from_bytes(next.invitation()?.contact.as_bytes()).map_err(error)?;
        if !auth.nodes().contains(&(provider, Access::manage()))
            || !auth.membership_authorization_valid(authorization, next.identity())
        {
            return Err(rejected());
        }
        next.confirmed_admission = Some(AdmissionAttempt {
            request_id: self.admission_request_id(),
            progress: if next.secret.is_some() {
                ApplicationProgress::Complete
            } else {
                ApplicationProgress::Authorized
            },
        });
        Ok(next)
    }

    fn with_admission_secret(&self, material: [u8; 40]) -> Result<Self, JsValue> {
        if u64::from_be_bytes(material[..8].try_into().unwrap()) != self.generation {
            return Err(rejected());
        }
        let mut next = self.clone();
        next.secret = Some(material[8..].try_into().unwrap());
        next.record_admission_progress(ApplicationProgress::Complete);
        Ok(next)
    }

    fn admission_receipt(&self) -> Result<AdmissionReceipt, JsValue> {
        Ok(AdmissionReceipt {
            genesis: self.invitation()?.anchor.genesis,
            request_id: self.admission_request_id(),
            authorization: self.authorization.ok_or_else(rejected)?,
        })
    }

    fn pending_admission_receipt(&self) -> Result<String, JsValue> {
        let receipt = self.admission_receipt()?;
        serde_json::to_string(&(hex::encode(receipt.encode()), self.invitation()?.contact))
            .map_err(error)
    }

    fn manual_retry_stopped(&self) -> bool {
        self.precode.is_none() && self.manual_rejected
    }

    fn identity(&self) -> VerifyingKey {
        p2panda_core::SigningKey::from_bytes(&self.key).verifying_key()
    }
    fn invitation(&self) -> Result<Invitation, JsValue> {
        Invitation::decode(self.invitation.as_ref().ok_or_else(rejected)?)
    }

    /// Read the signed authorization projection. Startup and ordinary writes
    /// validate the complete node; incremental receipt checks its new originals
    /// before publication. Pending input and unrelated journals grant no access.
    fn management_view(&self) -> Result<Option<Arc<ManagementAuth>>, JsValue> {
        if self.records.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            self.records
                .verified_arc(self.invitation()?.anchor)
                .map_err(error)?
                .clone(),
        ))
    }

    fn verify(&self) -> Result<Option<Arc<ManagementAuth>>, JsValue> {
        self.verify_ledger()?;
        if crate::management_record::history_page(&self.pending)
            .map_err(error)?
            .len()
            != self.pending.len()
        {
            return Err(error(
                "unresolved management history exceeds the pending limit",
            ));
        }
        if let Some(full) = &self.complete_invitation {
            full.encode().map_err(error)?;
            let precode = full.precode_bytes().map_err(error)?;
            if self.invitation.as_deref() != Some(full.material_bytes().map_err(error)?.as_slice())
                || precode.as_deref().map(|bytes| &bytes[96..])
                    != self.precode.as_ref().map(|token| token.as_slice())
            {
                return Err(rejected());
            }
        }
        if self.version != 1 || self.generation > i64::MAX as u64 {
            return Err(rejected());
        }
        if self.records.is_empty() {
            if self.secret.is_some() || self.authorization.is_some() || !self.services.is_empty() {
                return Err(rejected());
            }
            if let Some(bytes) = &self.invitation {
                let invitation = Invitation::decode(bytes)?;
                if self.creator_seed.is_some_and(|s| {
                    SigningKey::from_bytes(&s).verifying_key() != invitation.anchor.root
                }) {
                    return Err(rejected());
                }
                self.verify_device_recovery()?;
            }
            if !self.operations.entries.is_empty()
                || !self.custody.entries.is_empty()
                || self.restored.is_some()
                || self.replacement_source.is_some()
            {
                return Err(rejected());
            }
            return Ok(None);
        }
        let invitation = self.invitation()?;
        self.operations.verify(invitation.anchor).map_err(error)?;
        self.custody.verify(invitation.anchor).map_err(error)?;
        if let Some(source) = &self.replacement_source {
            source.package.verify().map_err(error)?;
            if source.package.identity != self.identity()
                || source.package.network != invitation.anchor
            {
                return Err(rejected());
            }
        }
        if let Some(restored) = &self.restored {
            restored
                .verify(self.identity(), invitation.anchor)
                .map_err(error)?;
        }
        self.verify_device_recovery()?;
        if self.recovery_saved && !self.recovery_exported
            || self.creator_seed.is_some_and(|seed| {
                p2panda_core::SigningKey::from_bytes(&seed).verifying_key()
                    != invitation.anchor.root
            })
        {
            return Err(rejected());
        }
        for (header, body) in &self.pending {
            crate::management_auth::decode_complete(header, body.as_deref(), invitation.anchor)
                .map_err(error)?;
        }
        let auth = self
            .records
            .verified_arc(invitation.anchor)
            .map_err(error)?;
        if Hash::digest(&self.records[0].0) != invitation.anchor.genesis {
            return Err(rejected());
        }
        self.services
            .access(&self.records, invitation.anchor, self.identity(), auth)
            .map_err(error)?;
        if let Some(guest) = &self.guest {
            guest.encode().map_err(error)?;
            if guest.anchor != invitation.anchor {
                return Err(rejected());
            }
        }
        Ok(Some(auth.clone()))
    }
    fn stage(&self) -> &'static str {
        if self.replacement_source.is_some() {
            return "ReplacementPaused";
        }
        if self.restored.as_ref().is_some_and(|r| r.receipt.is_none()) {
            return "RestoringAuthorization";
        }
        if self.recovery.as_ref().is_some_and(|r| !r.complete) {
            return "AwaitingManagementRecovery";
        }
        if self.guest.is_some() {
            return self.guest_stage();
        }
        if self.creator_seed.is_some() && !self.recovery_saved {
            "AwaitingRecoverySave"
        } else if self.authorization.is_none() && self.manual_retry_stopped() {
            "Rejected"
        } else if self.authorization.is_none() {
            "AwaitingApproval"
        } else if self.management_view().ok().flatten().is_some_and(|auth| {
            !auth.membership_authorization_valid(self.authorization.unwrap(), self.identity())
        }) {
            "Removed"
        } else if self.secret.is_none() {
            "PendingMaterials"
        } else {
            "Complete"
        }
    }

    fn public_status(&self, pairing: bool, running: bool) -> serde_json::Value {
        let anchor = self.invitation().ok().map(|i| i.anchor);
        let stage = if pairing && self.complete_invitation.is_none() {
            "Pairing"
        } else {
            self.stage()
        };
        with_display_name(
            serde_json::json!({
                "id": self.identity().to_string(), "stage": stage,
                "network": anchor.map(|a| a.root.to_string()), "genesis": anchor.map(|a| a.genesis.to_string()),
                "recovery_exported": self.recovery_exported,
                "recovery_saved": self.creator_seed.is_none() || self.recovery_saved,
                "admission_attempt": if pairing { None } else { self.admission_attempt().map(|attempt| attempt.public_json()) },
                "admission_history": self.admission_history.as_ref().filter(|_| self.recovery.is_none()).map(|history| serde_json::json!({
                    "request_id":hex::encode(history.binding.request), "provider":hex::encode(history.binding.provider),
                    "generation":history.binding.generation, "authorization":history.authorization.to_string(),
                    "records":history.records.len(), "complete":history.complete,
                })),
                "automatic_retry": !self.manual_retry_stopped() && stage != "Removed", "authorization_saved": self.authorization.is_some(),
                "secret_saved": self.secret.is_some(), "running": running
            }),
            self.device_naming.names.name(self.identity()),
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct IrcConfiguration {
    facility: crate::irc_datagram::IrcFacility,
    profile: crate::irc_datagram::Profile,
}
fn rtc_enabled_by_default() -> bool {
    true
}
fn legacy_resource_replacement() -> bool {
    // Older snapshots stored only the selected vectors. Preserve that saved
    // allow-list conservatively when no explicit preference marker exists.
    true
}

#[derive(Clone, Serialize, Deserialize)]
struct Configuration {
    #[serde(default = "rtc_enabled_by_default")]
    rtc_enabled: bool,
    #[serde(default)]
    member_data: Option<MemberDataConfiguration>,
    #[serde(default)]
    member_data_relay_disabled: bool,
    #[serde(default)]
    path_selection: crate::path_selection::PathSelectionPolicy,
    #[serde(default)]
    congestion_control: CongestionControl,
    relays: Vec<String>,
    disabled: Vec<String>,
    #[serde(default)]
    resource_permissions: ResourcePermissions,
    #[serde(default = "legacy_resource_replacement")]
    relay_replacement: bool,
    #[serde(default = "legacy_resource_replacement")]
    mqtt_replacement: bool,
    #[serde(default = "legacy_resource_replacement")]
    irc_replacement: bool,
    #[serde(default)]
    mqtt: Vec<crate::mqtt_datagram::MqttFacility>,
    #[serde(default)]
    contact_routes: Vec<ContactRoute>,
    #[serde(default)]
    maintenance: BrowserMaintenancePolicy,
    #[serde(default)]
    business_channel: crate::forwarding::ChannelPolicy,
    #[serde(default)]
    irc: Vec<IrcConfiguration>,
    #[cfg(feature = "rtc-probe")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rtc_ice: Option<crate::rtc_ice_profile::RtcIceProfile>,
}

use crate::config_contract::{ResourcePermissions, ResourceUse};

type RelayPermissions = Arc<RwLock<BTreeSet<String>>>;

use crate::maintenance_policy::MaintenancePolicy as BrowserMaintenancePolicy;

#[derive(Clone, Serialize, Deserialize)]
struct ContactRoute {
    contact: String,
    facility: String,
    address: String,
}
#[derive(Clone)]
struct RuntimeContactRoute {
    contact: iroh_base::EndpointId,
    address: iroh_base::CustomAddr,
}

fn target_address(
    target: iroh_base::EndpointId,
    relays: &[RelayUrl],
    routes: &[RuntimeContactRoute],
) -> EndpointAddr {
    let mut address = EndpointAddr::new(target);
    address
        .addrs
        .extend(relays.iter().cloned().map(iroh_base::TransportAddr::Relay));
    address.addrs.extend(
        routes
            .iter()
            .filter(|route| route.contact == target)
            .map(|route| iroh_base::TransportAddr::Custom(route.address.clone())),
    );
    address
}

impl Configuration {
    fn allowed_relays(&self) -> Result<Vec<RelayUrl>, JsValue> {
        crate::config_contract::effective_relays(
            &self.resource_permissions,
            &self.relays,
            &self.disabled,
        )
        .map_err(error)
    }

    fn allows_member_data_relay(&self) -> bool {
        !self.member_data_relay_disabled && self.resource_permissions.enabled(ResourceUse::DataRelay)
    }

    fn allows_signaling_mapping(&self, native: &str, wss: &str, logical_id: &str) -> bool {
        self.resource_permissions.allows(wss, ResourceUse::Signaling, true, &self.disabled)
            && !self.resource_permissions.denied(native, ResourceUse::Signaling)
            && !self.resource_permissions.denied(logical_id, ResourceUse::Signaling)
    }

    fn allows_mqtt(&self, facility: &crate::mqtt_datagram::MqttFacility) -> bool {
        facility.check_allowed(&self.disabled).is_ok()
            && self.allows_signaling_mapping(&facility.native_url, &facility.wss_url, &facility.logical_id)
    }

    fn allows_irc(&self, facility: &crate::irc_datagram::IrcFacility) -> bool {
        facility.check_allowed(&self.disabled).is_ok()
            && self.allows_signaling_mapping(&facility.native_url, &facility.wss_url, &facility.logical_id)
    }

    fn validate_signaling(&self) -> Result<(), JsValue> {
        if self.mqtt.len() + self.irc.len() > 16 || self.contact_routes.len() > 64 {
            return Err(error("too many MQTT resources or contact routes"));
        }
        let mut logical_ids = std::collections::BTreeSet::new();
        for facility in &self.mqtt {
            facility.validate().map_err(error)?;
            if !logical_ids.insert(&facility.logical_id) {
                return Err(error("duplicate MQTT logical facility"));
            }
        }
        for entry in &self.irc {
            entry.facility.validate().map_err(error)?;
            entry.profile.validate().map_err(error)?;
            if !logical_ids.insert(&entry.facility.logical_id) {
                return Err(error("duplicate signaling logical facility"));
            }
        }
        self.runtime_contact_routes(None)?;
        Ok(())
    }

    fn runtime_contact_routes(
        &self,
        target: Option<iroh_base::EndpointId>,
    ) -> Result<Vec<RuntimeContactRoute>, JsValue> {
        let mut contact_routes = Vec::new();
        let target = target.map(|target| target.to_string());
        for route in self.contact_routes.iter().filter(|route| {
            target
                .as_ref()
                .is_none_or(|target| &route.contact == target)
        }) {
            let contact = route
                .contact
                .parse::<iroh_base::EndpointId>()
                .map_err(error)?;
            let bytes = hex::decode(&route.address).map_err(error)?;
            let addr = if let Some(facility) = self
                .mqtt
                .iter()
                .find(|item| item.logical_id == route.facility)
            {
                let addr =
                    iroh_base::CustomAddr::from_parts(crate::mqtt_datagram::TRANSPORT_ID, &bytes);
                crate::mqtt_datagram::route_from_addr(
                    &addr,
                    Some(facility.service_tag().map_err(error)?),
                )
                .map_err(error)?;
                addr
            } else if let Some(entry) = self
                .irc
                .iter()
                .find(|item| item.facility.logical_id == route.facility)
            {
                let addr =
                    iroh_base::CustomAddr::from_parts(crate::irc_datagram::TRANSPORT_ID, &bytes);
                crate::irc_datagram::route_from_addr(
                    &addr,
                    entry.facility.service_tag().map_err(error)?,
                )
                .map_err(error)?;
                addr
            } else {
                return Err(error("contact route has no trusted facility"));
            };
            if !self.mqtt.iter().any(|facility| {
                facility.logical_id == route.facility
                    && self.allows_mqtt(facility)
            }) && !self.irc.iter().any(|entry| {
                entry.facility.logical_id == route.facility
                    && self.allows_irc(&entry.facility)
            }) {
                continue;
            }
            contact_routes.push(RuntimeContactRoute {
                contact,
                address: addr,
            });
        }
        Ok(contact_routes)
    }
}

impl SavedNode {
    fn address_for(&self, target: iroh_base::EndpointId) -> Result<EndpointAddr, JsValue> {
        let address = self.service_address_for(target)?;
        if address.addrs.is_empty() {
            return Err(error("temporarily unreachable: no allowed contact route"));
        }
        Ok(address)
    }

    fn service_address_for(&self, target: iroh_base::EndpointId) -> Result<EndpointAddr, JsValue> {
        let resources = self.resources.as_ref().ok_or_else(rejected)?;
        Ok(target_address(
            target,
            &resources.allowed_relays()?,
            &resources.runtime_contact_routes(Some(target))?,
        ))
    }
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            rtc_enabled: true,
            member_data: None,
            member_data_relay_disabled: false,
            path_selection: crate::path_selection::PathSelectionPolicy::default(),
            congestion_control: CongestionControl::default(),
            relays: iroh::defaults::prod::default_relay_map()
                .urls::<Vec<_>>()
                .into_iter()
                .map(|url| url.to_string())
                .collect(),
            disabled: Vec::new(),
            resource_permissions: Default::default(),
            relay_replacement: false,
            mqtt_replacement: false,
            irc_replacement: false,
            mqtt: Vec::new(),
            irc: Vec::new(),
            contact_routes: Vec::new(),
            maintenance: BrowserMaintenancePolicy::default(),
            business_channel: crate::forwarding::ChannelPolicy::default(),
            #[cfg(feature = "rtc-probe")]
            rtc_ice: None,
        }
    }
}
#[derive(Deserialize)]
struct ConfigurationInput {
    host_device_name: Option<String>,
    member_data: Option<MemberDataConfiguration>,
    member_data_relay_disabled: Option<bool>,
    path_selection: Option<crate::path_selection::PathSelectionPolicy>,
    congestion_control: Option<CongestionControl>,
    rtc_enabled: Option<bool>,
    relays: Option<Vec<String>>,
    disabled: Option<Vec<String>>,
    resource_permissions: Option<ResourcePermissions>,
    mqtt: Option<Vec<crate::mqtt_datagram::MqttFacility>>,
    irc: Option<Vec<IrcConfiguration>>,
    contact_routes: Option<Vec<ContactRoute>>,
    maintenance: Option<BrowserMaintenancePolicy>,
    business_channel: Option<crate::forwarding::ChannelPolicy>,
    #[cfg(feature = "rtc-probe")]
    rtc_ice: Option<crate::rtc_ice_profile::RtcIceProfile>,
}

fn origin(value: &str) -> Result<String, JsValue> {
    let url: RelayUrl = value.parse().map_err(error)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.scheme(), "http" | "https")
    {
        return Err(error("invalid relay origin"));
    }
    Ok(format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().ok_or_else(rejected)?.trim_end_matches('.'),
        url.port_or_known_default().ok_or_else(rejected)?
    ))
}

async fn send_fixed(exchange: &ControlExchange, bytes: &[u8]) -> Result<(), JsValue> {
    exchange
        .send_message(
            ControlMessageFormat::Fixed {
                length: bytes.len(),
            },
            bytes,
        )
        .await
        .map_err(error)
}
async fn recv_fixed<const N: usize>(exchange: &ControlExchange) -> Result<[u8; N], JsValue> {
    exchange
        .recv_message(ControlMessageFormat::Fixed { length: N })
        .await
        .map_err(error)?
        .try_into()
        .map_err(|_| rejected())
}

struct Delivery {
    connection: ControlOwner,
    deadline: n0_future::time::Instant,
    exchange: ControlExchange,
}
struct RequestConnection<C: AuthenticatedControl>(Option<C>);
impl<C: AuthenticatedControl> Drop for RequestConnection<C> {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            connection.close(0u32.into(), b"browser request ended or cancelled");
        }
    }
}
impl Drop for Delivery {
    fn drop(&mut self) {
        self.connection
            .close(0u32.into(), b"browser delivery ended");
    }
}

#[wasm_bindgen]
pub struct BrowserNetwork {
    endpoint: RestrictedEndpoint,
    incoming: std::rc::Rc<incoming::IncomingDispatcher>,
    member: iroh::endpoint::MemberFusionEndpoint,
    member_relay: crate::shared_member_relay::MemberRelay,
    standby: member_standby::Runtime,
    admission: admission::AdmissionService,
    rotation: rotation::RotationRuntime,
    migration: migration::Runtime,
    files: std::rc::Rc<files::BrowserFiles>,
    _file_owner: files::FileOwner,
    clipboard: std::rc::Rc<clipboard_host::BrowserClipboard>,
    channel_budget: std::sync::Arc<crate::business_channel::ChannelContext>,
    forwarding: std::rc::Rc<forwarding_host::BrowserForwarding>,
    web: std::rc::Rc<web_host::BrowserWeb>,
    _web_owner: web_host::WebOwner,
    terminal: std::rc::Rc<terminal_host::BrowserTerminal>,
    _terminal_owner: terminal_host::TerminalOwner,
    _clipboard_owner: clipboard_host::ClipboardOwner,
    services: std::rc::Rc<services::BrowserServices>,
    _service_owner: services::ServiceOwner,
    member_data_transport: Option<crate::member_data::BrowserMemberDataTransport>,
    member_data_lease: Option<crate::member_data::MemberDataLease>,
    #[cfg(feature = "rtc-probe")]
    rtc_transport: crate::rtc_transport::RtcTransport,
    relay_map: iroh::RelayMap,
    mqtt: Vec<(
        crate::mqtt_datagram::MqttFacility,
        crate::mqtt::BrowserMqttTransport,
    )>,
    irc: Vec<(IrcConfiguration, crate::irc::BrowserIrcTransport)>,
    carrier_started: n0_future::time::Instant,
    startup_request_started: Option<n0_future::time::Instant>,
    caller_budget: std::time::Duration,
    last_request: Option<serde_json::Value>,
    last_replica: Option<serde_json::Value>,
    attempt_started: Option<n0_future::time::Instant>,
    gate: BrowserGate,
    lease: Option<Lease>,
    saved: SavedNode,
    committed: Arc<str>,
    delivery: Option<Delivery>,
    management: Option<management::Session>,
    pairing: Option<crate::invitation_pairing::PairingInfo>,
}

enum Startup {
    Existing,
    Create,
    Join(crate::client_invitation::ClientInvitation),
    Pairing,
    Guest(crate::service_policy::GuestInvitation),
    Recovery(crate::recovery_card::RecoveryCard, iroh_base::EndpointId),
    Restore(crate::node_backup::NodeBackup),
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Configuration is a startup snapshot. Allowed relays are replaceable;
    /// no default facility is silently installed when none can be used.
    pub async fn start(configuration: String) -> Result<BrowserNetwork, JsValue> {
        Self::start_bounded(configuration, None).await
    }

    /// Owned-fixture diagnostic only. This explicit budget never changes the
    /// normal BrowserNetwork default caller budget. No business handle escapes.
    pub async fn irc_restricted_probe(
        configuration: String,
        invitation: String,
        budget_ms: u32,
    ) -> Result<String, JsValue> {
        if !(1..=45000).contains(&budget_ms) {
            return Err(error("invalid IRC diagnostic budget"));
        }
        let mut network = Self::start_bounded(
            configuration,
            Some(std::time::Duration::from_millis(budget_ms.into())),
        )
        .await?;
        if network.irc.is_empty() || !network.mqtt.is_empty() || !network.relay_map.is_empty() {
            network.close().await;
            return Err(error(
                "IRC diagnostic requires IRC-only explicit facilities",
            ));
        }
        // Only this explicitly startup-inclusive fixture attempt shares the
        // outer caller clock. Ordinary public calls begin their own attempt.
        network.startup_request_started = Some(network.carrier_started);
        let result = network.request_admission(invitation).await;
        let diagnostics: serde_json::Value =
            serde_json::from_str(&network.path_diagnostics()).map_err(error)?;
        let status: serde_json::Value = serde_json::from_str(&network.status()).map_err(error)?;
        for (_, transport) in &network.irc {
            transport.close();
        }
        // Fixture retirement is separate from the caller's attempt. Closing a
        // QUIC endpoint may drain for several PTOs; the owned browser context
        // is destroyed by the runner if this bounded graceful drain expires.
        let cleanup_started = n0_future::time::Instant::now();
        let graceful_close =
            n0_future::time::timeout(std::time::Duration::from_secs(2), network.close())
                .await
                .is_ok();
        Ok(serde_json::json!({"result":result.as_ref().ok(),"failure":result.err().map(|e|format!("{e:?}")),"status":status,"diagnostics":diagnostics,"graceful_close":graceful_close,"cleanup_elapsed_ms":cleanup_started.elapsed().as_millis(),"cleanup":serde_json::from_str::<serde_json::Value>(&network.path_diagnostics()).map_err(error)?}).to_string())
    }
}

impl BrowserNetwork {
    async fn start_bounded(
        configuration: String,
        caller_override: Option<std::time::Duration>,
    ) -> Result<BrowserNetwork, JsValue> {
        Self::start_onboarding(configuration, caller_override, Startup::Existing).await
    }
    async fn start_onboarding(
        configuration: String,
        caller_override: Option<std::time::Duration>,
        startup: Startup,
    ) -> Result<BrowserNetwork, JsValue> {
        let input: ConfigurationInput = serde_json::from_str(&configuration).map_err(error)?;
        if let Some(policy) = &input.maintenance {
            policy.validate().map_err(error)?;
        }
        let startup_budget = caller_override.unwrap_or_else(|| {
            input
                .maintenance
                .as_ref()
                .map_or(crate::connection_budget::DEFAULT, |policy| {
                    std::time::Duration::from_millis(policy.contact_timeout_ms)
                })
        });
        let carrier_started = n0_future::time::Instant::now();
        n0_future::time::timeout(
            startup_budget,
            Self::start_inner(configuration, caller_override, carrier_started, startup),
        )
        .await
        .map_err(|_| error("temporarily unreachable: browser startup caller deadline"))?
    }
    async fn start_inner(
        configuration: String,
        caller_override: Option<std::time::Duration>,
        carrier_started: n0_future::time::Instant,
        startup: Startup,
    ) -> Result<BrowserNetwork, JsValue> {
        let mut prepared =
            startup::PreparedNode::load(configuration, caller_override, startup).await?;
        let configuration = prepared.configuration();
        let relays = configuration.allowed_relays()?;
        let pairing_receiver = prepared.pairing_receiver();
        let reopening_application = prepared.reopening_application();
        configuration.maintenance.validate().map_err(error)?;
        let channel_budget =
            crate::business_channel::ChannelContext::new(configuration.business_channel.clone())
                .map_err(error)?;
        let caller_budget = caller_override.unwrap_or_else(|| {
            std::time::Duration::from_millis(configuration.maintenance.contact_timeout_ms)
        });
        #[cfg(feature = "rtc-probe")]
        let ice_profile = crate::config_contract::effective_ice_profile(
            configuration.rtc_ice.clone().unwrap_or_default(),
            &configuration.resource_permissions,
            &configuration.disabled,
        )
        .map_err(error)?;
        let rtc_permitted = configuration.rtc_enabled;
        #[cfg(feature = "rtc-probe")]
        let rtc_permitted = rtc_permitted && ice_profile.is_some();
        let rtc_capability = crate::rtc_capability::RtcCapability::probe(rtc_permitted)?;
        configuration.validate_signaling()?;
        let pending_migration = prepared.migration_resources(&configuration);
        let signaling_config = pending_migration.as_ref().unwrap_or(&configuration);
        let mut mqtt = Vec::new();
        for facility in &signaling_config.mqtt {
            if signaling_config.allows_mqtt(facility) {
                mqtt.push((
                    facility.clone(),
                    crate::mqtt::BrowserMqttTransport::new(facility, &configuration.disabled)?,
                ));
            }
        }
        let mut irc = Vec::new();
        for entry in &signaling_config.irc {
            if signaling_config.allows_irc(&entry.facility) {
                let mut profile = entry.profile.clone();
                if caller_override.is_some() {
                    profile.attempt_ms = profile.attempt_ms.min(
                        caller_budget
                            .saturating_sub(carrier_started.elapsed())
                            .as_millis() as u64,
                    );
                }
                irc.push((
                    entry.clone(),
                    crate::irc::BrowserIrcTransport::new(
                        &entry.facility,
                        &profile,
                        &configuration.disabled,
                        caller_override.is_some(),
                    )?,
                ));
            }
        }
        let member_data_transport = configuration
            .member_data
            .as_ref()
            .filter(|entry| {
                entry.forward_data && !entry.disabled && configuration.allows_member_data_relay()
            })
            .map(|entry| {
                entry
                    .via
                    .parse()
                    .map(crate::member_data::BrowserMemberDataTransport::new)
            })
            .transpose()
            .map_err(error)?;
        let mut installed_direct = Vec::new();
        #[cfg(feature = "rtc-probe")]
        if rtc_capability.effective {
            installed_direct.push(crate::rtc_transport::TRANSPORT_ID);
        }
        let member_relay =
            crate::shared_member_relay::MemberRelay::new(configuration.allows_member_data_relay());
        let installed_relay = vec![crate::member_data::DATA_TRANSPORT_ID];
        let path_selector = configuration
            .path_selection
            .selector_with_carriers(crate::path_selection::CarrierClasses::new(
                installed_direct,
                installed_relay,
            ))
            .map_err(error)?;
        let congestion_control = configuration.congestion_control;
        let standby_policy = configuration.maintenance.clone();
        let standby_member_limit = standby_policy.standby_member_limit;
        let (saved, committed, lease) = prepared.commit(configuration).await?;
        let has_carriers = !(relays.is_empty() && mqtt.is_empty() && irc.is_empty());
        // Reopened applicants can read saved progress while paths reconnect.
        let resume_offline = reopening_application.is_some_and(|attempt| {
            has_carriers || attempt.progress != ApplicationProgress::Created
        }) || saved.rotation.is_some()
            || saved.migration.is_some();
        if !has_carriers && !resume_offline {
            return Err(error(
                "temporarily unreachable: no allowed browser relay or MQTT carrier",
            ));
        }
        let relay_map = RelayMode::custom(relays.clone()).relay_map();
        let gate = BrowserGate::with_runtime(
            &saved,
            committed.clone(),
            lease.0,
            rtc_capability.clone(),
            member_data_transport.clone(),
            member_relay.clone(),
            pairing_receiver,
        );
        let allowed_relays = gate.relay_permissions();
        let mut signaling: Vec<iroh::RelayUrl> = mqtt
            .iter()
            .map(|(facility, _)| facility.wss_url.parse().unwrap())
            .collect();
        signaling.extend(
            irc.iter()
                .map(|(entry, _)| entry.facility.wss_url.parse().unwrap()),
        );
        let irc_services: Vec<_> = irc
            .iter()
            .map(|(entry, _)| entry.facility.service_tag().unwrap())
            .collect();
        let custom_services: Vec<_> = mqtt
            .iter()
            .map(|(facility, _)| facility.service_tag().unwrap())
            .collect();
        let rtc_effective = rtc_capability.effective;
        let data_policy = member_data_transport.clone();
        let relay_policy = member_relay.clone();
        let mut builder =
            crate::endpoint_crypto::prefer_chacha20(Endpoint::builder(presets::Minimal))
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .transport_config(
                    (if irc.is_empty()
                        || !mqtt.is_empty()
                        || !relays.is_empty()
                        || rtc_effective
                        || member_data_transport.is_some()
                    {
                        iroh::endpoint::QuicTransportConfig::builder()
                    } else {
                        iroh::endpoint::QuicTransportConfig::builder().active_connection_id_limit(2)
                    })
                    .stream_receive_window(2_500_000u32.into())
                    .build(),
                )
                .congestion_control(congestion_control)
                .secret_key(SecretKey::from_bytes(&saved.key))
                .connection_path_selector(path_selector)
                .relay_mode(RelayMode::Custom(relay_map.clone()))
                .relay_resource_policy(
                    RelayResourcePolicy::new(move |url, usage| match usage {
                        RelayResourceUse::DataRelay => origin(url.as_str()).is_ok_and(|origin| {
                            allowed_relays.read().unwrap().contains(&origin)
                        }),
                        RelayResourceUse::Signaling => signaling.contains(url),
                        _ => false,
                    })
                    .with_custom_addresses(move |addr| {
                        if addr.id() == crate::member_data::DATA_TRANSPORT_ID {
                            return relay_policy.permits_address(addr)
                                || data_policy
                                    .as_ref()
                                    .is_some_and(|transport| transport.permits_address(addr));
                        }
                        #[cfg(feature = "rtc-probe")]
                        if addr.id() == crate::rtc_transport::TRANSPORT_ID
                            && addr.data().len() == 16
                        {
                            return rtc_effective;
                        }
                        custom_services.iter().any(|service| {
                            crate::mqtt_datagram::route_from_addr(addr, Some(*service)).is_ok()
                        }) || irc_services.iter().any(|service| {
                            crate::irc_datagram::route_from_addr(addr, *service).is_ok()
                        })
                    }),
                )
                .alpns({
                    let mut alpns = vec![
                        BUSINESS_ALPN.to_vec(),
                        crate::file_transfer::FILE_ALPN.to_vec(),
                        crate::clipboard::CLIPBOARD_ALPN.to_vec(),
                        crate::service_policy::POLICY_ALPN.to_vec(),
                        crate::service_policy::GUEST_ALPN.to_vec(),
                        crate::device_operation::DEVICE_ALPN.to_vec(),
                        crate::device_operation::DEVICE_RESULT_ALPN.to_vec(),
                        DEPARTURE_ALPN.to_vec(),
                        REMOVAL_ALPN.to_vec(),
                        crate::credential_custody::CUSTODY_ALPN.to_vec(),
                        device_recovery::RECOVERY_ALPN.to_vec(),
                        crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN.to_vec(),
                        REPLICA_ALPN.to_vec(),
                        REQUEST_ALPN.to_vec(),
                        PRECODE_REQUEST_ALPN.to_vec(),
                        ADMISSION_RECEIPT_ALPN.to_vec(),
                        ADMISSION_ROTATION_ALPN.to_vec(),
                        ROTATION_DELIVERY_ALPN.to_vec(),
                    ];
                    if pairing_receiver {
                        alpns.push(crate::invitation_pairing::PAIRING_ALPN.to_vec());
                    }
                    alpns
                })
                .hooks(BrowserBeforeConnect(gate.clone()))
                .add_custom_transport(Arc::new(member_relay.clone()));
        if let Some(transport) = &member_data_transport {
            builder = builder.add_custom_transport(Arc::new(transport.clone()));
        }
        for (_, transport) in &mqtt {
            builder = builder.add_custom_transport(Arc::new(transport.clone()));
        }
        for (_, transport) in &irc {
            builder = builder.add_custom_transport(Arc::new(transport.clone()));
        }
        #[cfg(feature = "rtc-probe")]
        let rtc_transport = if rtc_capability.effective {
            crate::rtc_transport::RtcTransport::with_ice_profile(ice_profile.unwrap())
                .map_err(error)?
        } else {
            crate::rtc_transport::RtcTransport::new()
        };
        #[cfg(feature = "rtc-probe")]
        {
            rtc_transport.set_resource_allowed(rtc_capability.effective);
            if rtc_capability.effective {
                builder = builder.add_custom_transport(Arc::new(rtc_transport.clone()));
                gate.attach_rtc(rtc_transport.clone());
            }
        }
        let (endpoint, member) = builder
            .restricted_application(gate.clone())
            .bind_with_member_retention(
                member_services::FUSED_MEMBER_ALPN,
                gate.clone(),
                iroh::endpoint::MemberRetention::Standby(
                    crate::standby_schedule::retention_limit(standby_member_limit),
                ),
            )
            .await
            .map_err(error)?;
        if !resume_offline
            && n0_future::time::timeout(
                caller_budget.saturating_sub(carrier_started.elapsed()),
                async {
                    use futures_util::{FutureExt, future::select_all};
                    let mut candidates = Vec::new();
                    for (_, transport) in &mqtt {
                        candidates.push(
                            async move {
                                transport.wait_ready().await?;
                                transport.route()?;
                                Ok::<_, JsValue>(())
                            }
                            .boxed_local(),
                        );
                    }
                    for (_, transport) in &irc {
                        candidates.push(
                            async move {
                                transport.wait_ready().await?;
                                transport.route()?;
                                Ok::<_, JsValue>(())
                            }
                            .boxed_local(),
                        );
                    }
                    if !relays.is_empty() {
                        candidates.push(
                            async {
                                endpoint.online().await;
                                Ok::<_, JsValue>(())
                            }
                            .boxed_local(),
                        );
                    }
                    while !candidates.is_empty() {
                        let (result, _, remaining) = select_all(candidates).await;
                        if result.is_ok() {
                            return Ok(());
                        }
                        candidates = remaining;
                    }
                    Err(error("no browser carrier became ready"))
                },
            )
            .await
            .map_or(true, |result| result.is_err())
        {
            endpoint.close().await;
            return Err(error(
                "temporarily unreachable: allowed browser carriers unavailable",
            ));
        }
        let incoming = incoming::IncomingDispatcher::start(endpoint.clone());
        gate.install_active_responder(&endpoint, &incoming);
        let files = files::BrowserFiles::start(
            endpoint.clone(),
            gate.clone(),
            incoming.clone(),
            caller_budget,
            channel_budget.clone(),
            lease.0,
            saved
                .invitation()
                .ok()
                .map(|invitation| invitation.anchor.genesis),
        )
        .await?;
        let file_owner = files::FileOwner(files.clone());
        let admission = admission::AdmissionService::start(&incoming, &gate, &files, caller_budget);
        let clipboard = clipboard_host::BrowserClipboard::start(
            endpoint.clone(),
            gate.clone(),
            incoming.clone(),
            caller_budget,
        );
        let clipboard_owner = clipboard_host::ClipboardOwner(clipboard.clone());
        let services = services::BrowserServices::start(
            endpoint.clone(),
            gate.clone(),
            incoming.clone(),
            files.clone(),
            caller_budget,
        );
        let service_owner = services::ServiceOwner(services.clone());
        let web = std::rc::Rc::new(web_host::BrowserWeb::default());
        let terminal = std::rc::Rc::new(terminal_host::BrowserTerminal::default());
        member_services::receive_members(
            &incoming,
            &member,
            &gate,
            &endpoint,
            &member_relay,
            &files,
            &clipboard,
            caller_budget,
        );
        let mut network = Self {
            member,
            member_relay,
            endpoint,
            incoming,
            standby: Default::default(),
            admission,
            rotation: Default::default(),
            migration: Default::default(),
            files,
            _file_owner: file_owner,
            clipboard,
            channel_budget,
            forwarding: Default::default(),
            _web_owner: web_host::WebOwner(web.clone()),
            web,
            _terminal_owner: terminal_host::TerminalOwner(terminal.clone()),
            terminal,
            _clipboard_owner: clipboard_owner,
            services,
            _service_owner: service_owner,
            member_data_transport,
            member_data_lease: None,
            #[cfg(feature = "rtc-probe")]
            rtc_transport,
            relay_map,
            mqtt,
            irc,
            carrier_started,
            startup_request_started: None,
            caller_budget,
            last_request: None,
            last_replica: None,
            attempt_started: None,
            gate,
            lease: Some(lease),
            saved,
            committed,
            delivery: None,
            management: None,
            pairing: None,
        };
        if pairing_receiver {
            let (address, bootstrap) = network.contact();
            network.pairing = Some(crate::invitation_pairing::PairingInfo::new(
                address, bootstrap,
            ));
        }
        network
            .admission
            .start_receipts(&network, network.lease.as_ref().unwrap().0);
        network.services.start_member_sync(&network);
        network.standby = member_standby::Runtime::start(&network, standby_policy);
        network
            .files
            .start_reconciling(network.service_dialer(), caller_budget);
        network.rotation.start(&network);
        network.start_migration_worker();
        Ok(network)
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }
    pub fn status(&self) -> String {
        self.gate
            .service_snapshot()
            .as_deref()
            .unwrap_or(&self.saved)
            .public_status(self.pairing.is_some(), self.lease.is_some())
            .to_string()
    }

    pub fn state_snapshot(&self) -> Result<String, JsValue> {
        self.gate
            .state_snapshot(self.pairing.is_some(), self.lease.is_some())
    }

    /// Persist this device's display name without contacting other members.
    pub async fn set_device_display_name(&mut self, display_name: String) -> Result<(), JsValue> {
        let alias = DeviceAlias::new(&display_name).map_err(error)?;
        self.gate
            .update_saved(|saved| {
                let key = SigningKey::from_bytes(&saved.key);
                saved.device_naming.set_alias(&key, &alias).map_err(error)
            })
            .await?;
        self.refresh_service_snapshot().await
    }

    /// The promise owns its subscription, leaving the node available for other
    /// operations while the host waits for its next applied snapshot.
    pub fn observe_state(&self, after: String) -> Result<js_sys::Promise, JsValue> {
        let after = after.parse::<u64>().map_err(error)?;
        let mut updates = self.gate.subscribe();
        let gate = self.gate.clone();
        let pairing = self.pairing.is_some();
        let cancellation = self.incoming.cancellation();
        Ok(wasm_bindgen_futures::future_to_promise(async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(error("browser node disconnected")),
                changed = updates.wait_for(|cursor| *cursor != after) => {
                    changed.map_err(error)?;
                    gate.state_snapshot(pairing, true).map(|snapshot| JsValue::from_str(&snapshot))
                }
            }
        }))
    }

    /// Redacted loaded material receipt, checked against the actual leased store.
    pub async fn admission_material_receipt(&self) -> Result<String, JsValue> {
        let saved = self.gate.installed().await?;
        let invitation = saved.invitation()?;
        Ok(serde_json::json!({"id":self.id(),"contact":invitation.contact.to_string(),"stage":saved.stage(),
            "request":hex::encode(saved.admission_request_id()),
            "authorization":saved.authorization.map(|id|id.to_string()),"generation":saved.generation,
            "authorization_saved":saved.authorization.is_some(),"secret_saved":saved.secret.is_some(),
            "records":saved.records.iter().map(|(header,_)|Hash::digest(header).to_string()).collect::<Vec<_>>()}).to_string())
    }

    /// Owned identity-binding diagnostic over a genuine restricted TLS A.
    /// Claims affect only this existing request wire; durable node state is untouched.
    #[cfg(feature = "rtc-probe")]
    pub async fn admission_identity_probe(
        &self,
        request: String,
        claimed: String,
    ) -> Result<String, JsValue> {
        let request = hex::decode(request).map_err(error)?;
        if request.len() != 16 {
            return Err(rejected());
        }
        let claimed: iroh_base::EndpointId = claimed.parse().map_err(error)?;
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let connection = self
            .connect_control_target_until(self.saved.invitation()?.contact, REQUEST_ALPN, deadline)
            .await?;
        let _scope = RequestConnection(Some(connection.clone()));
        n0_future::time::timeout(deadline.saturating_duration_since(n0_future::time::Instant::now()),async {
            let exchange=connection.open_control_exchange().await.map_err(error)?;
            let mut wire=self.saved.invitation.clone().ok_or_else(rejected)?;
            wire.extend_from_slice(&request);wire.extend_from_slice(claimed.as_bytes());
            send_fixed(&exchange,&wire).await?;exchange.finish_send().await.map_err(error)?;
            let response=recv_fixed::<1>(&exchange).await?;
            if response!=[0] {return Err(error("identity probe unexpectedly obtained approved material"));}
            Ok(serde_json::json!({"local_id":self.id(),"remote_id":connection.remote_id().to_string(),"claimed":claimed.to_string(),
                "alpn":String::from_utf8_lossy(connection.alpn()),"stable_id":connection.stable_id(),"approved_material":false,"response":response[0]}).to_string())
        }).await.map_err(|_|error("identity probe caller deadline"))?
    }

    pub async fn request_admission(&mut self, invitation: String) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        if self.saved.stage() == "Removed" {
            return Err(error("membership ended; start a new rejoin attempt"));
        }
        if self.saved.manual_rejected {
            return Ok("Rejected".into());
        }
        let started = self
            .startup_request_started
            .take()
            .unwrap_or_else(n0_future::time::Instant::now);
        self.attempt_started = Some(started);
        self.gate.start_request(started + self.caller_budget);
        self.last_request = Some(serde_json::json!({"stage":"connecting","business_handle":false}));
        self.delivery = None;
        let bytes = hex::decode(invitation).map_err(error)?;
        Invitation::decode(&bytes)?;
        if self
            .saved
            .invitation
            .as_ref()
            .is_some_and(|saved| saved != &bytes)
        {
            return Err(error("another network is already selected"));
        }
        let mut next = self.saved.clone();
        next.invitation = Some(bytes);
        next.precode = None;
        if self.saved.admission_request_id() != next.admission_request_id() {
            next.reset_admission_progress();
        }
        if next.complete_invitation.as_ref().is_some_and(|full| {
            full.material_bytes()
                .ok()
                .as_ref()
                .map(|bytes| bytes.as_slice())
                != next.invitation.as_deref()
                || full.precode_bytes().ok().flatten().is_some()
        }) {
            next.complete_invitation = None;
        }
        // A network deadline cannot cancel installation of a local commit.
        self.commit(next).await?;
        let result = self.request_inner().await;
        if let Some(report) = self.last_request.as_mut() {
            report["attempt_elapsed_ms"] = serde_json::json!(started.elapsed().as_millis());
        }
        result
    }

    /// Public protocol diagnostics contain identities and counters only.
    pub fn path_diagnostics(&self) -> String {
        use n0_watcher::Watcher;
        let home = self.endpoint.home_relay_status().get();
        let relay_home = serde_json::json!({
            "publishedCount":self.endpoint.addr().relay_urls().count(),
            "connectedCount":home.iter().filter(|status|status.is_connected()).count(),
            "errorCount":home.iter().filter(|status|status.last_error().is_some()).count(),
        });
        let mut diagnostics = self.gate.diagnostics();
        diagnostics["incoming"] = self.incoming.diagnostics();
        diagnostics["relayHome"] = relay_home;
        diagnostics["request"] = serde_json::json!(self.last_request);
        diagnostics["carriers"] = serde_json::json!(
            self.mqtt
                .iter()
                .map(|(_, transport)| serde_json::from_str::<serde_json::Value>(
                    &transport.diagnostics()
                )
                .unwrap())
                .chain(self.irc.iter().map(|(_, transport)| {
                    serde_json::from_str::<serde_json::Value>(&transport.diagnostics()).unwrap()
                }))
                .collect::<Vec<_>>()
        );
        diagnostics.to_string()
    }

    /// A separate handle can cancel while WASM owns the mutable request future.
    /// Cancellation disconnects this endpoint; reopen retains durable identity.
    pub fn cancellation_handle(&self) -> BrowserCancellation {
        BrowserCancellation {
            runtime_stop: self.incoming.cancellation(),
            endpoint: self.endpoint.clone(),
            irc: self
                .irc
                .iter()
                .map(|(_, transport)| transport.clone())
                .collect(),
            carriers: self
                .mqtt
                .iter()
                .map(|(_, transport)| transport.clone())
                .collect(),
        }
    }

    /// Redeem through the designated node. A new code changes the request
    /// namespace, preserving this device and original durable attempt.
    pub async fn request_precode(&mut self, code: String) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        if self.saved.stage() == "Removed" {
            return Err(error("membership ended; start a new rejoin attempt"));
        }
        let started = n0_future::time::Instant::now();
        self.attempt_started = Some(started);
        self.gate.start_request(started + self.caller_budget);
        self.delivery = None;
        let bytes = hex::decode(code).map_err(error)?;
        if bytes.len() != 128 {
            return Err(rejected());
        }
        let invitation = Invitation::decode(&bytes[..96])?;
        if self.saved.invitation.is_some() && self.saved.invitation()?.anchor != invitation.anchor {
            return Err(error("another network is already selected"));
        }
        let mut next = self.saved.clone();
        next.invitation = Some(bytes[..96].to_vec());
        next.precode = Some(bytes[96..].try_into().unwrap());
        if self.saved.admission_request_id() != next.admission_request_id() {
            next.reset_admission_progress();
        }
        if next.complete_invitation.as_ref().is_some_and(|full| {
            full.precode_bytes()
                .ok()
                .flatten()
                .as_deref()
                .map(|code| code.as_slice())
                != Some(bytes.as_slice())
        }) {
            next.complete_invitation = None;
        }
        self.last_request = Some(serde_json::json!({"stage":"connecting","business_handle":false}));
        self.commit(next).await?;
        self.request_inner().await
    }

    pub async fn complete_admission(&mut self) -> Result<String, JsValue> {
        self.gate.service_snapshot()?.admissions_open()?;
        let delivery = self.delivery.take().ok_or_else(rejected)?;
        let remaining = delivery
            .deadline
            .saturating_duration_since(n0_future::time::Instant::now());
        if remaining.is_zero() {
            return Err(admission_timeout());
        }
        if let Some(report) = self.last_request.as_mut() {
            report["completion_remaining_ms"] = serde_json::json!(remaining.as_millis());
            report["material_events"] = serde_json::json!([]);
        }
        let auth = self.saved.verify()?.ok_or_else(rejected)?;
        if !auth.membership_authorization_valid(
            self.saved.authorization.ok_or_else(rejected)?,
            self.saved.identity(),
        ) {
            return Err(rejected());
        }
        let material = admission::network_until(
            delivery.deadline,
            admission::receive_material(&delivery.exchange, || self.material_event("AUTH-sent")),
        )
        .await?;
        let next = self.saved.with_admission_secret(material)?;
        self.material_event("secret-received-generation-verified");
        let receipt = next.admission_receipt()?;
        let lease = self.lease.as_ref().ok_or_else(rejected)?.0;
        let pending = next.pending_admission_receipt()?;
        // IndexedDB writes that have started can commit after their Rust future
        // is dropped. Await installation before returning a network timeout.
        self.commit_node(next, Some(&pending)).await?;
        self.material_event("secret-committed");
        let received = async {
            admission::network_until(
                delivery.deadline,
                admission::acknowledge_material(&delivery.exchange, |stage| {
                    self.material_event(stage)
                }),
            )
            .await?;
            admission::settle_receipt(&self.gate, lease, receipt).await
        }
        .await;
        if received.is_err() {
            self.admission.receipt_ready.notify_one();
        }
        received?;
        self.refresh_service_snapshot().await?;
        Ok(self.saved.stage().to_string())
    }

    /// Controlled member protocol, with a fresh native gate qualification.
    pub async fn exchange(&self, message: String) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        if message.len() > 65536 || saved.stage() != "Complete" {
            return Err(rejected());
        }
        self.check_store().await?;
        n0_future::time::timeout(TIMEOUT, async {
            let connection = self.connect(BUSINESS_ALPN).await?;
            let result = async {
                let (mut send, mut recv) = connection.open_bi().await.map_err(error)?;
                send.write_all(message.as_bytes()).await.map_err(error)?;
                send.finish().map_err(error)?;
                let reply = recv.read_to_end(65536).await.map_err(error)?;
                String::from_utf8(reply).map_err(error)
            }
            .await;
            connection.close(0u32.into(), b"browser exchange ended");
            result
        })
        .await
        .map_err(|_| error("temporarily unreachable: member data path unavailable"))?
    }

    /// Disconnect only. Closing, freezing or reclaiming a page never authors
    /// a membership Remove, and successful saved admission survives restart.
    pub async fn close(&mut self) {
        self.standby.cancel();
        self.forwarding.close().await;
        self.stop_runtime().await;
        if let Some(lease) = self.lease.take() {
            let _ = release_node_and_wait(lease.0).await;
        }
    }
    pub(super) async fn stop_runtime(&mut self) {
        self.standby.stop().await;
        self.migration.stop().await;
        self.terminal.close().await;
        self.web.close().await;
        self.clipboard.close().await;
        self.services.close().await;
        self.files.close().await;
        self.delivery = None;
        self.management = None;
        self.gate.finish_pairing();
        self.member_relay.set_enabled(false);
        self.gate.retire_member_data();
        if let Some(mut lease) = self.member_data_lease.take() {
            let _ = lease.close().await;
        }
        self.incoming.close();
        self.incoming.stopped().await;
        self.rotation.stopped().await;
        self.member.close().await;
        self.endpoint.close().await;
    }
}

impl BrowserNetwork {
    fn material_event(&mut self, stage: &str) {
        if let Some(events) = self
            .last_request
            .as_mut()
            .and_then(|report| report["material_events"].as_array_mut())
        {
            events.push(serde_json::json!({"stage":stage,"sequence":events.len(),"elapsed_ms":self.attempt_started.map(|start|start.elapsed().as_millis())}));
        }
    }
    async fn check_store(&self) -> Result<(), JsValue> {
        self.lease
            .as_ref()
            .ok_or_else(|| error("browser node disconnected"))?;
        self.gate.installed().await?;
        Ok(())
    }
    async fn connect(&self, alpn: &[u8]) -> Result<Connection, JsValue> {
        self.check_store().await?;
        let invitation = self.gate.service_snapshot()?.invitation()?;
        self.connect_target(invitation.contact, alpn).await
    }
    async fn connect_target(
        &self,
        target: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> Result<Connection, JsValue> {
        self.connect_target_until(
            target,
            alpn,
            n0_future::time::Instant::now() + self.caller_budget,
        )
        .await
    }
    fn connection_coordinator(&self) -> crate::connection_coordinator::ConnectionCoordinator {
        use crate::connection_coordinator::MemberPathAdapter;
        let caps = self
            .gate
            .capabilities(crate::connection_coordinator::AttemptRole::Initiator);
        let mut contact_ids = Vec::new();
        if !self.mqtt.is_empty() {
            contact_ids.push(crate::mqtt_datagram::TRANSPORT_ID);
        }
        if !self.irc.is_empty() {
            contact_ids.push(crate::irc_datagram::TRANSPORT_ID);
        }
        crate::connection_coordinator::ConnectionCoordinator::new_restricted(
            self.endpoint.clone(),
            caps.permitted,
            contact_ids,
        )
    }

    async fn connect_target_until(
        &self,
        target: iroh_base::EndpointId,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
    ) -> Result<Connection, JsValue> {
        self.check_store().await?;
        let addr = self.target_address(target)?;
        if crate::connection_coordinator::SessionPurpose::from_alpn(alpn).is_some() {
            let coordinator = self.connection_coordinator();
            return coordinator
                .connect_alpn(
                    addr,
                    alpn,
                    crate::connection_coordinator::AttemptContext::new(
                        deadline,
                        tokio_util::sync::CancellationToken::new(),
                    ),
                )
                .await
                .map_err(error);
        }
        let options = iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline);
        n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                self.endpoint
                    .connect_with_opts(addr, alpn, options)
                    .await
                    .map_err(error)?
                    .await
                    .map_err(error)
            },
        )
        .await
        .map_err(|_| error("browser connection caller deadline exceeded"))?
    }

    async fn connect_control_target_until(
        &self,
        target: iroh_base::EndpointId,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
    ) -> Result<ControlOwner, JsValue> {
        self.check_store().await?;
        let addr = self.target_address(target)?;
        if crate::connection_coordinator::SessionPurpose::from_alpn(alpn).is_some() {
            let coordinator = self.connection_coordinator();
            return coordinator
                .connect_control_alpn(
                    addr,
                    alpn,
                    crate::connection_coordinator::AttemptContext::new(
                        deadline,
                        tokio_util::sync::CancellationToken::new(),
                    ),
                )
                .await
                .map_err(|failure| match failure {
                    crate::connection_coordinator::ConnectError::DeadlineExceeded
                        if is_request_alpn(alpn) =>
                    {
                        admission_timeout()
                    }
                    _ => error(failure),
                });
        }
        Err(error("unsupported browser control purpose"))
    }

    fn target_address(&self, target: iroh_base::EndpointId) -> Result<EndpointAddr, JsValue> {
        self.gate.service_snapshot()?.address_for(target)
    }
    async fn request_inner(&mut self) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        let started = n0_future::time::Instant::now();
        let deadline = self.attempt_started.unwrap_or(started) + self.caller_budget;
        let alpn = self.saved.request_alpn();
        let connection = self
            .connect_control_target_until(self.saved.invitation()?.contact, alpn, deadline)
            .await?;
        let mut request_scope = RequestConnection(Some(connection.clone()));
        self.last_request = Some(
            serde_json::json!({"local_id":self.endpoint.id().to_string(),"remote_id":connection.remote_id().to_string(),"alpn":String::from_utf8_lossy(connection.alpn()),"stable_id":connection.stable_id(),"restricted":true,"business_handle":false,"handshake_ms":started.elapsed().as_millis()}),
        );
        let result = async {
            let (exchange, status) = admission::network_until(deadline, async {
                let exchange = connection.open_control_exchange().await.map_err(error)?;
                let status = self.saved.write_admission_request(&exchange).await?;
                Ok((exchange, status))
            })
            .await?;
            if matches!(status, 0 | 1 | 3) {
                let mut next = self.saved.clone();
                next.record_admission_progress(ApplicationProgress::Delivered);
                if next.confirmed_admission != self.saved.confirmed_admission {
                    self.commit(next).await?;
                }
            }
            if status == 0 {
                admission::network_until(deadline, async {
                    exchange.finish_send().await.map_err(error)
                })
                .await?;
                return Ok("AwaitingApproval".to_string());
            }
            if status == 2 && self.saved.precode.is_none() {
                let mut next = self.saved.clone();
                next.manual_rejected = true;
                next.record_admission_progress(ApplicationProgress::Rejected);
                self.commit(next).await?;
                admission::network_until(deadline, async {
                    exchange.finish_send().await.map_err(error)
                })
                .await?;
                return Ok("Rejected".into());
            }
            if !matches!(status, 1 | 3) {
                return Err(rejected());
            }
            let gate = self.gate.clone();
            let history = admission::network_until(
                deadline,
                self.saved
                    .authorized_admission(&exchange, status, move |checkpoint| {
                        let gate = gate.clone();
                        async move {
                            gate.update_saved_owned(move |saved| {
                                saved.save_admission_history(checkpoint)
                            })
                            .await
                            .map_err(|failure| std::io::Error::other(format!("{failure:?}")))
                        }
                    }),
            )
            .await?;
            self.refresh_service_snapshot().await?;
            let next = self.saved.with_authorized_admission(history)?;
            self.commit(next).await?;
            self.delivery = Some(Delivery {
                connection: connection.clone(),
                deadline,
                exchange,
            });
            Ok(self.saved.stage().to_string())
        }
        .await;
        if let Some(report) = self.last_request.as_mut() {
            report["exchange_ms"] = serde_json::json!(started.elapsed().as_millis());
            report["remaining_caller_ms"] = serde_json::json!(
                self.caller_budget
                    .saturating_sub(self.attempt_started.unwrap_or(started).elapsed())
                    .as_millis()
            );
            report["stage"] = serde_json::json!(result.as_ref().ok());
            report["stats"] = serde_json::json!(format!(
                "{:?}",
                connection.path_handle(&self.endpoint).stats()
            ));
            report["paths"] = serde_json::json!(
                connection
                    .paths()
                    .iter()
                    .map(|path| format!("{:?}", path.remote_addr()))
                    .collect::<Vec<_>>()
            );
        }
        if self.delivery.is_some() {
            request_scope.0 = None;
        }
        result
    }
}

#[wasm_bindgen]
pub struct BrowserCancellation {
    runtime_stop: tokio_util::sync::CancellationToken,
    endpoint: RestrictedEndpoint,
    carriers: Vec<crate::mqtt::BrowserMqttTransport>,
    irc: Vec<crate::irc::BrowserIrcTransport>,
}
#[wasm_bindgen]
impl BrowserCancellation {
    pub fn cancel(&self) {
        self.runtime_stop.cancel();
        for carrier in &self.irc {
            carrier.close();
        }
        for carrier in &self.carriers {
            carrier.close();
        }
        let endpoint = self.endpoint.clone();
        wasm_bindgen_futures::spawn_local(async move {
            endpoint.close().await;
        });
    }
}

#[path = "replica.rs"]
mod replica;

#[path = "management.rs"]
mod management;

#[path = "admission.rs"]
mod admission;
#[path = "network_migration.rs"]
mod migration;

#[path = "member_standby.rs"]
mod member_standby;

#[path = "member_connection.rs"]
mod member_connection;
#[path = "member_services.rs"]
mod member_services;
pub use member_connection::{
    BrowserMemberAcceptAttempt, BrowserMemberAttempt, BrowserMemberConnection,
};

#[path = "incoming.rs"]
mod incoming;

#[path = "clipboard.rs"]
mod clipboard_host;
#[path = "device_custody.rs"]
mod device_custody;
#[path = "device_management.rs"]
mod device_management;
#[path = "device_recovery.rs"]
mod device_recovery;
#[path = "files.rs"]
mod files;
#[path = "forwarding.rs"]
mod forwarding_host;
#[path = "node_replacement.rs"]
mod node_replacement;

#[path = "services.rs"]
mod services;
#[path = "terminal.rs"]
mod terminal_host;
#[path = "web.rs"]
mod web_host;

#[path = "data_stream.rs"]
mod data_stream;

#[cfg(feature = "rtc-probe")]
#[path = "rtc.rs"]
mod rtc;
#[cfg(feature = "rtc-probe")]
#[path = "rtc_member.rs"]
mod rtc_member;

#[path = "member_data_sdk.rs"]
mod member_data_sdk;
use member_data_sdk::MemberDataConfiguration;

#[path = "admission_rotation.rs"]
mod rotation;

#[path = "onboarding.rs"]
mod onboarding;

#[path = "gate.rs"]
mod gate;
use gate::{BrowserBeforeConnect, BrowserGate};

#[path = "startup.rs"]
mod startup;
