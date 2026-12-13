//! Bounded transfer of original signed control records. No admission secret,
//! invitation bearer or business file content is included in this history.
use crate::{
    admission_history_wire::{self as history, History, HistoryBinding, HistoryCheckpoint},
    data_stream::DataStream,
    device_name::DeviceNames,
    management_auth::{ManagementAuth, NetworkAnchor},
    management_record::{HistoryPrefix, HistoryRecord, MAX_PAGE_BYTES, raw_records_page},
    service_policy::{GuestInvitation, MAX_RECORDS, ServiceLedger},
};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};

/// Ordered complete originals, not a pending queue or a service ledger.
/// Page limits apply during transfer, never to the entire applied history.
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
                maximum: MAX_PAGE_BYTES,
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
            maximum: MAX_PAGE_BYTES,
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
const GUEST_PAGES: &[u8] = b"miocube/guest-history/pages/1";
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberSyncMode {
    Full,
    Management,
    /// Routine member contact with signed names, without service policies.
    Names,
}

impl MemberSyncMode {
    pub fn carries_names(self) -> bool {
        matches!(self, Self::Names | Self::Full)
    }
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

/// Every admitted member exchange carries management history.
/// Only Full includes services. Both Names and Full carry signed names.
#[derive(Serialize, Deserialize)]
pub struct MemberSync {
    #[serde(flatten)]
    pub bundle: ServiceBundle,
    #[serde(default, skip_serializing_if = "DeviceNames::is_empty")]
    pub device_names: DeviceNames,
    mode: MemberSyncMode,
}

// Single bundles are complete. Paged exchanges end only at a service tail;
// no page of originals can be mistaken for the final commit candidate.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum MemberSyncWire {
    Prefix {
        member_sync_prefix: usize,
        mode: MemberSyncMode,
    },
    Originals {
        member_sync_originals: usize,
        mode: MemberSyncMode,
    },
    Offer {
        member_sync_offer: Vec<Hash>,
        mode: MemberSyncMode,
    },
    Page {
        member_sync_page: MemberSync,
        continues: bool,
    },
    Single(MemberSync),
}

#[derive(Serialize, Deserialize)]
struct MissingManagement {
    missing: Vec<Hash>,
}

#[derive(Serialize, Deserialize)]
struct SavedManagement {
    saved: bool,
}

/// A reply relative to the exact immutable management snapshot passed to
/// read_delta. Only additions are in sync.bundle.management. Recheck the
/// base and live admission under the host writer before installing anything.
pub struct VerifiedMemberDelta {
    pub sync: MemberSync,
    pub auth: Arc<ManagementAuth>,
    base: Arc<ManagementAuth>,
}

impl VerifiedMemberDelta {
    pub fn matches_base(&self, current: &Arc<ManagementAuth>) -> bool {
        Arc::ptr_eq(&self.base, current)
    }
}

async fn verify_additions(
    mut auth: Arc<ManagementAuth>,
    page: ManagementRecords,
) -> io::Result<(Arc<ManagementAuth>, ManagementRecords)> {
    if page.is_empty() {
        return Ok((auth, page));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        static VERIFIERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let permit = VERIFIERS.acquire().await.map_err(|_| rejected())?;
        let (send, receive) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            for (header, body) in &page {
                if send.is_closed() {
                    return;
                }
                if Arc::make_mut(&mut auth)
                    .accept_record(header, body.as_deref())
                    .is_err()
                {
                    let _ = send.send(Err(rejected()));
                    return;
                }
            }
            let _ = send.send(Ok((auth, page)));
        });
        receive.await.map_err(|_| rejected())?
    }
    #[cfg(target_arch = "wasm32")]
    {
        Arc::make_mut(&mut auth)
            .replay_page(&page)
            .map_err(|_| rejected())?;
        Ok((auth, page))
    }
}

// A known signed header is not evidence that the peer supplied its complete
// body. Validate that binding before discarding duplicates from direct frames.
fn additions(auth: &ManagementAuth, page: ManagementRecords) -> io::Result<ManagementRecords> {
    let mut additions = Vec::new();
    for (bytes, body) in page {
        if let Some(header) = auth.header_by_hash(Hash::digest(&bytes)) {
            crate::management_auth::validate_complete_header(
                header.as_ref().clone(),
                body.as_deref(),
                auth.anchor(),
            )
            .map_err(|_| rejected())?;
        } else {
            additions.push((bytes, body));
        }
    }
    Ok(additions)
}

