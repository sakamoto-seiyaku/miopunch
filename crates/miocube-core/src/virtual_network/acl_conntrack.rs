//! Deny-first virtual network ACLs and bounded L1 return-traffic state.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};

use super::{
    ip_pool::Ipv4Cidr,
    packet::{ParsedPacket, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, VnProto},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualIpSelector {
    pub proto: Option<VnProto>,
    pub port_start: Option<u16>,
    pub port_end: Option<u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("port ranges require TCP or UDP and 1 <= start <= end")]
pub struct SelectorError;

impl VirtualIpSelector {
    pub fn validate(&self) -> Result<(), SelectorError> {
        match (self.proto, self.port_start, self.port_end) {
            (_, None, None) => Ok(()),
            (Some(VnProto::Tcp | VnProto::Udp), Some(start), Some(end))
                if start != 0 && start <= end =>
            {
                Ok(())
            }
            _ => Err(SelectorError),
        }
    }

    pub fn matches(&self, proto: VnProto, dst_port: Option<u16>) -> bool {
        if self.proto.is_some_and(|expected| expected != proto) {
            return false;
        }
        match (self.port_start, self.port_end) {
            (None, None) => true,
            (Some(start), Some(end))
                if matches!(self.proto, Some(VnProto::Tcp | VnProto::Udp)) && start != 0 =>
            {
                dst_port.is_some_and(|port| (start..=end).contains(&port))
            }
            _ => false,
        }
    }

    /// Larger values mean a narrower match. Never used to resolve effects.
    pub fn specificity(&self) -> (bool, bool, u16) {
        let span = self
            .port_start
            .zip(self.port_end)
            .map(|(start, end)| end.saturating_sub(start));
        (
            self.proto.is_some(),
            span.is_some(),
            span.map_or(0, |span| u16::MAX - span),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VnRuleEffect {
    Allow,
    // This order also resolves concurrent signed effects on the same selector.
    Deny,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualIpRule {
    pub provider: VerifyingKey,
    pub peer: VerifyingKey,
    pub selector: VirtualIpSelector,
    pub effect: VnRuleEffect,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubnetRule {
    pub provider: VerifyingKey,
    pub route_id: String,
    pub site_id: u32,
    pub approved_prefix: Ipv4Cidr,
    pub peer: VerifyingKey,
    pub sub_prefix: Option<Ipv4Cidr>,
    pub selector: VirtualIpSelector,
    pub effect: VnRuleEffect,
}

// Published together with the signed rules. A wildcard protocol/port
// also matches a missing port; an interval never does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PortIndex {
    wildcard: Option<VnRuleEffect>,
    protocols: BTreeMap<VnProto, ProtocolRules>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProtocolRules {
    all: Option<VnRuleEffect>,
    intervals: BTreeMap<VnRuleEffect, Vec<(u16, u16)>>,
}

impl PortIndex {
    fn insert(&mut self, selector: VirtualIpSelector, effect: VnRuleEffect) {
        if selector.validate().is_err() {
            return;
        }
        let Some(proto) = selector.proto else {
            self.wildcard = self.wildcard.max(Some(effect));
            return;
        };
        let bucket = self.protocols.entry(proto).or_default();
        if let Some(range) = selector.port_start.zip(selector.port_end) {
            bucket.intervals.entry(effect).or_default().push(range);
        } else {
            bucket.all = bucket.all.max(Some(effect));
        }
    }

    fn compile(&mut self) {
        for ranges in self
            .protocols
            .values_mut()
            .flat_map(|p| p.intervals.values_mut())
        {
            ranges.sort_unstable();
            ranges.dedup_by(|later, earlier| {
                if later.0 > earlier.1.saturating_add(1) {
                    return false;
                }
                earlier.1 = earlier.1.max(later.1);
                true
            });
        }
    }

    fn effect(&self, proto: VnProto, port: Option<u16>) -> Option<VnRuleEffect> {
        let Some(bucket) = self.protocols.get(&proto) else {
            return self.wildcard;
        };
        let mut result = self.wildcard.max(bucket.all);
        if let Some(port) = port {
            for (&effect, ranges) in bucket.intervals.iter().rev() {
                let end = ranges.partition_point(|&(start, _)| start <= port);
                if end > 0 && ranges[end - 1].1 >= port {
                    result = result.max(Some(effect));
                    break;
                }
            }
        }
        result
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectiveVirtualIpAcl {
    rules: Vec<VirtualIpRule>,
    index: PortIndex,
}

impl EffectiveVirtualIpAcl {
    pub(crate) fn new(mut rules: Vec<VirtualIpRule>) -> Self {
        rules.sort_by_key(|r| (r.selector.specificity(), r.selector));
        let mut index = PortIndex::default();
        for rule in &rules {
            index.insert(rule.selector, rule.effect);
        }
        index.compile();
        Self { rules, index }
    }

    pub fn rules(&self) -> &[VirtualIpRule] {
        &self.rules
    }

    pub fn is_allowed(&self, proto: VnProto, dst_port: Option<u16>) -> bool {
        self.index.effect(proto, dst_port) == Some(VnRuleEffect::Allow)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectiveSubnetAcl {
    rules: Vec<SubnetRule>,
    // Group by approval first: its network and broadcast exclusions are
    // independent of the optional sub-prefix used for matching.
    prefixes: BTreeMap<Ipv4Cidr, BTreeMap<u8, BTreeMap<Ipv4Addr, PortIndex>>>,
}

impl EffectiveSubnetAcl {
    pub(crate) fn new(mut rules: Vec<SubnetRule>) -> Self {
        rules.sort_by_key(|r| {
            (
                r.sub_prefix.map(|p| p.prefix_len()),
                r.selector.specificity(),
                r.sub_prefix,
                r.selector,
            )
        });
        let mut acl = Self {
            rules,
            ..Self::default()
        };
        for rule in &acl.rules {
            let prefix = rule.sub_prefix.unwrap_or(rule.approved_prefix);
            acl.prefixes
                .entry(rule.approved_prefix)
                .or_default()
                .entry(prefix.prefix_len())
                .or_default()
                .entry(prefix.addr())
                .or_default()
                .insert(rule.selector, rule.effect);
        }
        for lengths in acl.prefixes.values_mut() {
            for bucket in lengths.values_mut().flat_map(|nets| nets.values_mut()) {
                bucket.compile();
            }
        }
        acl
    }

    pub fn rules(&self) -> &[SubnetRule] {
        &self.rules
    }

    pub fn is_allowed(&self, dst_ipv4: Ipv4Addr, proto: VnProto, dst_port: Option<u16>) -> bool {
        let mut allowed = false;
        for (approved, lengths) in &self.prefixes {
            if !approved.contains_unicast_host(dst_ipv4) {
                continue;
            }
            for (&len, nets) in lengths {
                let addr = Ipv4Cidr::new(dst_ipv4, len)
                    .expect("canonical prefix length")
                    .addr();
                match nets
                    .get(&addr)
                    .and_then(|index| index.effect(proto, dst_port))
                {
                    Some(VnRuleEffect::Deny) => return false,
                    Some(VnRuleEffect::Allow) => allowed = true,
                    None => {}
                }
            }
        }
        allowed
    }
}

/// Effective ACLs involving one member, indexed once per policy projection.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VnPolicySnapshot {
    l1: BTreeMap<(FlowDirection, VerifyingKey), EffectiveVirtualIpAcl>,
    subnet: BTreeMap<(VerifyingKey, VerifyingKey), BTreeMap<String, EffectiveSubnetAcl>>,
}

impl VnPolicySnapshot {
    pub(crate) fn from_rules(
        local: VerifyingKey,
        l1: impl Iterator<Item = VirtualIpRule>,
        subnet: impl Iterator<Item = SubnetRule>,
    ) -> Self {
        let mut snapshot = Self::default();
        for rule in l1 {
            let key = if rule.provider == local {
                (FlowDirection::InboundInitiated, rule.peer)
            } else {
                (FlowDirection::OutboundInitiated, rule.provider)
            };
            snapshot.l1.entry(key).or_default().rules.push(rule);
        }
        for rule in subnet {
            snapshot
                .subnet
                .entry((rule.provider, rule.peer))
                .or_default()
                .entry(rule.route_id.clone())
                .or_default()
                .rules
                .push(rule);
        }
        for acl in snapshot.l1.values_mut() {
            *acl = EffectiveVirtualIpAcl::new(std::mem::take(&mut acl.rules));
        }
        for acl in snapshot
            .subnet
            .values_mut()
            .flat_map(|routes| routes.values_mut())
        {
            *acl = EffectiveSubnetAcl::new(std::mem::take(&mut acl.rules));
        }
        snapshot
    }

    pub fn changed_l1(&self, next: &Self) -> BTreeSet<(FlowDirection, VerifyingKey)> {
        self.l1
            .keys()
            .chain(next.l1.keys())
            .filter(|key| self.l1.get(*key) != next.l1.get(*key))
            .copied()
            .collect()
    }

    pub fn changed_subnets(&self, next: &Self) -> BTreeSet<(VerifyingKey, VerifyingKey, String)> {
        self.subnet
            .iter()
            .chain(&next.subnet)
            .flat_map(|(&(provider, peer), routes)| {
                routes.keys().map(move |route| (provider, peer, route))
            })
            .filter(|(provider, peer, route)| {
                self.subnet_acl(*provider, *peer, route) != next.subnet_acl(*provider, *peer, route)
            })
            .map(|(provider, peer, route)| (provider, peer, route.clone()))
            .collect()
    }

    pub fn allows_l1(
        &self,
        direction: FlowDirection,
        peer: VerifyingKey,
        proto: VnProto,
        port: Option<u16>,
    ) -> bool {
        self.l1
            .get(&(direction, peer))
            .is_some_and(|acl| acl.is_allowed(proto, port))
    }

    fn subnet_acl(
        &self,
        provider: VerifyingKey,
        peer: VerifyingKey,
        route_id: &str,
    ) -> Option<&EffectiveSubnetAcl> {
        self.subnet.get(&(provider, peer))?.get(route_id)
    }

    pub fn allows_subnet(
        &self,
        provider: VerifyingKey,
        peer: VerifyingKey,
        route_id: &str,
        (dst, proto, port): (Ipv4Addr, VnProto, Option<u16>),
    ) -> bool {
        self.subnet_acl(provider, peer, route_id)
            .is_some_and(|acl| acl.is_allowed(dst, proto, port))
    }
}

pub const MAX_CONNTRACK_FLOWS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum FlowDirection {
    InboundInitiated,
    OutboundInitiated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TcpState {
    SynSeen,
    Established,
    Closing,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowDecision {
    AllowNew,
    AllowReturn,
    Deny,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutboundDecision {
    ReplyFlow { policy_epoch: u64 },
    InitiateFlow,
    Deny,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct FlowTuple {
    pub local_ip: IpAddr,
    pub local_port: Option<u16>,
    pub remote_ip: IpAddr,
    pub remote_port: Option<u16>,
    pub proto: VnProto,
    pub icmp_id: Option<u16>,
}

impl FlowTuple {
    #[allow(clippy::too_many_arguments)]
    fn normalized(
        src: IpAddr,
        dst: IpAddr,
        proto: VnProto,
        src_port: Option<u16>,
        dst_port: Option<u16>,
        icmp_id: Option<u16>,
        inbound: bool,
    ) -> Option<Self> {
        let (src_port, dst_port, icmp_id) = match proto {
            VnProto::Tcp | VnProto::Udp => (Some(src_port?), Some(dst_port?), None),
            VnProto::Icmp => (None, None, Some(icmp_id?)),
        };
        let (local_ip, remote_ip, local_port, remote_port) = if inbound {
            (dst, src, dst_port, src_port)
        } else {
            (src, dst, src_port, dst_port)
        };
        Some(Self {
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            proto,
            icmp_id,
        })
    }

    pub fn from_packet(packet: &ParsedPacket, inbound: bool) -> Option<Self> {
        Self::normalized(
            packet.src,
            packet.dst,
            packet.proto,
            packet.src_port,
            packet.dst_port,
            packet.icmp_id,
            inbound,
        )
    }

    fn for_return(packet: &ParsedPacket, inbound: bool) -> Option<Self> {
        if packet.icmp_is_error {
            let quote = packet.icmp_embedded_5tuple?;
            if packet.dst != quote.src
                || (quote.proto == VnProto::Icmp && !matches!(quote.icmp_type, Some(8 | 128)))
            {
                return None;
            }
            return Self::normalized(
                quote.src,
                quote.dst,
                quote.proto,
                quote.src_port,
                quote.dst_port,
                quote.icmp_id,
                !inbound,
            );
        }
        if packet.proto == VnProto::Icmp && !packet.is_echo_reply() {
            return None;
        }
        Self::from_packet(packet, inbound)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevokedFlow {
    pub tuple: FlowTuple,
    pub peer: VerifyingKey,
    pub direction: FlowDirection,
    pub policy_epoch: u64,
    pub proto: VnProto,
    pub dst_port: Option<u16>,
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct FlowKey {
    peer: VerifyingKey,
    direction: FlowDirection,
    tuple: FlowTuple,
}

#[derive(Clone, Copy)]
struct Flow {
    last_seen: Instant,
    policy_epoch: u64,
    dst_port: Option<u16>,
    tcp: Option<TcpState>,
    syn_ack: bool,
    initiator_fin_seen: bool,
    responder_fin_seen: bool,
}

impl Flow {
    fn new(packet: &ParsedPacket, policy_epoch: u64, now: Instant) -> Self {
        Self {
            last_seen: now,
            policy_epoch,
            dst_port: packet.dst_port,
            tcp: (packet.proto == VnProto::Tcp).then_some(TcpState::SynSeen),
            syn_ack: false,
            initiator_fin_seen: false,
            responder_fin_seen: false,
        }
    }

    fn idle_limit(&self, proto: VnProto) -> Duration {
        Duration::from_secs(match (proto, self.tcp) {
            (_, Some(TcpState::SynSeen)) => 30,
            (_, Some(TcpState::Established)) => 300,
            (_, Some(TcpState::Closing)) => 15,
            (_, Some(TcpState::Closed)) => 0,
            (VnProto::Udp, None) => 60,
            (VnProto::Icmp, None) => 15,
            (VnProto::Tcp, None) => unreachable!("TCP flow has state"),
        })
    }

    fn active(&self, key: FlowKey, now: Instant) -> bool {
        now.saturating_duration_since(self.last_seen) < self.idle_limit(key.tuple.proto)
    }

    fn initiating_packet(packet: &ParsedPacket) -> bool {
        match packet.proto {
            VnProto::Tcp => packet
                .tcp_flags
                .is_some_and(|flags| flags & (TCP_SYN | TCP_ACK | TCP_FIN | TCP_RST) == TCP_SYN),
            VnProto::Udp => true,
            VnProto::Icmp => packet.is_echo_request(),
        }
    }

    fn observe(&mut self, packet: &ParsedPacket, returning: bool, now: Instant) -> bool {
        // An error may pass based on its quotation; it cannot extend state.
        if packet.icmp_is_error {
            return returning;
        }
        if let Some(state) = self.tcp {
            let Some(flags) = packet.tcp_flags else {
                return false;
            };
            let (syn, ack, fin, rst) = (
                flags & TCP_SYN != 0,
                flags & TCP_ACK != 0,
                flags & TCP_FIN != 0,
                flags & TCP_RST != 0,
            );
            if syn && (fin || rst) {
                return false;
            }
            let mut next = match state {
                TcpState::SynSeen if rst && (!returning || ack) => TcpState::Closed,
                TcpState::SynSeen if syn && ack && returning => {
                    self.syn_ack = true;
                    TcpState::SynSeen
                }
                TcpState::SynSeen if syn && !ack && !returning => TcpState::SynSeen,
                TcpState::SynSeen if self.syn_ack && ack && !syn && !returning => {
                    TcpState::Established
                }
                // Our final ACK may have been lost. The responder can retry
                // the handshake, but a reverse bare SYN never matches it.
                TcpState::Established if returning && syn && ack => TcpState::Established,
                TcpState::Established | TcpState::Closing if !syn && rst => TcpState::Closed,
                TcpState::Established | TcpState::Closing if !syn && ack => state,
                _ => return false,
            };
            if fin && next == TcpState::Established {
                if returning {
                    self.responder_fin_seen = true;
                } else {
                    self.initiator_fin_seen = true;
                }
                if self.initiator_fin_seen && self.responder_fin_seen {
                    next = TcpState::Closing;
                }
            }
            self.tcp = Some(next);
        } else if packet.proto == VnProto::Icmp && returning != packet.is_echo_reply() {
            return false;
        }
        self.last_seen = now;
        true
    }
}

pub const L3_TCP_HANDSHAKE: Duration = Duration::from_secs(30);
pub const L3_TCP_ESTABLISHED: Duration = Duration::from_secs(7_440);
pub const L3_TCP_CLOSING: Duration = Duration::from_secs(15);

/// One consumer-side grant. The caller checks the binding, member and tuple
/// before observation, and commits outbound changes only after queue admission.
#[derive(Clone, Copy)]
pub struct L3Flow {
    deadline: Instant,
    tcp: Option<L3Tcp>,
}

#[derive(Clone, Copy, Default)]
struct StreamEnd {
    // All sequence space from the cumulative ACK to the furthest observed end
    // fits in the unscaled 16-bit window, including across u32 wraparound.
    una: u32,
    next: u32,
    window: u16, // advertised by the other endpoint
    fin: Option<u32>,
}

#[derive(Clone, Copy)]
struct L3Tcp {
    ends: [StreamEnd; 2], // member, bridge
    syn: u32,
    syn_ack: Option<u32>,
    // Reordering can leave holes below the bridge high-water mark. Never
    // accept an old ACK above the last observed hole or before this SYN.
    gap_end: Option<u32>,
    upload_acked: u16,
    state: TcpState,
}

struct WireTcp {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    len: u32,
}

impl WireTcp {
    fn from_packet(packet: &ParsedPacket, raw: &[u8]) -> Option<Self> {
        let header = raw.get(packet.header_len..packet.total_len)?;
        let flags = packet.tcp_flags?;
        let len = header
            .len()
            .checked_sub(usize::from(*header.get(12)? >> 4) * 4)?;
        Some(Self {
            seq: u32::from_be_bytes(header.get(4..8)?.try_into().ok()?),
            ack: u32::from_be_bytes(header.get(8..12)?.try_into().ok()?),
            flags,
            window: u16::from_be_bytes(header.get(14..16)?.try_into().ok()?),
            len: len as u32,
        })
    }
}

impl L3Flow {
    pub fn start(packet: &ParsedPacket, raw: &[u8], now: Instant) -> Option<Self> {
        if !Flow::initiating_packet(packet) {
            return None;
        }
        let (limit, tcp) = match packet.proto {
            VnProto::Tcp => {
                let seg = WireTcp::from_packet(packet, raw)?;
                let mut ends = [StreamEnd::default(); 2];
                ends[0].una = seg.seq.wrapping_add(1);
                ends[0].next = ends[0].una;
                ends[1].window = seg.window;
                (
                    L3_TCP_HANDSHAKE,
                    Some(L3Tcp {
                        ends,
                        syn: seg.seq,
                        syn_ack: None,
                        gap_end: None,
                        upload_acked: 0,
                        state: TcpState::SynSeen,
                    }),
                )
            }
            VnProto::Udp => (Duration::from_secs(60), None),
            VnProto::Icmp => (Duration::from_secs(15), None),
        };
        Some(Self {
            deadline: now + limit,
            tcp,
        })
    }

    /// Keep retired datagrams indexed at this original deadline.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn alive(&self, now: Instant) -> bool {
        now < self.deadline
    }

    pub fn observe(
        mut self,
        packet: &ParsedPacket,
        raw: &[u8],
        returning: bool,
        now: Instant,
    ) -> Option<Self> {
        if !self.alive(now) {
            return None;
        }
        if packet.icmp_is_error {
            return (returning && FlowTuple::for_return(packet, true).is_some()).then_some(self);
        }
        if let Some(tcp) = &mut self.tcp {
            let seg = WireTcp::from_packet(packet, raw)?;
            if let Some(limit) = tcp.observe(seg, returning)? {
                self.deadline = now + limit;
            }
        } else {
            self.deadline = now
                + match packet.proto {
                    VnProto::Udp => Duration::from_secs(60),
                    VnProto::Icmp
                        if (returning && packet.is_echo_reply())
                            || (!returning && packet.is_echo_request()) =>
                    {
                        Duration::from_secs(15)
                    }
                    _ => return None,
                };
        }
        Some(self)
    }
}

#[derive(Clone, Copy)]
enum Recovery {
    Abort { edge: u32 },
    FinalAck { member: u32, bridge: u32 },
}

struct Receipt<G> {
    grant: G,
    until: Instant,
    action: Recovery,
    raw: Vec<u8>,
}

/// One bounded control-only receipt per tuple, separate from live grants.
/// G must identify the exact provider, route, session, authorization epoch and
/// binding handles. Invalidate before tuple reuse and on any grant teardown.
/// Returned packets still require normal authorization and queue admission.
pub struct TcpRecovery<G> {
    receipts: BTreeMap<FlowTuple, Receipt<G>>,
    deadlines: BTreeSet<(Instant, FlowTuple)>,
}

impl<G> Default for TcpRecovery<G> {
    fn default() -> Self {
        Self {
            receipts: BTreeMap::new(),
            deadlines: BTreeSet::new(),
        }
    }
}

impl<G: Eq> TcpRecovery<G> {
    pub fn invalidate(&mut self, tuple: FlowTuple) {
        if let Some(old) = self.receipts.remove(&tuple) {
            self.deadlines.remove(&(old.until, tuple));
        }
    }

    pub fn retain_grants(&mut self, mut valid: impl FnMut(&FlowTuple, &G) -> bool) {
        self.receipts.retain(|tuple, receipt| {
            if valid(tuple, &receipt.grant) {
                return true;
            }
            self.deadlines.remove(&(receipt.until, *tuple));
            false
        });
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|entry| entry.0)
    }

    pub fn purge_expired(&mut self, now: Instant) {
        while let Some(&(until, tuple)) = self.deadlines.first() {
            if until > now {
                break;
            }
            self.invalidate(tuple);
        }
    }

    fn remember(&mut self, tuple: FlowTuple, receipt: Receipt<G>, now: Instant) {
        self.purge_expired(now);
        self.invalidate(tuple);
        if self.receipts.len() == MAX_CONNTRACK_FLOWS {
            let &(_, oldest) = self.deadlines.first().unwrap();
            self.invalidate(oldest);
        }
        self.deadlines.insert((receipt.until, tuple));
        self.receipts.insert(tuple, receipt);
    }

    /// Only call for a rejected outbound reset on the exact live flow.
    pub fn defer_abort(&mut self, flow: &L3Flow, grant: G, raw: &[u8], now: Instant) -> bool {
        let Some(tcp) = flow.tcp else { return false };
        let [member, bridge] = tcp.ends;
        let Ok(packet) = super::packet::parse_unicast_l3_packet(raw) else {
            return false;
        };
        let Some(seg) = WireTcp::from_packet(&packet, raw) else {
            return false;
        };
        if !flow.alive(now)
            || tcp.state != TcpState::Established
            || member.una == member.next
            || seg.seq != member.next
            || seg.len != 0
            || (seg.flags != TCP_RST && seg.flags != (TCP_RST | TCP_ACK))
            || (seg.flags & TCP_ACK != 0
                && seg.ack.wrapping_sub(bridge.una) > bridge.next.wrapping_sub(bridge.una))
        {
            return false;
        }
        let tuple = FlowTuple::from_packet(&packet, false).unwrap();
        self.remember(
            tuple,
            Receipt {
                grant,
                until: flow.deadline.min(now + Duration::from_secs(3)),
                action: Recovery::Abort { edge: member.next },
                raw: raw.to_vec(),
            },
            now,
        );
        true
    }

    /// Call after committing an inbound ACK. Consume at most once; re-run
    /// the ordinary outbound path, including the exact reset check, on replay.
    pub fn take_abort(
        &mut self,
        tuple: FlowTuple,
        grant: &G,
        flow: &L3Flow,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let receipt = self.receipts.get(&tuple)?;
        let Recovery::Abort { edge } = receipt.action else {
            return None;
        };
        let tcp = flow.tcp?;
        if receipt.until <= now
            || &receipt.grant != grant
            || !flow.alive(now)
            || tcp.ends[0].next != edge
            || tcp.state != TcpState::Established
        {
            self.invalidate(tuple);
            return None;
        }
        if tcp.ends[0].una != edge {
            return None;
        }
        self.deadlines.remove(&(receipt.until, tuple));
        let raw = self.receipts.remove(&tuple)?.raw;
        let packet = super::packet::parse_unicast_l3_packet(&raw).ok()?;
        let closed = flow.observe(&packet, &raw, false, now)?;
        (!closed.alive(now)).then_some(raw)
    }

    /// Supply the pre-commit flow only after the final ACK was admitted.
    /// The caller removes the live grant immediately, regardless of this result.
    pub fn remember_final_ack(
        &mut self,
        flow: &L3Flow,
        grant: G,
        raw: &[u8],
        now: Instant,
    ) -> bool {
        let Some(tcp) = flow.tcp else { return false };
        let [member, bridge] = tcp.ends;
        let Ok(packet) = super::packet::parse_unicast_l3_packet(raw) else {
            return false;
        };
        let Some(seg) = WireTcp::from_packet(&packet, raw) else {
            return false;
        };
        if tcp.state != TcpState::Closing
            || seg.flags != TCP_ACK
            || seg.len != 0
            || member.fin != Some(seg.seq)
            || member.una != seg.seq
            || bridge.fin != Some(seg.ack)
            || bridge.una == seg.ack
            || !flow
                .observe(&packet, raw, false, now)
                .is_some_and(|next| !next.alive(now))
        {
            return false;
        }
        let tuple = FlowTuple::from_packet(&packet, false).unwrap();
        self.remember(
            tuple,
            Receipt {
                grant,
                until: now + L3_TCP_CLOSING,
                action: Recovery::FinalAck {
                    member: seg.seq,
                    bridge: seg.ack,
                },
                raw: raw.to_vec(),
            },
            now,
        );
        true
    }

    /// Match only an exact, data-free retransmission. Never deliver the FIN
    /// to the TUN, renew this receipt or create another live flow.
    pub fn duplicate_fin_ack(&self, grant: &G, raw: &[u8], now: Instant) -> Option<&[u8]> {
        let packet = super::packet::parse_unicast_l3_packet(raw).ok()?;
        let tuple = FlowTuple::from_packet(&packet, true)?;
        let receipt = self.receipts.get(&tuple)?;
        let Recovery::FinalAck { member, bridge } = receipt.action else {
            return None;
        };
        let seg = WireTcp::from_packet(&packet, raw)?;
        (receipt.until > now
            && &receipt.grant == grant
            && seg.len == 0
            && seg.flags == (TCP_ACK | TCP_FIN)
            && seg.seq.wrapping_add(1) == bridge
            && seg.ack == member)
            .then_some(receipt.raw.as_slice())
    }
}

impl L3Tcp {
    // None rejects; Some(None) forwards without extending the deadline (e.g.
    // a retransmission must reach the endpoint even if its first ACK was lost).
    fn observe(&mut self, seg: WireTcp, returning: bool) -> Option<Option<Duration>> {
        let flags = seg.flags & (TCP_SYN | TCP_FIN | TCP_RST | TCP_ACK);
        let side = usize::from(returning);
        let other = 1 - side;
        if flags & TCP_SYN != 0 {
            if returning && flags == (TCP_SYN | TCP_ACK) && seg.ack == self.syn.wrapping_add(1) {
                if self.syn_ack.is_some_and(|seq| seq != seg.seq) {
                    return None;
                }
                if self.syn_ack.is_none() {
                    let next = seg.seq.wrapping_add(1);
                    self.ends[1].una = next;
                    self.ends[1].next = next;
                    self.ends[0].window = seg.window;
                    self.syn_ack = Some(seg.seq);
                }
                return Some(None);
            }
            return (!returning
                && flags == TCP_SYN
                && self.state == TcpState::SynSeen
                && seg.seq == self.syn)
                .then_some(None);
        }

        let sent = self.ends[side];
        let peer = self.ends[other];
        let acked = seg.ack.wrapping_sub(peer.una);
        let valid_ack = acked <= peer.next.wrapping_sub(peer.una);
        if flags & TCP_RST != 0 {
            let valid = if self.state == TcpState::SynSeen && returning && self.syn_ack.is_none() {
                flags == (TCP_RST | TCP_ACK) && seg.ack == self.syn.wrapping_add(1)
            } else {
                seg.seq == sent.una && (flags & TCP_ACK == 0 || valid_ack)
            };
            return (valid && flags & TCP_FIN == 0).then_some(Some(Duration::ZERO));
        }
        if flags & TCP_ACK == 0 {
            return None;
        }
        if !valid_ack {
            // A later download segment can acknowledge more of the upload
            // before a missing segment arrives. Only forward data inside
            // already observed sequence space, never update ACK/window/idle.
            let offset = seg.seq.wrapping_sub(sent.una);
            let behind = peer.una.wrapping_sub(seg.ack);
            return (returning
                && self.state == TcpState::Established
                && flags == TCP_ACK
                && seg.len != 0
                && (1..=u32::from(self.upload_acked)).contains(&behind)
                && offset.checked_add(seg.len).is_some_and(|end| {
                    end <= u32::from(sent.window)
                        && self
                            .gap_end
                            .is_some_and(|gap| end <= gap.wrapping_sub(sent.una))
                        && end <= sent.next.wrapping_sub(sent.una)
                        && sent.fin.is_none_or(|fin| end < fin.wrapping_sub(sent.una))
                }))
            .then_some(None);
        }
        let handshake = self.state == TcpState::SynSeen;
        if handshake && (returning || self.syn_ack.is_none() || seg.seq != sent.una) {
            return None;
        }
        if !handshake && flags == TCP_ACK && seg.len <= 1 && seg.seq == sent.una.wrapping_sub(1) {
            // The member's keepalive is activity. The bridge's persist probe
            // needs to reach the member but says nothing about endpoint life.
            if returning {
                return Some(None);
            }
            self.acknowledge(other, acked, &seg);
            return Some((self.state != TcpState::Closing).then_some(L3_TCP_ESTABLISHED));
        }
        let fin = flags & TCP_FIN != 0;
        let span = seg.len + u32::from(fin);
        // Signed distance to the cumulative ACK: a resegmented retransmission
        // can start behind it and still carry a new suffix inside the window.
        let offset = i64::from(seg.seq.wrapping_sub(sent.una) as i32);
        let right = offset + i64::from(span);
        let end = seg.seq.wrapping_add(span);
        if span != 0 && right <= 0 {
            // The observing gateway may have seen an ACK that the sender lost.
            return (offset >= -i64::from(u16::MAX)).then_some(None);
        }
        let window = i64::from(sent.window);
        let high = i64::from(sent.next.wrapping_sub(sent.una));
        if right > window
            || (span == 0 && (offset < 0 || offset > high))
            || (span != 0
                && sent.fin.is_some_and(|last| {
                    right > i64::from(last.wrapping_sub(sent.una) as i32) || (fin && end != last)
                }))
        {
            return None;
        }
        // A member segment beyond the contiguous bytes cannot be accepted by
        // the in-order bridge. Forward it for a duplicate ACK, without renewal.
        if !returning && (offset > high || (span == 0 && offset != high)) {
            return Some(None);
        }
        let progress = span != 0 && right > high;
        if progress {
            if returning && offset > high {
                self.gap_end = Some(seg.seq);
            }
            self.ends[side].next = end;
        }
        if fin {
            self.ends[side].fin = Some(end);
        }
        self.acknowledge(other, acked, &seg);
        if self.ends.iter().all(|e| e.fin.is_some()) {
            if self.ends.iter().all(|e| e.fin == Some(e.una)) {
                return Some(Some(Duration::ZERO));
            }
            let closing = self.state == TcpState::Closing;
            self.state = TcpState::Closing;
            return Some((!closing).then_some(L3_TCP_CLOSING));
        }
        self.state = TcpState::Established;
        // A bridge retry may carry a newer ACK, but the retransmitted payload
        // itself is not evidence that the LAN endpoint is still active.
        let activity = handshake || progress || (span == 0 && (!returning || acked != 0));
        Some(activity.then_some(L3_TCP_ESTABLISHED))
    }

    fn acknowledge(&mut self, side: usize, acked: u32, seg: &WireTcp) {
        let end = &mut self.ends[side];
        if side == 0 {
            self.upload_acked = self.upload_acked.saturating_add(acked as u16);
        } else if self
            .gap_end
            .is_some_and(|gap| gap.wrapping_sub(end.una) <= acked)
        {
            self.gap_end = None;
        }
        end.una = seg.ack;
        end.window = seg.window;
    }
}

/// Admission of a new key when all 4,096 slots hold live flows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CapacityPolicy {
    #[default]
    EvictOldest,
    RejectNew,
}

/// A decision for one packet. Keep the table lock from preflight through
/// queue admission and commit. Dropping this value changes no flow state.
#[must_use]
pub struct PendingOutbound(Option<(FlowKey, Flow)>);

impl PendingOutbound {
    pub fn decision(&self) -> OutboundDecision {
        match self.0 {
            None => OutboundDecision::Deny,
            Some((key, flow)) if key.direction == FlowDirection::InboundInitiated => {
                OutboundDecision::ReplyFlow {
                    policy_epoch: flow.policy_epoch,
                }
            }
            Some(_) => OutboundDecision::InitiateFlow,
        }
    }

    pub fn flow_id(&self) -> Option<(FlowDirection, FlowTuple)> {
        self.0.map(|(key, _)| (key.direction, key.tuple))
    }
}

#[derive(Default)]
pub struct ConntrackTable {
    flows: BTreeMap<FlowKey, Flow>,
    capacity_policy: CapacityPolicy,
    deadlines: BTreeSet<(Instant, FlowKey)>,
    next: Option<Instant>,
    oldest: BTreeSet<(Instant, FlowKey)>,
}

impl ConntrackTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity_policy(capacity_policy: CapacityPolicy) -> Self {
        Self {
            capacity_policy,
            ..Self::default()
        }
    }

    pub fn clear(&mut self) {
        self.flows.clear();
        self.deadlines.clear();
        self.oldest.clear();
        self.next = None;
    }

    pub fn active_count(&mut self, now: Instant) -> usize {
        self.purge_expired(now);
        self.flows.len()
    }

    /// The caller authenticates the active member and checks that the packet
    /// uses the peer and local VIPs before consulting or creating flow state.
    pub fn evaluate_inbound(
        &mut self,
        peer: VerifyingKey,
        pkt: &ParsedPacket,
        local_acl: impl Fn(VerifyingKey, VnProto, Option<u16>) -> bool,
        policy_epoch: u64,
        now: Instant,
    ) -> FlowDecision {
        self.evaluate_inbound_directional(
            peer,
            pkt,
            |dir, proto, port| {
                dir == FlowDirection::OutboundInitiated || local_acl(peer, proto, port)
            },
            policy_epoch,
            now,
        )
    }

    /// Check the ACL for the original initiator, including for quoted ICMP errors.
    pub fn evaluate_inbound_directional(
        &mut self,
        peer: VerifyingKey,
        pkt: &ParsedPacket,
        allowed: impl Fn(FlowDirection, VnProto, Option<u16>) -> bool,
        policy_epoch: u64,
        now: Instant,
    ) -> FlowDecision {
        let candidate = Self::classify(peer, pkt, true, now, self.has_capacity(now), |key| {
            let flow = *self.flows.get(&key)?;
            if flow.active(key, now) {
                Some(flow)
            } else {
                self.remove(key);
                None
            }
        });
        let Some((key, mut flow)) = candidate else {
            return FlowDecision::Deny;
        };
        if !allowed(key.direction, key.tuple.proto, flow.dst_port) {
            return FlowDecision::Deny;
        }
        let decision = match key.direction {
            FlowDirection::InboundInitiated => {
                flow.policy_epoch = policy_epoch;
                FlowDecision::AllowNew
            }
            FlowDirection::OutboundInitiated => FlowDecision::AllowReturn,
        };
        self.commit(key, flow);
        decision
    }

    pub fn evaluate_outbound(
        &mut self,
        peer: VerifyingKey,
        pkt: &ParsedPacket,
        now: Instant,
    ) -> OutboundDecision {
        let pending = self.preflight_outbound(peer, pkt, now);
        let decision = pending.decision();
        self.commit_outbound(pending);
        decision
    }

    pub fn preflight_outbound(
        &self,
        peer: VerifyingKey,
        pkt: &ParsedPacket,
        now: Instant,
    ) -> PendingOutbound {
        let candidate = Self::classify(peer, pkt, false, now, self.has_capacity(now), |key| {
            self.flows.get(&key).copied().filter(|f| f.active(key, now))
        });
        PendingOutbound(candidate)
    }

    fn classify(
        peer: VerifyingKey,
        pkt: &ParsedPacket,
        inbound: bool,
        now: Instant,
        can_insert: bool,
        mut active: impl FnMut(FlowKey) -> Option<Flow>,
    ) -> Option<(FlowKey, Flow)> {
        if let Some(tuple) = FlowTuple::for_return(pkt, inbound) {
            let key = FlowKey {
                peer,
                direction: if inbound {
                    FlowDirection::OutboundInitiated
                } else {
                    FlowDirection::InboundInitiated
                },
                tuple,
            };
            if let Some(mut flow) = active(key) {
                if flow.observe(pkt, true, now) {
                    return Some((key, flow));
                }
                if pkt.proto == VnProto::Tcp && Flow::initiating_packet(pkt) {
                    return None;
                }
            }
        }
        let key = FlowKey {
            peer,
            direction: if inbound {
                FlowDirection::InboundInitiated
            } else {
                FlowDirection::OutboundInitiated
            },
            tuple: FlowTuple::from_packet(pkt, inbound)?,
        };
        if let Some(mut flow) = active(key) {
            return flow.observe(pkt, false, now).then_some((key, flow));
        }
        (can_insert && Flow::initiating_packet(pkt)).then(|| (key, Flow::new(pkt, 0, now)))
    }

    fn has_capacity(&self, now: Instant) -> bool {
        // Preflight may reuse an expired slot, but never changes the table.
        self.capacity_policy == CapacityPolicy::EvictOldest
            || self.flows.len() < MAX_CONNTRACK_FLOWS
            || self.next.is_some_and(|deadline| deadline <= now)
    }

    pub fn commit_outbound(&mut self, pending: PendingOutbound) {
        if let Some((key, flow)) = pending.0 {
            self.commit(key, flow);
        }
    }

    /// The original initiator determines the tuple and FIN directions.
    pub fn flow_lifetime(
        &self,
        peer: VerifyingKey,
        direction: FlowDirection,
        tuple: FlowTuple,
        now: Instant,
    ) -> Option<(Option<TcpState>, Duration)> {
        let flow = self.flows.get(&FlowKey {
            peer,
            direction,
            tuple,
        })?;
        let left = flow
            .idle_limit(tuple.proto)
            .saturating_sub(now.saturating_duration_since(flow.last_seen));
        (!left.is_zero()).then_some((flow.tcp, left))
    }

    fn commit(&mut self, key: FlowKey, flow: Flow) {
        if flow.tcp == Some(TcpState::Closed) {
            self.remove(key);
            return;
        }
        if self.flows.len() >= MAX_CONNTRACK_FLOWS && !self.flows.contains_key(&key) {
            self.purge_expired(flow.last_seen);
            if self.flows.len() >= MAX_CONNTRACK_FLOWS {
                // RejectNew preflight and commit share the caller's lock.
                if self.capacity_policy == CapacityPolicy::RejectNew {
                    return;
                }
                let &(_, oldest) = self.oldest.first().expect("full table");
                self.remove(oldest);
            }
        }
        if let Some(old) = self.flows.insert(key, flow) {
            self.unindex(key, old);
        }
        let deadline = flow.last_seen + flow.idle_limit(key.tuple.proto);
        self.deadlines.insert((deadline, key));
        if self.capacity_policy == CapacityPolicy::EvictOldest {
            self.oldest.insert((flow.last_seen, key));
        }
        self.next = self.deadlines.first().map(|entry| entry.0);
    }

    fn unindex(&mut self, key: FlowKey, flow: Flow) {
        self.deadlines
            .remove(&(flow.last_seen + flow.idle_limit(key.tuple.proto), key));
        self.oldest.remove(&(flow.last_seen, key));
    }

    fn remove(&mut self, key: FlowKey) {
        if let Some(flow) = self.flows.remove(&key) {
            self.unindex(key, flow);
            self.next = self.deadlines.first().map(|entry| entry.0);
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.next
    }

    pub fn purge_expired(&mut self, now: Instant) {
        while self.next.is_some_and(|deadline| deadline <= now) {
            let &(_, key) = self.deadlines.first().unwrap();
            self.remove(key);
        }
    }

    /// Batch host invalidation without allocating a discarded revocation list.
    pub fn purge_peers(&mut self, peers: &BTreeSet<VerifyingKey>) {
        self.retain_flows(|key, _| !peers.contains(&key.peer));
    }

    fn retain_flows(&mut self, mut keep: impl FnMut(&FlowKey, &mut Flow) -> bool) {
        self.flows.retain(|key, flow| {
            if keep(key, flow) {
                return true;
            }
            self.deadlines
                .remove(&(flow.last_seen + flow.idle_limit(key.tuple.proto), *key));
            self.oldest.remove(&(flow.last_seen, *key));
            false
        });
        self.next = self.deadlines.first().map(|entry| entry.0);
    }

    /// Call on every effective L1 policy change before releasing queued data.
    pub fn enforce_policy(
        &mut self,
        new_policy_epoch: u64,
        still_allowed: impl Fn(VerifyingKey, VnProto, Option<u16>) -> bool,
    ) -> Vec<RevokedFlow> {
        self.revoke(|key, flow| {
            if key.direction == FlowDirection::OutboundInitiated {
                return false;
            }
            if !still_allowed(key.peer, key.tuple.proto, flow.dst_port) {
                return true;
            }
            flow.policy_epoch = new_policy_epoch;
            false
        })
    }

    pub fn enforce_directional_policy(
        &mut self,
        new_policy_epoch: u64,
        still_allowed: impl Fn(FlowDirection, VerifyingKey, VnProto, Option<u16>) -> bool,
    ) -> Vec<RevokedFlow> {
        self.revoke(|key, flow| {
            if !still_allowed(key.direction, key.peer, key.tuple.proto, flow.dst_port) {
                return true;
            }
            flow.policy_epoch = new_policy_epoch;
            false
        })
    }

    pub fn purge_peer(&mut self, peer: VerifyingKey) -> Vec<RevokedFlow> {
        self.revoke(|key, _| key.peer == peer)
    }

    /// Drop the return permissions opened by outbound flows to this provider.
    pub fn revoke_outbound_to_peer(&mut self, peer: VerifyingKey) -> Vec<RevokedFlow> {
        self.revoke(|key, _| key.peer == peer && key.direction == FlowDirection::OutboundInitiated)
    }

    fn revoke(
        &mut self,
        mut should_revoke: impl FnMut(&FlowKey, &mut Flow) -> bool,
    ) -> Vec<RevokedFlow> {
        let mut revoked = Vec::new();
        self.retain_flows(|key, flow| {
            if !should_revoke(key, flow) {
                return true;
            }
            revoked.push(RevokedFlow {
                tuple: key.tuple,
                peer: key.peer,
                direction: key.direction,
                policy_epoch: flow.policy_epoch,
                proto: key.tuple.proto,
                dst_port: flow.dst_port,
            });
            false
        });
        revoked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_network::packet::{
        VN_MTU, build_icmp_packet_too_big, ipv4_header_checksum, parse_unicast_l3_packet,
        transport_checksum_v4,
    };
    use p2panda_core::SigningKey;

    const LOCAL: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);
    const REMOTE: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 3);

    fn peer() -> VerifyingKey {
        SigningKey::generate().verifying_key()
    }

    fn raw_packet(proto: VnProto, inbound: bool, mode: u8, payload_len: usize) -> Vec<u8> {
        let header_len = if proto == VnProto::Tcp { 20 } else { 8 };
        let mut raw = vec![0; 20 + header_len + payload_len];
        let (src, dst, src_port, dst_port) = if inbound {
            (REMOTE, LOCAL, 443u16, 49000u16)
        } else {
            (LOCAL, REMOTE, 49000u16, 443u16)
        };
        raw[0] = 0x45;
        let total = raw.len() as u16;
        raw[2..4].copy_from_slice(&total.to_be_bytes());
        raw[8] = 64;
        raw[9] = proto as u8;
        raw[12..16].copy_from_slice(&src.octets());
        raw[16..20].copy_from_slice(&dst.octets());
        if proto == VnProto::Icmp {
            raw[20] = mode;
            raw[24..26].copy_from_slice(&42u16.to_be_bytes());
        } else {
            raw[20..22].copy_from_slice(&src_port.to_be_bytes());
            raw[22..24].copy_from_slice(&dst_port.to_be_bytes());
            if proto == VnProto::Tcp {
                raw[32] = 0x50;
                raw[33] = mode;
            } else {
                raw[24..26].copy_from_slice(&(total - 20).to_be_bytes());
            }
        }
        let transport_sum = if proto == VnProto::Icmp {
            ipv4_header_checksum(&raw[20..])
        } else {
            transport_checksum_v4(src, dst, proto as u8, &raw[20..])
        };
        let offset = match proto {
            VnProto::Tcp => 36,
            VnProto::Udp => 26,
            VnProto::Icmp => 22,
        };
        raw[offset..offset + 2].copy_from_slice(&transport_sum.to_be_bytes());
        let header_sum = ipv4_header_checksum(&raw[..20]);
        raw[10..12].copy_from_slice(&header_sum.to_be_bytes());
        raw
    }

    fn packet(proto: VnProto, inbound: bool, mode: u8) -> ParsedPacket {
        parse_unicast_l3_packet(&raw_packet(proto, inbound, mode, 0)).unwrap()
    }

    fn segment(back: bool, seq: u32, ack: u32, flags: u8, len: usize, window: u16) -> Vec<u8> {
        let mut raw = raw_packet(VnProto::Tcp, back, flags, len);
        raw[24..28].copy_from_slice(&seq.to_be_bytes());
        raw[28..32].copy_from_slice(&ack.to_be_bytes());
        raw[34..36].copy_from_slice(&window.to_be_bytes());
        raw[36..38].fill(0);
        let (src, dst) = if back {
            (REMOTE, LOCAL)
        } else {
            (LOCAL, REMOTE)
        };
        let sum = transport_checksum_v4(src, dst, 6, &raw[20..]);
        raw[36..38].copy_from_slice(&sum.to_be_bytes());
        raw
    }

    fn established(member: u32, bridge: u32, now: Instant) -> L3Flow {
        let syn = segment(false, member.wrapping_sub(1), 0, TCP_SYN, 0, 4096);
        let reply = segment(
            true,
            bridge.wrapping_sub(1),
            member,
            TCP_SYN | TCP_ACK,
            0,
            4096,
        );
        let ack = segment(false, member, bridge, TCP_ACK, 0, 4096);
        L3Flow::start(&parse_unicast_l3_packet(&syn).unwrap(), &syn, now)
            .unwrap()
            .observe(&parse_unicast_l3_packet(&reply).unwrap(), &reply, true, now)
            .unwrap()
            .observe(&parse_unicast_l3_packet(&ack).unwrap(), &ack, false, now)
            .unwrap()
    }

    #[test]
    fn download_gap_fill_does_not_roll_back_ack_credit_or_refresh_activity() {
        let now = Instant::now();
        for (m, b) in [(100u32, 1000u32), (u32::MAX - 50, u32::MAX - 600)] {
            let flow = established(m, b, now);
            let upload = segment(false, m, b, TCP_ACK, 100, 4096);
            let flow = flow
                .observe(
                    &parse_unicast_l3_packet(&upload).unwrap(),
                    &upload,
                    false,
                    now,
                )
                .unwrap();
            let apply = |flow: L3Flow, seq, ack, len, flags, window, at| {
                let raw = segment(true, seq, ack, flags, len, window);
                flow.observe(&parse_unicast_l3_packet(&raw).unwrap(), &raw, true, at)
            };
            let first = |f, t| apply(f, b, m, 1200, TCP_ACK, u16::MAX, t).unwrap();
            let second = |f| {
                apply(
                    f,
                    b.wrapping_add(1200),
                    m.wrapping_add(100),
                    1200,
                    TCP_ACK,
                    17,
                    now,
                )
                .unwrap()
            };
            let later = now + Duration::from_secs(5);
            let reordered = second(flow);
            let filled = first(reordered, later);
            assert_eq!(filled.deadline(), reordered.deadline());
            for state in [filled, second(first(flow, now))] {
                let [member, bridge] = state.tcp.unwrap().ends;
                assert_eq!((member.una, member.window), (m.wrapping_add(100), 17));
                assert_eq!(bridge.next, b.wrapping_add(2400));
            }
            for (ack, len, flags) in [
                (m, 0, TCP_ACK),
                (m, 1, TCP_ACK | TCP_FIN),
                (m, 1, TCP_ACK | TCP_RST),
                (m.wrapping_add(101), 1, TCP_ACK),
                (m.wrapping_sub(1), 1, TCP_ACK),
                (m.wrapping_sub(65536), 1, TCP_ACK),
            ] {
                assert!(apply(reordered, b, ack, len, flags, 17, later).is_none());
            }
            assert!(apply(reordered, b.wrapping_add(2400), m, 1, TCP_ACK, 17, later).is_none());
            assert!(apply(reordered, b.wrapping_add(1200), m, 1, TCP_ACK, 17, later).is_none());
            assert!(apply(second(first(flow, now)), b, m, 1, TCP_ACK, 17, later).is_none());
        }
    }

    #[test]
    fn lost_final_ack_and_in_transit_abort_are_control_only_and_generation_bound() {
        let now = Instant::now();
        let initial = established(1000, 80, now);
        let apply = |f: L3Flow, raw: &[u8], back| {
            f.observe(&parse_unicast_l3_packet(raw).unwrap(), raw, back, now)
        };
        let mut recovery = TcpRecovery::default();
        let upload = segment(false, 1000, 80, TCP_ACK, 1200, 4096);
        let flow = apply(initial, &upload, false).unwrap();
        let tuple =
            FlowTuple::from_packet(&parse_unicast_l3_packet(&upload).unwrap(), false).unwrap();
        let abort = segment(false, 2200, 80, TCP_RST | TCP_ACK, 0, 0);
        assert!(apply(flow, &abort, false).is_none());
        for seq in [1000, 2199, 2201] {
            assert!(!recovery.defer_abort(&flow, 1, &segment(false, seq, 80, TCP_RST, 0, 0), now));
        }
        assert!(recovery.defer_abort(&flow, 1, &abort, now));
        let ack = |seq| apply(flow, &segment(true, 80, seq, TCP_ACK, 0, 4096), true).unwrap();
        assert!(recovery.take_abort(tuple, &1, &ack(2000), now).is_none());
        assert_eq!(
            recovery.take_abort(tuple, &1, &ack(2200), now),
            Some(abort.clone())
        );
        assert!(recovery.take_abort(tuple, &1, &ack(2200), now).is_none());
        assert!(recovery.defer_abort(&flow, 1, &abort, now));
        assert!(recovery.take_abort(tuple, &2, &ack(2200), now).is_none());
        assert!(recovery.next_deadline().is_none());

        let member_fin = segment(false, 1000, 80, TCP_ACK | TCP_FIN, 0, 4096);
        let fin = segment(true, 80, 1001, TCP_ACK | TCP_FIN, 0, 4096);
        let closing = apply(apply(initial, &member_fin, false).unwrap(), &fin, true).unwrap();
        let final_ack = segment(false, 1001, 81, TCP_ACK, 0, 4096);
        assert!(!apply(closing, &final_ack, false).unwrap().alive(now));
        assert!(recovery.remember_final_ack(&closing, 7, &final_ack, now));
        let retry = now + Duration::from_millis(350);
        assert_eq!(
            recovery.duplicate_fin_ack(&7, &fin, retry),
            Some(final_ack.as_slice())
        );
        assert!(recovery.duplicate_fin_ack(&8, &fin, retry).is_none());
        for (seq, ack, len) in [(81, 1001, 0), (80, 1000, 0), (80, 1001, 1)] {
            let wrong = segment(true, seq, ack, TCP_ACK | TCP_FIN, len, 4096);
            assert!(recovery.duplicate_fin_ack(&7, &wrong, retry).is_none());
        }
        assert!(
            recovery
                .duplicate_fin_ack(&7, &fin, now + L3_TCP_CLOSING)
                .is_none()
        );
        recovery.retain_grants(|_, _| false);
        assert!(recovery.duplicate_fin_ack(&7, &fin, retry).is_none());
        assert!(recovery.next_deadline().is_none());
    }

    #[test]
    fn l3_binding_distinguishes_peer_activity_from_bridge_retries_and_persist_probes() {
        let wire = |back, seq: u32, ack: u32, flags, len| {
            let raw = segment(back, seq, ack, flags, len, 4096);
            (parse_unicast_l3_packet(&raw).unwrap(), raw)
        };
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let observe = |flow: L3Flow, back, seq, ack, flags, len, s| {
            let (packet, raw) = wire(back, seq, ack, flags, len);
            flow.observe(&packet, &raw, back, at(s))
        };
        let (syn, raw) = wire(false, 20, 0, TCP_SYN, 0);
        let flow = L3Flow::start(&syn, &raw, start).unwrap();
        let flow = observe(flow, false, 20, 0, TCP_SYN, 0, 29).unwrap();
        assert!(!flow.alive(at(30)));
        let flow = observe(flow, true, 80, 21, TCP_SYN | TCP_ACK, 0, 29).unwrap();
        let flow = observe(flow, false, 21, 81, TCP_ACK, 0, 29).unwrap();
        let flow = observe(flow, true, 81, 21, TCP_ACK, 8, 330).unwrap();
        // Duplicating the same bytes across the tunnel cannot renew this grant.
        let retry = observe(flow, true, 81, 21, TCP_ACK, 8, 1000).unwrap();
        assert_eq!(retry.deadline, flow.deadline);
        assert!(observe(flow, false, 5000, 89, TCP_ACK, 0, 1000).is_none());
        assert!(observe(flow, false, 21, 90, TCP_ACK, 0, 1000).is_none());
        let acknowledged = observe(flow, false, 21, 89, TCP_ACK, 0, 1000).unwrap();
        let probe = observe(acknowledged, true, 88, 21, TCP_ACK, 0, 1301).unwrap();
        assert_eq!(probe.deadline, acknowledged.deadline);
        let alive = observe(probe, false, 20, 89, TCP_ACK, 1, 1500).unwrap();
        assert!(alive.alive(at(1500 + 7439)));
        assert!(!alive.alive(at(1500 + 7440)));
        assert!(observe(alive, false, 22, 89, TCP_RST, 0, 1500).is_none());
        assert!(
            !observe(alive, false, 21, 89, TCP_RST, 0, 1500)
                .unwrap()
                .alive(at(1500))
        );
    }

    #[test]
    fn indexed_policy_matches_deny_first_across_interval_boundaries() {
        let provider = peer();
        let remote = peer();
        let rules: Vec<_> = [
            (1, 20, VnRuleEffect::Allow),
            (10, 30, VnRuleEffect::Allow),
            (31, 31, VnRuleEffect::Allow),
            (16, 25, VnRuleEffect::Deny),
            (65534, 65535, VnRuleEffect::Allow),
        ]
        .into_iter()
        .map(|(start, end, effect)| VirtualIpRule {
            provider,
            peer: remote,
            selector: VirtualIpSelector {
                proto: Some(VnProto::Tcp),
                port_start: Some(start),
                port_end: Some(end),
            },
            effect,
        })
        .collect();
        let snapshot =
            VnPolicySnapshot::from_rules(provider, rules.iter().copied(), std::iter::empty());
        for port in [
            None,
            Some(0),
            Some(1),
            Some(16),
            Some(25),
            Some(26),
            Some(30),
            Some(31),
            Some(32),
            Some(65535),
        ] {
            let expected = rules
                .iter()
                .filter(|rule| rule.selector.matches(VnProto::Tcp, port))
                .map(|rule| rule.effect)
                .max();
            assert_eq!(
                snapshot.allows_l1(FlowDirection::InboundInitiated, remote, VnProto::Tcp, port),
                expected == Some(VnRuleEffect::Allow)
            );
            assert!(!snapshot.allows_l1(
                FlowDirection::InboundInitiated,
                remote,
                VnProto::Icmp,
                port
            ));
        }
    }

    #[test]
    fn selector_and_subnet_denies_override_all_specificity_levels() {
        let all = VirtualIpSelector::default();
        let https = VirtualIpSelector {
            proto: Some(VnProto::Tcp),
            port_start: Some(443),
            port_end: Some(443),
        };
        assert!(https.validate().is_ok());
        assert!(
            VirtualIpSelector {
                proto: Some(VnProto::Icmp),
                ..https
            }
            .validate()
            .is_err()
        );
        assert!(
            VirtualIpSelector {
                port_start: None,
                ..https
            }
            .validate()
            .is_err()
        );
        assert!(
            VirtualIpSelector {
                port_start: Some(0),
                ..https
            }
            .validate()
            .is_err()
        );
        assert!(
            VirtualIpSelector {
                port_start: Some(444),
                ..https
            }
            .validate()
            .is_err()
        );
        let provider = peer();
        let peer = self::peer();
        let rule = |selector, effect| VirtualIpRule {
            provider,
            peer,
            selector,
            effect,
        };
        assert!(!EffectiveVirtualIpAcl::default().is_allowed(VnProto::Tcp, Some(443)));
        for (allow, deny) in [(all, https), (https, all)] {
            let acl = EffectiveVirtualIpAcl::new(vec![
                rule(allow, VnRuleEffect::Allow),
                rule(deny, VnRuleEffect::Deny),
            ]);
            assert!(!acl.is_allowed(VnProto::Tcp, Some(443)));
        }
        let rule = |sub_prefix, selector, effect| SubnetRule {
            provider,
            peer,
            route_id: "office".into(),
            site_id: 1,
            approved_prefix: "10.0.0.0/24".parse().unwrap(),
            sub_prefix,
            selector,
            effect,
        };
        let acl = EffectiveSubnetAcl::new(vec![
            rule(None, all, VnRuleEffect::Allow),
            rule(
                Some("10.0.0.128/25".parse().unwrap()),
                https,
                VnRuleEffect::Deny,
            ),
        ]);
        assert!(!acl.is_allowed("10.0.0.129".parse().unwrap(), VnProto::Tcp, Some(443)));
        assert!(acl.is_allowed("10.0.0.127".parse().unwrap(), VnProto::Tcp, Some(443)));
        assert!(acl.is_allowed("10.0.0.129".parse().unwrap(), VnProto::Udp, Some(443)));
        let snapshot =
            VnPolicySnapshot::from_rules(provider, std::iter::empty(), acl.rules().iter().cloned());
        for (addr, expected) in [
            ("10.0.0.0", false),
            ("10.0.0.127", true),
            ("10.0.0.129", false),
        ] {
            assert_eq!(
                snapshot.allows_subnet(
                    provider,
                    peer,
                    "office",
                    (addr.parse().unwrap(), VnProto::Tcp, Some(443))
                ),
                expected
            );
        }
    }

    #[test]
    fn tcp_return_requires_the_peer_tuple_and_handshake_not_a_reverse_syn() {
        let remote = peer();
        let wrong_peer = peer();
        let mut table = ConntrackTable::new();
        let now = Instant::now();
        let deny = |_, _, _| false;
        assert_eq!(
            table.evaluate_outbound(remote, &packet(VnProto::Tcp, false, TCP_SYN), now),
            OutboundDecision::InitiateFlow
        );
        for flags in [TCP_SYN, TCP_ACK, TCP_FIN | TCP_ACK] {
            assert_eq!(
                table.evaluate_inbound(remote, &packet(VnProto::Tcp, true, flags), deny, 1, now),
                FlowDecision::Deny
            );
        }
        let syn_ack = packet(VnProto::Tcp, true, TCP_SYN | TCP_ACK);
        assert_eq!(
            table.evaluate_inbound(wrong_peer, &syn_ack, deny, 1, now),
            FlowDecision::Deny
        );
        assert_eq!(
            table.evaluate_inbound(remote, &syn_ack, deny, 1, now),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.evaluate_outbound(remote, &packet(VnProto::Tcp, false, TCP_ACK), now),
            OutboundDecision::InitiateFlow
        );
        assert_eq!(
            table.evaluate_inbound(remote, &syn_ack, deny, 1, now),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.evaluate_inbound(
                remote,
                &packet(VnProto::Tcp, true, TCP_SYN),
                |_, _, _| true,
                1,
                now
            ),
            FlowDecision::Deny
        );
        let remote_data = packet(VnProto::Tcp, true, TCP_ACK);
        assert_eq!(
            table.evaluate_inbound(remote, &remote_data, deny, 1, now + Duration::from_secs(31)),
            FlowDecision::AllowReturn
        );
        let remote_fin = packet(VnProto::Tcp, true, TCP_FIN | TCP_ACK);
        assert_eq!(
            table.evaluate_inbound(remote, &remote_fin, deny, 1, now + Duration::from_secs(31)),
            FlowDecision::AllowReturn
        );
        let tuple = FlowTuple::from_packet(&remote_fin, true).unwrap();
        let t = now + Duration::from_secs(31);
        let direction = FlowDirection::OutboundInitiated;
        assert_eq!(
            table.evaluate_inbound(remote, &remote_fin, deny, 1, t),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.flow_lifetime(remote, direction, tuple, t),
            Some((Some(TcpState::Established), Duration::from_secs(300)))
        );
        assert!(
            table
                .flow_lifetime(remote, direction, tuple, t + Duration::from_secs(300))
                .is_none()
        );
        let rst =
            table.preflight_outbound(remote, &packet(VnProto::Tcp, false, TCP_RST | TCP_ACK), t);
        assert_eq!(rst.decision(), OutboundDecision::InitiateFlow);
        drop(rst); // queue refused the packet
        assert!(table.flow_lifetime(remote, direction, tuple, t).is_some());
        assert_eq!(
            table.evaluate_inbound(remote, &remote_data, deny, 1, now + Duration::from_secs(46)),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.evaluate_outbound(
                remote,
                &packet(VnProto::Tcp, false, TCP_FIN | TCP_ACK),
                now + Duration::from_secs(46)
            ),
            OutboundDecision::InitiateFlow
        );
        assert_eq!(
            table.evaluate_inbound(remote, &remote_data, deny, 1, now + Duration::from_secs(61)),
            FlowDecision::Deny
        );
        assert_eq!(
            table.evaluate_outbound(
                remote,
                &packet(VnProto::Tcp, false, TCP_ACK),
                now + Duration::from_secs(61)
            ),
            OutboundDecision::Deny
        );
    }

    #[test]
    fn inbound_replies_carry_the_current_epoch_and_revoke_immediately() {
        let remote = peer();
        let mut table = ConntrackTable::new();
        let now = Instant::now();
        let allow =
            |key, proto, port| key == remote && proto == VnProto::Tcp && port == Some(49000);
        let reverse_syn = packet(VnProto::Tcp, true, TCP_SYN);
        assert_eq!(
            table.evaluate_inbound(remote, &reverse_syn, allow, 17, now),
            FlowDecision::AllowNew
        );
        let syn_ack = packet(VnProto::Tcp, false, TCP_SYN | TCP_ACK);
        assert_eq!(
            table.evaluate_outbound(remote, &syn_ack, now),
            OutboundDecision::ReplyFlow { policy_epoch: 17 }
        );
        assert!(table.enforce_policy(18, allow).is_empty());
        assert_eq!(
            table.evaluate_outbound(remote, &syn_ack, now),
            OutboundDecision::ReplyFlow { policy_epoch: 18 }
        );
        assert_eq!(
            table.evaluate_inbound(remote, &packet(VnProto::Tcp, true, TCP_ACK), allow, 18, now),
            FlowDecision::AllowNew
        );
        let data = packet(VnProto::Tcp, false, TCP_ACK | 0x08);
        assert_eq!(
            table.evaluate_outbound(remote, &data, now),
            OutboundDecision::ReplyFlow { policy_epoch: 18 }
        );
        let revoked = table.enforce_policy(19, |_, _, _| false);
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].dst_port, Some(49000));
        assert_eq!(revoked[0].policy_epoch, 18);
        assert_eq!(
            table.evaluate_outbound(remote, &syn_ack, now),
            OutboundDecision::Deny
        );
        assert_eq!(
            table.evaluate_outbound(remote, &data, now),
            OutboundDecision::Deny
        );
        assert_eq!(
            table.evaluate_inbound(remote, &reverse_syn, |_, _, _| false, 19, now),
            FlowDecision::Deny
        );
    }

    #[test]
    fn provider_revocation_only_discards_outbound_initiated_state_for_that_peer() {
        let remote = peer();
        let other = peer();
        let now = Instant::now();
        let mut table = ConntrackTable::new();
        let syn = packet(VnProto::Tcp, false, TCP_SYN);
        let reverse_syn = packet(VnProto::Tcp, true, TCP_SYN);
        let syn_ack = packet(VnProto::Tcp, true, TCP_SYN | TCP_ACK);
        table.evaluate_inbound(remote, &reverse_syn, |_, _, _| true, 17, now);
        // A separate outbound flow to the same peer uses a different tuple.
        let mut separate_syn = syn.clone();
        separate_syn.src_port = Some(49_001);
        table.evaluate_outbound(remote, &separate_syn, now);
        let mut ssh = syn.clone();
        ssh.dst_port = Some(22);
        table.evaluate_outbound(remote, &ssh, now);
        table.evaluate_outbound(other, &syn, now);
        let revoked = table.enforce_directional_policy(17, |direction, peer, _, port| {
            !(direction == FlowDirection::OutboundInitiated && peer == remote && port == Some(443))
        });
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].direction, FlowDirection::OutboundInitiated);
        assert_eq!(
            revoked[0].tuple,
            FlowTuple::from_packet(&separate_syn, false).unwrap()
        );
        let mut ssh_reply = syn_ack.clone();
        ssh_reply.src_port = Some(22);
        assert_eq!(
            table.evaluate_inbound(remote, &ssh_reply, |_, _, _| false, 17, now),
            FlowDecision::AllowReturn
        );
        let mut separate_syn_ack = syn_ack.clone();
        separate_syn_ack.dst_port = separate_syn.src_port;
        assert_eq!(
            table.evaluate_inbound(remote, &separate_syn_ack, |_, _, _| false, 1, now),
            FlowDecision::Deny
        );
        assert_eq!(
            table.evaluate_inbound(other, &syn_ack, |_, _, _| false, 1, now),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.evaluate_outbound(remote, &packet(VnProto::Tcp, false, TCP_SYN | TCP_ACK), now),
            OutboundDecision::ReplyFlow { policy_epoch: 17 }
        );
    }

    #[test]
    fn echoes_and_quoted_errors_require_an_active_initiated_flow() {
        let remote = peer();
        let mut table = ConntrackTable::new();
        let now = Instant::now();
        let deny = |_, _, _| false;
        table.evaluate_outbound(remote, &packet(VnProto::Icmp, false, 8), now);
        let echo = packet(VnProto::Icmp, true, 0);
        assert_eq!(
            table.evaluate_inbound(remote, &echo, deny, 1, now),
            FlowDecision::AllowReturn
        );
        assert_eq!(
            table.evaluate_inbound(remote, &packet(VnProto::Icmp, true, 8), deny, 1, now),
            FlowDecision::Deny
        );
        let new_id = ParsedPacket {
            icmp_id: Some(43),
            ..echo.clone()
        };
        assert_eq!(
            table.evaluate_inbound(remote, &new_id, deny, 1, now),
            FlowDecision::Deny
        );
        assert_eq!(
            table.evaluate_inbound(remote, &echo, deny, 1, now + Duration::from_secs(15)),
            FlowDecision::Deny
        );

        let udp = packet(VnProto::Udp, false, 0);
        let original = raw_packet(VnProto::Udp, false, 0, 1300);
        let raw_error = build_icmp_packet_too_big(&original, REMOTE.into(), VN_MTU).unwrap();
        let error = parse_unicast_l3_packet(&raw_error).unwrap();
        assert_eq!(
            table.evaluate_inbound(remote, &error, deny, 1, now),
            FlowDecision::Deny
        );
        table.evaluate_outbound(remote, &udp, now);
        assert_eq!(
            table.evaluate_inbound(remote, &error, deny, 1, now + Duration::from_secs(59)),
            FlowDecision::AllowReturn
        );
        let changed = ParsedPacket {
            dst: "100.64.0.100".parse().unwrap(),
            ..error.clone()
        };
        assert_eq!(
            table.evaluate_inbound(remote, &changed, deny, 1, now),
            FlowDecision::Deny
        );
        assert_eq!(
            table.evaluate_inbound(remote, &error, deny, 1, now + Duration::from_secs(60)),
            FlowDecision::Deny
        );
        table.evaluate_outbound(remote, &udp, now);
        assert_eq!(table.purge_peer(remote).len(), 1);
        assert_eq!(
            table.evaluate_inbound(remote, &error, deny, 1, now),
            FlowDecision::Deny
        );
    }

    #[test]
    fn reject_new_preserves_live_returns_and_reclaims_expired_slots() {
        let remote = peer();
        let now = Instant::now();
        let mut table = ConntrackTable::with_capacity_policy(CapacityPolicy::RejectNew);
        let mut udp = packet(VnProto::Udp, false, 0);
        for port in 1..=MAX_CONNTRACK_FLOWS as u16 {
            udp.src_port = Some(port);
            assert_eq!(
                table.evaluate_outbound(remote, &udp, now),
                OutboundDecision::InitiateFlow
            );
        }
        let syn = packet(VnProto::Tcp, false, TCP_SYN);
        assert_eq!(
            table.preflight_outbound(remote, &syn, now).decision(),
            OutboundDecision::Deny
        );
        let inbound = packet(VnProto::Tcp, true, TCP_SYN);
        assert_eq!(
            table.evaluate_inbound(remote, &inbound, |_, _, _| true, 1, now),
            FlowDecision::Deny
        );

        let mut reply = packet(VnProto::Udp, true, 0);
        reply.dst_port = Some(1);
        let later = now + Duration::from_secs(59);
        assert_eq!(
            table.evaluate_inbound(remote, &reply, |_, _, _| false, 1, later),
            FlowDecision::AllowReturn
        );
        let expiry = now + Duration::from_secs(60);
        assert_eq!(
            table.evaluate_outbound(remote, &syn, expiry),
            OutboundDecision::InitiateFlow
        );
        assert_eq!(table.flows.len(), 2);
        assert_eq!(table.active_count(expiry), 2);
        assert_eq!(table.next_deadline(), Some(expiry + L3_TCP_HANDSHAKE));
        assert_eq!(table.deadlines.len(), 2);
        table.purge_peers(&BTreeSet::from([remote]));
        assert!(table.next_deadline().is_none());
        assert!(table.flows.is_empty());
    }

    #[test]
    fn reject_new_preflight_neither_reserves_nor_renews_until_commit() {
        let remote = peer();
        let now = Instant::now();
        let mut table = ConntrackTable::with_capacity_policy(CapacityPolicy::RejectNew);
        let udp = packet(VnProto::Udp, false, 0);
        let refused = table.preflight_outbound(remote, &udp, now);
        assert_eq!(refused.decision(), OutboundDecision::InitiateFlow);
        drop(refused);
        assert_eq!(table.active_count(now), 0);

        table.evaluate_outbound(remote, &udp, now);
        let refused = table.preflight_outbound(remote, &udp, now + Duration::from_secs(59));
        assert_eq!(refused.decision(), OutboundDecision::InitiateFlow);
        drop(refused);
        assert_eq!(table.active_count(now + Duration::from_secs(60)), 0);
    }

    #[test]
    fn flow_capacity_is_hard_bounded() {
        let remote = peer();
        let mut table = ConntrackTable::new();
        let now = Instant::now();
        let mut udp = packet(VnProto::Udp, false, 0);
        udp.src_port = Some(1);
        table.evaluate_outbound(remote, &udp, now);
        for port in 2..=MAX_CONNTRACK_FLOWS as u16 {
            udp.src_port = Some(port);
            table.evaluate_outbound(remote, &udp, now + Duration::from_millis(1));
        }
        let before: Vec<_> = table.flows.keys().copied().collect();
        let syn = packet(VnProto::Tcp, false, TCP_SYN);
        let refused = table.preflight_outbound(remote, &syn, now + Duration::from_millis(1));
        assert_eq!(refused.decision(), OutboundDecision::InitiateFlow);
        drop(refused); // the full datagram queue did not admit this SYN
        assert!(table.flows.keys().copied().eq(before));
        let admitted = table.preflight_outbound(remote, &syn, now + Duration::from_millis(1));
        table.commit_outbound(admitted);
        assert_eq!(table.flows.len(), MAX_CONNTRACK_FLOWS);
        let mut returned = packet(VnProto::Udp, true, 0);
        returned.dst_port = Some(1);
        assert_eq!(
            table.evaluate_inbound(remote, &returned, |_, _, _| false, 1, now),
            FlowDecision::Deny
        );
    }
}
