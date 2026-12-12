//! Bounded transfer of original signed control records. No admission secret,
//! invitation bearer or business file content is included in this history.
use crate::{
    admission_history_wire::{self as history, History, HistoryBinding, HistoryCheckpoint},
    data_stream::DataStream,
    device_name::DeviceNames,
    management_auth::{ManagementAuth, NetworkAnchor},
    service_policy::{GuestInvitation, MAX_RECORDS, ServiceLedger},
};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::io;

pub type ManagementRecords = Vec<(Vec<u8>, Option<Vec<u8>>)>;
#[derive(Serialize, Deserialize)]
pub enum GuestRequest {
    Redeem {
        invitation: p2panda_core::Hash,
        token: [u8; 32],
    },
    End {
        record: Vec<u8>,
    },
}
pub async fn write_guest(
    exchange: &iroh::endpoint::ControlExchange,
    value: &impl Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    exchange
        .send_message(
            iroh::endpoint::ControlMessageFormat::LengthPrefixed32 {
                maximum: 16 * 1024 * 1024,
            },
            &bytes,
        )
        .await
        .map_err(io::Error::other)
}
pub async fn read_guest<T: serde::de::DeserializeOwned>(
    exchange: &iroh::endpoint::ControlExchange,
) -> io::Result<T> {
    let bytes = exchange
        .recv_message(iroh::endpoint::ControlMessageFormat::LengthPrefixed32 {
            maximum: 16 * 1024 * 1024,
        })
        .await
        .map_err(io::Error::other)?;
    Ok(serde_json::from_slice(&bytes)?)
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ServiceBundle {
    pub management: ManagementRecords,
    pub services: Vec<Vec<u8>>,
}

// Keep the original JSON response whenever it fits. Only histories that the
// old wire could not deliver switch to the verified, resumable page exchange.
const GUEST_PAGES: &[u8] = b"miopunch/guest-history/pages/1";
const GUEST_FRAME: iroh::endpoint::ControlMessageFormat =
    iroh::endpoint::ControlMessageFormat::LengthPrefixed32 {
        maximum: MAX_BUNDLE_BYTES,
    };
const POLICY_PAGE_RECORDS: usize = 128;

pub fn guest_history_binding(invitation: &GuestInvitation) -> HistoryBinding {
    HistoryBinding {
        anchor: invitation.anchor,
        provider: *invitation.issuer.id.as_bytes(),
        request: invitation.id().as_bytes()[..16].try_into().unwrap(),
        generation: 0,
    }
}

impl ServiceBundle {
    pub async fn send_guest_history(
        &self,
        exchange: &iroh::endpoint::ControlExchange,
        invitation: Hash,
    ) -> io::Result<()> {
        if self.services.len() > MAX_RECORDS {
            return Err(rejected());
        }
        // A JSON byte array costs at least two characters per byte. Avoid
        // serializing an unlimited applied history just to discover its size.
        let raw_bytes: usize = self
            .management
            .iter()
            .map(|(header, body)| header.len() + body.as_ref().map_or(0, Vec::len))
            .chain(self.services.iter().map(Vec::len))
            .sum();
        if raw_bytes <= MAX_BUNDLE_BYTES / 2 {
            let bytes = serde_json::to_vec(self)?;
            if bytes.len() <= MAX_BUNDLE_BYTES {
                return exchange.send_message(GUEST_FRAME, &bytes).await;
            }
        }
        let history = History::paged(invitation, &self.management)?;
        exchange.send_message(GUEST_FRAME, GUEST_PAGES).await?;
        history.send(exchange).await?;
        write_guest(exchange, &self.services.len()).await?;
        let mut remaining = self.services.as_slice();
        while !remaining.is_empty() {
            // JSON byte arrays cost at most four characters per byte plus
            // array delimiters. A chunked-frontier signature can exceed 16 KiB.
            let mut upper_bound = 2usize;
            let count = remaining
                .iter()
                .take(POLICY_PAGE_RECORDS)
                .take_while(|r| {
                    upper_bound = upper_bound
                        .saturating_add(3)
                        .saturating_add(r.len().saturating_mul(4));
                    upper_bound <= MAX_BUNDLE_BYTES
                })
                .count();
            if count == 0 {
                return Err(rejected());
            }
            let (page, rest) = remaining.split_at(count);
            write_guest(exchange, &page).await?;
            remaining = rest;
        }
        Ok(())
    }

    pub async fn read_guest_history<Fut>(
        exchange: &iroh::endpoint::ControlExchange,
        invitation: &GuestInvitation,
        previous: Option<HistoryCheckpoint>,
        persist: impl FnMut(HistoryCheckpoint) -> Fut,
    ) -> io::Result<Self>
    where
        Fut: Future<Output = io::Result<()>>,
    {
        let frame = exchange.recv_message(GUEST_FRAME).await?;
        if frame != GUEST_PAGES {
            return Ok(serde_json::from_slice(&frame)?);
        }
        let expected = invitation.id();
        let (_, management, _) = history::receive_pages(
            exchange,
            guest_history_binding(invitation),
            Some(expected),
            previous,
            persist,
        )
        .await?;
        let count: usize = read_guest(exchange).await?;
        if count > MAX_RECORDS {
            return Err(rejected());
        }
        let mut services = Vec::with_capacity(count);
        while services.len() < count {
            let page: Vec<Vec<u8>> = read_guest(exchange).await?;
            if page.is_empty() || page.len() > POLICY_PAGE_RECORDS.min(count - services.len()) {
                return Err(rejected());
            }
            services.extend(page);
        }
        Ok(Self {
            management,
            services,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemberSyncMode {
    Full,
    Management,
}

#[derive(Clone)]
pub struct MemberSyncMembership {
    local: (VerifyingKey, Hash),
    peer: (VerifyingKey, Hash),
}

impl MemberSyncMembership {
    pub fn capture(
        auth: &ManagementAuth,
        local: VerifyingKey,
        peer: iroh_base::EndpointId,
    ) -> Option<Self> {
        let peer = VerifyingKey::from_bytes(peer.as_bytes()).ok()?;
        let tips = auth.tips();
        Some(Self {
            local: (local, auth.authorization_origin_at(local, &tips, false)?),
            peer: (peer, auth.authorization_origin_at(peer, &tips, false)?),
        })
    }

    pub fn is_current(&self, auth: &ManagementAuth, local: VerifyingKey) -> bool {
        self.local.0 == local
            && [self.local, self.peer]
                .into_iter()
                .all(|(id, grant)| auth.membership_authorization_valid(grant, id))
    }
}

/// The admitted member exchange carries management history in either mode.
/// Explicit service synchronization also shares service policies and names.
#[derive(Serialize, Deserialize)]
pub struct MemberSync {
    #[serde(flatten)]
    pub bundle: ServiceBundle,
    #[serde(default, skip_serializing_if = "DeviceNames::is_empty")]
    pub device_names: DeviceNames,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    management_only: bool,
}

// A distinct outer shape makes old receivers reject a paged transfer before
// they can mistake its first page for a complete history.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum MemberSyncWire {
    Offer {
        member_sync_offer: Vec<Hash>,
        management_only: bool,
    },
    Page {
        member_sync_page: MemberSync,
        continues: bool,
    },
    Legacy(MemberSync),
}

#[derive(Serialize, Deserialize)]
struct MissingManagement {
    missing: Vec<Hash>,
}

#[derive(Serialize, Deserialize)]
struct SavedManagement {
    saved: bool,
}

impl MemberSync {
    pub fn new(bundle: ServiceBundle, device_names: DeviceNames, mode: MemberSyncMode) -> Self {
        let mut sync = Self {
            bundle,
            device_names,
            management_only: false,
        };
        sync.restrict(mode);
        sync
    }

    pub fn mode(&self) -> MemberSyncMode {
        if self.management_only {
            MemberSyncMode::Management
        } else {
            MemberSyncMode::Full
        }
    }

    fn restrict(&mut self, mode: MemberSyncMode) {
        if mode == MemberSyncMode::Management {
            self.management_only = true;
            self.bundle.services.clear();
            self.device_names = DeviceNames::default();
        }
    }

    pub(crate) async fn exchange(
        &self,
        connection: &iroh::endpoint::Connection,
        anchor: NetworkAnchor,
    ) -> io::Result<Self> {
        let mut stream = DataStream::open(connection).await?;
        self.write(&mut stream).await?;
        let mut reply = Self::read(&mut stream, anchor).await?;
        // Older responders return the full bundle regardless of the flag.
        reply.restrict(self.mode());
        Ok(reply)
    }

    fn validate_service_tail(&self) -> io::Result<()> {
        if self.bundle.services.len() > MAX_RECORDS {
            return Err(rejected());
        }
        if self.management_only
            && (!self.bundle.services.is_empty() || !self.device_names.is_empty())
        {
            return Err(rejected());
        }
        let empty_tail = serde_json::to_vec(&MemberSyncWire::Page {
            member_sync_page: Self {
                bundle: ServiceBundle {
                    management: Vec::new(),
                    services: Vec::new(),
                },
                device_names: self.device_names.clone(),
                management_only: self.management_only,
            },
            continues: false,
        })?;
        if empty_tail.len() > MAX_BUNDLE_BYTES {
            return Err(rejected());
        }
        if self
            .bundle
            .services
            .iter()
            .any(|record| record.len() > MAX_BUNDLE_BYTES / 2)
        {
            return Err(rejected());
        }
        Ok(())
    }

    async fn write_service_tail(&self, stream: &mut DataStream) -> io::Result<()> {
        let mut remaining = self.bundle.services.as_slice();
        loop {
            let raw_remaining: usize = remaining.iter().map(Vec::len).sum();
            if raw_remaining <= MAX_BUNDLE_BYTES / 2 {
                let final_bytes = serde_json::to_vec(&MemberSyncWire::Page {
                    member_sync_page: Self {
                        bundle: ServiceBundle {
                            management: Vec::new(),
                            services: remaining.to_vec(),
                        },
                        device_names: self.device_names.clone(),
                        management_only: self.management_only,
                    },
                    continues: false,
                })?;
                if final_bytes.len() <= MAX_BUNDLE_BYTES {
                    return write_bundle_bytes(&final_bytes, stream).await;
                }
            }
            if remaining.is_empty() || self.management_only {
                return Err(rejected());
            }
            let mut count = 0usize;
            let mut raw = 0usize;
            for record in remaining {
                let next_raw = raw.saturating_add(record.len());
                let estimated = next_raw
                    .saturating_mul(4)
                    .saturating_add(count.saturating_add(1).saturating_mul(4));
                if count > 0 && estimated > MAX_BUNDLE_BYTES - 1024 {
                    break;
                }
                raw = next_raw;
                count += 1;
            }
            let (count, bytes) = loop {
                let bytes = serde_json::to_vec(&MemberSyncWire::Page {
                    member_sync_page: Self {
                        bundle: ServiceBundle {
                            management: Vec::new(),
                            services: remaining[..count].to_vec(),
                        },
                        device_names: DeviceNames::default(),
                        management_only: self.management_only,
                    },
                    continues: true,
                })?;
                if bytes.len() <= MAX_BUNDLE_BYTES {
                    break (count, bytes);
                }
                if count <= 1 {
                    return Err(rejected());
                }
                count /= 2;
            };
            write_bundle_bytes(&bytes, stream).await?;
            remaining = &remaining[count..];
        }
    }

    pub async fn write(&self, stream: &mut DataStream) -> io::Result<()> {
        self.validate_service_tail()?;
        let raw_management_bytes: usize = self
            .bundle
            .management
            .iter()
            .map(|(header, body)| header.len() + body.as_ref().map_or(0, Vec::len))
            .sum();
        let raw_service_bytes: usize = self.bundle.services.iter().map(Vec::len).sum();
        if self.bundle.management.len() <= MAX_RECORDS
            && raw_management_bytes.saturating_add(raw_service_bytes) <= MAX_BUNDLE_BYTES / 2
        {
            let bytes = serde_json::to_vec(self)?;
            if bytes.len() <= MAX_BUNDLE_BYTES {
                return write_bundle_bytes(&bytes, stream).await;
            }
        }
        let mut remaining = self.bundle.management.as_slice();
        while !remaining.is_empty() {
            let (count, bytes) =
                crate::management_record::encode_history_page(remaining, |records| {
                    serde_json::to_vec(&MemberSyncWire::Page {
                        member_sync_page: MemberSync {
                            bundle: ServiceBundle {
                                management: records.to_vec(),
                                services: Vec::new(),
                            },
                            device_names: DeviceNames::default(),
                            management_only: self.management_only,
                        },
                        continues: true,
                    })
                    .map_err(io::Error::other)
                })?;
            write_bundle_bytes(&bytes, stream).await?;
            remaining = &remaining[count..];
        }
        self.write_service_tail(stream).await
    }

    pub async fn write_resuming(&self, stream: &mut DataStream) -> io::Result<()> {
        const TARGET_RECORDS: usize = 128;
        const TARGET_BYTES: usize = 1024 * 1024;
        self.validate_service_tail()?;
        let raw_management_bytes: usize = self
            .bundle
            .management
            .iter()
            .map(|(header, body)| header.len() + body.as_ref().map_or(0, Vec::len))
            .sum();
        let raw_service_bytes: usize = self.bundle.services.iter().map(Vec::len).sum();
        if self.bundle.management.len() <= TARGET_RECORDS
            && raw_management_bytes.saturating_add(raw_service_bytes) <= TARGET_BYTES / 2
        {
            let bytes = serde_json::to_vec(self)?;
            if bytes.len() <= TARGET_BYTES {
                return write_bundle_bytes(&bytes, stream).await;
            }
        }
        let mut remaining = self.bundle.management.as_slice();
        while !remaining.is_empty() {
            let mut limit = remaining.len().min(TARGET_RECORDS);
            let count = loop {
                let (count, bytes) =
                    crate::management_record::raw_records_page(&remaining[..limit], 0)?;
                if bytes.len() <= TARGET_BYTES || count == 1 {
                    break count;
                }
                limit = count.div_ceil(2);
            };
            let page = &remaining[..count];
            let ids: Vec<_> = page
                .iter()
                .map(|(header, _)| Hash::digest(header))
                .collect();
            write_bundle_bytes(
                &serde_json::to_vec(&MemberSyncWire::Offer {
                    member_sync_offer: ids.clone(),
                    management_only: self.management_only,
                })?,
                stream,
            )
            .await?;
            let needed: MissingManagement = read_bundle(stream).await?;
            let missing: ManagementRecords = page
                .iter()
                .zip(&ids)
                .filter(|(_, id)| needed.missing.contains(id))
                .map(|(record, _)| record.clone())
                .collect();
            if needed.missing
                != missing
                    .iter()
                    .map(|(header, _)| Hash::digest(header))
                    .collect::<Vec<_>>()
            {
                return Err(rejected());
            }
            write_bundle_bytes(
                &crate::management_record::encode_raw_records(&missing)?,
                stream,
            )
            .await?;
            let ack: SavedManagement = read_bundle(stream).await?;
            if !ack.saved {
                return Err(rejected());
            }
            remaining = &remaining[count..];
        }
        self.write_service_tail(stream).await
    }

    pub async fn exchange_resuming<F, Fut>(
        &self,
        connection: &iroh::endpoint::Connection,
        anchor: NetworkAnchor,
        known: ManagementAuth,
        persist: F,
    ) -> io::Result<Self>
    where
        F: FnMut(ManagementRecords) -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        let mut stream = DataStream::open(connection).await?;
        self.write_resuming(&mut stream).await?;
        let mut reply = Self::read_resuming(
            &mut stream,
            anchor,
            self.bundle.management.clone(),
            known,
            persist,
        )
        .await?;
        reply.restrict(self.mode());
        Ok(reply)
    }

    pub async fn read(stream: &mut DataStream, anchor: NetworkAnchor) -> io::Result<Self> {
        Self::read_with_anchor(stream, Some(anchor)).await
    }

    async fn read_with_anchor(
        stream: &mut DataStream,
        anchor: Option<NetworkAnchor>,
    ) -> io::Result<Self> {
        Self::read_resuming_inner(stream, anchor, Vec::new(), None, |_| async { Ok(()) }).await
    }

    /// The records and authority view come from one verified local snapshot.
    pub async fn read_resuming<F, Fut>(
        stream: &mut DataStream,
        anchor: NetworkAnchor,
        local: ManagementRecords,
        known: ManagementAuth,
        persist: F,
    ) -> io::Result<Self>
    where
        F: FnMut(ManagementRecords) -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        Self::read_resuming_inner(stream, Some(anchor), local, Some(known), persist).await
    }

    async fn read_resuming_inner<F, Fut>(
        stream: &mut DataStream,
        anchor: Option<NetworkAnchor>,
        local: ManagementRecords,
        known: Option<ManagementAuth>,
        mut persist: F,
    ) -> io::Result<Self>
    where
        F: FnMut(ManagementRecords) -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        let mut auth = known.or_else(|| anchor.map(ManagementAuth::new));
        let mut management = local;
        let mut wire = read_bundle(stream).await?;
        let mut resume_mode = None;
        loop {
            let MemberSyncWire::Offer {
                member_sync_offer: ids,
                management_only,
            } = wire
            else {
                break;
            };
            let verified = auth.as_mut().ok_or_else(rejected)?;
            if ids.is_empty()
                || ids.len() > MAX_RECORDS
                || ids
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != ids.len()
                || resume_mode.is_some_and(|mode| mode != management_only)
            {
                return Err(rejected());
            }
            resume_mode = Some(management_only);
            let missing: Vec<_> = ids
                .into_iter()
                .filter(|id| !verified.contains_operation(*id))
                .collect();
            write_bundle_bytes(
                &serde_json::to_vec(&MissingManagement {
                    missing: missing.clone(),
                })?,
                stream,
            )
            .await?;
            let bytes = read_bundle_bytes(stream).await?;
            let page = crate::management_record::decode_raw_records(&bytes)?;
            if page.len() != missing.len() {
                return Err(rejected());
            }
            for ((header, body), expected) in page.iter().zip(&missing) {
                if Hash::digest(header) != *expected {
                    return Err(rejected());
                }
                verified
                    .accept_record(header, body.as_deref())
                    .map_err(|_| rejected())?;
            }
            if !page.is_empty() {
                persist(page.clone()).await?;
            }
            management.extend(page);
            write_bundle_bytes(
                &serde_json::to_vec(&SavedManagement { saved: true })?,
                stream,
            )
            .await?;
            wire = read_bundle(stream).await?;
        }
        let (mut sync, mut continues) = match wire {
            MemberSyncWire::Legacy(sync) if resume_mode.is_none() => (sync, false),
            MemberSyncWire::Legacy(_) => return Err(rejected()),
            MemberSyncWire::Page {
                member_sync_page,
                continues,
            } if anchor.is_some() => (member_sync_page, continues),
            MemberSyncWire::Page { .. } | MemberSyncWire::Offer { .. } => return Err(rejected()),
        };
        if sync.bundle.management.len() > MAX_RECORDS || sync.bundle.services.len() > MAX_RECORDS {
            return Err(rejected());
        }
        if resume_mode
            .is_some_and(|mode| mode != sync.management_only || !sync.bundle.management.is_empty())
        {
            return Err(rejected());
        }
        let mut services = Vec::new();
        let mut in_service_pages = resume_mode.is_some();
        loop {
            let has_management = !sync.bundle.management.is_empty();
            if in_service_pages && has_management {
                return Err(rejected());
            }
            if continues && !sync.device_names.is_empty() {
                return Err(rejected());
            }
            if has_management {
                if continues && !sync.bundle.services.is_empty() {
                    return Err(rejected());
                }
                if let Some(auth) = &mut auth {
                    sync.bundle
                        .management
                        .retain(|(header, _)| !auth.contains_operation(Hash::digest(header)));
                    for (header, body) in &sync.bundle.management {
                        auth.accept_record(header, body.as_deref())
                            .map_err(|_| rejected())?;
                    }
                }
            }
            if services.len() + sync.bundle.services.len() > MAX_RECORDS {
                return Err(rejected());
            }
            if !continues {
                break;
            }
            if has_management {
                management.append(&mut sync.bundle.management);
            } else {
                if sync.management_only || sync.bundle.services.is_empty() {
                    return Err(rejected());
                }
                in_service_pages = true;
                services.append(&mut sync.bundle.services);
            }
            let MemberSyncWire::Page {
                member_sync_page: next,
                continues: more,
            } = read_bundle(stream).await?
            else {
                return Err(rejected());
            };
            if next.mode() != sync.mode()
                || next.bundle.management.len() > MAX_RECORDS
                || next.bundle.services.len() > MAX_RECORDS
            {
                return Err(rejected());
            }
            sync = next;
            continues = more;
        }
        management.append(&mut sync.bundle.management);
        services.append(&mut sync.bundle.services);
        sync.bundle.management = management;
        sync.bundle.services = services;
        sync.restrict(sync.mode());
        Ok(sync)
    }
}

pub fn next_member_sync_peer(
    peers: impl IntoIterator<Item = iroh_base::EndpointId>,
    after: Option<iroh_base::EndpointId>,
) -> Option<iroh_base::EndpointId> {
    peers
        .into_iter()
        .min_by_key(|peer| (after.is_some_and(|id| *peer <= id), *peer))
}
/// Verified management is publishable even when accompanying service changes
/// are rejected. Adapters commit this bundle before returning policy_error.
pub struct ServiceMerge {
    pub bundle: ServiceBundle,
    pub policy_error: Option<io::Error>,
}
impl ServiceBundle {
    pub fn merged(&self, anchor: NetworkAnchor, incoming: &Self) -> io::Result<Self> {
        let result = self.reconcile(anchor, incoming)?;
        if let Some(error) = result.policy_error {
            return Err(error);
        }
        Ok(result.bundle)
    }
    pub fn reconcile(&self, anchor: NetworkAnchor, incoming: &Self) -> io::Result<ServiceMerge> {
        ManagementAuth::replay_records(anchor, &incoming.management).map_err(|_| rejected())?;
        let mut management = self.management.clone();
        let existing: std::collections::BTreeSet<_> = management
            .iter()
            .map(|(header, _)| p2panda_core::Hash::digest(header))
            .collect();
        management.extend(
            incoming
                .management
                .iter()
                .filter(|(header, _)| !existing.contains(&p2panda_core::Hash::digest(header)))
                .cloned(),
        );
        let auth = ManagementAuth::replay_records(anchor, &management).map_err(|_| rejected())?;
        let current =
            ServiceLedger::replay(anchor, &auth, &self.services).map_err(|_| rejected())?;
        let (ledger, policy_error) = if incoming.services.len() > MAX_RECORDS {
            (current, Some(rejected()))
        } else {
            let (ledger, error) = current.reconcile(anchor, &auth, &incoming.services);
            (ledger, error.map(|_| rejected()))
        };
        Ok(ServiceMerge {
            bundle: Self {
                management,
                services: ledger.records().to_vec(),
            },
            policy_error,
        })
    }
    pub fn verify(&self, anchor: NetworkAnchor) -> io::Result<(ManagementAuth, ServiceLedger)> {
        if self.services.len() > MAX_RECORDS {
            return Err(rejected());
        }
        let auth =
            ManagementAuth::replay_records(anchor, &self.management).map_err(|_| rejected())?;
        let ledger =
            ServiceLedger::replay(anchor, &auth, &self.services).map_err(|_| rejected())?;
        Ok((auth, ledger))
    }
    pub async fn write(&self, stream: &mut DataStream) -> io::Result<()> {
        MemberSync::new(self.clone(), DeviceNames::default(), MemberSyncMode::Full)
            .write(stream)
            .await
    }
    /// Read a bounded legacy bundle. Paged histories use read_verified.
    pub async fn read(stream: &mut DataStream) -> io::Result<Self> {
        Ok(MemberSync::read_with_anchor(stream, None).await?.bundle)
    }
    /// Read paged management history against this node's trusted network.
    pub async fn read_verified(stream: &mut DataStream, anchor: NetworkAnchor) -> io::Result<Self> {
        Ok(MemberSync::read(stream, anchor).await?.bundle)
    }
}

const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
#[cfg(feature = "miopunch-test-hooks")]
#[doc(hidden)]
pub const TEST_MAX_BUNDLE_BYTES: usize = MAX_BUNDLE_BYTES;

async fn write_bundle_bytes(bytes: &[u8], stream: &mut DataStream) -> io::Result<()> {
    if bytes.len() > MAX_BUNDLE_BYTES {
        return Err(rejected());
    }
    for chunk in bytes.chunks(crate::data_stream::CHUNK_BYTES) {
        stream.write_chunk(chunk).await?;
    }
    stream.write_chunk(&[]).await
}

async fn read_bundle<T: serde::de::DeserializeOwned>(stream: &mut DataStream) -> io::Result<T> {
    let bytes = read_bundle_bytes(stream).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn read_bundle_bytes(stream: &mut DataStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let chunk = stream.read_chunk().await?;
        if chunk.is_empty() {
            break;
        }
        if bytes.len() + chunk.len() > MAX_BUNDLE_BYTES {
            return Err(rejected());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
fn rejected() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "invalid service history")
}

#[cfg(feature = "miopunch-test-hooks")]
#[doc(hidden)]
pub fn test_continuing_page(sync: MemberSync) -> Vec<u8> {
    serde_json::to_vec(&MemberSyncWire::Page {
        member_sync_page: sync,
        continues: true,
    })
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn member_sync_pages_record_count_and_rejects_invalid_pages() {
        let records: ManagementRecords = (0..MAX_RECORDS + 3)
            .map(|n| (n.to_be_bytes().to_vec(), None))
            .collect();
        let sync = MemberSync::new(
            ServiceBundle {
                management: records.clone(),
                services: vec![vec![3]],
            },
            DeviceNames::default(),
            MemberSyncMode::Full,
        );
        let (mut sending, mut wire, _unused) = DataStream::local(128 * 1024);
        let writer = async {
            sync.write(&mut sending).await.unwrap();
            sending.finish().unwrap();
        };
        let reader = async {
            let mut received = Vec::new();
            loop {
                let mut bytes = Vec::new();
                loop {
                    let length = wire.read_u32().await.unwrap();
                    if length == 0 {
                        break;
                    }
                    let start = bytes.len();
                    bytes.resize(start + length as usize, 0);
                    wire.read_exact(&mut bytes[start..]).await.unwrap();
                }
                let MemberSyncWire::Page {
                    member_sync_page,
                    continues,
                } = serde_json::from_slice(&bytes).unwrap()
                else {
                    panic!("missing page");
                };
                assert!(member_sync_page.bundle.management.len() <= MAX_RECORDS);
                received.extend(member_sync_page.bundle.management);
                if !continues {
                    assert_eq!(member_sync_page.bundle.services, vec![vec![3]]);
                    break;
                }
            }
            assert_eq!(received, records);
        };
        tokio::join!(writer, reader);

        let page = MemberSyncWire::Page {
            member_sync_page: MemberSync::new(
                ServiceBundle {
                    management: vec![(vec![1], None)],
                    services: vec![],
                },
                DeviceNames::default(),
                MemberSyncMode::Management,
            ),
            continues: true,
        };
        let bytes = serde_json::to_vec(&page).unwrap();
        assert!(serde_json::from_slice::<ServiceBundle>(&bytes).is_err());
        let (mut stream, _unused, mut input) = DataStream::local(4096);
        input.write_u32(bytes.len() as u32).await.unwrap();
        input.write_all(&bytes).await.unwrap();
        input.write_u32(0).await.unwrap();
        // Keep the connection open. Invalid first-page content must fail before
        // the receiver asks for another page or retains a growing prefix.
        let key = p2panda_core::SigningKey::generate();
        let anchor = NetworkAnchor {
            root: key.verifying_key(),
            genesis: Hash::from_bytes([0; 32]),
        };
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                MemberSync::read(&mut stream, anchor)
            )
            .await
            .unwrap()
            .is_err()
        );
    }

    #[tokio::test]
    async fn member_sync_small_history_keeps_original_wire_shape() {
        let sync = MemberSync::new(
            ServiceBundle {
                management: vec![(vec![2], None)],
                services: vec![],
            },
            DeviceNames::default(),
            MemberSyncMode::Management,
        );
        let (mut stream, mut wire, _unused) = DataStream::local(4096);
        sync.write(&mut stream).await.unwrap();
        let length = wire.read_u32().await.unwrap();
        let mut bytes = vec![0; length as usize];
        wire.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, serde_json::to_vec(&sync).unwrap());
        assert_eq!(wire.read_u32().await.unwrap(), 0);
    }

    fn signed_genesis() -> (p2panda_core::SigningKey, NetworkAnchor, ManagementRecords) {
        use crate::management_auth::ManagementExtension;
        use p2panda_auth::{
            Access, GroupsExtensionArgs,
            group::{GroupAction, GroupMember},
        };
        let root = p2panda_core::SigningKey::generate();
        let admin = p2panda_core::SigningKey::generate();
        let create = p2panda_core::Header::builder().build(
            &root,
            ManagementExtension {
                version: 1,
                log_id: [0; 16],
                group: GroupsExtensionArgs {
                    group_id: root.verifying_key(),
                    dependencies: vec![],
                    action: GroupAction::Create {
                        initial_members: vec![
                            (
                                GroupMember::Individual(root.verifying_key()),
                                Access::manage(),
                            ),
                            (
                                GroupMember::Individual(admin.verifying_key()),
                                Access::manage(),
                            ),
                        ],
                    },
                },
            },
        );
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: create.hash(),
        };
        (root, anchor, vec![(create.encode(), None)])
    }

    #[tokio::test]
    async fn member_sync_resuming_pages_large_service_history_over_bundle_limit() {
        let (root, anchor, management) = signed_genesis();
        let mut device_names = DeviceNames::default();
        device_names.set_local(&root, "LargeHistoryHost").unwrap();
        // 300 valid-sized (16 KiB) service records filled with 0xff serialize
        // above the 16 MiB single-frame JSON limit while staying well within
        // the 4,096-record ledger limit.
        let services: Vec<Vec<u8>> = (0u32..300)
            .map(|index| {
                let mut record = vec![0xffu8; 16 * 1024];
                record[..4].copy_from_slice(&index.to_be_bytes());
                record
            })
            .collect();
        let sync = MemberSync::new(
            ServiceBundle {
                management: management.clone(),
                services: services.clone(),
            },
            device_names.clone(),
            MemberSyncMode::Full,
        );
        assert!(serde_json::to_vec(&sync).unwrap().len() > MAX_BUNDLE_BYTES);

        // Resuming transfer (`write_resuming` <-> `read_resuming`) must page
        // the service tail across frames and preserve management, services, and
        // device display names.
        let (mut sending, mut outgoing, mut sender_input) = DataStream::local(128 * 1024);
        let (mut receiving, mut feedback, mut receiver_input) = DataStream::local(128 * 1024);
        let writer = async {
            sync.write_resuming(&mut sending).await?;
            sending.finish()
        };
        let up = async {
            tokio::io::copy(&mut outgoing, &mut receiver_input).await?;
            receiver_input.shutdown().await
        };
        let down = async {
            tokio::io::copy(&mut feedback, &mut sender_input).await?;
            sender_input.shutdown().await
        };
        let reader = async {
            let received = MemberSync::read_resuming(
                &mut receiving,
                anchor,
                Vec::new(),
                ManagementAuth::new(anchor),
                |_| async { Ok(()) },
            )
            .await?;
            receiving.finish()?;
            Ok::<_, io::Error>(received)
        };
        let (_, _, _, resumed) = tokio::try_join!(writer, up, down, reader).unwrap();
        assert_eq!(resumed.mode(), MemberSyncMode::Full);
        assert_eq!(resumed.bundle.management, management);
        assert_eq!(resumed.bundle.services, services);
        assert_eq!(resumed.device_names, device_names);

        // Non-resuming transfer (`write` <-> `read`) must also page the large
        // service tail symmetrically.
        let (mut sending, mut wire, _unused) = DataStream::local(128 * 1024);
        let (mut receiving, _unused, mut input) = DataStream::local(128 * 1024);
        let writer = async {
            sync.write(&mut sending).await?;
            sending.finish()
        };
        let relay = async {
            tokio::io::copy(&mut wire, &mut input).await?;
            input.shutdown().await
        };
        let (_, _, direct) =
            tokio::try_join!(writer, relay, MemberSync::read(&mut receiving, anchor)).unwrap();
        assert_eq!(direct.mode(), MemberSyncMode::Full);
        assert_eq!(direct.bundle.management, management);
        assert_eq!(direct.bundle.services, services);
        assert_eq!(direct.device_names, device_names);
    }

    #[tokio::test]
    async fn member_sync_rejects_invalid_service_pages() {
        let (root, anchor, management) = signed_genesis();
        let mut device_names = DeviceNames::default();
        device_names.set_local(&root, "Peer").unwrap();

        async fn read_frames(anchor: NetworkAnchor, frames: &[Vec<u8>]) -> io::Result<MemberSync> {
            let (mut stream, _unused, mut input) = DataStream::local(128 * 1024);
            let writer = async {
                for frame in frames {
                    for chunk in frame.chunks(crate::data_stream::CHUNK_BYTES) {
                        input.write_u32(chunk.len() as u32).await?;
                        input.write_all(chunk).await?;
                    }
                    input.write_u32(0).await?;
                }
                input.shutdown().await
            };
            let (_, result) = tokio::join!(writer, MemberSync::read(&mut stream, anchor));
            result
        }

        let encode_page =
            |bundle: ServiceBundle, names: DeviceNames, management_only: bool, continues: bool| {
                serde_json::to_vec(&MemberSyncWire::Page {
                    member_sync_page: MemberSync {
                        bundle,
                        device_names: names,
                        management_only,
                    },
                    continues,
                })
                .unwrap()
            };

        // 1. Truncated continuing service page (EOF without final page).
        let continuing_service = encode_page(
            ServiceBundle {
                management: Vec::new(),
                services: vec![vec![1, 2, 3]],
            },
            DeviceNames::default(),
            false,
            true,
        );
        assert!(
            read_frames(anchor, std::slice::from_ref(&continuing_service))
                .await
                .is_err()
        );

        // 2. Empty continuing service page.
        let empty_continuing = encode_page(
            ServiceBundle::default(),
            DeviceNames::default(),
            false,
            true,
        );
        let final_empty = encode_page(
            ServiceBundle::default(),
            DeviceNames::default(),
            false,
            false,
        );
        assert!(
            read_frames(anchor, &[empty_continuing, final_empty.clone()])
                .await
                .is_err()
        );

        // 3. Continuing service page in Management-only mode.
        let mgmt_only_service = encode_page(
            ServiceBundle {
                management: Vec::new(),
                services: vec![vec![9]],
            },
            DeviceNames::default(),
            true,
            true,
        );
        let mgmt_only_final = encode_page(
            ServiceBundle::default(),
            DeviceNames::default(),
            true,
            false,
        );
        assert!(
            read_frames(anchor, &[mgmt_only_service, mgmt_only_final])
                .await
                .is_err()
        );

        // 4. Continuing service page carrying device_names.
        let service_with_names = encode_page(
            ServiceBundle {
                management: Vec::new(),
                services: vec![vec![7]],
            },
            device_names,
            false,
            true,
        );
        assert!(
            read_frames(anchor, &[service_with_names, final_empty.clone()])
                .await
                .is_err()
        );

        // 5. Management page arriving after a continuing service page.
        let late_management = encode_page(
            ServiceBundle {
                management,
                services: Vec::new(),
            },
            DeviceNames::default(),
            false,
            false,
        );
        assert!(
            read_frames(anchor, &[continuing_service, late_management])
                .await
                .is_err()
        );

        // 6. Cumulative service count across pages exceeding MAX_RECORDS.
        let full_page = encode_page(
            ServiceBundle {
                management: Vec::new(),
                services: vec![vec![1]; MAX_RECORDS],
            },
            DeviceNames::default(),
            false,
            true,
        );
        let overflow_final = encode_page(
            ServiceBundle {
                management: Vec::new(),
                services: vec![vec![2]],
            },
            DeviceNames::default(),
            false,
            false,
        );
        assert!(
            read_frames(anchor, &[full_page, overflow_final])
                .await
                .is_err()
        );
    }
}