// Both transfer directions use the same binary envelope. A single original
// may exceed the scheduling target, but never the hard frame bound.
fn page_fits(size: usize, record: &(Vec<u8>, Option<Vec<u8>>)) -> Option<usize> {
    let next = size.saturating_add(8).saturating_add(record.byte_len());
    (size == 4 || next <= history::TARGET_BYTES).then_some(next)
}

// If the receiver is ahead, compare just the sender's range. A different
// ordering or fork falls back to asking for actual missing IDs.
fn verified_prefix(auth: &ManagementAuth, count: usize) -> HistoryPrefix {
    use crate::management_auth::{history_seed, history_step};

    if count >= auth.headers().len() {
        return HistoryPrefix::from_verified(auth);
    }
    HistoryPrefix {
        count: count as u64,
        revision: auth.headers()[..count]
            .iter()
            .fold(history_seed(auth.anchor()), |prev, h| {
                history_step(prev, Hash::digest(h))
            }),
    }
}

impl MemberSync {
    pub fn management(records: ManagementRecords) -> Self {
        Self::new(
            ServiceBundle {
                management: records,
                services: Vec::new(),
            },
            DeviceNames::default(),
            MemberSyncMode::Management,
        )
    }

    /// Opt-in preflight on an already authenticated, negotiated management
    /// stream. Equal summaries only suppress transport of originals, never
    /// authorization, expiry, pending receipts or corrective publication.
    pub async fn management_matches(
        stream: &mut DataStream,
        auth: &ManagementAuth,
    ) -> io::Result<bool> {
        let revision = auth.revision();
        stream.write_control(&revision).await?;
        Ok(stream.read_control::<Hash>().await? == revision)
    }

    pub fn new(bundle: ServiceBundle, device_names: DeviceNames, mode: MemberSyncMode) -> Self {
        let mut sync = Self {
            bundle,
            device_names,
            mode,
        };
        if mode != MemberSyncMode::Full {
            sync.bundle.services.clear();
        }
        if !mode.carries_names() {
            sync.device_names = DeviceNames::default();
        }
        sync
    }

    pub fn mode(&self) -> MemberSyncMode {
        self.mode
    }

    fn check_reply(&self, reply: Self) -> io::Result<Self> {
        if self.mode != reply.mode {
            return Err(rejected());
        }
        Ok(reply)
    }

    pub(crate) async fn exchange(
        &self,
        connection: &iroh::endpoint::Connection,
        anchor: NetworkAnchor,
    ) -> io::Result<Self> {
        let mut stream = DataStream::open(connection).await?;
        self.write(&mut stream).await?;
        self.check_reply(Self::read(&mut stream, anchor).await?)
    }

    fn validate_mode(&self) -> io::Result<()> {
        if self.bundle.services.len() > MAX_RECORDS
            || (self.mode != MemberSyncMode::Full && !self.bundle.services.is_empty())
            || (!self.mode.carries_names() && !self.device_names.is_empty())
        {
            return Err(rejected());
        }
        Ok(())
    }

