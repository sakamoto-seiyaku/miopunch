//! Versioned VN datagrams and bounded reassembly on authenticated member links.

use std::{
    collections::{BTreeMap, VecDeque},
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

pub const VN_DATAGRAM_MAGIC: [u8; 2] = *b"VN";
pub const VN_WIRE_VERSION: u8 = 2;
pub const FLAG_SINGLE: u8 = 0x00;
pub const FLAG_FRAGMENTED: u8 = 0x01;
pub const MAX_TUNNEL_FRAGMENTS: u8 = 4;
pub const MAX_INNER_PACKET_BYTES: usize = 1500;
pub const MIN_DATAGRAM_BUDGET: usize = 340;
const SINGLE_HEADER: usize = 12;
const FRAGMENT_HEADER: usize = 18;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FragmentError {
    #[error("empty or oversized inner packet")]
    PacketLength,
    #[error("datagram budget is too small for bounded fragmentation")]
    DatagramBudgetTooSmall,
}

pub fn encode_datagrams(
    pkt_id: u32,
    flow_binding_handle: u64,
    inner_packet: &[u8],
    max_datagram_size: usize,
) -> Result<Vec<Vec<u8>>, FragmentError> {
    if inner_packet.is_empty() || inner_packet.len() > MAX_INNER_PACKET_BYTES {
        return Err(FragmentError::PacketLength);
    }
    let [a, b] = VN_DATAGRAM_MAGIC;
    if inner_packet.len() + SINGLE_HEADER <= max_datagram_size {
        let mut frame = vec![a, b, VN_WIRE_VERSION, FLAG_SINGLE];
        frame.extend_from_slice(&flow_binding_handle.to_be_bytes());
        frame.extend_from_slice(inner_packet);
        return Ok(vec![frame]);
    }
    if max_datagram_size < MIN_DATAGRAM_BUDGET {
        return Err(FragmentError::DatagramBudgetTooSmall);
    }
    let chunk_size = max_datagram_size - FRAGMENT_HEADER;
    let count = inner_packet.len().div_ceil(chunk_size);
    if count > usize::from(MAX_TUNNEL_FRAGMENTS) {
        return Err(FragmentError::DatagramBudgetTooSmall);
    }
    Ok(inner_packet
        .chunks(chunk_size)
        .enumerate()
        .map(|(index, chunk)| {
            let mut frame = vec![a, b, VN_WIRE_VERSION, FLAG_FRAGMENTED];
            frame.extend_from_slice(&flow_binding_handle.to_be_bytes());
            frame.extend_from_slice(&pkt_id.to_be_bytes());
            frame.extend_from_slice(&[index as u8, count as u8]);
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
    total: u8,
    chunks: [Option<Vec<u8>>; MAX_TUNNEL_FRAGMENTS as usize],
    received: u8,
    bytes: usize,
}

#[derive(Default)]
struct PeerReassembly {
    slots: VecDeque<PartialPacket>,
    bytes: usize,
}

impl PeerReassembly {
    fn remove(&mut self, index: usize) -> PartialPacket {
        let slot = self.slots.remove(index).expect("known reassembly slot");
        self.bytes -= slot.bytes;
        slot
    }

    fn discard(&mut self, mut matches: impl FnMut(&PartialPacket) -> bool) {
        self.slots.retain(|slot| {
            if matches(slot) {
                self.bytes -= slot.bytes;
                false
            } else {
                true
            }
        });
    }

    fn expire(&mut self, now: Instant, ttl: Duration) {
        self.discard(|slot| now.saturating_duration_since(slot.created) >= ttl);
    }
}

pub struct ReassemblyTable {
    peers: BTreeMap<VerifyingKey, PeerReassembly>,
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
        self.ingest_inner(peer, PacketScope::Bound(offer), datagram, now)
    }

    fn ingest_inner(
        &mut self,
        peer: VerifyingKey,
        scope: PacketScope,
        datagram: &[u8],
        now: Instant,
    ) -> Result<Option<Vec<u8>>, ReassemblyError> {
        use ReassemblyError::*;
        let handle = binding_handle(datagram)?;
        let (id, index, total, chunk) = match datagram[3] {
            FLAG_SINGLE => {
                let payload = &datagram[SINGLE_HEADER..];
                if payload.is_empty() || payload.len() > MAX_INNER_PACKET_BYTES {
                    return Err(PacketLength);
                }
                return Ok(Some(payload.to_vec()));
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
            self.purge_expired(now);
            if self.peers.len() == self.max_peers {
                return Err(Capacity);
            }
        }
        let state = self.peers.entry(peer).or_default();
        state.expire(now, self.ttl);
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
        if state.slots.is_empty() {
            self.peers.remove(&peer);
        }
        result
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
        let mut slot = state.slots.iter().position(|slot| slot.id == id);
        let index = usize::from(index);
        if let Some(position) = slot {
            let existing = &state.slots[position];
            if existing.total != total || existing.handle != handle || existing.scope != scope {
                state.remove(position);
                return Err(Conflict);
            }
            if let Some(bytes) = &existing.chunks[index] {
                if bytes == chunk {
                    return Ok(None);
                }
                state.remove(position);
                return Err(Conflict);
            }
            if existing.bytes + chunk.len() > MAX_INNER_PACKET_BYTES {
                state.remove(position);
                return Err(PacketLength);
            }
            if existing.bytes + chunk.len() > max_bytes {
                state.remove(position);
                return Err(Capacity);
            }
        }
        while state.bytes > max_bytes - chunk.len()
            || (slot.is_none() && state.slots.len() == max_slots)
        {
            // Evict the oldest other packet; keep the slot receiving this chunk.
            let position = usize::from(slot == Some(0));
            state.remove(position);
            slot = slot.map(|slot| if slot > position { slot - 1 } else { slot });
        }
        let position = slot.unwrap_or_else(|| {
            state.slots.push_back(PartialPacket {
                scope,
                handle,
                id,
                created: now,
                total,
                chunks: Default::default(),
                received: 0,
                bytes: 0,
            });
            state.slots.len() - 1
        });
        let slot = &mut state.slots[position];
        slot.chunks[index] = Some(chunk.to_vec());
        slot.received += 1;
        slot.bytes += chunk.len();
        state.bytes += chunk.len();
        if slot.received != total {
            return Ok(None);
        }
        let slot = state.remove(position);
        let mut packet = Vec::with_capacity(slot.bytes);
        for chunk in slot.chunks.into_iter().flatten() {
            packet.extend(chunk);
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
            state.discard(matches);
            if state.slots.is_empty() {
                self.peers.remove(&peer);
            }
        }
    }

    pub fn purge_expired(&mut self, now: Instant) {
        self.peers.retain(|_, state| {
            state.expire(now, self.ttl);
            !state.slots.is_empty()
        });
    }

    pub fn purge_peer(&mut self, peer: VerifyingKey) {
        self.peers.remove(&peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::SigningKey;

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
        assert_eq!(table.peers[&peer].slots.front().unwrap().id, 1);
        assert_eq!(table.ingest(peer, &b[1], now), Ok(Some(vec![2; 900])));
        assert_eq!(table.ingest(peer, &a[0], now), Ok(None));
        table.purge_peer(peer);
        assert_eq!(table.ingest(other, &a[1], now), Ok(None));
        assert_eq!(table.ingest(peer, &a[0], now + ttl), Ok(None));
        assert!(!table.peers.contains_key(&other));
        assert_eq!(table.ingest(peer, &a[1], now + ttl * 2), Ok(None));
    }
}
