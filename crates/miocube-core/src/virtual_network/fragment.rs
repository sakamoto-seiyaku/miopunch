//! Versioned VN datagrams and bounded reassembly on authenticated member links.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Negotiated on an authenticated member connection. The receiver assigns a
/// fresh, non-reused handle for each binding and authorization epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VnFlowBinding {
    pub offer_id: Hash,
    pub site_id: u32,
    pub auth_epoch: u64,
}

/// One rotation turn per inner packet, independent of framing and revocation tags.
/// Locally constructed replies can supply their tuple without reparsing bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct SchedulingKey {
    binding: u64,
    flow: super::acl_conntrack::FlowTuple,
}

impl SchedulingKey {
    pub fn new(binding: u64, flow: super::acl_conntrack::FlowTuple) -> Self {
        Self { binding, flow }
    }
}

pub const VN_DATAGRAM_MAGIC: [u8; 2] = *b"VN";
pub const VN_WIRE_VERSION: u8 = 2;
pub const FLAG_SINGLE: u8 = 0x00;
pub const FLAG_FRAGMENTED: u8 = 0x01;
pub const MAX_TUNNEL_FRAGMENTS: u8 = 4;
pub const MAX_INNER_PACKET_BYTES: usize = 1500;
pub const MIN_DATAGRAM_BUDGET: usize = 340;
pub const SINGLE_HEADER: usize = 12;
const FRAGMENT_HEADER: usize = 18;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FragmentError {
    #[error("empty or oversized inner packet")]
    PacketLength,
    #[error("datagram budget is too small for bounded fragmentation")]
    DatagramBudgetTooSmall,
}

/// Number of frames and exact wire bytes. Reserve one inner-packet slot
/// and this byte charge atomically before allocating any frame buffers.
pub fn datagram_charge(len: usize, budget: usize) -> Result<(usize, usize), FragmentError> {
    if len == 0 || len > MAX_INNER_PACKET_BYTES {
        return Err(FragmentError::PacketLength);
    }
    if len + SINGLE_HEADER <= budget {
        return Ok((1, len + SINGLE_HEADER));
    }
    if budget < MIN_DATAGRAM_BUDGET {
        return Err(FragmentError::DatagramBudgetTooSmall);
    }
    let count = len.div_ceil(budget - FRAGMENT_HEADER);
    if count > usize::from(MAX_TUNNEL_FRAGMENTS) {
        return Err(FragmentError::DatagramBudgetTooSmall);
    }
    Ok((count, len + count * FRAGMENT_HEADER))
}

/// Cap an already MSS/credit-limited read only if a useful single segment
/// fits. Tiny budgets and later path changes still use normal fragmentation.
pub fn tcp_read_cap(limit: usize, budget: usize, via6: bool) -> usize {
    let ip = if via6 { 40 } else { 20 };
    let available = budget.saturating_sub(SINGLE_HEADER + ip + 20);
    if available >= 536 {
        limit.min(available)
    } else {
        limit
    }
}

fn write_header(dst: &mut [u8], handle: u64, flag: u8) {
    dst[..2].copy_from_slice(&VN_DATAGRAM_MAGIC);
    dst[2] = VN_WIRE_VERSION;
    dst[3] = flag;
    dst[4..12].copy_from_slice(&handle.to_be_bytes());
}

/// Frame an owned packet in place. The first SINGLE_HEADER bytes must be
/// reserved headroom. A false result leaves the packet untouched.
pub fn frame_single_in_place(frame: &mut [u8], handle: u64, budget: usize) -> bool {
    if !(SINGLE_HEADER + 1..=SINGLE_HEADER + MAX_INNER_PACKET_BYTES).contains(&frame.len())
        || frame.len() > budget
    {
        return false;
    }
    write_header(frame, handle, FLAG_SINGLE);
    true
}