    fn validate_service_tail(&self) -> io::Result<()> {
        self.validate_mode()?;
        let empty_tail = serde_json::to_vec(&MemberSyncWire::Page {
            member_sync_page: Self {
                bundle: ServiceBundle {
                    management: Vec::new(),
                    services: Vec::new(),
                },
                device_names: self.device_names.clone(),
                mode: self.mode,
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
                        mode: self.mode,
                    },
                    continues: false,
                })?;
                if final_bytes.len() <= MAX_BUNDLE_BYTES {
                    return write_bundle_bytes(&final_bytes, stream).await;
                }
            }
            if remaining.is_empty() || self.mode != MemberSyncMode::Full {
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
                        mode: self.mode,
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

    fn single_frame(&self) -> io::Result<Option<Vec<u8>>> {
        self.validate_service_tail()?;
        let records = &self.bundle.management;
        if records.len() > POLICY_PAGE_RECORDS {
            return Ok(None);
        }
        let raw = records
            .iter()
            .map(|(header, body)| header.len() + body.as_ref().map_or(0, Vec::len))
            .chain(self.bundle.services.iter().map(Vec::len))
            .sum::<usize>();
        if raw > history::TARGET_BYTES / 2 {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(self)?;
        Ok((bytes.len() <= history::TARGET_BYTES).then_some(bytes))
    }

    /// One-way transfer. The frame preceding the raw pages declares their
    /// total record count, leaving the full binary page budget for originals.
    pub async fn write(&self, stream: &mut DataStream) -> io::Result<()> {
        if let Some(bytes) = self.single_frame()? {
            return write_bundle_bytes(&bytes, stream).await;
        }
        let mut remaining = self.bundle.management.as_slice();
        if !remaining.is_empty() {
            let start = MemberSyncWire::Originals {
                member_sync_originals: remaining.len(),
                mode: self.mode,
            };
            write_bundle_bytes(&serde_json::to_vec(&start)?, stream).await?;
            while !remaining.is_empty() {
                let mut count = 0;
                let mut size = 4;
                for record in remaining.iter().take(POLICY_PAGE_RECORDS) {
                    let Some(next) = page_fits(size, record) else {
                        break;
                    };
                    size = next;
                    count += 1;
                }
                let (count, bytes) = raw_records_page(&remaining[..count], 0)?;
                write_bundle_bytes(&bytes, stream).await?;
                remaining = &remaining[count..];
            }
        }
        self.write_service_tail(stream).await
    }

    pub async fn write_resuming(&self, stream: &mut DataStream) -> io::Result<()> {
        if let Some(bytes) = self.single_frame()? {
            return write_bundle_bytes(&bytes, stream).await;
        }
        let records = &self.bundle.management;
        let mut skip = 0;
        if !records.is_empty() {
            let probe = MemberSyncWire::Prefix {
                member_sync_prefix: records.len(),
                mode: self.mode,
            };
            write_bundle_bytes(&serde_json::to_vec(&probe)?, stream).await?;
            // A peer can decline its own originals, never grant admission.
            let (anchor, prefix): (NetworkAnchor, HistoryPrefix) = read_bundle(stream).await?;
            if anchor.genesis != Hash::digest(&records[0].0) {
                return Err(rejected());
            }
            skip = prefix.matched_len(anchor, records);
        }
        self.write_offers(stream, records[skip..].iter()).await
    }

    /// Management-only, paged path after a negotiated revision miss. Borrow
    /// the frozen history and copy only the originals the peer requests.
    pub async fn write_management(
        stream: &mut DataStream,
        history: &crate::applied_history::AppliedHistory,
    ) -> io::Result<()> {
        Self::management(Vec::new())
            .write_offers(stream, history.iter())
            .await
    }

    async fn write_offers<'a>(
        &self,
        stream: &mut DataStream,
        records: impl Iterator<Item = &'a (Vec<u8>, Option<Vec<u8>>)>,
    ) -> io::Result<()> {
        let mut remaining = records.peekable();
        let mut page = Vec::with_capacity(POLICY_PAGE_RECORDS);
        while remaining.peek().is_some() {
            page.clear();
            let mut size = 4;
            while page.len() < POLICY_PAGE_RECORDS {
                let Some(&record) = remaining.peek() else {
                    break;
                };
                let Some(next) = page_fits(size, record) else {
                    break;
                };
                if next > MAX_BUNDLE_BYTES {
                    return Err(rejected());
                }
                size = next;
                page.push(record);
                remaining.next();
            }
            let ids: Vec<_> = page
                .iter()
                .map(|(header, _)| Hash::digest(header))
                .collect();
            write_bundle_bytes(
                &serde_json::to_vec(&MemberSyncWire::Offer {
                    member_sync_offer: ids.clone(),
                    mode: self.mode,
                })?,
                stream,
            )
            .await?;
            let needed: MissingManagement = read_bundle(stream).await?;
            let mut requested = needed.missing.iter().peekable();
            let mut missing = Vec::new();
            for (record, id) in page.iter().zip(&ids) {
                if requested.next_if_eq(&id).is_some() {
                    missing.push((**record).clone());
                }
            }
            if requested.next().is_some() {
                return Err(rejected());
            }
            if missing.is_empty() {
                continue;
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
        let reply = Self::read_resuming(
            &mut stream,
            anchor,
            self.bundle.management.clone(),
            known,
            persist,
        )
        .await?;
        self.check_reply(reply)
    }

    pub async fn read(stream: &mut DataStream, anchor: NetworkAnchor) -> io::Result<Self> {
        Self::read_with_anchor(stream, Some(anchor)).await
    }

    async fn read_with_anchor(
        stream: &mut DataStream,
        anchor: Option<NetworkAnchor>,
    ) -> io::Result<Self> {
        Self::read_resuming_inner(stream, anchor, Vec::new(), None, |_| async { Ok(()) })
            .await
            .map(|(sync, _)| sync)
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
        Self::read_resuming_inner(stream, Some(anchor), local, Some(Arc::new(known)), persist)
            .await
            .map(|(sync, _)| sync)
    }

    /// Read against an immutable base without copying the originals. The
    /// persistence callback still runs before each durable page ACK.
    pub async fn read_delta<F, Fut>(
        stream: &mut DataStream,
        base: Arc<ManagementAuth>,
        persist: F,
    ) -> io::Result<VerifiedMemberDelta>
    where
        F: FnMut(ManagementRecords) -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        let (sync, auth) = Self::read_resuming_inner(
            stream,
            Some(base.anchor()),
            Vec::new(),
            Some(base.clone()),
            persist,
        )
        .await?;
        Ok(VerifiedMemberDelta {
            sync,
            auth: auth.ok_or_else(rejected)?,
            base,
        })
    }

    async fn read_resuming_inner<F, Fut>(
        stream: &mut DataStream,
        anchor: Option<NetworkAnchor>,
        local: ManagementRecords,
        known: Option<Arc<ManagementAuth>>,
        mut persist: F,
    ) -> io::Result<(Self, Option<Arc<ManagementAuth>>)>
    where
        F: FnMut(ManagementRecords) -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        if known
            .as_ref()
            .is_some_and(|view| Some(view.anchor()) != anchor)
        {
            return Err(rejected());
        }
        let resumable = known.is_some();
        let mut auth = known.or_else(|| anchor.map(ManagementAuth::new).map(Arc::new));
        let mut management = local;
        let mut wire = read_bundle(stream).await?;
        let mut resume_mode = None;
        if let MemberSyncWire::Prefix {
            member_sync_prefix: count,
            mode,
        } = wire
        {
            if !resumable || count == 0 {
                return Err(rejected());
            }
            let verified = auth.as_ref().ok_or_else(rejected)?;
            let prefix = verified_prefix(verified, count);
            write_bundle_bytes(&serde_json::to_vec(&(verified.anchor(), prefix))?, stream).await?;
            resume_mode = Some(mode);
            wire = read_bundle(stream).await?;
        }
        if let MemberSyncWire::Originals {
            member_sync_originals: mut remaining,
            mode,
        } = wire
        {
            if remaining == 0 || resume_mode.is_some() {
                return Err(rejected());
            }
            while remaining != 0 {
                let verified = auth.take().ok_or_else(rejected)?;
                let bytes = read_bundle_bytes(stream).await?;
                let page = crate::management_record::decode_raw_records(&bytes)?;
                if page.is_empty() || page.len() > remaining.min(POLICY_PAGE_RECORDS) {
                    return Err(rejected());
                }
                remaining -= page.len();
                let page = additions(&verified, page)?;
                let (verified, page) = verify_additions(verified, page).await?;
                auth = Some(verified);
                management.extend(page);
            }
            resume_mode = Some(mode);
            wire = read_bundle(stream).await?;
            if !matches!(wire, MemberSyncWire::Page { .. }) {
                return Err(rejected());
            }
        }
        while let MemberSyncWire::Offer {
            member_sync_offer: ids,
            mode,
        } = wire
        {
            if !resumable
                || ids.is_empty()
                || ids.len() > POLICY_PAGE_RECORDS
                || ids
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != ids.len()
                || resume_mode.is_some_and(|expected| expected != mode)
            {
                return Err(rejected());
            }
            let verified = auth.as_ref().ok_or_else(rejected)?;
            resume_mode = Some(mode);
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
            if missing.is_empty() {
                wire = read_bundle(stream).await?;
                continue;
            }
            let verified = auth.take().ok_or_else(rejected)?;
            let bytes = read_bundle_bytes(stream).await?;
            let page = crate::management_record::decode_raw_records(&bytes)?;
            if page.len() != missing.len() {
                return Err(rejected());
            }
            if page
                .iter()
                .zip(&missing)
                .any(|((header, _), expected)| Hash::digest(header) != *expected)
            {
                return Err(rejected());
            }
            let (verified, page) = verify_additions(verified, page).await?;
            auth = Some(verified);
            persist(page.clone()).await?;
            management.extend(page);
            write_bundle_bytes(
                &serde_json::to_vec(&SavedManagement { saved: true })?,
                stream,
            )
            .await?;
            wire = read_bundle(stream).await?;
        }
        let mut sync = match wire {
            MemberSyncWire::Single(mut sync) if resume_mode.is_none() => {
                if sync.bundle.management.len() > POLICY_PAGE_RECORDS
                    || sync.bundle.services.len() > MAX_RECORDS
                {
                    return Err(rejected());
                }
                if let Some(view) = auth.take() {
                    let page = additions(&view, sync.bundle.management)?;
                    let (verified, page) = verify_additions(view, page).await?;
                    auth = Some(verified);
                    sync.bundle.management = page;
                }
                management.append(&mut sync.bundle.management);
                sync
            }
            MemberSyncWire::Page { .. } if anchor.is_some() => {
                let mut services = Vec::new();
                loop {
                    let MemberSyncWire::Page {
                        member_sync_page: mut page,
                        continues,
                    } = wire
                    else {
                        return Err(rejected());
                    };
                    if resume_mode.is_some_and(|mode| mode != page.mode)
                        || !page.bundle.management.is_empty()
                        || services.len() + page.bundle.services.len() > MAX_RECORDS
                    {
                        return Err(rejected());
                    }
                    if continues
                        && (page.mode != MemberSyncMode::Full
                            || page.bundle.services.is_empty()
                            || !page.device_names.is_empty())
                    {
                        return Err(rejected());
                    }
                    services.append(&mut page.bundle.services);
                    if !continues {
                        page.bundle.services = services;
                        break page;
                    }
                    resume_mode = Some(page.mode);
                    wire = read_bundle(stream).await?;
                }
            }
            _ => return Err(rejected()),
        };
        sync.bundle.management = management;
        sync.validate_mode()?;
        Ok((sync, auth))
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

/// A single commit candidate. Local waiters that became ready are part of
/// management, never attributed to the remote delta or its page receipts.
pub struct ReconciledHistory {
    pub management: ManagementRecords,
    pub pending: ManagementRecords,
    pub auth: ManagementAuth,
    pub ledger: ServiceLedger,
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
        let (bundle, _, ledger, policy_error) = self.reconcile_verified(anchor, incoming)?;
        Ok(ServiceMerge {
            bundle: Self {
                management: bundle,
                services: ledger.records().to_vec(),
            },
            policy_error,
        })
    }

    /// Return the verified projection directly. Management corrections are
    /// independent of the optional service-stream rejection.
    pub fn reconcile_verified(
        &self,
        anchor: NetworkAnchor,
        incoming: &Self,
    ) -> io::Result<(
        ManagementRecords,
        ManagementAuth,
        ServiceLedger,
        Option<io::Error>,
    )> {
        let next = self.reconcile_with_pending(anchor, incoming, Vec::new())?;
        Ok((next.management, next.auth, next.ledger, next.policy_error))
    }

    /// Verify the incoming history independently, then settle the local
    /// queue before evaluating either service history against the final view.
    pub fn reconcile_with_pending(
        &self,
        anchor: NetworkAnchor,
        incoming: &Self,
        pending: ManagementRecords,
    ) -> io::Result<ReconciledHistory> {
        let remote =
            ManagementAuth::replay_records(anchor, &incoming.management).map_err(|_| rejected())?;
        let (mut management, mut auth) = if incoming.management.starts_with(&self.management) {
            (incoming.management.clone(), remote)
        } else {
            let mut management = self.management.clone();
            let existing: std::collections::BTreeSet<_> = management
                .iter()
                .map(|(header, _)| Hash::digest(header))
                .collect();
            management.extend(
                incoming
                    .management
                    .iter()
                    .filter(|(header, _)| !existing.contains(&Hash::digest(header)))
                    .cloned(),
            );
            let auth =
                ManagementAuth::replay_records(anchor, &management).map_err(|_| rejected())?;
            (management, auth)
        };
        let mut pending = pending;
        if !pending.is_empty() {
            let settled = crate::pending_management::settle_after_bundle(&auth, pending)
                .map_err(|_| rejected())?;
            management.extend(settled.applied);
            auth = settled.auth;
            pending = settled.pending;
        }
        let current =
            ServiceLedger::replay(anchor, &auth, &self.services).map_err(|_| rejected())?;
        let (ledger, policy_error) = if incoming.services.len() > MAX_RECORDS {
            (current, Some(rejected()))
        } else if incoming.services.is_empty() {
            (current, None)
        } else {
            let (ledger, error) = current.reconcile(anchor, &auth, &incoming.services);
            (ledger, error.map(|_| rejected()))
        };
        Ok(ReconciledHistory {
            management,
            pending,
            auth,
            ledger,
            policy_error,
        })
    }

    pub fn verify(&self, anchor: NetworkAnchor) -> io::Result<(ManagementAuth, ServiceLedger)> {
        Self::verify_parts(anchor, &self.management, &self.services)
    }

    /// Replay complete ordered originals without charging a pending or
    /// transport-page budget. Only service records use the ledger count cap.
    pub fn verify_parts(
        anchor: NetworkAnchor,
        management: &[(Vec<u8>, Option<Vec<u8>>)],
        services: &[Vec<u8>],
    ) -> io::Result<(ManagementAuth, ServiceLedger)> {
        if services.len() > MAX_RECORDS {
            return Err(rejected());
        }
        let auth = ManagementAuth::replay_records(anchor, management).map_err(|_| rejected())?;
        let ledger = ServiceLedger::replay(anchor, &auth, services).map_err(|_| rejected())?;
        Ok((auth, ledger))
    }
    pub async fn write(&self, stream: &mut DataStream) -> io::Result<()> {
        MemberSync::new(self.clone(), DeviceNames::default(), MemberSyncMode::Full)
            .write(stream)
            .await
    }
    /// Read a single bounded bundle. Paged histories require read_verified.
    pub async fn read(stream: &mut DataStream) -> io::Result<Self> {
        Ok(MemberSync::read_with_anchor(stream, None).await?.bundle)
    }
    /// Read paged management history against this node's trusted network.
    pub async fn read_verified(stream: &mut DataStream, anchor: NetworkAnchor) -> io::Result<Self> {
        Ok(MemberSync::read(stream, anchor).await?.bundle)
    }
}

const MAX_BUNDLE_BYTES: usize = MAX_PAGE_BYTES;
#[cfg(feature = "miocube-test-hooks")]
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

#[cfg(feature = "miocube-test-hooks")]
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
            let mut announced = false;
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
                if !announced {
                    assert!(matches!(
                        serde_json::from_slice(&bytes).unwrap(),
                        MemberSyncWire::Originals {
                            member_sync_originals,
                            mode: MemberSyncMode::Full,
                        } if member_sync_originals == records.len()
                    ));
                    announced = true;
                    continue;
                }
                if received.len() < records.len() {
                    let page = crate::management_record::decode_raw_records(&bytes).unwrap();
                    assert!(!page.is_empty() && page.len() <= POLICY_PAGE_RECORDS);
                    received.extend(page);
                    continue;
                }
                let MemberSyncWire::Page {
                    member_sync_page,
                    continues,
                } = serde_json::from_slice(&bytes).unwrap()
                else {
                    panic!("missing page");
                };
                assert!(member_sync_page.bundle.management.is_empty());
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
    async fn one_way_binary_history_preserves_signed_bodies_regardless_of_digit_width() {
        let root = p2panda_core::SigningKey::generate();
        let admin = p2panda_core::SigningKey::generate();
        for byte in [0, 255] {
            let body = vec![byte; 4 * 1024 * 1024];
            let (anchor, record) = crate::management_auth::fixtures::create(
                &root,
                admin.verifying_key(),
                [1; 16],
                Some(&body),
            );
            let bundle = ServiceBundle {
                management: vec![record.into_parts()],
                services: Vec::new(),
            };
            let (mut sending, mut wire, _unused) = DataStream::local(128 * 1024);
            let (mut receiving, _unused, mut input) = DataStream::local(128 * 1024);
            let writer = async {
                bundle.write(&mut sending).await?;
                sending.finish()
            };
            let relay = async {
                tokio::io::copy(&mut wire, &mut input).await?;
                input.shutdown().await
            };
            let (_, _, received) = tokio::try_join!(
                writer,
                relay,
                ServiceBundle::read_verified(&mut receiving, anchor)
            )
            .unwrap();
            assert_eq!(received.management, bundle.management);
            let (auth, _) = received.verify(anchor).unwrap();
            let mut damaged = received.management;
            damaged[0].1 = None;
            assert!(additions(&auth, damaged).is_err());
        }
    }

    async fn transfer_known_prefix(sync: &MemberSync, base: Arc<ManagementAuth>) -> MemberSync {
        let (mut sending, mut outgoing, mut sender_input) = DataStream::local(4096);
        let (mut receiving, mut feedback, mut receiver_input) = DataStream::local(4096);
        let writer = async {
            sync.write_resuming(&mut sending).await?;
            sending.finish()
        };
        let up = async {
            tokio::io::copy(&mut outgoing, &mut receiver_input).await?;
            receiver_input.shutdown().await
        };
        let down = async {
            let bytes = tokio::io::copy(&mut feedback, &mut sender_input).await?;
            sender_input.shutdown().await?;
            Ok::<_, io::Error>(bytes)
        };
        let reader = async {
            let delta = MemberSync::read_delta(&mut receiving, base.clone(), |_| async {
                panic!("known originals cannot require persistence")
            })
            .await?;
            receiving.finish()?;
            Ok::<_, io::Error>(delta)
        };
        let (_, _, bytes, delta) = tokio::try_join!(writer, up, down, reader).unwrap();
        let prefix = (base.anchor(), HistoryPrefix::from_verified(&base));
        assert_eq!(bytes, serde_json::to_vec(&prefix).unwrap().len() as u64 + 8);
        assert!(delta.matches_base(&base));
        assert!(delta.sync.bundle.management.is_empty());
        delta.sync
    }

    #[tokio::test]
    async fn known_prefix_still_delivers_the_full_rule_or_only_signed_names() {
        use crate::service_policy::{RuleTarget, Service};
        let (anchor, records, _, admin) =
            crate::admission_history_wire::test_fixtures::signed_history();
        let base = Arc::new(ManagementAuth::replay_records(anchor, &records).unwrap());
        let provider = admin.verifying_key();
        let mut names = DeviceNames::default();
        names.set_local(&admin, "New name").unwrap();
        let ledger = ServiceLedger::for_network(anchor);
        let action = ledger
            .edit_rule(provider, Service::Files, None, RuleTarget::Guests, true)
            .unwrap();
        let rule = ledger.author(anchor, &base, &admin, action).unwrap();
        let bundle = ServiceBundle {
            management: records,
            services: vec![rule],
        };
        let full = MemberSync::new(bundle.clone(), names.clone(), MemberSyncMode::Full);
        let received = transfer_known_prefix(&full, base.clone()).await;
        let saved = ledger
            .merge(anchor, &base, &received.bundle.services)
            .unwrap();
        assert!(saved.rule(provider, Service::Files).rule.guests);

        let routine = MemberSync::new(bundle.clone(), names.clone(), MemberSyncMode::Names);
        let received = transfer_known_prefix(&routine, base.clone()).await;
        assert_eq!(received.mode(), MemberSyncMode::Names);
        assert!(received.bundle.services.is_empty());
        let mut visible = DeviceNames::default();
        visible.merge_members(&base.nodes(), received.device_names);
        assert_eq!(visible.name(provider), Some("New name"));
        let management = MemberSync::new(bundle, names, MemberSyncMode::Management);
        assert!(management.device_names.is_empty());
        assert!(management.bundle.services.is_empty());
    }

    #[test]
    fn bundle_settles_waiters_even_when_the_service_tail_is_rejected() {
        let (anchor, records, _, _) =
            crate::admission_history_wire::test_fixtures::signed_history();
        let local = ServiceBundle {
            management: records[..1].to_vec(),
            services: Vec::new(),
        };
        let mut remote = local.clone();
        let pending = vec![records[2].clone()];
        let waiting = local
            .reconcile_with_pending(anchor, &remote, pending.clone())
            .unwrap();
        assert_eq!(waiting.pending, pending);
        remote.management.push(records[1].clone());
        remote.services.push(vec![0]);
        let next = local
            .reconcile_with_pending(anchor, &remote, waiting.pending)
            .unwrap();
        assert!(next.policy_error.is_some());
        assert!(next.pending.is_empty());
        assert_eq!(next.management, records[..3]);
        assert!(next.auth.contains_operation(Hash::digest(&records[2].0)));
    }

    #[tokio::test]
    async fn borrowed_management_pages_send_only_the_missing_original() {
        let (_, _, mut records) = signed_genesis();
        let wanted = records[0].clone();
        records.insert(0, (vec![1], Some(vec![2])));
        let history = crate::applied_history::AppliedHistory::from(records);
        let (mut stream, mut out, mut tx) = DataStream::local(65536);
        for reply in [
            serde_json::to_vec(&MissingManagement {
                missing: vec![Hash::digest(&wanted.0)],
            })
            .unwrap(),
            serde_json::to_vec(&SavedManagement { saved: true }).unwrap(),
        ] {
            tx.write_u32(reply.len() as u32).await.unwrap();
            tx.write_all(&reply).await.unwrap();
            tx.write_u32(0).await.unwrap();
        }
        MemberSync::write_management(&mut stream, &history)
            .await
            .unwrap();
        let mut offer = vec![0; out.read_u32().await.unwrap() as usize];
        out.read_exact(&mut offer).await.unwrap();
        assert_eq!(out.read_u32().await.unwrap(), 0);
        assert!(matches!(
            serde_json::from_slice::<MemberSyncWire>(&offer).unwrap(),
            MemberSyncWire::Offer {
                mode: MemberSyncMode::Management,
                ..
            }
        ));
        let mut body = vec![0; out.read_u32().await.unwrap() as usize];
        out.read_exact(&mut body).await.unwrap();
        assert_eq!(
            crate::management_record::decode_raw_records(&body).unwrap(),
            vec![wanted]
        );
    }

    #[tokio::test]
    async fn verified_additions_are_isolated_and_management_summary_matches_only_the_same_base() {
        let (_, anchor, records) = signed_genesis();
        let base = Arc::new(ManagementAuth::new(anchor));
        let (next, _) = verify_additions(base.clone(), records).await.unwrap();
        assert!(base.headers().is_empty());
        assert_ne!(next.revision(), base.revision());
        assert!(
            verify_additions(next.clone(), vec![(vec![0], None)])
                .await
                .is_err()
        );
        for remote in [&base, &next] {
            let (mut stream, _out, mut tx) = DataStream::local(4096);
            let bytes = serde_json::to_vec(&remote.revision()).unwrap();
            tx.write_all(&(bytes.len() as u32).to_be_bytes())
                .await
                .unwrap();
            tx.write_all(&bytes).await.unwrap();
            assert_eq!(
                MemberSync::management_matches(&mut stream, &next)
                    .await
                    .unwrap(),
                Arc::ptr_eq(remote, &next)
            );
        }
    }

    #[tokio::test]
    async fn unchanged_delta_keeps_the_verified_base_without_receipt_replay() {
        use tokio::io::AsyncWriteExt;
        let (_, anchor, records) = signed_genesis();
        let base = Arc::new(ManagementAuth::replay_records(anchor, &records).unwrap());
        let sync = MemberSync::management(records);
        let (mut stream, _, mut tx) = DataStream::local(65536);
        let bytes = serde_json::to_vec(&sync).unwrap();
        tx.write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .unwrap();
        tx.write_all(&bytes).await.unwrap();
        tx.write_all(&0u32.to_be_bytes()).await.unwrap();
        let delta = MemberSync::read_delta(&mut stream, base.clone(), |_| async {
            panic!("unchanged history cannot require persistence")
        })
        .await
        .unwrap();
        assert!(delta.matches_base(&base));
        assert!(Arc::ptr_eq(&delta.auth, &base));
        assert!(delta.sync.bundle.management.is_empty());
        assert!(!delta.matches_base(&Arc::new((*base).clone())));
        let (_, projected, ledger, error) = sync
            .bundle
            .reconcile_verified(anchor, &sync.bundle)
            .unwrap();
        assert_eq!(base.revision(), projected.revision());
        assert!(ledger.records().is_empty() && error.is_none());
        let oversized = ServiceBundle {
            management: sync.bundle.management.clone(),
            services: vec![vec![]; MAX_RECORDS + 1],
        };
        let (_, projected, ledger, error) =
            sync.bundle.reconcile_verified(anchor, &oversized).unwrap();
        assert_eq!(base.revision(), projected.revision());
        assert!(ledger.records().is_empty() && error.is_some());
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
                        mode: if management_only {
                            MemberSyncMode::Management
                        } else {
                            MemberSyncMode::Full
                        },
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