pub fn encode_datagrams(
    pkt_id: u32,
    flow_binding_handle: u64,
    inner_packet: &[u8],
    max_datagram_size: usize,
) -> Result<Vec<Vec<u8>>, FragmentError> {
    let (count, _) = datagram_charge(inner_packet.len(), max_datagram_size)?;
    let (header, chunk_size, flag) = if count == 1 {
        (SINGLE_HEADER, inner_packet.len(), FLAG_SINGLE)
    } else {
        (
            FRAGMENT_HEADER,
            max_datagram_size - FRAGMENT_HEADER,
            FLAG_FRAGMENTED,
        )
    };
    Ok(inner_packet
        .chunks(chunk_size)
        .enumerate()
        .map(|(index, chunk)| {
            let mut frame = Vec::with_capacity(header + chunk.len());
            frame.resize(header, 0);
            write_header(&mut frame, flow_binding_handle, flag);
            if count > 1 {
                frame[12..16].copy_from_slice(&pkt_id.to_be_bytes());
                frame[16] = index as u8;
                frame[17] = count as u8;
            }
            frame.extend_from_slice(chunk);
            frame
        })
        .collect())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ReassemblyError {
    #[error("invalid VN datagram magic, version or flags")]
    WireHeader,
    #[error("invalid fragment count or index")]
    FragmentHeader,
    #[error("empty or oversized reassembled packet")]
    PacketLength,
    #[error("fragment disagrees with a fragment already received")]
    Conflict,
    #[error("reassembly capacity exhausted")]
    Capacity,
}

/// Inspect before allocating a slot; revalidate the handle at delivery.
pub fn binding_handle(datagram: &[u8]) -> Result<u64, ReassemblyError> {
    if datagram.len() < SINGLE_HEADER
        || datagram[..2] != VN_DATAGRAM_MAGIC
        || datagram[2] != VN_WIRE_VERSION
        || !matches!(datagram[3], FLAG_SINGLE | FLAG_FRAGMENTED)
    {
        return Err(ReassemblyError::WireHeader);
    }
    Ok(u64::from_be_bytes(datagram[4..12].try_into().unwrap()))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PacketScope {
    HandleOnly,
    Bound(Option<Hash>), // None is an authorized L1 binding.
}

struct PartialPacket {
    scope: PacketScope,
    handle: u64,
    id: u32,
    created: Instant,
    order: u64,
    total: u8,
    chunks: [Option<Vec<u8>>; MAX_TUNNEL_FRAGMENTS as usize],
    received: u8,
    bytes: usize,
}

#[derive(Default)]
struct PeerReassembly {
    slots: BTreeMap<u32, PartialPacket>,
    age: BTreeSet<(Instant, u64, u32)>,
    order: u64,
    bytes: usize,
}

impl PeerReassembly {
    fn remove(&mut self, id: u32) -> PartialPacket {
        let slot = self.slots.remove(&id).expect("known reassembly slot");
        self.age.remove(&(slot.created, slot.order, id));
        self.bytes -= slot.bytes;
        slot
    }

    fn discard(&mut self, mut matches: impl FnMut(&PartialPacket) -> bool) {
        self.slots.retain(|&id, slot| {
            if matches(slot) {
                self.age.remove(&(slot.created, slot.order, id));
                self.bytes -= slot.bytes;
                false
            } else {
                true
            }
        });
    }

    fn oldest(&self) -> Option<Instant> {
        self.age.first().map(|entry| entry.0)
    }
}

pub struct ReassemblyTable {
    peers: BTreeMap<VerifyingKey, PeerReassembly>,
    heads: BTreeSet<(Instant, VerifyingKey)>,
    max_peers: usize,
    max_slots_per_peer: usize,
    max_bytes_per_peer: usize,
    ttl: Duration,
}

impl Default for ReassemblyTable {
    fn default() -> Self {
        Self::new(256, 32, 64 * 1024, Duration::from_millis(750))
    }
}

impl ReassemblyTable {
    pub fn new(
        max_peers: usize,
        max_slots_per_peer: usize,
        max_bytes_per_peer: usize,
        ttl: Duration,
    ) -> Self {
        Self {
            peers: BTreeMap::new(),
            heads: BTreeSet::new(),
            max_peers,
            max_slots_per_peer,
            max_bytes_per_peer,
            ttl,
        }
    }

    /// The caller must pass the authenticated, currently authorized peer.
    /// After reassembly the caller must still validate the inner packet and ACL.
    pub fn ingest(
        &mut self,
        peer: VerifyingKey,
        datagram: &[u8],
        now: Instant,
    ) -> Result<Option<Vec<u8>>, ReassemblyError> {
        self.ingest_inner(peer, PacketScope::HandleOnly, datagram, now)
            .map(|packet| packet.map(Cow::into_owned))
    }

    /// Ingest under the verified offer (or L1 for `None`). A length error on
    /// a fragment discards any partial packet with that peer and packet ID.
    pub fn ingest_scoped(
        &mut self,
        peer: VerifyingKey,
        offer: Option<Hash>,
        datagram: &[u8],
        now: Instant,
    ) -> Result<Option<Vec<u8>>, ReassemblyError> {
        self.ingest_scoped_view(peer, offer, datagram, now)
            .map(|packet| packet.map(Cow::into_owned))
    }

    /// The table never retains a borrowed datagram or its backing allocation.
    pub fn ingest_scoped_view<'a>(
        &mut self,
        peer: VerifyingKey,
        offer: Option<Hash>,
        datagram: &'a [u8],
        now: Instant,
    ) -> Result<Option<Cow<'a, [u8]>>, ReassemblyError> {
        self.ingest_inner(peer, PacketScope::Bound(offer), datagram, now)
    }

    fn ingest_inner<'a>(
        &mut self,
        peer: VerifyingKey,
        scope: PacketScope,
        datagram: &'a [u8],
        now: Instant,
    ) -> Result<Option<Cow<'a, [u8]>>, ReassemblyError> {
        use ReassemblyError::*;
        self.purge_expired(now);
        let handle = binding_handle(datagram)?;
        let (id, index, total, chunk) = match datagram[3] {
            FLAG_SINGLE => {
                let payload = &datagram[SINGLE_HEADER..];
                if payload.is_empty() || payload.len() > MAX_INNER_PACKET_BYTES {
                    return Err(PacketLength);
                }
                return Ok(Some(Cow::Borrowed(payload)));
            }
            FLAG_FRAGMENTED if datagram.len() >= FRAGMENT_HEADER => (
                u32::from_be_bytes(datagram[12..16].try_into().unwrap()),
                datagram[16],
                datagram[17],
                &datagram[FRAGMENT_HEADER..],
            ),
            FLAG_FRAGMENTED => return Err(FragmentHeader),
            _ => return Err(WireHeader),
        };
        if !(2..=MAX_TUNNEL_FRAGMENTS).contains(&total) || index >= total {
            return Err(FragmentHeader);
        }
        if chunk.is_empty() || chunk.len() > MAX_INNER_PACKET_BYTES {
            if matches!(scope, PacketScope::Bound(_)) {
                self.discard(peer, |slot| slot.id == id);
            }
            return Err(PacketLength);
        }
        if self.max_slots_per_peer == 0 || chunk.len() > self.max_bytes_per_peer {
            return Err(Capacity);
        }
        if !self.peers.contains_key(&peer) && self.peers.len() == self.max_peers {
            return Err(Capacity);
        }
        let state = self.peers.entry(peer).or_default();
        let previous = state.oldest();
        let result = Self::ingest_fragment(
            state,
            scope,
            handle,
            id,
            index,
            total,
            chunk,
            now,
            self.max_slots_per_peer,
            self.max_bytes_per_peer,
        );
        self.reindex(peer, previous);
        result.map(|packet| packet.map(Cow::Owned))
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_fragment(
        state: &mut PeerReassembly,
        scope: PacketScope,
        handle: u64,
        id: u32,
        index: u8,
        total: u8,
        chunk: &[u8],
        now: Instant,
        max_slots: usize,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, ReassemblyError> {
        use ReassemblyError::*;
        let index = usize::from(index);
        let new = !state.slots.contains_key(&id);
        if let Some(existing) = state.slots.get(&id) {
            if existing.total != total || existing.handle != handle || existing.scope != scope {
                state.remove(id);
                return Err(Conflict);
            }
            if let Some(bytes) = &existing.chunks[index] {
                if bytes == chunk {
                    return Ok(None);
                }
                state.remove(id);
                return Err(Conflict);
            }
            if existing.bytes + chunk.len() > MAX_INNER_PACKET_BYTES {
                state.remove(id);
                return Err(PacketLength);
            }
            if existing.bytes + chunk.len() > max_bytes {
                state.remove(id);
                return Err(Capacity);
            }
        }
        while state.bytes > max_bytes - chunk.len() || (new && state.slots.len() == max_slots) {
            // At most the first two entries can be needed to find a victim.
            let &(_, _, victim) = state.age.iter().find(|entry| entry.2 != id).unwrap();
            state.remove(victim);
        }
        let slot = state.slots.entry(id).or_insert_with(|| {
            state.order += 1;
            state.age.insert((now, state.order, id));
            PartialPacket {
                scope,
                handle,
                id,
                created: now,
                order: state.order,
                total,
                chunks: Default::default(),
                received: 0,
                bytes: 0,
            }
        });
        if slot.received + 1 != total {
            slot.chunks[index] = Some(chunk.to_vec());
            slot.received += 1;
            slot.bytes += chunk.len();
            state.bytes += chunk.len();
            return Ok(None);
        }
        // Copy the completing fragment directly from the incoming datagram.
        let slot = state.remove(id);
        let mut packet = Vec::with_capacity(slot.bytes + chunk.len());
        for (i, part) in slot.chunks[..usize::from(total)].iter().enumerate() {
            packet.extend_from_slice(if i == index {
                chunk
            } else {
                part.as_deref().unwrap()
            });
        }
        Ok(Some(packet))
    }

    /// Discard partial packets from `ingest_scoped` whose L1 or offer binding is revoked.
    pub fn purge_bindings(
        &mut self,
        peer: VerifyingKey,
        mut revoked: impl FnMut(Option<Hash>) -> bool,
    ) {
        self.discard(
            peer,
            |slot| matches!(slot.scope, PacketScope::Bound(offer) if revoked(offer)),
        );
    }

    fn discard(&mut self, peer: VerifyingKey, matches: impl FnMut(&PartialPacket) -> bool) {
        if let Some(state) = self.peers.get_mut(&peer) {
            let previous = state.oldest();
            state.discard(matches);
            self.reindex(peer, previous);
        }
    }

    fn reindex(&mut self, peer: VerifyingKey, previous: Option<Instant>) {
        let current = self.peers[&peer].oldest();
        if previous != current {
            if let Some(old) = previous {
                self.heads.remove(&(old, peer));
            }
            if let Some(new) = current {
                self.heads.insert((new, peer));
            }
        }
        if current.is_none() {
            self.peers.remove(&peer);
        }
    }

    /// Arm one host timer, or park it when no incomplete packets remain.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.heads.first()?.0.checked_add(self.ttl)
    }

    pub fn purge_expired(&mut self, now: Instant) {
        while let Some(&(created, peer)) = self.heads.first() {
            if now.saturating_duration_since(created) < self.ttl {
                break;
            }
            let state = self.peers.get_mut(&peer).unwrap();
            while let Some(&(start, _, id)) = state.age.first() {
                if now.saturating_duration_since(start) < self.ttl {
                    break;
                }
                state.remove(id);
            }
            self.reindex(peer, Some(created));
        }
    }

    pub fn purge_peer(&mut self, peer: VerifyingKey) {
        if let Some(state) = self.peers.remove(&peer)
            && let Some(old) = state.oldest()
        {
            self.heads.remove(&(old, peer));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::SigningKey;

    #[test]
    fn charge_headroom_and_budget_hints_match_actual_frames() {
        let now = Instant::now();
        let peer = SigningKey::generate().verifying_key();
        let mut table = ReassemblyTable::default();
        for (via6, limit, cap) in [(true, 1200, 1128), (false, 1220, 1148)] {
            assert_eq!(tcp_read_cap(limit, 1200, via6), cap);
            assert_eq!(tcp_read_cap(limit, 1272, via6), limit);
            assert_eq!(tcp_read_cap(limit, 340, via6), limit);
            assert_eq!(tcp_read_cap(100, 1200, via6), 100);
        }
        let packet = [1; 1260];
        let mut frame = vec![0; packet.len() + SINGLE_HEADER];
        frame[SINGLE_HEADER..].copy_from_slice(&packet);
        assert!(!frame_single_in_place(&mut frame, 17, 1200));
        assert!(frame_single_in_place(&mut frame, 17, 1272));
        assert_eq!(
            encode_datagrams(7, 17, &packet, 1272).unwrap(),
            [frame.clone()]
        );
        let view = table
            .ingest_scoped_view(peer, None, &frame, now)
            .unwrap()
            .unwrap();
        assert!(matches!(view, Cow::Borrowed(_)));
        assert_eq!(view.as_ptr(), frame[SINGLE_HEADER..].as_ptr());
        let frames = encode_datagrams(7, 17, &packet, 1200).unwrap();
        assert_eq!(datagram_charge(1260, 1200), Ok((2, 1296)));
        assert_eq!(datagram_charge(1260, 1272), Ok((1, 1272)));
        assert_eq!(datagram_charge(1128 + 60, 1200), Ok((1, 1200)));
        table.ingest(peer, &frames[0], now).unwrap();
        let due = now + Duration::from_millis(750);
        assert_eq!(table.next_deadline(), Some(due));
        table.ingest(peer, &frame, due).unwrap();
        assert_eq!(table.next_deadline(), None);
        assert!(table.peers.is_empty());
    }

    #[test]
    fn mtu_crosses_each_budget_including_out_of_order_frames() {
        let packet: Vec<u8> = (0..1280).map(|i| (i % 251) as u8).collect();
        let peer = SigningKey::generate().verifying_key();
        let mut table = ReassemblyTable::default();
        for (budget, count) in [(1300, 1), (1200, 2), (900, 2), (500, 3), (340, 4)] {
            let frames = encode_datagrams(42, 17, &packet, budget).unwrap();
            assert_eq!(frames.len(), count);
            assert!(frames.iter().all(|frame| frame.len() <= budget));
            for (i, frame) in frames.iter().rev().enumerate() {
                let result = table.ingest(peer, frame, Instant::now()).unwrap();
                assert_eq!(
                    result.as_deref(),
                    (i + 1 == count).then_some(packet.as_slice())
                );
            }
            assert!(table.peers.is_empty());
        }
        assert_eq!(
            encode_datagrams(42, 17, &packet, 339),
            Err(FragmentError::DatagramBudgetTooSmall)
        );
        assert_eq!(
            encode_datagrams(42, 17, &[0; 1500], 340),
            Err(FragmentError::DatagramBudgetTooSmall)
        );
        assert_eq!(
            encode_datagrams(42, 17, &[0; 1501], 2000),
            Err(FragmentError::PacketLength)
        );
    }

    #[test]
    fn conflicting_duplicates_versions_and_oversized_assembly_are_rejected() {
        let peer = SigningKey::generate().verifying_key();
        let mut table = ReassemblyTable::default();
        let now = Instant::now();
        let frames = encode_datagrams(42, 17, &[42; 1280], 900).unwrap();
        assert_eq!(table.ingest(peer, &frames[0], now), Ok(None));
        assert_eq!(table.ingest(peer, &frames[0], now), Ok(None));
        let mut wrong = frames[0].clone();
        wrong[17] = 3;
        assert_eq!(
            table.ingest(peer, &wrong, now),
            Err(ReassemblyError::Conflict)
        );
        table.ingest(peer, &frames[0], now).unwrap();
        wrong[17] = 2;
        wrong[10] ^= 1; // same packet ID, different binding;
        assert_eq!(
            table.ingest(peer, &wrong, now),
            Err(ReassemblyError::Conflict)
        );
        wrong[2] = 1;
        assert_eq!(
            table.ingest(peer, &wrong, now),
            Err(ReassemblyError::WireHeader)
        );
        table.ingest(peer, &frames[0], now).unwrap();
        let mut oversized = frames[1].clone();
        oversized.resize(700, 0);
        assert_eq!(
            table.ingest(peer, &oversized, now),
            Err(ReassemblyError::PacketLength)
        );
        assert!(table.peers.is_empty());
    }

    #[test]
    fn revocation_releases_only_partial_packets_in_scope() {
        let peer = SigningKey::generate().verifying_key();
        let other_peer = SigningKey::generate().verifying_key();
        let lost = Hash::digest(b"lost");
        let kept = Hash::digest(b"kept");
        let now = Instant::now();
        // Completing the sibling at this budget needs the bytes refunded by revocation.
        let mut table = ReassemblyTable::new(2, 3, 1200, Duration::from_secs(1));
        let packet = [17; 600];
        let parts =
            |id, handle| encode_datagrams(id, handle, &packet, MIN_DATAGRAM_BUDGET).unwrap();
        let old = parts(1, 10);
        let sibling = parts(2, 11);
        let l1 = parts(3, 12);
        for (sender, binding, frames) in [
            (peer, Some(lost), &old),
            (other_peer, Some(lost), &old),
            (peer, Some(kept), &sibling),
            (peer, None, &l1),
        ] {
            assert_eq!(
                table.ingest_scoped(sender, binding, &frames[0], now),
                Ok(None)
            );
        }
        table.purge_bindings(peer, |offer| offer == Some(lost));
        // A newly issued handle can reuse the message ID without colliding
        // with the revoked partial packet or completing it with stale bytes.
        let fresh = parts(1, 13);
        assert_eq!(
            table.ingest_scoped(peer, Some(lost), &fresh[1], now),
            Ok(None)
        );
        assert_eq!(
            table.ingest_scoped(peer, Some(kept), &sibling[1], now),
            Ok(Some(packet.to_vec()))
        );
        assert_eq!(
            table.ingest_scoped(peer, None, &l1[1], now),
            Ok(Some(packet.to_vec()))
        );
        assert_eq!(table.ingest_scoped(peer, None, &l1[0], now), Ok(None));
        table.purge_bindings(peer, |_| true);
        assert_eq!(table.ingest_scoped(peer, None, &l1[1], now), Ok(None));
        assert_eq!(
            table.ingest_scoped(other_peer, Some(lost), &old[1], now),
            Ok(Some(packet.to_vec()))
        );
    }

    #[test]
    fn early_packet_length_error_discards_only_on_scoped_ingest() {
        let peer = SigningKey::generate().verifying_key();
        let now = Instant::now();
        let packet = vec![17; 600];
        let parts = encode_datagrams(7, 42, &packet, MIN_DATAGRAM_BUDGET).unwrap();
        let empty_chunk = &parts[1][..FRAGMENT_HEADER];

        let mut table = ReassemblyTable::default();
        assert_eq!(table.ingest(peer, &parts[0], now), Ok(None));
        assert_eq!(
            table.ingest(peer, empty_chunk, now),
            Err(ReassemblyError::PacketLength)
        );
        assert_eq!(table.ingest(peer, &parts[1], now), Ok(Some(packet.clone())));

        assert_eq!(table.ingest_scoped(peer, None, &parts[0], now), Ok(None));
        assert_eq!(
            table.ingest_scoped(peer, None, empty_chunk, now),
            Err(ReassemblyError::PacketLength)
        );
        assert_eq!(table.ingest_scoped(peer, None, &parts[1], now), Ok(None));
        assert_eq!(
            table.ingest_scoped(peer, None, &parts[0], now),
            Ok(Some(packet))
        );
    }

    #[test]
    fn later_fragments_do_not_extend_the_creation_deadline() {
        let peer = SigningKey::generate().verifying_key();
        let now = Instant::now();
        let ttl = Duration::from_millis(750);
        let mut table = ReassemblyTable::new(1, 1, 900, ttl);
        let packet = vec![1; 900];
        let parts = encode_datagrams(7, 42, &packet, MIN_DATAGRAM_BUDGET).unwrap();
        assert_eq!(table.ingest_scoped(peer, None, &parts[0], now), Ok(None));
        assert_eq!(
            table.ingest_scoped(peer, None, &parts[1], now + ttl / 2),
            Ok(None)
        );
        for part in [&parts[2], &parts[0]] {
            assert_eq!(table.ingest_scoped(peer, None, part, now + ttl), Ok(None));
        }
        assert_eq!(
            table.ingest_scoped(peer, None, &parts[1], now + ttl),
            Ok(Some(packet))
        );
    }

    #[test]
    fn caps_expiry_and_purge_isolate_authenticated_peers() {
        let peer = SigningKey::generate().verifying_key();
        let other = SigningKey::generate().verifying_key();
        let ttl = Duration::from_millis(750);
        let now = Instant::now();
        let mut table = ReassemblyTable::new(1, 2, 1000, ttl);
        let a = encode_datagrams(0, 17, &[1; 900], 700).unwrap();
        let b = encode_datagrams(1, 17, &[2; 900], 700).unwrap();
        assert_eq!(table.ingest(peer, &a[0], now), Ok(None));
        assert_eq!(
            table.ingest(other, &a[1], now),
            Err(ReassemblyError::Capacity)
        );
        assert_eq!(table.ingest(peer, &b[0], now), Ok(None));
        assert_eq!(table.peers[&peer].age.first().unwrap().2, 1);
        assert_eq!(table.ingest(peer, &b[1], now), Ok(Some(vec![2; 900])));
        assert_eq!(table.ingest(peer, &a[0], now), Ok(None));
        table.purge_peer(peer);
        assert_eq!(table.ingest(other, &a[1], now), Ok(None));
        assert_eq!(table.ingest(peer, &a[0], now + ttl), Ok(None));
        assert!(!table.peers.contains_key(&other));
        assert_eq!(table.ingest(peer, &a[1], now + ttl * 2), Ok(None));
    }
}
