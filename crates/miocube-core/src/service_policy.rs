//! Signed node/service policies and temporary, single-identity invitations.
//! Native and WASM replay the same records against the existing management
//! graph. Platform adapters commit the complete verified record set before use.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::Arc,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub use miocube_types::host_ipc::GuestPhase;
use miocube_types::{
    DigestId, NodeId, VerifyingKeyId,
    host_ipc::{
        GuestDepartureDelivery, GuestDepartureReceipt, GuestDepartureTarget, LocalApiErrorCode,
        LocalApiOfferSelector, SubnetOfferCandidate,
    },
};
use p2panda_auth::Access;
use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::{
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor, ServiceFrontierCutoff},
    virtual_network::{
        acl_conntrack::{
            EffectiveSubnetAcl, EffectiveVirtualIpAcl, SubnetRule, VirtualIpRule,
            VirtualIpSelector, VnPolicySnapshot, VnRuleEffect,
        },
        ip_pool::{
            ConflictClaim, Ipv4Cidr, Ipv6Cidr, PeerVirtualIpAssignment, VirtualNetworkPool,
            derive_site_id, resolve_network_vips, suggest_conflict_claim,
        },
        packet::VnProto,
        route_table::{SubnetApproval, SubnetOfferRecord},
    },
};

pub const POLICY_ALPN: &[u8] = b"miocube/service-policy/2";
pub const GUEST_ALPN: &[u8] = b"miocube/guest-invitation/1";
/// Service ledger budget only; not a limit on management proofs or history.
pub const MAX_RECORDS: usize = 4096;
const MAX_RECORD_BYTES: usize = 16 * 1024;
// A single signed update can observe a full frontier of 4,096 digests.
const MAX_SIGNED_RECORD_BYTES: usize = MAX_RECORD_BYTES + MAX_RECORDS * 40;
const MAX_HISTORY_BYTES: usize = MAX_RECORD_BYTES * MAX_RECORDS;
const MAX_PENDING_VIRTUAL: usize = 256;
const MAX_PENDING_RULES: usize = 256;
const EMERGENCY_SLOTS: usize = 64;
const EMERGENCY_BYTES: usize = EMERGENCY_SLOTS * MAX_RECORD_BYTES;

// 0xff is not a valid CBOR header start. Each witness is still an original,
// independently signed service header, with its original digest.
const WITNESS_BLOCK: &[u8] = b"\xffMIO-SVC\x01";

/// Private, short-lived bearer material. It contains neither a genesis seed
/// nor the network admission secret, and deliberately has no Debug output.
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct GuestInvitation {
    #[zeroize(skip)]
    pub anchor: NetworkAnchor,
    #[zeroize(skip)]
    #[serde(with = "crate::client_invitation::contact_addr")]
    pub issuer: iroh::EndpointAddr,
    #[zeroize(skip)]
    #[serde(with = "crate::client_invitation::contact_addr")]
    pub provider: iroh::EndpointAddr,
    #[zeroize(skip)]
    pub bootstrap: crate::client_invitation::BootstrapContact,
    #[zeroize(skip)]
    pub record: Vec<u8>,
    pub token: [u8; 32],
}
impl GuestInvitation {
    pub const LINK: &str = "miocube://guest/";

    pub fn id(&self) -> Hash {
        Hash::digest(&self.record)
    }
    pub fn details(&self) -> Result<GuestStatus, PolicyError> {
        self.validate()
    }

    /// Preflight a new host-driven join before selecting the network or
    /// redeeming the invitation. `Ok(None)` means the host cannot consume the
    /// invited service; the invitation remains usable by a capable host.
    /// This does not check remote ACLs or change how a bound guest reopens.
    pub fn consumer_scope(
        &self,
        can_consume: impl FnOnce(Service) -> bool,
    ) -> Result<Option<GuestStatus>, PolicyError> {
        let scope = self.details()?;
        Ok(can_consume(scope.service).then_some(scope))
    }

    pub fn encode(&self) -> Result<Vec<u8>, PolicyError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| PolicyError::Rejected)?;
        if bytes.len() > crate::client_invitation::MAX_INVITATION_BYTES {
            return Err(PolicyError::History);
        }
        Ok(bytes)
    }
    pub fn text(&self) -> Result<String, PolicyError> {
        let bytes = Zeroizing::new(self.encode()?);
        let mut link = String::from(Self::LINK);
        URL_SAFE_NO_PAD.encode_string(bytes.as_slice(), &mut link);
        Ok(link)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, PolicyError> {
        if bytes.len() > crate::client_invitation::MAX_INVITATION_BYTES * 2 {
            return Err(PolicyError::History);
        }
        let mut decoded = Zeroizing::new(Vec::new());
        let bytes = if let Some(value) = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .and_then(|s| s.strip_prefix(Self::LINK))
        {
            URL_SAFE_NO_PAD
                .decode_vec(value, &mut decoded)
                .map_err(|_| PolicyError::Rejected)?;
            decoded.as_slice()
        } else {
            bytes
        };
        if bytes.len() > crate::client_invitation::MAX_INVITATION_BYTES {
            return Err(PolicyError::History);
        }
        let invitation: Self = serde_json::from_slice(bytes).map_err(|_| PolicyError::Rejected)?;
        invitation.validate()?;
        Ok(invitation)
    }
    pub fn ordinary_contact(
        &self,
    ) -> Result<crate::client_invitation::ClientInvitation, PolicyError> {
        self.validate()?;
        let mut material = [0; 96];
        material[..32].copy_from_slice(self.anchor.root.as_bytes());
        material[32..64].copy_from_slice(self.anchor.genesis.as_bytes());
        material[64..].copy_from_slice(self.issuer.id.as_bytes());
        crate::client_invitation::ClientInvitation::new(
            material,
            self.issuer.clone(),
            None,
            self.bootstrap.clone(),
        )
        .map_err(|_| PolicyError::Rejected)
    }
    fn validate(&self) -> Result<GuestStatus, PolicyError> {
        if self.record.len() > 16 * 1024
            || self.issuer.addrs.len() > 32
            || self.provider.addrs.len() > 32
        {
            return Err(PolicyError::History);
        }
        self.bootstrap
            .validate()
            .map_err(|_| PolicyError::Rejected)?;
        let header = Header::<Extension>::decode(&self.record)?;
        if header.extensions.anchor != self.anchor
            || header.extensions.version != 1
            || header.payload_size != 0
            || header.seq_num != 0
            || header.backlink.is_some()
            || header.verifying_key.as_bytes() != self.issuer.id.as_bytes()
        {
            return Err(PolicyError::Rejected);
        }
        match header.extensions.command {
            ServiceAction::InviteGuest {
                provider,
                service,
                token_hash,
                created,
                expires,
            } if provider.as_bytes() == self.provider.id.as_bytes()
                && service.guest_supported()
                && token_hash == Hash::digest(self.token.as_slice())
                && created < expires =>
            {
                Ok(GuestStatus {
                    invitation: self.id(),
                    issuer: header.verifying_key,
                    provider,
                    service,
                    created,
                    expires,
                    guest: None,
                    ended: false,
                })
            }
            _ => Err(PolicyError::Rejected),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    Files,
    Clipboard,
    TcpForward,
    UdpForward,
    Web,
    Terminal,
    DesktopInput,
    DesktopStream,
    Notifications,
}
impl Service {
    /// One supported invitation boundary shared by encoders and platform APIs.
    pub fn guest_supported(self) -> bool {
        match self {
            Self::Files
            | Self::Clipboard
            | Self::TcpForward
            | Self::UdpForward
            | Self::Web
            | Self::Terminal => true,
            Self::DesktopInput | Self::DesktopStream | Self::Notifications => false,
        }
    }
}

/// One effective rule, edited through either authorized entry point.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRule {
    /// When `true`, every formal network member is allowed unless explicitly listed in `denied`.
    /// Never grants access to guests.
    pub members: bool,
    /// Permits scoped invitations. A signed binding to the guest's device
    /// is still required; this bit alone never grants access.
    pub guests: bool,
    #[serde(default)]
    pub allowed: BTreeSet<VerifyingKey>,
    pub denied: BTreeSet<VerifyingKey>,
}
impl ServiceRule {
    pub fn all_members() -> Self {
        Self {
            members: true,
            ..Self::default()
        }
    }

    pub fn allows_member(&self, peer: VerifyingKey) -> bool {
        (self.members || self.allowed.contains(&peer)) && !self.denied.contains(&peer)
    }

    /// Replace this device's explicit exception, including in overlapping legacy lists.
    pub fn set_peer_allowed(&mut self, peer: VerifyingKey, allowed: bool) {
        if allowed {
            self.denied.remove(&peer);
            if !self.members {
                self.allowed.insert(peer);
            }
        } else {
            self.allowed.remove(&peer);
            self.denied.insert(peer);
        }
    }
}
impl Default for ServiceRule {
    fn default() -> Self {
        Self {
            members: false,
            guests: false,
            allowed: BTreeSet::new(),
            denied: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ServiceAction {
    Declare {
        provider: VerifyingKey,
        service: Service,
        previous: Option<Hash>,
        capable: bool,
        enabled: bool,
    },
    SetRule {
        provider: VerifyingKey,
        service: Service,
        previous: Option<Hash>,
        rule: ServiceRule,
    },
    InviteGuest {
        provider: VerifyingKey,
        service: Service,
        token_hash: Hash,
        created: u64,
        expires: u64,
    },
    BindGuest {
        invitation: Hash,
        guest: VerifyingKey,
    },
    EndGuest {
        invitation: Hash,
    },
    SetVirtualNetworkPool {
        ipv4: Ipv4Cidr,
        ipv6_ula: Ipv6Cidr,
    },
    ClaimVirtualIpConflict {
        peer: VerifyingKey,
        salt: u32,
    },
    SetVirtualIpRule {
        provider: VerifyingKey,
        peer: VerifyingKey,
        selector: VirtualIpSelector,
        effect: Option<VnRuleEffect>,
    },
    AdvertiseSubnetOffer {
        provider: VerifyingKey,
        prefix: Ipv4Cidr,
        #[serde(default, alias = "route_id")]
        site_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_for_route_id: Option<String>,
        priority: u16,
        label: Option<String>,
    },
    WithdrawSubnetOffer {
        provider: VerifyingKey,
        offer_id: Hash,
    },
    ApproveSubnetOffer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_for_route_id: Option<String>,
        offer_id: Hash,
        route_id: String,
        site_id: u32,
        priority: u16,
    },
    RevocationReceipt {
        provider: VerifyingKey,
        revocation: Hash,
    },
    RevokeSubnetOffer {
        offer_id: Hash,
    },
    SetSubnetRule {
        provider: VerifyingKey,
        route_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        site_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_prefix: Option<Ipv4Cidr>,
        peer: VerifyingKey,
        sub_prefix: Option<Ipv4Cidr>,
        selector: VirtualIpSelector,
        effect: Option<VnRuleEffect>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Extension {
    version: u8,
    anchor: NetworkAnchor,
    nonce: [u8; 16],
    management: Vec<Hash>,
    command: ServiceAction,
    /// Canonical observed frontier for a service register. The field names
    /// on the wire are shared with virtual network records.
    #[serde(
        default,
        rename = "vn_dependencies",
        deserialize_with = "present_dependencies",
        skip_serializing_if = "Vec::is_empty"
    )]
    dependencies: Vec<Hash>,
    #[serde(
        default,
        rename = "vn_dependency_chunks",
        deserialize_with = "present_chunks",
        skip_serializing_if = "Option::is_none"
    )]
    dependency_chunks: Option<Vec<Vec<Hash>>>,
}

fn present_dependencies<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Hash>, D::Error> {
    let ids = Vec::<Hash>::deserialize(d)?;
    if ids.is_empty() {
        return Err(serde::de::Error::custom("omit empty dependencies"));
    }
    Ok(ids)
}

fn present_chunks<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<Vec<Hash>>>, D::Error> {
    Vec::<Vec<Hash>>::deserialize(d).map(Some)
}

type DecodedRecord<'a> = (&'a [u8], Header<Extension>);
type VirtualRecords<'a> = BTreeMap<Hash, DecodedRecord<'a>>;

#[derive(Clone)]
struct SignedRecord {
    bytes: Vec<u8>,
    header: Header<Extension>,
}

type RuleKey = (VerifyingKey, Service);
type RuleRecords = BTreeMap<Hash, Arc<SignedRecord>>;

impl SignedRecord {
    fn rule_key(&self) -> RuleKey {
        let ServiceAction::SetRule {
            provider, service, ..
        } = self.header.extensions.command
        else {
            unreachable!("only rule records enter a rule history")
        };
        (provider, service)
    }
}

/// A register replaces only the heads actually observed by its author.
/// Records stay indexed by their real signed IDs, never by a revision token.
#[derive(Clone, Default)]
struct RuleHistory {
    reduced: Arc<ServiceRule>,
    records: RuleRecords,
    heads: BTreeSet<Hash>,
}

impl RuleHistory {
    fn closing_cost(&self) -> (usize, usize) {
        let r = &self.reduced;
        let grants =
            usize::from(r.guests) + usize::from(r.members) + r.allowed.difference(&r.denied).count();
        if grants == 0 {
            (0, 0)
        } else {
            (grants, MAX_RECORD_BYTES * grants + 40 * self.heads.len())
        }
    }

    fn token(heads: &[Hash]) -> Option<Hash> {
        match heads {
            [] => None,
            [id] => Some(*id),
            _ => {
                let mut bytes = b"miocube/service-rule/frontier/1\0".to_vec();
                for id in heads {
                    bytes.extend_from_slice(id.as_bytes());
                }
                Some(Hash::digest(bytes))
            }
        }
    }

    fn observed(history: Option<&Self>, previous: Option<Hash>) -> Result<Vec<Hash>, PolicyError> {
        let heads = history
            .into_iter()
            .flat_map(|h| h.heads.iter().copied())
            .collect::<Vec<_>>();
        if Self::token(&heads) != previous {
            return Err(PolicyError::StaleRevision);
        }
        Ok(heads)
    }

    fn revision(&self) -> Option<Hash> {
        Self::token(&self.heads.iter().copied().collect::<Vec<_>>())
    }

    fn effective(&self) -> ServiceRule {
        let mut heads = self.heads.iter().map(|id| {
            let ServiceAction::SetRule { rule, .. } = &self.records[id].header.extensions.command
            else {
                unreachable!("only rule records enter a rule history")
            };
            rule
        });
        let Some(first) = heads.next() else {
            return ServiceRule::default();
        };
        let mut result = first.clone();
        for head in heads {
            result.members &= head.members;
            result.guests &= head.guests;
            result.allowed.retain(|peer| head.allowed.contains(peer));
            result.denied.extend(head.denied.iter().copied());
        }
        if self.heads.len() > 1 {
            result.allowed.retain(|peer| !result.denied.contains(peer));
        }
        result
    }

    fn validate(
        &self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        header: &Header<Extension>,
    ) -> Result<(), PolicyError> {
        ServiceLedger::validate_header(anchor, header)?;
        let e = &header.extensions;
        let ServiceAction::SetRule {
            provider,
            previous,
            rule,
            ..
        } = &e.command
        else {
            return Err(PolicyError::Rejected);
        };
        let parents: Vec<_> = e.parents().collect();
        if *previous != Self::token(&parents) || rule.allowed.len() + rule.denied.len() > 256 {
            return Err(PolicyError::Rejected);
        }
        let nodes = auth
            .nodes_at(&e.management)
            .map_err(|_| PolicyError::History)?;
        if !nodes.iter().any(|(node, _)| node == provider)
            || (header.verifying_key != *provider
                && !nodes.contains(&(header.verifying_key, Access::manage())))
        {
            return Err(PolicyError::Rejected);
        }
        for parent in &parents {
            let record = self.records.get(parent).ok_or(PolicyError::History)?;
            if !auth.covers(&e.management, &record.header.extensions.management) {
                return Err(PolicyError::Rejected);
            }
        }
        // The signed set must be a frontier, not an ancestor and its descendant.
        if parents.len() > 1 {
            let mut seen = BTreeSet::new();
            let mut stack = parents.clone();
            while let Some(id) = stack.pop() {
                if seen.insert(id) {
                    for parent in self.records[&id].header.extensions.parents() {
                        if parents.binary_search(&parent).is_ok() {
                            return Err(PolicyError::Rejected);
                        }
                        stack.push(parent);
                    }
                }
            }
        }
        Ok(())
    }

    fn reduce(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        incoming: RuleRecords,
        replay: bool,
        retries: &BTreeSet<Hash>,
        pending: &mut RuleRecords,
        error: &mut Option<PolicyError>,
    ) {
        let graph: BTreeMap<_, BTreeSet<_>> = incoming
            .iter()
            .filter(|(id, _)| !self.records.contains_key(*id))
            .map(|(&id, record)| (id, record.header.extensions.parents().collect()))
            .collect();
        let order = topological_order(&graph);
        if order.len() != graph.len() {
            error.get_or_insert(PolicyError::History);
        }
        let mut qualified = BTreeSet::new();
        let mut verified = Vec::new();
        for id in order {
            let record = &incoming[&id];
            let header = &record.header;
            match self.validate(anchor, auth, header) {
                Ok(()) => {
                    self.records.insert(id, record.clone());
                    verified.push(id);
                    if replay || ServiceLedger::current_rule_authority(auth, header) {
                        qualified.insert(id);
                    }
                }
                Err(reason) => {
                    if !replay
                        && matches!(reason, PolicyError::History)
                        && ServiceLedger::current_rule_authority(auth, header)
                        && pending.len() < MAX_PENDING_RULES
                    {
                        pending.insert(id, record.clone());
                    }
                    if !retries.contains(&id) {
                        error.get_or_insert(reason);
                    }
                }
            }
        }
        // Historical authority alone can justify a dependency, never a new
        // head. An authorized sibling cannot carry a demoted author's edit.
        for &id in verified.iter().rev() {
            if qualified.contains(&id) {
                qualified.extend(graph[&id].iter().copied());
            } else {
                self.records.remove(&id);
                error.get_or_insert(PolicyError::Rejected);
            }
        }
        for id in verified {
            if qualified.contains(&id) {
                for parent in &graph[&id] {
                    self.heads.remove(parent);
                }
                self.heads.insert(id);
            }
        }
        self.reduced = Arc::new(self.effective());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleTarget {
    Peer(VerifyingKey),
    Members,
    Guests,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuleStatus {
    pub provider: VerifyingKey,
    pub service: Service,
    pub revision: Option<Hash>,
    pub rule: ServiceRule,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceDeclaration {
    pub provider: VerifyingKey,
    pub service: Service,
    pub revision: Hash,
    pub capable: bool,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuestStatus {
    pub invitation: Hash,
    pub issuer: VerifyingKey,
    pub provider: VerifyingKey,
    pub service: Service,
    pub created: u64,
    pub expires: u64,
    pub guest: Option<VerifyingKey>,
    pub ended: bool,
}

/// A management row is not a local guest session. A bound grant may be
/// ineffective under the current ACL without having expired or ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InvitationPhase {
    Pending,
    Active,
    Inactive,
    Ended,
    Expired,
}

#[derive(Serialize)]
pub struct GuestInventoryRow<'a> {
    #[serde(flatten)]
    pub grant: &'a GuestStatus,
    pub phase: InvitationPhase,
    pub can_revoke: bool,
}

/// Only a local, signed exit can be retried. Delivery acknowledgements
/// belong to this exact decision and each distinct target, not to the grant.
pub struct GuestExit {
    record: Vec<u8>,
    receipt: GuestDepartureReceipt,
}

impl GuestExit {
    pub fn record(&self) -> &[u8] {
        &self.record
    }

    pub fn receipt(&self) -> &GuestDepartureReceipt {
        &self.receipt
    }

    /// Call only after a positive save acknowledgement on the authenticated
    /// peer's exchange. A lost response leaves that target unconfirmed.
    pub fn acknowledge(&mut self, peer: NodeId) -> Result<(), PolicyError> {
        let target = self
            .receipt
            .delivery
            .iter_mut()
            .find(|entry| entry.node == peer)
            .ok_or(PolicyError::Rejected)?;
        target.saved = true;
        Ok(())
    }
}

/// Effective state of the local guest for this invitation, including its scope.
pub struct LocalGuestStatus {
    pub phase: GuestPhase,
    pub scope: GuestStatus,
}

impl LocalGuestStatus {
    pub fn to_json(&self) -> serde_json::Value {
        let stage = match self.phase {
            GuestPhase::Pending => "GuestPending",
            GuestPhase::Active => "GuestActive",
            GuestPhase::Ended => "GuestEnded",
            GuestPhase::Expired => "GuestExpired",
        };
        serde_json::json!({"stage":stage,"role":"guest","scope":self.scope})
    }
}

#[derive(Clone)]
struct Guest {
    status: GuestStatus,
    token_hash: Hash,
    authority: Hash,
    binding: Option<Hash>,
    ended_by: Option<Hash>,
    revision: Hash,
}

impl Guest {
    fn issued_or_provided_by(&self, node: VerifyingKey) -> bool {
        self.status.issuer == node || self.status.provider == node
    }

    fn end_predecessor(&self) -> Hash {
        self.binding.unwrap_or(self.status.invitation)
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum PolicyStream {
    Declaration(VerifyingKey, Service),
    Guest(Hash),
}

// A write replaces only versions it has actually observed. In particular,
// identical management heads do not order independently signed ACL edits.
#[derive(Clone)]
struct CausalRegister<T> {
    frontier: BTreeMap<Hash, T>,
}

impl<T> Default for CausalRegister<T> {
    fn default() -> Self {
        Self {
            frontier: BTreeMap::new(),
        }
    }
}

impl<T> CausalRegister<T> {
    fn write(&mut self, id: Hash, observed: &BTreeSet<Hash>, value: T) {
        if observed.len() < self.frontier.len() {
            for id in observed {
                self.frontier.remove(id);
            }
        } else {
            self.frontier
                .retain(|version, _| !observed.contains(version));
        }
        self.frontier.insert(id, value);
    }
}

type VirtualRuleKey = (VerifyingKey, VerifyingKey, VirtualIpSelector);
type SubnetRuleKey = (
    VerifyingKey,
    String,
    u32,
    Ipv4Cidr,
    VerifyingKey,
    Option<Ipv4Cidr>,
    VirtualIpSelector,
);

fn approved_route(offer: &SubnetOfferRecord) -> Option<((VerifyingKey, &str), (u32, Ipv4Cidr))> {
    let approval = offer.approval.as_ref()?;
    (!offer.withdrawn && !offer.conflicted).then_some((
        (offer.provider, &approval.route_id),
        (approval.site_id, offer.prefix),
    ))
}

#[derive(Clone)]
struct SubnetOffer {
    record: SubnetOfferRecord,
    withdrawals: BTreeSet<Hash>,
    approvals: CausalRegister<Option<SubnetApproval>>,
    // Needed to validate an approval against the approvals at its own signed
    // causal view, including versions later replaced in the local projection.
    approval_history: BTreeMap<Hash, Option<SubnetApproval>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct ApprovalHeads {
    withdrawn: bool,
    versions: BTreeSet<Hash>,
}
type ApprovalView = BTreeMap<Hash, ApprovalHeads>;

#[derive(Clone, Default)]
struct VirtualNetworkState {
    pool: CausalRegister<VirtualNetworkPool>,
    claims: BTreeMap<VerifyingKey, CausalRegister<ConflictClaim>>,
    virtual_rules: BTreeMap<VirtualRuleKey, CausalRegister<Option<VnRuleEffect>>>,
    subnet_rules: BTreeMap<SubnetRuleKey, CausalRegister<Option<VnRuleEffect>>>,
    offers: BTreeMap<Hash, SubnetOffer>,
    parents: BTreeMap<Hash, Vec<Hash>>,
    qualified_roots: BTreeSet<Hash>,
    awaiting_cutoff: bool,
    revocation_owners: BTreeMap<Hash, VerifyingKey>,
    approval_views: BTreeMap<Hash, Arc<ApprovalView>>,
    members: Option<BTreeSet<VerifyingKey>>,
}

#[derive(Clone, Copy)]
enum VirtualAuthority {
    Genesis,
    Provider(VerifyingKey),
    Administrator,
    MemberOrAdministrator(VerifyingKey),
}

impl ServiceAction {
    fn validate_guest_scope(&self) -> Result<(), PolicyError> {
        match self {
            Self::InviteGuest { service, .. } if !service.guest_supported() => {
                Err(PolicyError::Rejected)
            }
            // Preserve legacy signed desktop rules, including their inert guest bit.
            Self::SetRule {
                service: Service::Notifications,
                rule,
                ..
            } if rule.guests => Err(PolicyError::Rejected),
            _ => Ok(()),
        }
    }

    fn virtual_authority(&self) -> Option<(VirtualAuthority, Option<VerifyingKey>)> {
        use VirtualAuthority::*;
        let authority = match self {
            Self::SetVirtualNetworkPool { .. } => (Genesis, None),
            Self::ClaimVirtualIpConflict { peer, .. } => (MemberOrAdministrator(*peer), None),
            Self::SetVirtualIpRule { provider, peer, .. }
            | Self::SetSubnetRule { provider, peer, .. } => {
                (MemberOrAdministrator(*provider), Some(*peer))
            }
            Self::AdvertiseSubnetOffer { provider, .. }
            | Self::RevocationReceipt { provider, .. } => (Provider(*provider), None),
            Self::WithdrawSubnetOffer { provider, .. } => (MemberOrAdministrator(*provider), None),
            Self::ApproveSubnetOffer { .. } | Self::RevokeSubnetOffer { .. } => {
                (Administrator, None)
            }
            _ => return None,
        };
        Some(authority)
    }

    fn is_virtual_network(&self) -> bool {
        self.virtual_authority().is_some()
    }

    fn can_carry_virtual_history(&self, ancestor: &Self, ancestor_id: Hash) -> bool {
        if let Some(offer_id) = self.virtual_offer_target() {
            return ancestor.virtual_offer_target() == Some(offer_id)
                || (ancestor_id == offer_id
                    && matches!(ancestor, Self::AdvertiseSubnetOffer { .. }));
        }
        match (self, ancestor) {
            (Self::SetVirtualNetworkPool { .. }, Self::SetVirtualNetworkPool { .. }) => true,
            (
                Self::ClaimVirtualIpConflict { peer, .. },
                Self::ClaimVirtualIpConflict { peer: former, .. },
            ) => peer == former,
            (
                Self::SetVirtualIpRule {
                    provider,
                    peer,
                    selector,
                    ..
                },
                Self::SetVirtualIpRule {
                    provider: former_provider,
                    peer: former_peer,
                    selector: former_selector,
                    ..
                },
            ) => (provider, peer, selector) == (former_provider, former_peer, former_selector),
            (
                Self::SetSubnetRule {
                    provider,
                    route_id,
                    site_id,
                    approved_prefix,
                    peer,
                    sub_prefix,
                    selector,
                    ..
                },
                Self::SetSubnetRule {
                    provider: former_provider,
                    route_id: former_route,
                    site_id: former_site,
                    approved_prefix: former_approved,
                    peer: former_peer,
                    sub_prefix: former_prefix,
                    selector: former_selector,
                    ..
                },
            ) => {
                (
                    provider,
                    route_id,
                    site_id,
                    approved_prefix,
                    peer,
                    sub_prefix,
                    selector,
                ) == (
                    former_provider,
                    former_route,
                    former_site,
                    former_approved,
                    former_peer,
                    former_prefix,
                    former_selector,
                )
            }
            _ => false,
        }
    }

    fn virtual_offer_target(&self) -> Option<Hash> {
        match self {
            Self::WithdrawSubnetOffer { offer_id, .. }
            | Self::ApproveSubnetOffer { offer_id, .. }
            | Self::RevokeSubnetOffer { offer_id } => Some(*offer_id),
            _ => None,
        }
    }

    fn reserve_candidate(&self) -> bool {
        matches!(
            self,
            Self::SetVirtualNetworkPool { .. }
                | Self::RevokeSubnetOffer { .. }
                | Self::WithdrawSubnetOffer { .. }
                | Self::RevocationReceipt { .. }
                | Self::SetVirtualIpRule {
                    effect: None | Some(VnRuleEffect::Deny),
                    ..
                }
                | Self::SetSubnetRule {
                    effect: None | Some(VnRuleEffect::Deny),
                    ..
                }
        )
    }
}

impl Extension {
    fn check_frontier(&self) -> Result<(), PolicyError> {
        let canonical = match &self.dependency_chunks {
            None => {
                self.dependencies.len() <= 512 && self.dependencies.windows(2).all(|p| p[0] < p[1])
            }
            Some(chunks) => {
                let total: usize = chunks.iter().map(Vec::len).sum();
                self.dependencies.is_empty()
                    && (513..=MAX_RECORDS).contains(&total)
                    && chunks.iter().enumerate().all(|(i, chunk)| {
                        chunk.len()
                            == if i + 1 == chunks.len() {
                                (total - 1) % 256 + 1
                            } else {
                                256
                            }
                    })
                    && chunks
                        .iter()
                        .flatten()
                        .zip(chunks.iter().flatten().skip(1))
                        .all(|(a, b)| a < b)
            }
        };
        let target = self.implicit_parent();
        if target.is_some_and(|id| {
            self.dependencies.contains(&id)
                || self
                    .dependency_chunks
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|digest| *digest == id)
        }) {
            return Err(PolicyError::Rejected);
        }
        (canonical && self.parents().count() <= MAX_RECORDS)
            .then_some(())
            .ok_or(PolicyError::Rejected)
    }

    fn implicit_parent(&self) -> Option<Hash> {
        match self.command {
            ServiceAction::RevocationReceipt { revocation, .. } => Some(revocation),
            _ => self.command.virtual_offer_target(),
        }
    }

    fn parents(&self) -> impl Iterator<Item = Hash> + '_ {
        self.implicit_parent()
            .into_iter()
            .chain(self.dependencies.iter().copied())
            .chain(self.dependency_chunks.iter().flatten().flatten().copied())
    }
}

fn unpack_records(entry: &[u8]) -> Result<Vec<&[u8]>, PolicyError> {
    let Some(mut block) = entry.strip_prefix(WITNESS_BLOCK) else {
        return (entry.len() <= MAX_SIGNED_RECORD_BYTES)
            .then(|| vec![entry])
            .ok_or(PolicyError::History);
    };
    if entry.len() > MAX_RECORD_BYTES {
        return Err(PolicyError::History);
    }
    let mut records = Vec::new();
    while let Some((size, rest)) = block.split_at_checked(2) {
        let len = usize::from(u16::from_be_bytes([size[0], size[1]]));
        let (record, rest) = rest.split_at_checked(len).ok_or(PolicyError::History)?;
        if record.is_empty() || record.starts_with(WITNESS_BLOCK) {
            return Err(PolicyError::History);
        }
        records.push(record);
        block = rest;
    }
    if !block.is_empty() || records.is_empty() {
        return Err(PolicyError::History);
    }
    Ok(records)
}

#[cfg(test)]
fn flush_witnesses(output: &mut Vec<Vec<u8>>, block: &mut Vec<u8>) {
    if !block.is_empty() {
        output.push(std::mem::take(block));
    }
}

#[cfg(test)]
fn pack_witness(output: &mut Vec<Vec<u8>>, block: &mut Vec<u8>, record: &[u8]) {
    if block.len() + 2 + record.len() > MAX_RECORD_BYTES {
        flush_witnesses(output, block);
    }
    if WITNESS_BLOCK.len() + 2 + record.len() > MAX_RECORD_BYTES {
        output.push(record.to_vec());
        return;
    }
    if block.is_empty() {
        block.extend_from_slice(WITNESS_BLOCK);
    }
    block.extend_from_slice(&(record.len() as u16).to_be_bytes());
    block.extend_from_slice(record);
}

// Missing parents are checked by the verifier. For known parents, a stable
// Kahn traversal emits the same order no matter how the batch was delivered.
fn topological_order<K: Copy + Ord>(graph: &BTreeMap<K, BTreeSet<K>>) -> Vec<K> {
    let mut children = BTreeMap::<_, Vec<_>>::new();
    let mut waiting = BTreeMap::new();
    let mut ready = BTreeSet::new();
    for (&id, parents) in graph {
        let mut count = 0;
        for &parent in parents.iter().filter(|parent| graph.contains_key(*parent)) {
            children.entry(parent).or_default().push(id);
            count += 1;
        }
        if count == 0 {
            ready.insert(id);
        } else {
            waiting.insert(id, count);
        }
    }
    let mut order = Vec::with_capacity(graph.len());
    while let Some(id) = ready.pop_first() {
        order.push(id);
        for child in children.remove(&id).into_iter().flatten() {
            let count = waiting.get_mut(&child).expect("known dependent");
            *count -= 1;
            if *count == 0 {
                ready.insert(child);
            }
        }
    }
    order
}

fn order_legacy_records(records: &[DecodedRecord<'_>]) -> Vec<usize> {
    let index: BTreeMap<_, _> = records
        .iter()
        .enumerate()
        .map(|(index, (_, header))| (header.hash(), index))
        .collect();
    let mut bindings = BTreeMap::<_, Vec<_>>::new();
    for (index, (_, header)) in records.iter().enumerate() {
        if let ServiceAction::BindGuest { invitation, .. } = &header.extensions.command {
            bindings.entry(*invitation).or_default().push(index);
        }
    }
    let graph = records
        .iter()
        .enumerate()
        .map(|(position, (_, header))| {
            use ServiceAction::*;
            let predecessor = match &header.extensions.command {
                Declare { previous, .. } => *previous,
                BindGuest { invitation, .. } | EndGuest { invitation } => Some(*invitation),
                _ => None,
            };
            let mut parents: BTreeSet<_> = predecessor
                .and_then(|id| index.get(&id).copied())
                .into_iter()
                .collect();
            if let EndGuest { invitation } = &header.extensions.command {
                parents.extend(bindings.get(invitation).into_iter().flatten().copied());
            }
            (position, parents)
        })
        .collect();
    topological_order(&graph)
}

pub fn validate_subnet_route_label(label: &str) -> bool {
    label.chars().count() <= 64 && !label.chars().any(char::is_control)
}
pub fn validate_subnet_offer_prefix(prefix: Ipv4Cidr) -> bool {
    prefix.is_unicast_route()
}

/// Validate local offer input before mapping separately checked authority errors.
pub fn validate_subnet_offer_fields(
    prefix: Ipv4Cidr,
    site_label: Option<&str>,
    backup_for_route_id: Option<&str>,
    label: Option<&str>,
) -> bool {
    validate_subnet_offer_prefix(prefix)
        && !(site_label.is_some() && backup_for_route_id.is_some())
        && site_label
            .into_iter()
            .chain(backup_for_route_id)
            .all(valid_route_id)
        && label.is_none_or(validate_subnet_route_label)
}

pub fn valid_route_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

fn effective_approval<'a>(
    revisions: impl IntoIterator<Item = &'a Option<SubnetApproval>>,
) -> Option<&'a SubnetApproval> {
    let mut resolved: Option<&SubnetApproval> = None;
    for revision in revisions {
        // A concurrent revoke, or concurrent approvals assigning different
        // identities to one offer, leave it unusable until reconciled.
        let candidate = revision.as_ref()?;
        if let Some(previous) = resolved {
            if (previous.route_id.as_str(), previous.site_id)
                != (candidate.route_id.as_str(), candidate.site_id)
            {
                return None;
            }
        } else {
            // The input is ordered by record ID for deterministic priority.
            resolved = Some(candidate);
        }
    }
    resolved
}

impl VirtualNetworkState {
    fn revocation_owner(&self, command: &ServiceAction) -> Option<VerifyingKey> {
        use ServiceAction::*;
        match command {
            SetVirtualIpRule {
                provider,
                effect: Some(VnRuleEffect::Deny),
                ..
            }
            | SetSubnetRule {
                provider,
                site_id: Some(_),
                effect: Some(VnRuleEffect::Deny),
                ..
            } => Some(*provider),
            RevokeSubnetOffer { offer_id } => {
                self.offers.get(offer_id).map(|offer| offer.record.provider)
            }
            _ => None,
        }
    }

    fn dependencies_for(&self, command: &ServiceAction) -> Vec<Hash> {
        let own_versions: Vec<Hash> = match command {
            ServiceAction::SetVirtualNetworkPool { .. } => {
                self.pool.frontier.keys().copied().collect()
            }
            ServiceAction::ClaimVirtualIpConflict { peer, .. } => self
                .claims
                .get(peer)
                .into_iter()
                .flat_map(|register| register.frontier.keys().copied())
                .collect(),
            ServiceAction::SetVirtualIpRule {
                provider,
                peer,
                selector,
                ..
            } => self
                .virtual_rules
                .get(&(*provider, *peer, *selector))
                .into_iter()
                .flat_map(|register| register.frontier.keys().copied())
                .collect(),
            ServiceAction::SetSubnetRule {
                provider,
                route_id,
                site_id: Some(site),
                approved_prefix: Some(prefix),
                peer,
                sub_prefix,
                selector,
                ..
            } => {
                let key = (
                    *provider,
                    route_id.clone(),
                    *site,
                    *prefix,
                    *peer,
                    *sub_prefix,
                    *selector,
                );
                let mut deps: Vec<Hash> = self
                    .subnet_rules
                    .get(&key)
                    .into_iter()
                    .flat_map(|reg| reg.frontier.keys().copied())
                    .collect();
                for offer in self.offers.values().filter(|o| {
                    o.record.provider == *provider
                        && o.record.prefix == *prefix
                        && o.withdrawals.is_empty()
                }) {
                    if effective_approval(offer.approvals.frontier.values())
                        .is_some_and(|a| a.route_id == *route_id && a.site_id == *site)
                    {
                        deps.extend(offer.approvals.frontier.keys().copied());
                    }
                }
                deps
            }
            _ => Vec::new(),
        };
        let mut dependencies: BTreeSet<_> = own_versions.into_iter().collect();
        if let Some(offer) = command
            .virtual_offer_target()
            .and_then(|id| self.offers.get(&id))
        {
            dependencies.extend(offer.approvals.frontier.keys().copied());
            dependencies.extend(offer.withdrawals.iter().copied());
        }
        if let ServiceAction::ApproveSubnetOffer {
            route_id, site_id, ..
        } = command
        {
            // Bind the new approval to any matching logical route the signer
            // already sees, not to unrelated advertisements.
            for offer in self.offers.values() {
                if offer.approval_history.values().any(|revision| {
                    revision.as_ref().is_some_and(|approval| {
                        approval.route_id == *route_id || approval.site_id == *site_id
                    })
                }) {
                    dependencies.extend(offer.approvals.frontier.keys().copied());
                    dependencies.extend(offer.withdrawals.iter().copied());
                }
            }
        }
        dependencies.into_iter().collect()
    }

    fn ancestors(&self, parents: impl IntoIterator<Item = Hash>) -> BTreeSet<Hash> {
        let mut pending = parents.into_iter().collect::<Vec<_>>();
        let mut observed = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if observed.insert(id)
                && let Some(parents) = self.parents.get(&id)
            {
                pending.extend(parents.iter().copied());
            }
        }
        observed
    }

    fn superseded<T>(
        &self,
        register: Option<&CausalRegister<T>>,
        parents: &[Hash],
    ) -> BTreeSet<Hash> {
        let Some(register) = register else {
            return BTreeSet::new();
        };
        // Most writes refer directly to the whole current frontier. Avoid
        // walking the entire retained history for every write in a long chain.
        if register.frontier.keys().all(|id| parents.contains(id)) {
            register.frontier.keys().copied().collect()
        } else {
            self.ancestors(parents.iter().copied())
        }
    }

    fn approval_view(&self, parents: &[Hash]) -> Arc<ApprovalView> {
        let mut views = parents
            .iter()
            .filter_map(|p| self.approval_views.get(p))
            .filter(|v| !v.is_empty());
        let Some(first) = views.next() else {
            return Arc::default();
        };
        let mut result = first.clone();
        for other in views {
            if Arc::ptr_eq(&result, other) {
                continue;
            }
            for (&offer, heads) in other.iter() {
                if result.get(&offer) == Some(heads) {
                    continue;
                }
                let merged = Arc::make_mut(&mut result).entry(offer).or_default();
                merged.withdrawn |= heads.withdrawn;
                if !heads.versions.is_subset(&merged.versions) {
                    merged.versions.extend(&heads.versions);
                    if merged.versions.len() > 1 {
                        let older = self.ancestors(
                            merged
                                .versions
                                .iter()
                                .flat_map(|id| self.parents[id].iter().copied()),
                        );
                        merged.versions.retain(|id| !older.contains(id));
                    }
                }
            }
        }
        result
    }

    fn rule_effect(&self, register: &CausalRegister<Option<VnRuleEffect>>) -> Option<VnRuleEffect> {
        let effect = register.frontier.values().copied().flatten().max()?;
        (!self.awaiting_cutoff || effect == VnRuleEffect::Deny).then_some(effect)
    }

    fn member(&self, peer: VerifyingKey) -> bool {
        self.members
            .as_ref()
            .is_some_and(|members| members.contains(&peer))
    }
}

#[derive(Clone, PartialEq)]
struct LegacyRecord {
    bytes: Arc<[u8]>,
    declaration: Option<Hash>,
}

impl LegacyRecord {
    fn new(bytes: &[u8], header: &Header<Extension>) -> Self {
        Self {
            bytes: Arc::from(bytes),
            declaration: matches!(header.extensions.command, ServiceAction::Declare { .. })
                .then(|| header.hash()),
        }
    }
}

// Use the same packing decisions for capacity trials and publication. Trials
// advance lengths only; no signed witness bytes are copied into scratch blocks.
#[derive(Default)]
struct Packing {
    output: Option<Vec<Vec<u8>>>,
    block: Vec<u8>,
    pending: usize,
    slots: usize,
    bytes: usize,
}

impl Packing {
    fn new(materialize: bool) -> Self {
        Self {
            output: materialize.then(Vec::new),
            ..Default::default()
        }
    }

    fn plain(&mut self, record: &[u8]) {
        self.slots += 1;
        self.bytes += record.len();
        if let Some(output) = &mut self.output {
            output.push(record.to_vec());
        }
    }

    fn flush(&mut self) {
        if self.pending != 0 {
            self.slots += 1;
            self.bytes += std::mem::take(&mut self.pending);
            if let Some(output) = &mut self.output {
                output.push(std::mem::take(&mut self.block));
            }
        }
    }

    fn witness(&mut self, record: &[u8]) {
        if self.pending + 2 + record.len() > MAX_RECORD_BYTES {
            self.flush();
        }
        if WITNESS_BLOCK.len() + 2 + record.len() > MAX_RECORD_BYTES {
            self.plain(record);
            return;
        }
        if self.pending == 0 {
            self.pending = WITNESS_BLOCK.len();
            if self.output.is_some() {
                self.block.extend_from_slice(WITNESS_BLOCK);
            }
        }
        self.pending += 2 + record.len();
        if self.output.is_some() {
            self.block
                .extend_from_slice(&(record.len() as u16).to_be_bytes());
            self.block.extend_from_slice(record);
        }
    }
}

#[derive(Clone, Default)]
pub struct ServiceLedger {
    records: Arc<Vec<Vec<u8>>>,
    packed_cost: (usize, usize),
    legacy_records: Vec<LegacyRecord>,
    ids: BTreeSet<Hash>,
    management: BTreeMap<Hash, Vec<Hash>>,
    rules: BTreeMap<RuleKey, RuleHistory>,
    pending_rules: RuleRecords,
    declarations: BTreeMap<(VerifyingKey, Service), ServiceDeclaration>,
    guests: BTreeMap<Hash, Guest>,
    anchor: Option<NetworkAnchor>,
    virtual_network: VirtualNetworkState,
    virtual_history: BTreeMap<Hash, Arc<SignedRecord>>,
    pending_virtual: BTreeMap<Hash, Arc<SignedRecord>>,
    previously_approved_offers: BTreeSet<Hash>,
}

#[derive(Clone)]
pub struct ServiceAccess {
    pub local: VerifyingKey,
    pub auth: ManagementAuth,
    pub ledger: ServiceLedger,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ServiceDeniedReason {
    #[error("local service is disabled")]
    Disabled,
    #[error("device is not authorized for this service")]
    PeerNotAuthorized,
}

impl ServiceAccess {
    /// Recheck signed policy for an existing subscription. This alone
    /// cannot authorize a new subscription or a queued OS invocation.
    pub fn notification_permitted(&self, scope: crate::notifications::NotificationScope) -> bool {
        use crate::notifications::Direction;
        let service = Service::Notifications;
        let Ok(peer) = VerifyingKey::from_bytes(scope.peer.as_bytes()) else {
            return false;
        };
        let (provider, recipient) = match scope.direction {
            Direction::Provide => (self.local, peer),
            Direction::Receive => (peer, self.local),
        };
        self.ledger.anchor == Some(self.auth.anchor())
            && peer != self.local
            && self.member(provider)
            && self.member(recipient)
            && self
                .current_declaration(provider, service)
                .is_some_and(|d| d.capable && d.enabled)
            && self
                .ledger
                .rule(provider, service)
                .rule
                .allows_member(recipient)
    }

    /// The bridge must be ready and supply this user's actual preference
    /// for the peer and direction. The service switch is not consent.
    pub fn notification_access(
        &self,
        scope: crate::notifications::NotificationScope,
        preferences: Option<&miocube_types::notifications::NotificationPreferencesDto>,
    ) -> Option<crate::notifications::NotificationAccess> {
        let preferences = preferences?;
        if !crate::notifications::valid_preferences(preferences)
            || !self.notification_permitted(scope)
        {
            return None;
        }
        Some(crate::notifications::NotificationAccess {
            network: self.ledger.anchor?.into(),
            local: miocube_types::NodeId::from_bytes(*self.local.as_bytes()),
            scope,
            preferences: preferences.clone(),
        })
    }

    /// A member pair or a current guest grant can contact the service in either
    /// direction. Opening a local target still requires the provider's ACL.
    pub fn can_contact_service(&self, service: Service, peer: VerifyingKey) -> bool {
        if self.member(self.local) && self.member(peer) {
            return true;
        }
        let current = now();
        self.ledger
            .guest_access(self.local, service, peer, &self.auth, current)
            || self
                .ledger
                .guest_access(peer, service, self.local, &self.auth, current)
    }

    /// One signed provider rule, including a guest's exact invited service.
    pub fn permits_service(&self, service: Service, peer: VerifyingKey) -> bool {
        if self.member(self.local) {
            self.ledger
                .allows(self.local, service, peer, &self.auth, now())
        } else {
            self.ledger
                .guest_access(peer, service, self.local, &self.auth, now())
        }
    }
    /// Check the provider's runtime switch separately from its signed ACL.
    pub fn check_service_access(
        &self,
        service: Service,
        peer: VerifyingKey,
        enabled: bool,
    ) -> Result<(), ServiceDeniedReason> {
        if !enabled {
            return Err(ServiceDeniedReason::Disabled);
        }
        if !self.permits_service(service, peer) {
            return Err(ServiceDeniedReason::PeerNotAuthorized);
        }
        Ok(())
    }
    pub fn declaration_change(
        &self,
        service: Service,
        capable: bool,
        enabled: bool,
    ) -> Option<ServiceAction> {
        if !self.member(self.local) {
            return None;
        }
        let previous = self.ledger.declaration(self.local, service);
        if previous.as_ref().is_some_and(|declaration| {
            declaration.capable == capable && declaration.enabled == enabled
        }) {
            return None;
        }
        Some(ServiceAction::Declare {
            provider: self.local,
            service,
            previous: previous.map(|declaration| declaration.revision),
            capable,
            enabled,
        })
    }
    pub fn refresh_declaration(
        &self,
        service: Service,
        capable: bool,
        enabled: bool,
    ) -> Option<ServiceAction> {
        let previous = self.ledger.declaration(self.local, service)?;
        (self.member(self.local) && !self.declaration_is_current(&previous)).then_some(
            ServiceAction::Declare {
                provider: self.local,
                service,
                previous: Some(previous.revision),
                capable,
                enabled,
            },
        )
    }
    pub fn has_stale_local_declarations(&self) -> bool {
        self.member(self.local)
            && self.ledger.declarations.values().any(|declaration| {
                declaration.provider == self.local && !self.declaration_is_current(declaration)
            })
    }
    pub fn declaration_is_current(&self, declaration: &ServiceDeclaration) -> bool {
        self.ledger
            .management
            .get(&declaration.revision)
            .is_some_and(|dependencies| {
                self.auth
                    .authorization_origin_at(declaration.provider, dependencies, false)
                    .is_some_and(|grant| {
                        self.auth
                            .membership_authorization_valid(grant, declaration.provider)
                    })
            })
    }
    /// Only the provider's current membership can advertise a capability.
    /// Absence is unknown, not disabled. Keep the signed head for refresh and replay.
    pub fn current_declaration(
        &self,
        provider: VerifyingKey,
        service: Service,
    ) -> Option<&ServiceDeclaration> {
        self.ledger
            .declarations
            .get(&(provider, service))
            .filter(|declaration| self.declaration_is_current(declaration))
    }

    pub fn local_service_status(
        &self,
        service: Service,
        capable: bool,
        enabled: bool,
    ) -> serde_json::Value {
        serde_json::json!({"service":service,"capable":capable,"enabled":enabled,
            "policy":self.ledger.rule(self.local, service)})
    }
    pub fn status(
        &self,
        invitation: Option<&GuestInvitation>,
        capable: bool,
        enabled: bool,
    ) -> Result<serde_json::Value, PolicyError> {
        let mut policies = self.ledger.policies();
        let mut guests: Vec<_> = self.guest_inventory_at(now()).collect();
        let service = invitation
            .map(GuestInvitation::details)
            .transpose()?
            .map_or(Service::Files, |scope| scope.service);
        let provider = if let Some(invitation) = invitation {
            let scope = invitation.details()?;
            let provider = scope.provider;
            policies.retain(|p| p.provider == provider && p.service == scope.service);
            guests.retain(|g| g.grant.invitation == invitation.id());
            provider
        } else {
            self.local
        };
        let declarations: Vec<_> = policies
            .iter()
            .filter_map(|p| self.current_declaration(p.provider, p.service))
            .collect();
        Ok(
            serde_json::json!({"node":self.local,"services":[{"service":service,"capable":capable,"enabled":enabled,
            "policy":self.ledger.rule(provider, service)}],"declarations":declarations,"policies":policies,"guests":guests}),
        )
    }
    /// Evaluate all invitations at one wall-clock instant (Unix seconds).
    /// Adapters retain their own visibility scope; eligibility is not visibility.
    pub fn guest_inventory_at(&self, current: u64) -> impl Iterator<Item = GuestInventoryRow<'_>> {
        let admin = self.auth.is_daily_administrator(self.local);
        self.ledger.guests.values().map(move |entry| {
            let grant = &entry.status;
            let phase = if grant.ended {
                InvitationPhase::Ended
            } else if current >= grant.expires {
                InvitationPhase::Expired
            } else if grant.guest.is_none() {
                InvitationPhase::Pending
            } else if self.ledger.invitation_live(entry, &self.auth, current) {
                InvitationPhase::Active
            } else {
                InvitationPhase::Inactive
            };
            let can_revoke = !matches!(phase, InvitationPhase::Ended | InvitationPhase::Expired)
                && (admin || self.local == grant.provider)
                && self.member(grant.provider);
            GuestInventoryRow {
                grant,
                phase,
                can_revoke,
            }
        })
    }

    pub fn managed_guests(&self) -> impl Iterator<Item = (&GuestStatus, bool)> {
        self.guest_inventory_at(now())
            .filter(|row| row.grant.issuer == self.local || row.grant.provider == self.local)
            .map(|row| (row.grant, row.phase == InvitationPhase::Active))
    }

    pub fn local_guest_exit(&self, invitation: Hash) -> Option<GuestExit> {
        let entry = self.ledger.guests.get(&invitation)?;
        if entry.status.guest != Some(self.local) {
            return None;
        }
        let record = self.ledger.guest_end_record(invitation)?;
        if !ServiceLedger::is_guest_end(&record, self.local) {
            return None;
        }
        use GuestDepartureTarget::*;
        let target = |key: VerifyingKey, role| GuestDepartureDelivery {
            target: role,
            node: NodeId::from_bytes(*key.as_bytes()),
            saved: false,
        };
        let grant = &entry.status;
        let delivery = if grant.issuer == grant.provider {
            vec![target(grant.issuer, IssuerAndProvider)]
        } else {
            vec![
                target(grant.issuer, Issuer),
                target(grant.provider, Provider),
            ]
        };
        Some(GuestExit {
            receipt: GuestDepartureReceipt {
                ended_locally: true,
                record: DigestId::from_bytes(*Hash::digest(&record).as_bytes()),
                delivery,
            },
            record,
        })
    }

    pub fn managed_guest(&self, invitation: Hash) -> Option<&GuestStatus> {
        self.ledger
            .guests
            .get(&invitation)
            .filter(|entry| entry.issued_or_provided_by(self.local))
            .map(|entry| &entry.status)
    }

    pub fn guest_status(
        &self,
        invitation: &GuestInvitation,
    ) -> Result<serde_json::Value, PolicyError> {
        Ok(self.local_guest_status(invitation)?.to_json())
    }

    pub fn local_guest_status(
        &self,
        invitation: &GuestInvitation,
    ) -> Result<LocalGuestStatus, PolicyError> {
        self.local_guest_status_at(invitation, now())
    }

    fn local_guest_status_at(
        &self,
        invitation: &GuestInvitation,
        current: u64,
    ) -> Result<LocalGuestStatus, PolicyError> {
        let entry = self.ledger.guests.get(&invitation.id());
        let status = match entry {
            Some(entry) => entry.status.clone(),
            None => invitation.details()?,
        };
        let active = entry.is_some_and(|entry| {
            entry.status.guest == Some(self.local)
                && self.ledger.invitation_live(entry, &self.auth, current)
        });
        let phase = if active {
            GuestPhase::Active
        } else if status.ended {
            GuestPhase::Ended
        } else if current >= status.expires {
            GuestPhase::Expired
        } else {
            GuestPhase::Pending
        };
        Ok(LocalGuestStatus {
            phase,
            scope: status,
        })
    }
    pub fn member(&self, peer: VerifyingKey) -> bool {
        self.auth.target_access(peer).is_some()
    }
    pub fn can_receive(&self, peer: VerifyingKey) -> bool {
        self.permits_service(Service::Files, peer)
    }
    pub fn can_send(&self, peer: VerifyingKey) -> bool {
        if self.member(self.local) && self.member(peer) {
            self.ledger
                .allows(peer, Service::Files, self.local, &self.auth, now())
        } else {
            self.ledger
                .guest_access(peer, Service::Files, self.local, &self.auth, now())
                || self
                    .ledger
                    .guest_access(self.local, Service::Files, peer, &self.auth, now())
        }
    }
    pub fn guest_pairs(&self) -> Vec<([u8; 32], u64)> {
        self.guest_pairs_for(Service::Files)
    }
    /// Bind a dedicated file receive to one signed grant so a later
    /// invitation to the same identity cannot extend cleanup authorization.
    pub fn permits_file_guest(&self, peer: VerifyingKey, grant: Hash) -> bool {
        if self.member(self.local) && self.member(peer) {
            return false;
        }
        self.ledger.guests.get(&grant).is_some_and(|entry| {
            let guest = &entry.status;
            let Some(node) = guest.guest else {
                return false;
            };
            guest.service == Service::Files
                && (self.local == guest.provider && peer == node
                    || self.local == node && peer == guest.provider)
                && self.ledger.invitation_live(entry, &self.auth, now())
        })
    }

    pub fn guest_pairs_for(&self, service: Service) -> Vec<([u8; 32], u64)> {
        let current = now();
        let pairs = self
            .ledger
            .guests
            .values()
            .filter_map(|entry| {
                let guest = &entry.status;
                let id = guest.guest?;
                // The deadline must come from this exact live scoped record,
                // not another invitation which happens to authorize its peer.
                if guest.service != service
                    || !self.ledger.invitation_live(entry, &self.auth, current)
                {
                    return None;
                }
                if self.local == guest.provider {
                    Some((*id.as_bytes(), guest.expires))
                } else if self.local == id {
                    Some((*guest.provider.as_bytes(), guest.expires))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let mut effective = BTreeMap::new();
        for (peer, expires) in pairs {
            effective
                .entry(peer)
                .and_modify(|deadline: &mut u64| *deadline = (*deadline).max(expires))
                .or_insert(expires);
        }
        effective.into_iter().collect()
    }
}

impl ServiceAccess {
    fn network_anchor(&self) -> Result<NetworkAnchor, PolicyError> {
        // The first retained management record is the verified canonical Create.
        // Deriving this from auth also works with a legacy unbound empty ledger.
        let bytes = self.auth.headers().first().ok_or(PolicyError::History)?;
        let genesis = Header::<ManagementExtension>::decode(bytes)?;
        Ok(NetworkAnchor {
            root: genesis.verifying_key,
            genesis: genesis.hash(),
        })
    }

    /// Virtual networking has no guest invitation or ordinary service branch.
    pub fn can_negotiate_virtual_network(&self, peer: VerifyingKey) -> bool {
        self.member(self.local) && self.member(peer)
    }

    /// Check before allocating tunnel reassembly or conntrack state.
    pub fn can_receive_virtual_network_from(&self, peer: VerifyingKey) -> bool {
        self.can_negotiate_virtual_network(peer)
    }

    pub fn permits_virtual_ip(
        &self,
        peer: VerifyingKey,
        proto: VnProto,
        dst_port: Option<u16>,
    ) -> bool {
        self.can_receive_virtual_network_from(peer)
            && self
                .ledger
                .effective_virtual_ip_acl(self.local, peer)
                .is_allowed(proto, dst_port)
    }

    /// Provider-side authorization on the original route and IPv4 destination.
    /// The caller still owns the local TUN and forwarding switches.
    pub fn permits_subnet(
        &self,
        peer: VerifyingKey,
        route_id: &str,
        dst: Ipv4Addr,
        proto: VnProto,
        dst_port: Option<u16>,
    ) -> bool {
        self.can_receive_virtual_network_from(peer)
            && self
                .ledger
                .effective_subnet_acl(self.local, route_id, peer)
                .is_allowed(dst, proto, dst_port)
    }

    fn sign_virtual_action(
        &self,
        key: &SigningKey,
        command: ServiceAction,
    ) -> Result<Vec<u8>, PolicyError> {
        if key.verifying_key() != self.local {
            return Err(PolicyError::Rejected);
        }
        self.ledger
            .author(self.network_anchor()?, &self.auth, key, command)
    }

    pub fn sign_virtual_network_pool(
        &self,
        genesis_key: &SigningKey,
        ipv4: Ipv4Cidr,
        ipv6_ula: Ipv6Cidr,
    ) -> Result<Vec<u8>, PolicyError> {
        let anchor = self.network_anchor()?;
        if genesis_key.verifying_key() != anchor.root {
            return Err(PolicyError::Rejected);
        }
        self.ledger.author(
            anchor,
            &self.auth,
            genesis_key,
            ServiceAction::SetVirtualNetworkPool { ipv4, ipv6_ula },
        )
    }

    /// Recompute under the writer. Physical overlap is a local availability
    /// issue, never a reason to sign a different network-wide assignment.
    pub fn automatic_virtual_ip_claim(&self) -> Result<Option<ConflictClaim>, PolicyError> {
        let anchor = self.network_anchor()?;
        let members: Vec<_> = self.auth.nodes().into_iter().map(|(key, _)| key).collect();
        let assignments = self.ledger.virtual_ip_assignments(&members);
        let local = assignments.get(&self.local).ok_or(PolicyError::Rejected)?;
        if !local.local_vips(|_| false).conflicts.needs_claim() {
            return Ok(None);
        }
        suggest_conflict_claim(
            &anchor,
            &self.ledger.virtual_network_pool(),
            &members,
            &self.ledger.virtual_ip_conflict_claims(),
            self.local,
        )
        .map(Some)
        .ok_or(PolicyError::Rejected)
    }

    pub fn sign_claim_virtual_ip_conflict(
        &self,
        key: &SigningKey,
        peer: VerifyingKey,
        salt: u32,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(key, ServiceAction::ClaimVirtualIpConflict { peer, salt })
    }

    pub fn sign_set_virtual_ip_rule(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        peer: VerifyingKey,
        selector: VirtualIpSelector,
        effect: Option<VnRuleEffect>,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(
            key,
            ServiceAction::SetVirtualIpRule {
                provider,
                peer,
                selector,
                effect,
            },
        )
    }

    pub fn sign_advertise_subnet_offer(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        prefix: Ipv4Cidr,
        route_id: Option<String>,
        priority: u16,
        label: Option<String>,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_subnet_offer(key, provider, prefix, route_id, None, priority, label)
    }

    pub fn sign_subnet_offer(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        prefix: Ipv4Cidr,
        site_label: Option<String>,
        backup_for_route_id: Option<String>,
        priority: u16,
        label: Option<String>,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(
            key,
            ServiceAction::AdvertiseSubnetOffer {
                provider,
                prefix,
                site_label,
                backup_for_route_id,
                priority,
                label,
            },
        )
    }

    /// Check the exact signed offer both before probing and under the
    /// commit lock. This path can never produce an advertisement.
    pub fn reconfirm_subnet_offer(&self, offer_id: Hash) -> Result<SubnetOfferRecord, PolicyError> {
        self.ledger
            .subnet_offers()
            .into_iter()
            .find(|offer| {
                offer.offer_id == offer_id
                    && offer.provider == self.local
                    && !offer.withdrawn
                    && !offer.conflicted
                    && offer.approval.is_some()
            })
            .ok_or(PolicyError::Rejected)
    }

    pub fn sign_withdraw_subnet_offer(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        offer_id: Hash,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(
            key,
            ServiceAction::WithdrawSubnetOffer { provider, offer_id },
        )
    }

    pub fn sign_approve_subnet_offer(
        &self,
        key: &SigningKey,
        offer_id: Hash,
        route_id: String,
        site_id: u32,
        priority: u16,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_subnet_approval(key, offer_id, route_id, site_id, priority, None)
    }

    pub fn sign_subnet_approval(
        &self,
        key: &SigningKey,
        offer_id: Hash,
        route_id: String,
        site_id: u32,
        priority: u16,
        backup_for_route_id: Option<String>,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(
            key,
            ServiceAction::ApproveSubnetOffer {
                backup_for_route_id,
                offer_id,
                route_id,
                site_id,
                priority,
            },
        )
    }

    /// Sign and merge missing receipts for this provider in original-hash order.
    /// On error, receipts already merged remain in the ledger for the caller to save.
    pub fn add_provider_receipts(&mut self, key: &SigningKey) -> Result<bool, PolicyError> {
        if !self.member(self.local) {
            return Ok(false);
        }
        if key.verifying_key() != self.local {
            return Err(PolicyError::Rejected);
        }
        let mut targets = BTreeSet::new();
        let mut acknowledged = BTreeSet::new();
        let ledger = &self.ledger;
        for (&id, record) in &ledger.virtual_history {
            match &record.header.extensions.command {
                ServiceAction::RevocationReceipt {
                    provider,
                    revocation,
                } if *provider == self.local => {
                    acknowledged.insert(*revocation);
                }
                // Resolve offer ownership in the current projection, not the
                // historical owner index used to verify an incoming receipt.
                command if ledger.virtual_network.revocation_owner(command) == Some(self.local) => {
                    targets.insert(id);
                }
                _ => {}
            }
        }
        let mut changed = false;
        for &id in targets.difference(&acknowledged) {
            let anchor = self.ledger.anchor.ok_or(PolicyError::History)?;
            let receipt = match self.sign_revocation_receipt(anchor, key, id) {
                Ok(receipt) => receipt,
                // A verified original may belong to a superseded appointment.
                Err(PolicyError::Rejected) => continue,
                Err(error) => return Err(error),
            };
            self.ledger = self.ledger.merge(anchor, &self.auth, &[receipt])?;
            changed = true;
        }
        Ok(changed)
    }

    fn sign_revocation_receipt(
        &self,
        anchor: NetworkAnchor,
        key: &SigningKey,
        revocation: Hash,
    ) -> Result<Vec<u8>, PolicyError> {
        let target = self
            .ledger
            .virtual_history
            .get(&revocation)
            .ok_or(PolicyError::History)?;
        self.ledger
            .validate_current_virtual_authority(anchor, &self.auth, &target.header)?;
        self.ledger.author(
            anchor,
            &self.auth,
            key,
            ServiceAction::RevocationReceipt {
                provider: self.local,
                revocation,
            },
        )
    }

    pub fn sign_revoke_subnet_offer(
        &self,
        key: &SigningKey,
        offer_id: Hash,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(key, ServiceAction::RevokeSubnetOffer { offer_id })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sign_set_subnet_rule(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        route_id: String,
        peer: VerifyingKey,
        sub_prefix: Option<Ipv4Cidr>,
        selector: VirtualIpSelector,
        effect: Option<VnRuleEffect>,
    ) -> Result<Vec<u8>, PolicyError> {
        let (site_id, approved_prefix) = self
            .ledger
            .approved_subnet_identity(provider, &route_id)
            .ok_or(PolicyError::Rejected)?;
        self.sign_bound_subnet_rule(
            key,
            provider,
            route_id,
            site_id,
            approved_prefix,
            peer,
            sub_prefix,
            selector,
            effect,
        )
    }

    /// Keep a transaction's selected site and prefix bound to the signed edit.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_bound_subnet_rule(
        &self,
        key: &SigningKey,
        provider: VerifyingKey,
        route_id: String,
        site_id: u32,
        approved_prefix: Ipv4Cidr,
        peer: VerifyingKey,
        sub_prefix: Option<Ipv4Cidr>,
        selector: VirtualIpSelector,
        effect: Option<VnRuleEffect>,
    ) -> Result<Vec<u8>, PolicyError> {
        self.sign_virtual_action(
            key,
            ServiceAction::SetSubnetRule {
                site_id: Some(site_id),
                approved_prefix: Some(approved_prefix),
                provider,
                route_id,
                peer,
                sub_prefix,
                selector,
                effect,
            },
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("invalid signed service header: {0}")]
    Header(#[from] p2panda_core::HeaderError),
    #[error("invalid or unauthorized service record")]
    Rejected,
    #[error("service rule changed; refresh the effective revision before editing")]
    StaleRevision,
    #[error("service history is incomplete or exceeds its bound")]
    History,
}

impl ServiceLedger {
    /// An empty ledger bound to a verified network. The legacy Default
    /// constructor remains available for callers that bind on replay or merge.
    pub fn for_network(anchor: NetworkAnchor) -> Self {
        Self {
            anchor: Some(anchor),
            ..Self::default()
        }
    }

    pub fn declaration(
        &self,
        provider: VerifyingKey,
        service: Service,
    ) -> Option<ServiceDeclaration> {
        self.declarations.get(&(provider, service)).cloned()
    }
    pub fn declarations(&self) -> Vec<ServiceDeclaration> {
        self.declarations.values().cloned().collect()
    }
    /// One row per known provider/service pair, including declarations without a saved rule.
    pub fn policies(&self) -> Vec<RuleStatus> {
        let keys: BTreeSet<_> = self
            .declarations
            .keys()
            .chain(self.rules.keys())
            .copied()
            .collect();
        keys.into_iter()
            .map(|(provider, service)| self.rule(provider, service))
            .collect()
    }
    pub fn replay(
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        records: &[Vec<u8>],
    ) -> Result<Self, PolicyError> {
        let mut ledger = Self::for_network(anchor);
        ledger.refresh_virtual_members(auth);
        let mut error = None;
        let (legacy, rules, virtual_records) = Self::decode_records(records, &mut error);
        if let Some(error) = error {
            return Err(error);
        }
        for index in order_legacy_records(&legacy) {
            let (bytes, header) = &legacy[index];
            ledger.accept_decoded(anchor, auth, bytes, header)?;
        }
        ledger.reduce_rules(anchor, auth, rules, true, &mut error);
        ledger.reconcile_virtual_records(anchor, auth, virtual_records, true, &mut error);
        if let Some(error) = error {
            return Err(error);
        }
        ledger.pack_records();
        if !ledger.history_fits() || !ledger.frontiers_encodable() {
            return Err(PolicyError::History);
        }
        Ok(ledger)
    }
    /// Opaque replay and replication entries. At capacity, an entry may
    /// pack a block of independently signed historical witnesses.
    pub fn records(&self) -> &[Vec<u8>] {
        &self.records
    }

    /// Number of verified signed records represented by the replay entries.
    pub fn signed_record_count(&self) -> usize {
        self.legacy_records.len()
            + self.virtual_history.len()
            + self.rules.values().map(|h| h.records.len()).sum::<usize>()
    }
    pub fn rule(&self, provider: VerifyingKey, service: Service) -> RuleStatus {
        let history = self.rules.get(&(provider, service));
        RuleStatus {
            provider,
            service,
            revision: history.and_then(RuleHistory::revision),
            rule: history.map(|h| (*h.reduced).clone()).unwrap_or_default(),
        }
    }
    /// A single-item edit always names the revision that was displayed.
    /// None means no signed rule was observed, never "use the latest".
    /// author() independently rechecks the full parent set at signing.
    pub fn edit_rule(
        &self,
        provider: VerifyingKey,
        service: Service,
        observed: Option<Hash>,
        target: RuleTarget,
        allowed: bool,
    ) -> Result<ServiceAction, PolicyError> {
        let current = self.rule(provider, service);
        if current.revision != observed {
            return Err(PolicyError::StaleRevision);
        }
        let mut rule = current.rule;
        match target {
            RuleTarget::Peer(peer) => {
                rule.set_peer_allowed(peer, allowed);
                if !service.guest_supported() {
                    rule.guests = false;
                }
            }
            RuleTarget::Members => {
                rule.members = allowed;
                if !service.guest_supported() {
                    rule.guests = false;
                }
            }
            RuleTarget::Guests => rule.guests = allowed,
        }
        let command = ServiceAction::SetRule {
            provider,
            service,
            previous: observed,
            rule,
        };
        command.validate_guest_scope()?;
        Ok(command)
    }

    /// Earliest outstanding signed deadline. Recompute on policy change,
    /// after waking, and when the host detects a wall-clock adjustment.
    pub fn next_guest_expiry(&self, current: u64) -> Option<u64> {
        self.guests
            .values()
            .filter(|g| !g.status.ended && g.status.expires > current)
            .map(|g| g.status.expires)
            .min()
    }

    pub fn guests(&self) -> Vec<GuestStatus> {
        self.guests
            .values()
            .map(|guest| guest.status.clone())
            .collect()
    }
    pub fn is_guest_end(bytes: &[u8], peer: VerifyingKey) -> bool {
        Header::<Extension>::decode(bytes).is_ok_and(|header| {
            header.verifying_key == peer
                && matches!(header.extensions.command, ServiceAction::EndGuest { .. })
        })
    }
    pub fn guest_end_record(&self, invitation: Hash) -> Option<Vec<u8>> {
        let id = self.guests.get(&invitation)?.ended_by?;
        self.legacy_records
            .iter()
            .rev()
            .find(|r| Hash::digest(&*r.bytes) == id)
            .map(|r| r.bytes.to_vec())
    }
    pub fn author(
        &self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        key: &SigningKey,
        command: ServiceAction,
    ) -> Result<Vec<u8>, PolicyError> {
        command.validate_guest_scope()?;
        if let ServiceAction::SetSubnetRule {
            site_id,
            approved_prefix,
            ..
        } = &command
            && (site_id.is_none() || approved_prefix.is_none())
        {
            // An unbound record is only readable as historical, inert evidence.
            return Err(PolicyError::Rejected);
        }
        let virtual_action = command.is_virtual_network();
        let dependencies = if let ServiceAction::SetRule {
            provider,
            service,
            previous,
            ..
        } = &command
        {
            RuleHistory::observed(self.rules.get(&(*provider, *service)), *previous)?
        } else {
            self.virtual_network.dependencies_for(&command)
        };
        if dependencies.len() > MAX_RECORDS {
            return Err(PolicyError::History);
        }
        let (dependencies, dependency_chunks) = if dependencies.len() > 512 {
            (
                Vec::new(),
                Some(dependencies.chunks(256).map(<[Hash]>::to_vec).collect()),
            )
        } else {
            (dependencies, None)
        };
        let extension = Extension {
            version: if matches!(command, ServiceAction::ApproveSubnetOffer { .. }) {
                2
            } else {
                1
            },
            anchor,
            nonce: rand::random(),
            management: auth.tips(),
            command,
            dependencies,
            dependency_chunks,
        };
        let bytes = Header::<Extension>::builder()
            .build(key, extension)
            .encode();
        let next = self.merge(anchor, auth, std::slice::from_ref(&bytes))?;
        if virtual_action
            && !next
                .virtual_network
                .parents
                .contains_key(&Hash::digest(&bytes))
        {
            return Err(PolicyError::History);
        }
        Ok(bytes)
    }
    fn stream_of(header: &Header<Extension>) -> (PolicyStream, bool) {
        match &header.extensions.command {
            ServiceAction::Declare {
                provider, service, ..
            } => (PolicyStream::Declaration(*provider, *service), false),
            ServiceAction::InviteGuest { .. } => (PolicyStream::Guest(header.hash()), false),
            ServiceAction::BindGuest { invitation, .. } => {
                (PolicyStream::Guest(*invitation), false)
            }
            ServiceAction::EndGuest { invitation } => (PolicyStream::Guest(*invitation), true),
            _ => unreachable!("causal registers have their own reducer"),
        }
    }
    pub fn merge(
        &self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        records: &[Vec<u8>],
    ) -> Result<Self, PolicyError> {
        let (next, error) = self.reconcile(anchor, auth, records);
        if let Some(error) = error {
            return Err(error);
        }
        // Strict append is also the commit half of local compare-and-set.
        // Replication uses reconcile and retains concurrent signed heads.
        if next.rules.iter().any(|(key, history)| {
            history.heads.len() > 1
                && self
                    .rules
                    .get(key)
                    .is_none_or(|old| old.heads != history.heads)
        }) {
            return Err(PolicyError::StaleRevision);
        }
        Ok(next)
    }
    pub fn reconcile(
        &self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        records: &[Vec<u8>],
    ) -> (Self, Option<PolicyError>) {
        if self.anchor.is_some_and(|existing| existing != anchor) {
            return (self.clone(), Some(PolicyError::Rejected));
        }
        let mut committed = self.clone();
        committed.anchor = Some(anchor);
        committed.refresh_virtual_members(auth);
        let mut first_error = None;
        let (legacy, rules, virtual_records) = Self::decode_records(records, &mut first_error);
        let mut stream_indices: BTreeMap<PolicyStream, usize> = BTreeMap::new();
        let mut streams: Vec<Vec<(&[u8], bool)>> = Vec::new();
        for index in order_legacy_records(&legacy) {
            let (record, header) = &legacy[index];
            if committed.ids.contains(&header.hash()) {
                continue;
            }
            let (stream, is_end_guest) = Self::stream_of(header);
            let index = *stream_indices.entry(stream).or_insert_with(|| {
                let next_index = streams.len();
                streams.push(Vec::new());
                next_index
            });
            streams[index].push((record, is_end_guest));
        }
        // Replay preserves accepted history. Each independent service stream
        // converges on its own: an obsolete or invalid newly arriving record is
        // rejected in isolation without blocking valid updates in other streams
        // or earlier valid revisions in the same stream. Intermediate history
        // can still be carried by a current, authorized successor in the stream.
        for stream_records in streams {
            let mut rollback: Option<ServiceLedger> = None;
            let mut pending_error: Option<PolicyError> = None;
            for (record, is_end_guest) in stream_records {
                if committed.ids.contains(&Hash::digest(record)) {
                    continue;
                }
                let authority = committed.validate_current_authority(auth, record);
                if is_end_guest {
                    if let Err(err) = authority {
                        first_error.get_or_insert(err);
                        continue;
                    }
                    match committed.accept(anchor, auth, record) {
                        Ok(()) => {
                            rollback = None;
                            pending_error = None;
                        }
                        Err(err) => {
                            first_error.get_or_insert(err);
                        }
                    }
                    continue;
                }
                match authority {
                    Ok(()) => match committed.accept(anchor, auth, record) {
                        Ok(()) => {
                            rollback = None;
                            pending_error = None;
                        }
                        Err(PolicyError::StaleRevision) => {
                            if let Some(mut saved) = rollback.take() {
                                if saved.accept(anchor, auth, record).is_ok() {
                                    if let Some(err) = pending_error.take() {
                                        first_error.get_or_insert(err);
                                    }
                                    committed = saved;
                                } else {
                                    rollback = Some(saved);
                                    first_error.get_or_insert(PolicyError::StaleRevision);
                                }
                            } else {
                                first_error.get_or_insert(PolicyError::StaleRevision);
                            }
                        }
                        Err(err) => {
                            first_error.get_or_insert(err);
                        }
                    },
                    Err(auth_err) => {
                        let snapshot = rollback.is_none().then(|| committed.clone());
                        match committed.accept(anchor, auth, record) {
                            Ok(()) => {
                                if let Some(snapshot) = snapshot {
                                    rollback = Some(snapshot);
                                }
                                pending_error = Some(auth_err);
                            }
                            Err(err) => {
                                first_error.get_or_insert(err);
                            }
                        }
                    }
                }
            }
            if let Some(saved) = rollback {
                committed = saved;
                if let Some(err) = pending_error {
                    first_error.get_or_insert(err);
                }
            }
        }
        committed.reduce_rules(anchor, auth, rules, false, &mut first_error);
        committed.reconcile_virtual_records(anchor, auth, virtual_records, false, &mut first_error);
        committed.project_packing(false);
        if !committed.history_fits()
            || committed.spends_reserve(self.packed_cost)
            || !committed.has_revocation_budget()
        {
            let full = committed;
            committed = self.clone();
            committed.anchor = Some(anchor);
            committed.refresh_virtual_members(auth);
            // Pending writes are not admitted witnesses. They participate in
            // the isolated full verification above, never implicitly in a trial.
            let pending = std::mem::take(&mut committed.pending_virtual);
            committed.reconcile_virtual_records(
                anchor,
                auth,
                BTreeMap::new(),
                false,
                &mut first_error,
            );
            for index in order_legacy_records(&legacy) {
                let (bytes, header) = &legacy[index];
                let id = header.hash();
                if committed.ids.contains(&id) || !full.ids.contains(&id) {
                    continue;
                }
                let tightening = committed.legacy_tightens(&header.extensions.command, auth);
                let mut trial = committed.clone();
                if trial.validate_current_authority(auth, bytes).is_err()
                    || trial.accept_decoded(anchor, auth, bytes, header).is_err()
                {
                    continue;
                }
                trial.project_packing(false);
                if (tightening && trial.can_pay_close(&committed))
                    || (!trial.spends_reserve(committed.packed_cost)
                        && trial.has_revocation_budget()
                        && trial.history_fits())
                {
                    committed = trial;
                }
            }
            // Budget whole verified streams, not individual replacement
            // values. A sibling that grants more in isolation can still
            // revoke access in the common projection. A resolution also
            // needs every one of its signed ancestors.
            committed.pending_rules = full.pending_rules.clone();
            let mut reserved = committed.reserved_cost();
            for (&key, history) in &full.rules {
                if committed
                    .rules
                    .get(&key)
                    .is_some_and(|old| old.heads == history.heads)
                {
                    continue;
                }
                // A rule trial touches one independent stream. Roll back that
                // slot alone and carry the unchanged reserve across trials.
                let closing = committed.closes_rule_access(key, history, auth);
                let before = committed.packed_cost;
                let old_deficit = committed.deficit_with(reserved);
                let old = committed.rules.insert(key, history.clone());
                let removed = old.as_ref().map_or((0, 0), RuleHistory::closing_cost);
                let added = history.closing_cost();
                let next = (
                    reserved.0 - removed.0 + added.0,
                    reserved.1 - removed.1 + added.1,
                );
                committed.project_packing(false);
                let deficit = committed.deficit_with(next);
                let affordable =
                    closing && deficit.0 <= old_deficit.0 && deficit.1 <= old_deficit.1
                        || (!committed.spends_reserve(before) && deficit == (0, 0));
                if affordable && committed.history_fits() && committed.frontiers_encodable() {
                    reserved = next;
                } else {
                    committed.packed_cost = before;
                    if let Some(old) = old {
                        committed.rules.insert(key, old);
                    } else {
                        committed.rules.remove(&key);
                    }
                    first_error.get_or_insert(PolicyError::History);
                }
            }
            let graph: BTreeMap<_, _> = full
                .virtual_network
                .parents
                .iter()
                .map(|(&id, parents)| (id, parents.iter().copied().collect()))
                .collect();
            for id in topological_order(&graph) {
                if committed.virtual_history.contains_key(&id)
                    || !full.virtual_network.qualified_roots.contains(&id)
                {
                    continue;
                }
                let record = &full.virtual_history[&id];
                if !record.header.extensions.command.reserve_candidate() {
                    continue;
                }
                let Some(closure) = full.emergency_closure(id, &committed) else {
                    continue;
                };
                // A previously unseen open can be necessary evidence for a close.
                // Bound that exception per signer, across batches and cold replay.
                if closure.len() > 1
                    && !committed.virtual_tightens(
                        &record.header.extensions.command,
                        &record.header.extensions,
                        &full,
                    )
                {
                    let signer = record.header.verifying_key;
                    if closure.len() > EMERGENCY_SLOTS / 8
                        || closure
                            .iter()
                            .map(|p| full.virtual_history[p].bytes.len())
                            .sum::<usize>()
                            > EMERGENCY_BYTES / 8
                        || committed.virtual_history.values().any(|r| {
                            r.header.verifying_key == signer
                                && r.header.extensions.command.reserve_candidate()
                        })
                    {
                        continue;
                    }
                }
                let mut trial = committed.clone();
                let mut err = None;
                let ancestors = closure
                    .iter()
                    .filter(|parent| **parent != id)
                    .map(|p| {
                        let r = &full.virtual_history[p];
                        (*p, (r.bytes.as_slice(), r.header.clone()))
                    })
                    .collect();
                trial.reconcile_virtual_records(anchor, auth, ancestors, false, &mut err);
                let command = &record.header.extensions.command;
                if !trial.virtual_tightens(command, &record.header.extensions, &full) {
                    continue;
                }
                let root = BTreeMap::from([(id, (record.bytes.as_slice(), record.header.clone()))]);
                trial.reconcile_virtual_records(anchor, auth, root, false, &mut err);
                if !trial.virtual_network.qualified_roots.contains(&id)
                    || !closure
                        .iter()
                        .all(|p| trial.virtual_history.contains_key(p))
                {
                    continue;
                }
                trial.project_packing(false);
                // A closure without a prepaid object may not consume space
                // owed to another provider's still-open grants.
                if trial.can_pay_close(&committed) {
                    committed = trial;
                }
            }
            committed.pending_virtual = pending
                .into_iter()
                .filter(|(id, _)| full.pending_virtual.contains_key(id))
                .collect();
            if committed.legacy_records != full.legacy_records
                || committed
                    .virtual_history
                    .keys()
                    .ne(full.virtual_history.keys())
                || committed
                    .pending_virtual
                    .keys()
                    .ne(full.pending_virtual.keys())
            {
                first_error.get_or_insert(PolicyError::History);
            }
        }
        committed.pack_records();
        (committed, first_error)
    }

    fn refresh_virtual_members(&mut self, auth: &ManagementAuth) {
        self.virtual_network.members =
            Some(auth.nodes().into_iter().map(|(peer, _)| peer).collect());
    }

    /// The current pool on a ledger bound by replay, merge or for_network.
    pub fn virtual_network_pool(&self) -> VirtualNetworkPool {
        self.virtual_network
            .pool
            .frontier
            .first_key_value()
            .map(|(_, pool)| *pool)
            .unwrap_or_else(|| {
                VirtualNetworkPool::for_anchor(
                    &self.anchor.expect("bind the ledger to a network first"),
                )
            })
    }

    /// Assign only verified members requested by the caller, never guests.
    pub fn virtual_ip_assignments(
        &self,
        members: &[VerifyingKey],
    ) -> BTreeMap<VerifyingKey, PeerVirtualIpAssignment> {
        let Some(anchor) = self.anchor else {
            return BTreeMap::new();
        };
        let active = members
            .iter()
            .copied()
            .filter(|peer| self.virtual_network.member(*peer))
            .collect::<Vec<_>>();
        let claims = self
            .virtual_network
            .claims
            .iter()
            .filter_map(|(peer, register)| {
                register
                    .frontier
                    .first_key_value()
                    .map(|(_, claim)| (*peer, *claim))
            })
            .collect();
        resolve_network_vips(&anchor, &self.virtual_network_pool(), &active, &claims)
    }

    pub fn virtual_ip_conflict_claims(&self) -> BTreeMap<VerifyingKey, ConflictClaim> {
        self.virtual_network
            .claims
            .iter()
            .filter_map(|(peer, register)| {
                self.virtual_network.member(*peer).then_some(())?;
                register
                    .frontier
                    .first_key_value()
                    .map(|(_, claim)| (*peer, *claim))
            })
            .collect()
    }

    pub fn virtual_network_acl(&self, local: VerifyingKey) -> VnPolicySnapshot {
        let involves_local = |provider, peer| provider == local || peer == local;
        VnPolicySnapshot::from_rules(
            local,
            self.virtual_ip_rules(involves_local),
            self.subnet_rules(&self.subnet_offers(), involves_local),
        )
    }

    fn virtual_ip_rules(
        &self,
        include: impl Fn(VerifyingKey, VerifyingKey) -> bool,
    ) -> impl Iterator<Item = VirtualIpRule> {
        let vn = &self.virtual_network;
        vn.virtual_rules
            .iter()
            .filter_map(move |(&(provider, peer, selector), register)| {
                if !include(provider, peer) || !vn.member(provider) || !vn.member(peer) {
                    return None;
                }
                Some(VirtualIpRule {
                    provider,
                    peer,
                    selector,
                    effect: vn.rule_effect(register)?,
                })
            })
    }

    pub fn virtual_ip_rules_for_provider(&self, provider: VerifyingKey) -> Vec<VirtualIpRule> {
        self.virtual_ip_rules(|owner, _| owner == provider)
            .collect()
    }

    pub fn approved_subnet_identity(
        &self,
        provider: VerifyingKey,
        route_id: &str,
    ) -> Option<(u32, Ipv4Cidr)> {
        self.subnet_offers()
            .iter()
            .filter_map(approved_route)
            .find_map(|(key, identity)| (key == (provider, route_id)).then_some(identity))
    }

    fn subnet_rules(
        &self,
        offers: &[SubnetOfferRecord],
        include: impl Fn(VerifyingKey, VerifyingKey) -> bool,
    ) -> impl Iterator<Item = SubnetRule> {
        let vn = &self.virtual_network;
        let approved: BTreeMap<_, _> = offers.iter().filter_map(approved_route).collect();
        vn.subnet_rules.iter().filter_map(
            move |(
                (provider, route_id, site_id, approved_prefix, peer, sub_prefix, selector),
                register,
            )| {
                if !include(*provider, *peer)
                    || !vn.member(*provider)
                    || !vn.member(*peer)
                    || approved.get(&(*provider, route_id.as_str()))
                        != Some(&(*site_id, *approved_prefix))
                {
                    return None;
                }
                let effect = vn.rule_effect(register)?;
                Some(SubnetRule {
                    provider: *provider,
                    route_id: route_id.clone(),
                    site_id: *site_id,
                    approved_prefix: *approved_prefix,
                    peer: *peer,
                    sub_prefix: *sub_prefix,
                    selector: *selector,
                    effect,
                })
            },
        )
    }

    pub fn subnet_rules_for_provider(&self, provider: VerifyingKey) -> Vec<SubnetRule> {
        self.subnet_rules(&self.subnet_offers(), |owner, _| owner == provider)
            .collect()
    }

    pub fn effective_virtual_ip_acl(
        &self,
        provider: VerifyingKey,
        peer: VerifyingKey,
    ) -> EffectiveVirtualIpAcl {
        EffectiveVirtualIpAcl::new(
            self.virtual_ip_rules(|owner, consumer| (owner, consumer) == (provider, peer))
                .collect(),
        )
    }

    pub fn effective_subnet_acl(
        &self,
        provider: VerifyingKey,
        route_id: &str,
        peer: VerifyingKey,
    ) -> EffectiveSubnetAcl {
        EffectiveSubnetAcl::new(
            self.subnet_rules(&self.subnet_offers(), |owner, consumer| {
                (owner, consumer) == (provider, peer)
            })
            .filter(|rule| rule.route_id == route_id)
            .collect(),
        )
    }

    pub fn subnet_offers(&self) -> Vec<SubnetOfferRecord> {
        let mut records: Vec<_> = self
            .virtual_network
            .offers
            .values()
            .map(|offer| {
                let mut record = offer.record.clone();
                record.withdrawn = !offer.withdrawals.is_empty();
                if !self.virtual_network.awaiting_cutoff
                    && self.virtual_network.member(record.provider)
                    && !record.withdrawn
                {
                    let versions = &offer.approvals.frontier;
                    record.approval = effective_approval(versions.values()).cloned();
                    record.conflicted =
                        record.approval.is_none() && versions.values().any(Option::is_some);
                }
                record
            })
            .collect();

        // Incompatible concurrent approvals cannot attach the same route ACL
        // to an ambiguous site. An administrator can revoke the wrong offer.
        let mut primaries = BTreeSet::new();
        let mut identities = BTreeMap::new();
        let mut sites = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for record in &records {
            if let Some(approval) = &record.approval {
                if approval.backup_for_route_id.is_none() && !primaries.insert(&approval.route_id) {
                    ambiguous.insert(approval.route_id.clone());
                }
                let identity = (approval.site_id, record.prefix);
                let existing = identities
                    .entry(approval.route_id.as_str())
                    .or_insert(identity);
                if *existing != identity {
                    ambiguous.insert(approval.route_id.clone());
                }
                let route_id = approval.route_id.as_str();
                let owner = sites.entry(approval.site_id).or_insert(route_id);
                if *owner != route_id {
                    ambiguous.insert((*owner).to_owned());
                    ambiguous.insert(approval.route_id.clone());
                }
            }
        }
        for record in &mut records {
            if record
                .approval
                .as_ref()
                .is_some_and(|approval| ambiguous.contains(&approval.route_id))
            {
                record.approval = None;
                record.conflicted = true;
            }
        }
        records
    }

    /// Use the same visible logical IDs and ambiguity rule at lookup and
    /// commit. Exact retries after resolution operate on the digest directly.
    pub fn resolve_subnet_offer(
        &self,
        selector: &LocalApiOfferSelector,
        provider: Option<VerifyingKeyId>,
    ) -> Result<Hash, LocalApiErrorCode> {
        let offers = self.subnet_offers();
        let prefixes: BTreeMap<_, _> = offers
            .iter()
            .filter_map(|offer| Some((offer.approval.as_ref()?.route_id.as_str(), offer.prefix)))
            .collect();
        let candidates = offers.iter().map(|offer| {
            let route_id = offer
                .approval
                .as_ref()
                .map(|approval| approval.route_id.as_str())
                .or(offer.site_label.as_deref())
                .filter(|id| {
                    prefixes
                        .get(id)
                        .is_none_or(|prefix| *prefix == offer.prefix)
                })
                .map_or_else(|| offer.offer_id.to_hex(), str::to_owned);
            SubnetOfferCandidate {
                id: DigestId::from_bytes(*offer.offer_id.as_bytes()),
                route_id,
                provider: VerifyingKeyId::from_bytes(*offer.provider.as_bytes()),
                withdrawn: offer.withdrawn,
            }
        });
        selector
            .resolve(provider, candidates)
            .map(|id| Hash::from_bytes(*id.as_bytes()))
    }

    /// Capture the observed service DAG heads for a signed administrator demotion.
    pub fn service_frontier_cutoff(&self) -> Result<ServiceFrontierCutoff, PolicyError> {
        let mut heads: BTreeSet<_> = self.virtual_network.parents.keys().copied().collect();
        for parents in self.virtual_network.parents.values() {
            for parent in parents {
                heads.remove(parent);
            }
        }
        ServiceFrontierCutoff::from_heads(heads).ok_or(PolicyError::History)
    }

    pub fn has_active_raw_approval(&self, offer_id: Hash) -> bool {
        self.virtual_network
            .offers
            .get(&offer_id)
            .is_some_and(|offer| offer.approvals.frontier.values().any(Option::is_some))
    }

    pub fn raw_approval_frontier(&self, offer_id: Hash) -> Vec<Hash> {
        if !self.virtual_network.offers.contains_key(&offer_id) {
            return Vec::new();
        }
        let mut deps = self
            .virtual_network
            .dependencies_for(&ServiceAction::RevokeSubnetOffer { offer_id });
        deps.push(offer_id);
        deps.sort_unstable();
        deps.dedup();
        deps
    }

    pub fn previously_approved_subnet_offers(&self) -> &BTreeSet<Hash> {
        &self.previously_approved_offers
    }

    fn validate_current_virtual_authority(
        &self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        header: &Header<Extension>,
    ) -> Result<(), PolicyError> {
        let e = &header.extensions;
        let actor = header.verifying_key;
        let (authority, peer) = e
            .command
            .virtual_authority()
            .expect("virtual network action");
        let administrator = match authority {
            VirtualAuthority::Genesis => {
                return (actor == anchor.root)
                    .then_some(())
                    .ok_or(PolicyError::Rejected);
            }
            VirtualAuthority::Provider(owner)
                if owner == actor && self.virtual_network.member(owner) =>
            {
                false
            }
            VirtualAuthority::Provider(_) => return Err(PolicyError::Rejected),
            VirtualAuthority::Administrator => true,
            VirtualAuthority::MemberOrAdministrator(target) => {
                if !self.virtual_network.member(target) {
                    return Err(PolicyError::Rejected);
                }
                target != actor
            }
        };
        if peer.is_some_and(|peer| !self.virtual_network.member(peer)) {
            return Err(PolicyError::Rejected);
        }
        let origin = auth
            .authorization_origin_at(actor, &e.management, administrator)
            .ok_or(PolicyError::Rejected)?;
        let valid = if administrator {
            auth.administrator_authorization_valid(origin, actor)
        } else {
            auth.membership_authorization_valid(origin, actor)
        };
        valid.then_some(()).ok_or(PolicyError::Rejected)
    }

    fn decode_records<'a>(
        entries: &'a [Vec<u8>],
        first_error: &mut Option<PolicyError>,
    ) -> (Vec<DecodedRecord<'a>>, RuleRecords, VirtualRecords<'a>) {
        let mut rules = RuleRecords::new();
        let mut legacy = Vec::new();
        let mut virtual_records = BTreeMap::new();
        if entries.len() > MAX_RECORDS
            || entries.iter().map(Vec::len).sum::<usize>() > MAX_HISTORY_BYTES
        {
            first_error.get_or_insert(PolicyError::History);
            return (legacy, rules, virtual_records);
        }
        let mut seen = BTreeSet::new();
        for entry in entries {
            match unpack_records(entry) {
                Ok(records) => {
                    for bytes in records {
                        let id = Hash::digest(bytes);
                        if !seen.insert(id) {
                            continue;
                        }
                        match Header::<Extension>::decode(bytes) {
                            Ok(header) if header.extensions.command.is_virtual_network() => {
                                virtual_records.insert(header.hash(), (bytes, header));
                            }
                            Ok(header)
                                if matches!(
                                    header.extensions.command,
                                    ServiceAction::SetRule { .. }
                                ) =>
                            {
                                rules.insert(
                                    id,
                                    Arc::new(SignedRecord {
                                        bytes: bytes.to_vec(),
                                        header,
                                    }),
                                );
                            }
                            Ok(header) if bytes.len() <= MAX_RECORD_BYTES => {
                                legacy.push((bytes, header))
                            }
                            Ok(_) => {
                                first_error.get_or_insert(PolicyError::History);
                            }
                            Err(error) => {
                                first_error.get_or_insert(error.into());
                            }
                        }
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        (legacy, rules, virtual_records)
    }

    fn reduce_rules(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        incoming: RuleRecords,
        replay: bool,
        error: &mut Option<PolicyError>,
    ) {
        let mut streams = BTreeMap::<RuleKey, RuleRecords>::new();
        for (id, record) in incoming {
            streams
                .entry(record.rule_key())
                .or_default()
                .insert(id, record);
        }
        // An out-of-order child is provisional and never part of records().
        // Retry it with the same stream, without blocking unrelated work.
        let staged = std::mem::take(&mut self.pending_rules);
        let mut retries = BTreeSet::new();
        for (id, record) in staged {
            if let Some(records) = streams.get_mut(&record.rule_key()) {
                if records.insert(id, record).is_none() {
                    retries.insert(id);
                }
            } else {
                self.pending_rules.insert(id, record);
            }
        }
        for (key, records) in streams {
            let history = self.rules.entry(key).or_default();
            history.reduce(
                anchor,
                auth,
                records,
                replay,
                &retries,
                &mut self.pending_rules,
                error,
            );
            if history.records.is_empty() {
                self.rules.remove(&key);
            }
        }
    }

    fn reconcile_virtual_records(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        incoming: VirtualRecords<'_>,
        replay: bool,
        first_error: &mut Option<PolicyError>,
    ) {
        let mut candidates = std::mem::take(&mut self.virtual_history);
        let mut pending_candidates = std::mem::take(&mut self.pending_virtual);
        let mut arrived = BTreeSet::new();
        for (id, (bytes, header)) in incoming {
            if candidates.contains_key(&id) {
                continue;
            }
            arrived.insert(id);
            pending_candidates.entry(id).or_insert_with(|| {
                Arc::new(SignedRecord {
                    bytes: bytes.to_vec(),
                    header,
                })
            });
        }
        candidates.append(&mut pending_candidates);

        let graph: BTreeMap<_, BTreeSet<_>> = candidates
            .iter()
            .map(|(&id, record)| (id, record.header.extensions.parents().collect()))
            .collect();
        let order = topological_order(&graph);
        if order.len() != candidates.len() {
            first_error.get_or_insert(PolicyError::History);
        }
        let mut history = Self::for_network(anchor);
        history.virtual_network.members = self.virtual_network.members.clone();
        let mut verified = Vec::new();
        let mut rejected = BTreeSet::new();
        let mut pending = BTreeSet::new();
        let mut current = BTreeSet::new();
        let mut effective = BTreeSet::new();

        for id in order {
            let header = &candidates[&id].header;
            if graph[&id].iter().any(|parent| rejected.contains(parent)) {
                first_error.get_or_insert(PolicyError::Rejected);
                rejected.insert(id);
                continue;
            }
            match history.accept_virtual_header(anchor, auth, header) {
                Ok(()) => verified.push(id),
                Err(PolicyError::History) => {
                    pending.insert(id);
                    continue;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                    rejected.insert(id);
                    continue;
                }
            }
        }

        // Cutoffs and receipts certify only a historically verified negative
        // write. They can never make a positive write a current root.
        let mut certified = BTreeSet::new();
        for (actor, episode, cutoff) in auth.service_cutoffs() {
            if cutoff
                .heads()
                .any(|id| !history.virtual_network.parents.contains_key(&id))
            {
                // Management may arrive before the signed service records it cuts off.
                // Keep accepting history, but never serve a stale positive projection.
                history.virtual_network.awaiting_cutoff = true;
            }
            for id in history.virtual_network.ancestors(cutoff.heads()) {
                if history.virtual_network.revocation_owners.contains_key(&id)
                    && candidates[&id].header.verifying_key == actor
                    && auth.authorization_origin_at(
                        actor,
                        &candidates[&id].header.extensions.management,
                        true,
                    ) == Some(episode)
                {
                    certified.insert(id);
                }
            }
        }
        for id in &verified {
            let receipt = &candidates[id].header;
            if let ServiceAction::RevocationReceipt { revocation, .. } = receipt.extensions.command
            {
                let target = &candidates[&revocation].header;
                let issuer = target.verifying_key;
                // The provider observed this administrator episode at application.
                // A receipt issued in a later appointment cannot certify it.
                if let Some(origin) =
                    auth.authorization_origin_at(issuer, &target.extensions.management, true)
                    && auth.authorization_origin_at(issuer, &receipt.extensions.management, true)
                        == Some(origin)
                {
                    certified.insert(revocation);
                }
            }
        }
        for &id in &verified {
            let header = &candidates[&id].header;
            // Both saved and arriving records pass the same current check
            // against their verified, signed management view. Historical
            // authority is only usable as evidence in a valid successor.
            if !certified.contains(&id)
                && history
                    .validate_current_virtual_authority(anchor, auth, header)
                    .is_err()
            {
                continue;
            }
            let mut carried = BTreeSet::new();
            let mut stack: Vec<_> = graph[&id].iter().copied().collect();
            let mut permitted = true;
            while let Some(parent) = stack.pop() {
                if current.contains(&parent) || !carried.insert(parent) {
                    continue;
                }
                if !certified.contains(&id)
                    && !header.extensions.command.can_carry_virtual_history(
                        &candidates[&parent].header.extensions.command,
                        parent,
                    )
                {
                    permitted = false;
                    break;
                }
                stack.extend(graph[&parent].iter().copied());
            }
            if permitted {
                current.insert(id);
                effective.insert(id);
                effective.extend(carried);
            }
        }

        if replay {
            if !pending.is_empty() {
                first_error.get_or_insert(PolicyError::History);
            }
        } else if arrived
            .iter()
            .any(|id| history.virtual_network.parents.contains_key(id) && !effective.contains(id))
        {
            first_error.get_or_insert(PolicyError::Rejected);
        }

        self.previously_approved_offers = history
            .virtual_network
            .offers
            .iter()
            .filter(|(_, offer)| offer.approval_history.values().any(Option::is_some))
            .map(|(&id, _)| id)
            .collect();
        if current.len() != verified.len() || !certified.is_empty() {
            // Validate against the historical DAG above, then apply only
            // authorized writes. Stale parents remain causal evidence, never
            // writes to a different register merely because a root cites them.
            let vn = &mut history.virtual_network;
            vn.pool = CausalRegister::default();
            vn.claims.clear();
            vn.virtual_rules.clear();
            vn.subnet_rules.clear();
            for offer in vn.offers.values_mut() {
                offer.approvals = CausalRegister::default();
                offer.withdrawals.retain(|id| current.contains(id));
            }
            for &id in verified.iter().filter(|id| current.contains(*id)) {
                let parents = &vn.parents[&id];
                match &candidates[&id].header.extensions.command {
                    ServiceAction::SetVirtualNetworkPool { ipv4, ipv6_ula } => {
                        let observed = vn.superseded(Some(&vn.pool), parents);
                        vn.pool.write(
                            id,
                            &observed,
                            VirtualNetworkPool {
                                ipv4: *ipv4,
                                ipv6_ula: *ipv6_ula,
                            },
                        );
                    }
                    ServiceAction::ClaimVirtualIpConflict { peer, salt } => {
                        let observed = vn.superseded(vn.claims.get(peer), parents);
                        vn.claims.entry(*peer).or_default().write(
                            id,
                            &observed,
                            ConflictClaim { salt: *salt },
                        );
                    }
                    ServiceAction::SetVirtualIpRule {
                        provider,
                        peer,
                        selector,
                        effect,
                    } => {
                        let key = (*provider, *peer, *selector);
                        let mut observed = vn.superseded(vn.virtual_rules.get(&key), parents);
                        // Clearing a register is not a fresh grant. Preserve a certified
                        // revocation against concurrent, unobserving positive writes.
                        if *effect != Some(VnRuleEffect::Allow) {
                            observed.retain(|head| !certified.contains(head));
                        }
                        vn.virtual_rules
                            .entry(key)
                            .or_default()
                            .write(id, &observed, *effect);
                    }
                    ServiceAction::SetSubnetRule {
                        provider,
                        route_id,
                        site_id: Some(site),
                        approved_prefix: Some(prefix),
                        peer,
                        sub_prefix,
                        selector,
                        effect,
                    } => {
                        let key = (
                            *provider,
                            route_id.clone(),
                            *site,
                            *prefix,
                            *peer,
                            *sub_prefix,
                            *selector,
                        );
                        let mut observed = vn.superseded(vn.subnet_rules.get(&key), parents);
                        // Clearing a register is not a fresh grant. Preserve a certified
                        // revocation against concurrent, unobserving positive writes.
                        if *effect != Some(VnRuleEffect::Allow) {
                            observed.retain(|head| !certified.contains(head));
                        }
                        vn.subnet_rules
                            .entry(key)
                            .or_default()
                            .write(id, &observed, *effect);
                    }
                    ServiceAction::ApproveSubnetOffer { offer_id, .. }
                    | ServiceAction::RevokeSubnetOffer { offer_id } => {
                        let observed = vn.superseded(Some(&vn.offers[offer_id].approvals), parents);
                        let offer = vn.offers.get_mut(offer_id).expect("verified offer");
                        offer
                            .approvals
                            .write(id, &observed, offer.approval_history[&id].clone());
                    }
                    _ => {}
                }
            }
            vn.offers.retain(|id, _| current.contains(id));
            vn.parents.retain(|id, _| effective.contains(id));
            vn.approval_views.retain(|id, _| effective.contains(id));
        }
        self.virtual_network = history.virtual_network;
        self.virtual_network.qualified_roots = current;
        if pending.len() > MAX_PENDING_VIRTUAL {
            first_error.get_or_insert(PolicyError::History);
        }
        self.pending_virtual = pending
            .into_iter()
            .take(MAX_PENDING_VIRTUAL)
            .map(|id| (id, candidates.remove(&id).expect("known pending record")))
            .collect();
        self.virtual_history = verified
            .into_iter()
            .map(|id| (id, candidates.remove(&id).expect("known verified record")))
            .collect();
    }

    fn accept_virtual_header(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        header: &Header<Extension>,
    ) -> Result<(), PolicyError> {
        Self::validate_header(anchor, header)?;
        let nodes = auth
            .nodes_at(&header.extensions.management)
            .map_err(|_| PolicyError::History)?;
        self.accept_virtual_network(anchor, auth, header, &nodes)?;
        self.management
            .insert(header.hash(), header.extensions.management.clone());
        Ok(())
    }

    fn pack_records(&mut self) {
        self.project_packing(true);
    }

    fn project_packing(&mut self, materialize: bool) {
        let compact = self.signed_record_count() > MAX_RECORDS - EMERGENCY_SLOTS;
        let mut records = Packing::new(materialize);
        let heads: BTreeSet<_> = self.declarations.values().map(|d| d.revision).collect();
        for record in &self.legacy_records {
            if compact && record.declaration.is_some_and(|id| !heads.contains(&id)) {
                records.witness(&record.bytes);
            } else {
                records.flush();
                records.plain(&record.bytes);
            }
        }
        records.flush();
        for history in self.rules.values() {
            for record in history.records.values() {
                if compact {
                    records.witness(&record.bytes);
                } else {
                    records.plain(&record.bytes);
                }
            }
        }
        records.flush();
        let virtual_start = (records.slots, records.bytes);
        let vn = &self.virtual_network;
        let mut heads: BTreeSet<_> = vn.pool.frontier.keys().copied().collect();
        heads.extend(
            vn.claims
                .values()
                .flat_map(|register| register.frontier.keys().copied()),
        );
        heads.extend(
            vn.virtual_rules
                .values()
                .flat_map(|register| register.frontier.keys().copied()),
        );
        heads.extend(
            vn.subnet_rules
                .values()
                .flat_map(|register| register.frontier.keys().copied()),
        );
        for (&id, offer) in &vn.offers {
            if offer.withdrawals.is_empty() {
                heads.insert(id);
            }
            heads.extend(offer.withdrawals.first().copied());
            heads.extend(offer.approvals.frontier.keys().copied());
        }
        for (&id, record) in &self.virtual_history {
            if compact && !heads.contains(&id) {
                records.witness(&record.bytes);
            } else {
                records.plain(&record.bytes);
            }
        }
        records.flush();
        if records.slots > MAX_RECORDS - EMERGENCY_SLOTS && virtual_start.0 < records.slots {
            // A wide concurrent frontier can use most of the entry budget
            // by itself. Keep every head, packing rather than dropping it.
            let mut packed = Packing::new(materialize);
            for record in self.virtual_history.values() {
                packed.witness(&record.bytes);
            }
            packed.flush();
            if virtual_start.0 + packed.slots < records.slots {
                records.slots = virtual_start.0 + packed.slots;
                records.bytes = virtual_start.1 + packed.bytes;
                if let (Some(output), Some(tail)) = (&mut records.output, packed.output) {
                    output.truncate(virtual_start.0);
                    output.extend(tail);
                }
            }
        }
        self.packed_cost = (records.slots, records.bytes);
        if let Some(output) = records.output {
            self.records = Arc::new(output);
        }
    }

    fn history_fits(&self) -> bool {
        self.packed_cost.0 <= MAX_RECORDS && self.history_bytes() <= MAX_HISTORY_BYTES
    }

    fn history_bytes(&self) -> usize {
        self.packed_cost.1
    }

    fn legacy_tightens(&self, action: &ServiceAction, auth: &ManagementAuth) -> bool {
        match action {
            ServiceAction::EndGuest { invitation } => self
                .guests
                .get(invitation)
                .is_some_and(|g| self.invitation_live(g, auth, now())),
            ServiceAction::Declare {
                provider,
                service,
                enabled: false,
                ..
            } => self
                .declarations
                .get(&(*provider, *service))
                .is_some_and(|d| d.enabled),
            _ => false,
        }
    }

    fn closes_rule_access(
        &self,
        (provider, service): RuleKey,
        next: &RuleHistory,
        auth: &ManagementAuth,
    ) -> bool {
        let Some(current) = self.rules.get(&(provider, service)) else {
            return false;
        };
        let old = &*current.reduced;
        let rule = &*next.reduced;
        // A conflict may be resolved to its existing restrictive projection
        // even at the reserve boundary. A redundant single-head edit cannot.
        if current.heads.len() > next.heads.len() && old == rule {
            return true;
        }
        if (!old.members && rule.members) || (!old.guests && rule.guests) {
            return false;
        }
        let allowed = |r: &ServiceRule| {
            r.allowed
                .difference(&r.denied)
                .filter(|peer| self.virtual_network.member(**peer))
                .copied()
                .collect::<BTreeSet<_>>()
        };
        let denied_members = |r: &ServiceRule| {
            r.denied
                .iter()
                .filter(|peer| self.virtual_network.member(**peer))
                .copied()
                .collect::<BTreeSet<_>>()
        };
        let (before, after) = (allowed(old), allowed(rule));
        let mut shrinks = (old.guests && !rule.guests) || (old.members && !rule.members);
        if old.members && rule.members {
            let (before_denied, after_denied) = (denied_members(old), denied_members(rule));
            if !before_denied.is_subset(&after_denied) {
                return false;
            }
            shrinks |= before_denied != after_denied;
        } else if !old.members && !rule.members {
            if !after.is_subset(&before) {
                return false;
            }
            shrinks |= before != after;
        } else {
            // Transitioning from `members: true` to `members: false`: any peer kept in `after`
            // must not have been explicitly denied under `old`.
            if after.iter().any(|peer| old.denied.contains(peer)) {
                return false;
            }
        }
        let now = now();
        for guest in self
            .guests
            .values()
            .filter(|g| g.status.provider == provider && g.status.service == service)
        {
            let before = Self::live_under_rule(guest, auth, now, old);
            let after = Self::live_under_rule(guest, auth, now, rule);
            if !before && after {
                return false;
            }
            shrinks |= before && !after;
        }
        shrinks
    }

    /// Keep a close operation encodable for every live object. A wide
    /// register costs more bytes to close; provider receipts cost a second
    /// slot. Use the maximum legacy envelope for management heads and framing.
    fn reserved_cost(&self) -> (usize, usize) {
        let mut slots = 0;
        let mut bytes = 0;
        let mut reserve = |heads: usize, n: usize| {
            slots += n;
            bytes += MAX_RECORD_BYTES * n + 40 * heads;
        };
        for guest in self.guests.values() {
            if !guest.status.ended {
                reserve(0, 1);
            }
        }
        for d in self.declarations.values() {
            if d.enabled {
                reserve(0, 1);
            }
        }
        let vn = &self.virtual_network;
        let receipted: BTreeSet<_> = self
            .virtual_history
            .values()
            .filter_map(|r| match r.header.extensions.command {
                ServiceAction::RevocationReceipt { revocation, .. } => Some(revocation),
                _ => None,
            })
            .collect();
        for r in vn.virtual_rules.values().chain(vn.subnet_rules.values()) {
            if r.frontier
                .values()
                .any(|effect| *effect == Some(VnRuleEffect::Allow))
            {
                reserve(r.frontier.len(), 2);
            }
            for (id, effect) in &r.frontier {
                if *effect == Some(VnRuleEffect::Deny) && !receipted.contains(id) {
                    reserve(0, 1);
                }
            }
        }
        for offer in vn.offers.values() {
            if offer.withdrawals.is_empty() {
                reserve(offer.approvals.frontier.len() + 1, 1);
            }
            if offer.approvals.frontier.values().any(Option::is_some) {
                reserve(offer.approvals.frontier.len() + 1, 2);
            }
            for (id, revision) in &offer.approvals.frontier {
                if revision.is_none() && !receipted.contains(id) {
                    reserve(0, 1);
                }
            }
        }
        for history in self.rules.values() {
            let cost = history.closing_cost();
            slots += cost.0;
            bytes += cost.1;
        }
        (slots, bytes)
    }

    fn budget_deficit(&self) -> (usize, usize) {
        self.deficit_with(self.reserved_cost())
    }

    fn deficit_with(&self, (slots, bytes): (usize, usize)) -> (usize, usize) {
        (
            (self.packed_cost.0 + slots).saturating_sub(MAX_RECORDS),
            (self.history_bytes() + bytes).saturating_sub(MAX_HISTORY_BYTES),
        )
    }

    fn has_revocation_budget(&self) -> bool {
        self.budget_deficit() == (0, 0) && self.frontiers_encodable()
    }

    fn frontiers_encodable(&self) -> bool {
        self.rules.values().all(|h| h.heads.len() <= MAX_RECORDS)
            && self
                .virtual_network
                .virtual_rules
                .values()
                .chain(self.virtual_network.subnet_rules.values())
                .all(|r| r.frontier.len() <= MAX_RECORDS)
            && self
                .virtual_network
                .offers
                .values()
                .all(|o| o.approvals.frontier.len() + o.withdrawals.len() < MAX_RECORDS)
    }

    fn can_pay_close(&self, before: &Self) -> bool {
        let (slots, bytes) = self.budget_deficit();
        let (old_slots, old_bytes) = before.budget_deficit();
        self.history_fits()
            && slots <= old_slots
            && bytes <= old_bytes
            && self.frontiers_encodable()
    }

    fn emergency_closure(&self, root: Hash, base: &Self) -> Option<BTreeSet<Hash>> {
        let mut needed = BTreeSet::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if base.virtual_history.contains_key(&id) || !needed.insert(id) {
                continue;
            }
            let e = &self.virtual_history.get(&id)?.header.extensions;
            for parent in e.parents() {
                if base.virtual_history.contains_key(&parent) {
                    continue;
                }
                let p = &self.virtual_history.get(&parent)?.header.extensions.command;
                let same = e.command.can_carry_virtual_history(p, parent);
                let binding = match (&e.command, p) {
                    (
                        ServiceAction::SetSubnetRule {
                            provider,
                            route_id,
                            site_id: Some(site),
                            approved_prefix: Some(prefix),
                            ..
                        },
                        ServiceAction::ApproveSubnetOffer {
                            offer_id,
                            route_id: route,
                            site_id: approved_site,
                            ..
                        },
                    ) => {
                        (site, route_id) == (approved_site, route)
                            && self.virtual_network.offers.get(offer_id).is_some_and(|o| {
                                (o.record.provider, o.record.prefix) == (*provider, *prefix)
                            })
                    }
                    (ServiceAction::RevocationReceipt { revocation, .. }, _) => {
                        *revocation == parent
                    }
                    _ => false,
                };
                if !same && !binding {
                    return None;
                }
                stack.push(parent);
            }
        }
        Some(needed)
    }

    fn virtual_tightens(&self, command: &ServiceAction, e: &Extension, full: &Self) -> bool {
        use ServiceAction::*;
        let vn = &self.virtual_network;
        match command {
            SetVirtualNetworkPool { ipv4, ipv6_ula } => {
                // A genesis emergency pool replacement must not displace
                // prepaid closes or be used as an unlimited reserve writer.
                vn.pool.frontier.is_empty()
                    && self.virtual_network_pool()
                        != (VirtualNetworkPool {
                            ipv4: *ipv4,
                            ipv6_ula: *ipv6_ula,
                        })
            }
            RevocationReceipt { revocation, .. } => !self.virtual_history.values().any(|r| {
                matches!(r.header.extensions.command,
                RevocationReceipt { revocation: old, .. } if old == *revocation)
            }),
            WithdrawSubnetOffer { offer_id, .. } | RevokeSubnetOffer { offer_id } => {
                let Some(offer) = vn.offers.get(offer_id) else {
                    return false;
                };
                let parents: Vec<_> = e.parents().collect();
                let signed = full.virtual_network.approval_view(&parents);
                if matches!(command, WithdrawSubnetOffer { .. }) {
                    offer.withdrawals.is_empty()
                        && signed.get(offer_id).is_none_or(|h| !h.withdrawn)
                } else {
                    signed.get(offer_id).is_some_and(|h| {
                        h.versions
                            .iter()
                            .any(|v| offer.approvals.frontier.get(v).is_some_and(Option::is_some))
                    })
                }
            }
            SetVirtualIpRule {
                provider,
                peer,
                selector,
                ..
            } => Self::closes_rule(
                vn.virtual_rules.get(&(*provider, *peer, *selector)),
                e,
                full,
            ),
            SetSubnetRule {
                provider,
                route_id,
                site_id: Some(site),
                approved_prefix: Some(prefix),
                peer,
                sub_prefix,
                selector,
                ..
            } => Self::closes_rule(
                vn.subnet_rules.get(&(
                    *provider,
                    route_id.clone(),
                    *site,
                    *prefix,
                    *peer,
                    *sub_prefix,
                    *selector,
                )),
                e,
                full,
            ),
            _ => false,
        }
    }

    fn closes_rule(
        reg: Option<&CausalRegister<Option<VnRuleEffect>>>,
        e: &Extension,
        full: &Self,
    ) -> bool {
        let Some(reg) = reg else {
            return false;
        };
        let observed = full.virtual_network.ancestors(e.parents());
        if reg.frontier.values().copied().flatten().max() != Some(VnRuleEffect::Allow) {
            return false;
        }
        // A signed clear of a Deny is never an emergency even when another
        // branch has since superseded that Deny with an Allow.
        let mut writes: BTreeSet<_> = observed
            .iter()
            .copied()
            .filter(|id| {
                e.command.can_carry_virtual_history(
                    &full.virtual_history[id].header.extensions.command,
                    *id,
                )
            })
            .collect();
        let covered = full.virtual_network.ancestors(
            writes
                .iter()
                .flat_map(|id| full.virtual_network.parents[id].iter().copied()),
        );
        writes.retain(|id| !covered.contains(id));
        let signed_effect = writes
            .iter()
            .filter_map(
                |id| match &full.virtual_history[id].header.extensions.command {
                    ServiceAction::SetVirtualIpRule { effect, .. }
                    | ServiceAction::SetSubnetRule { effect, .. } => *effect,
                    _ => None,
                },
            )
            .max();
        if signed_effect != Some(VnRuleEffect::Allow) {
            return false;
        }
        match e.command {
            ServiceAction::SetVirtualIpRule { effect: None, .. }
            | ServiceAction::SetSubnetRule { effect: None, .. } => reg
                .frontier
                .iter()
                .filter(|(_, v)| **v == Some(VnRuleEffect::Allow))
                .all(|(id, _)| observed.contains(id)),
            _ => true,
        }
    }

    fn spends_reserve(&self, (slots, bytes): (usize, usize)) -> bool {
        let (next_slots, next_bytes) = self.packed_cost;
        (next_slots > MAX_RECORDS - EMERGENCY_SLOTS && (next_slots > slots || next_bytes > bytes))
            || (next_bytes > MAX_HISTORY_BYTES - EMERGENCY_BYTES && next_bytes > bytes)
    }

    fn accept_virtual_network(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        header: &Header<Extension>,
        nodes: &[(VerifyingKey, Access)],
    ) -> Result<(), PolicyError> {
        use ServiceAction::*;
        let id = header.hash();
        let e = &header.extensions;
        let actor = header.verifying_key;
        if header.version != 1
            || !auth.header_by_hash(anchor.genesis).is_some_and(|genesis| {
                genesis.verifying_key == anchor.root
                    && matches!(
                        &genesis.extensions.group.action,
                        p2panda_auth::group::GroupAction::Create { .. }
                    )
            })
            || !auth.covers(&e.management, &[anchor.genesis])
        {
            return Err(PolicyError::Rejected);
        }
        // Header::decode has already verified the signature. The root is
        // intentionally excluded from nodes_at; its custody role is separate.
        let (authority, peer) = e
            .command
            .virtual_authority()
            .expect("virtual network action");
        let member = |key| nodes.iter().any(|(id, _)| *id == key);
        let admin = || nodes.contains(&(actor, Access::manage()));
        let allowed = match authority {
            VirtualAuthority::Genesis => actor == anchor.root,
            VirtualAuthority::Provider(owner) => owner == actor && member(owner),
            VirtualAuthority::Administrator => admin(),
            VirtualAuthority::MemberOrAdministrator(target) => {
                member(target) && (actor == target || admin())
            }
        };
        if !allowed || peer.is_some_and(|peer| !member(peer)) {
            return Err(PolicyError::Rejected);
        }

        let parents = e.parents().collect::<Vec<_>>();
        let vn = &mut self.virtual_network;
        for parent in &parents {
            if !vn.parents.contains_key(parent) {
                return Err(PolicyError::History);
            }
            let required = self.management.get(parent).ok_or(PolicyError::History)?;
            if !auth.covers(&e.management, required) {
                return Err(PolicyError::Rejected);
            }
        }
        let mut approval_view = vn.approval_view(&parents);
        match &e.command {
            SetVirtualNetworkPool { ipv4, ipv6_ula } => {
                let pool = VirtualNetworkPool {
                    ipv4: *ipv4,
                    ipv6_ula: *ipv6_ula,
                };
                pool.validate().map_err(|_| PolicyError::Rejected)?;
                let observed = vn.superseded(Some(&vn.pool), &parents);
                vn.pool.write(id, &observed, pool);
            }
            ClaimVirtualIpConflict { peer, salt } => {
                let observed = vn.superseded(vn.claims.get(peer), &parents);
                vn.claims.entry(*peer).or_default().write(
                    id,
                    &observed,
                    ConflictClaim { salt: *salt },
                );
            }
            SetVirtualIpRule {
                provider,
                peer,
                selector,
                effect,
            } => {
                selector.validate().map_err(|_| PolicyError::Rejected)?;
                let key = (*provider, *peer, *selector);
                let observed = vn.superseded(vn.virtual_rules.get(&key), &parents);
                vn.virtual_rules
                    .entry(key)
                    .or_default()
                    .write(id, &observed, *effect);
            }
            AdvertiseSubnetOffer {
                provider,
                prefix,
                site_label,
                backup_for_route_id,
                priority,
                label,
            } => {
                if !validate_subnet_offer_fields(
                    *prefix,
                    site_label.as_deref(),
                    backup_for_route_id.as_deref(),
                    label.as_deref(),
                ) {
                    return Err(PolicyError::Rejected);
                }
                vn.offers.insert(
                    id,
                    SubnetOffer {
                        record: SubnetOfferRecord {
                            offer_id: id,
                            provider: *provider,
                            prefix: *prefix,
                            site_label: site_label.clone(),
                            backup_for_route_id: backup_for_route_id.clone(),
                            priority: *priority,
                            label: label.clone(),
                            withdrawn: false,
                            approval: None,
                            conflicted: false,
                        },
                        withdrawals: BTreeSet::new(),
                        approvals: CausalRegister::default(),
                        approval_history: BTreeMap::new(),
                    },
                );
            }
            WithdrawSubnetOffer { provider, offer_id } => {
                let offer = vn.offers.get_mut(offer_id).ok_or(PolicyError::History)?;
                if offer.record.provider != *provider {
                    return Err(PolicyError::Rejected);
                }
                offer.withdrawals.insert(id);
                Arc::make_mut(&mut approval_view)
                    .entry(*offer_id)
                    .or_default()
                    .withdrawn = true;
            }
            ApproveSubnetOffer {
                offer_id,
                route_id,
                site_id,
                priority,
                backup_for_route_id,
            } => {
                let offer = vn.offers.get(offer_id).ok_or(PolicyError::History)?;
                if !valid_route_id(route_id)
                    || *site_id != derive_site_id(&anchor, route_id)
                    || !member(offer.record.provider)
                    || backup_for_route_id != &offer.record.backup_for_route_id
                    || backup_for_route_id.as_ref().is_some_and(|r| r != route_id)
                    || approval_view.get(offer_id).is_some_and(|h| h.withdrawn)
                {
                    return Err(PolicyError::Rejected);
                }
                let renewing = approval_view.get(offer_id).is_some_and(|h| {
                    effective_approval(h.versions.iter().map(|id| &offer.approval_history[id]))
                        .is_some_and(|v| v.route_id == *route_id && v.site_id == *site_id)
                });
                let mut target = false;
                for (other_id, heads) in approval_view
                    .iter()
                    .filter(|(other, h)| **other != *offer_id && !h.withdrawn)
                {
                    let other = &vn.offers[other_id];
                    for a in heads
                        .versions
                        .iter()
                        .filter_map(|v| other.approval_history[v].as_ref())
                    {
                        if a.route_id == *route_id || a.site_id == *site_id {
                            if (a.route_id.as_str(), a.site_id, other.record.prefix)
                                != (route_id.as_str(), *site_id, offer.record.prefix)
                                || (e.version == 2
                                    && backup_for_route_id.is_none()
                                    && (a.backup_for_route_id.is_none() || !renewing))
                            {
                                return Err(PolicyError::Rejected);
                            }
                            target |= effective_approval(
                                heads.versions.iter().map(|v| &other.approval_history[v]),
                            )
                            .is_some();
                        }
                    }
                }
                if backup_for_route_id.is_some() && !target {
                    return Err(PolicyError::Rejected);
                }
                let approval = Some(SubnetApproval {
                    route_id: route_id.clone(),
                    site_id: *site_id,
                    priority: *priority,
                    backup_for_route_id: backup_for_route_id.clone(),
                });
                let heads = Arc::make_mut(&mut approval_view)
                    .entry(*offer_id)
                    .or_default();
                let offer = vn.offers.get_mut(offer_id).expect("known offer");
                offer.approvals.write(id, &heads.versions, approval.clone());
                heads.versions = BTreeSet::from([id]);
                offer.approval_history.insert(id, approval);
            }
            RevokeSubnetOffer { offer_id } => {
                let heads = Arc::make_mut(&mut approval_view)
                    .entry(*offer_id)
                    .or_default();
                let offer = vn.offers.get_mut(offer_id).ok_or(PolicyError::History)?;
                offer.approvals.write(id, &heads.versions, None);
                heads.versions = BTreeSet::from([id]);
                offer.approval_history.insert(id, None);
            }
            SetSubnetRule {
                provider,
                route_id,
                site_id,
                approved_prefix,
                peer,
                sub_prefix,
                selector,
                effect,
            } => {
                selector.validate().map_err(|_| PolicyError::Rejected)?;
                if !valid_route_id(route_id) || sub_prefix.is_some_and(|p| !p.is_unicast_route()) {
                    return Err(PolicyError::Rejected);
                }
                match (site_id, approved_prefix) {
                    // Legacy records retain their digest but confer no rights.
                    (None, None) => {}
                    (Some(site), Some(prefix))
                        if sub_prefix.is_none_or(|p| p.is_subnet_of(prefix))
                            && approval_view.iter().any(|(id, h)| {
                                let o = &vn.offers[id];
                                !h.withdrawn
                                    && o.record.provider == *provider
                                    && o.record.prefix == *prefix
                                    && effective_approval(
                                        h.versions.iter().map(|v| &o.approval_history[v]),
                                    )
                                    .is_some_and(|a| a.route_id == *route_id && a.site_id == *site)
                            }) =>
                    {
                        let key = (
                            *provider,
                            route_id.clone(),
                            *site,
                            *prefix,
                            *peer,
                            *sub_prefix,
                            *selector,
                        );
                        let observed = vn.superseded(vn.subnet_rules.get(&key), &parents);
                        vn.subnet_rules
                            .entry(key)
                            .or_default()
                            .write(id, &observed, *effect);
                    }
                    _ => return Err(PolicyError::Rejected),
                }
            }
            RevocationReceipt {
                provider,
                revocation,
            } => {
                if parents.as_slice() != [*revocation]
                    || vn.revocation_owners.get(revocation) != Some(provider)
                {
                    return Err(PolicyError::Rejected);
                }
            }
            _ => unreachable!("not a virtual network action"),
        }
        if let Some(owner) = vn.revocation_owner(&e.command) {
            vn.revocation_owners.insert(id, owner);
        }
        vn.approval_views.insert(id, approval_view);
        vn.parents.insert(id, parents);
        Ok(())
    }

    fn validate_current_authority(
        &self,
        auth: &ManagementAuth,
        bytes: &[u8],
    ) -> Result<(), PolicyError> {
        let header = Header::<Extension>::decode(bytes)?;
        let e = &header.extensions;
        let actor = header.verifying_key;
        let provider = match &e.command {
            ServiceAction::Declare { provider, .. }
            | ServiceAction::InviteGuest { provider, .. } => *provider,
            ServiceAction::BindGuest { invitation, .. }
            | ServiceAction::EndGuest { invitation } => {
                let guest = self.guests.get(invitation).ok_or(PolicyError::History)?;
                if matches!(e.command, ServiceAction::EndGuest { .. })
                    && guest.status.guest == Some(actor)
                {
                    return Ok(());
                }
                guest.status.provider
            }
            _ => unreachable!("virtual records use virtual authority"),
        };
        Self::check_manager(auth, actor, provider, &e.management)
    }

    fn current_rule_authority(auth: &ManagementAuth, header: &Header<Extension>) -> bool {
        let e = &header.extensions;
        matches!(e.command, ServiceAction::SetRule { provider, .. }
            if Self::check_manager(auth, header.verifying_key, provider, &e.management).is_ok())
    }

    fn check_manager(
        auth: &ManagementAuth,
        actor: VerifyingKey,
        provider: VerifyingKey,
        management: &[Hash],
    ) -> Result<(), PolicyError> {
        if !auth.nodes().iter().any(|(id, _)| *id == provider) {
            return Err(PolicyError::Rejected);
        }
        let administrator = actor != provider;
        let origin = auth
            .authorization_origin_at(actor, management, administrator)
            .ok_or(PolicyError::Rejected)?;
        let valid = if administrator {
            auth.administrator_authorization_valid(origin, actor)
        } else {
            auth.membership_authorization_valid(origin, actor)
        };
        if !valid {
            return Err(PolicyError::Rejected);
        }
        Ok(())
    }
    fn accept(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        bytes: &[u8],
    ) -> Result<(), PolicyError> {
        let header = Header::<Extension>::decode(bytes)?;
        self.accept_decoded(anchor, auth, bytes, &header)
    }

    fn validate_header(
        anchor: NetworkAnchor,
        header: &Header<Extension>,
    ) -> Result<(), PolicyError> {
        let e = &header.extensions;
        e.command.validate_guest_scope()?;
        e.check_frontier()?;
        if header.size() as usize > MAX_RECORD_BYTES + 40 * e.parents().count() {
            return Err(PolicyError::History);
        }
        if !e.command.is_virtual_network()
            && !matches!(e.command, ServiceAction::SetRule { .. })
            && e.parents().next().is_some()
        {
            return Err(PolicyError::Rejected);
        }
        if !(e.version == 1
            || e.version == 2 && matches!(e.command, ServiceAction::ApproveSubnetOffer { .. }))
            || e.anchor != anchor
            || header.payload_size != 0
            || header.seq_num != 0
            || header.backlink.is_some()
        {
            return Err(PolicyError::Rejected);
        }
        Ok(())
    }

    fn accept_decoded(
        &mut self,
        anchor: NetworkAnchor,
        auth: &ManagementAuth,
        bytes: &[u8],
        header: &Header<Extension>,
    ) -> Result<(), PolicyError> {
        let id = header.hash();
        if self.ids.contains(&id) {
            return Ok(());
        }
        Self::validate_header(anchor, header)?;
        let e = &header.extensions;
        let nodes = auth
            .nodes_at(&e.management)
            .map_err(|_| PolicyError::History)?;
        let predecessor = match &e.command {
            ServiceAction::Declare { previous, .. } => *previous,
            ServiceAction::BindGuest { invitation, .. } => Some(*invitation),
            ServiceAction::EndGuest { invitation } => Some(
                self.guests
                    .get(invitation)
                    .ok_or(PolicyError::History)?
                    .end_predecessor(),
            ),
            ServiceAction::InviteGuest { .. } => None,
            _ => unreachable!("virtual action already handled"),
        };
        if let Some(previous) = predecessor {
            let required = self.management.get(&previous).ok_or(PolicyError::History)?;
            if !auth.covers(&e.management, required) {
                return Err(PolicyError::Rejected);
            }
        }
        let member = |node| nodes.iter().any(|(id, _)| *id == node);
        let manager = |provider| {
            member(provider)
                && (header.verifying_key == provider
                    || nodes.contains(&(header.verifying_key, Access::manage())))
        };
        if let ServiceAction::EndGuest { invitation } = &e.command {
            let entry = self
                .guests
                .get_mut(invitation)
                .ok_or(PolicyError::History)?;
            if Some(header.verifying_key) != entry.status.guest && !manager(entry.status.provider) {
                return Err(PolicyError::Rejected);
            }
            // Termination is idempotent per invitation: keep at most one
            // EndGuest record and converge concurrent valid terminations by
            // choosing the lexicographically smallest record ID.
            if let Some(existing_end) = entry.ended_by {
                if id.as_bytes() < existing_end.as_bytes() {
                    let slot = self
                        .legacy_records
                        .iter_mut()
                        .find(|record| Hash::digest(&*record.bytes) == existing_end)
                        .ok_or(PolicyError::History)?;
                    *slot = LegacyRecord::new(bytes, header);
                    self.ids.remove(&existing_end);
                    self.management.remove(&existing_end);
                    self.ids.insert(id);
                    self.management.insert(id, e.management.clone());
                    entry.ended_by = Some(id);
                    entry.revision = id;
                }
                return Ok(());
            }
            entry.status.ended = true;
            entry.ended_by = Some(id);
            entry.revision = id;
            self.ids.insert(id);
            self.management.insert(id, e.management.clone());
            self.legacy_records.push(LegacyRecord::new(bytes, header));
            return Ok(());
        }
        match &e.command {
            ServiceAction::Declare {
                provider,
                service,
                previous,
                capable,
                enabled,
            } => {
                if header.verifying_key != *provider || !member(*provider) || *enabled && !*capable
                {
                    return Err(PolicyError::Rejected);
                }
                if self.declaration(*provider, *service).map(|d| d.revision) != *previous {
                    return Err(PolicyError::StaleRevision);
                }
                self.declarations.insert(
                    (*provider, *service),
                    ServiceDeclaration {
                        provider: *provider,
                        service: *service,
                        revision: id,
                        capable: *capable,
                        enabled: *enabled,
                    },
                );
            }
            ServiceAction::InviteGuest {
                provider,
                service,
                token_hash,
                created,
                expires,
            } => {
                if !service.guest_supported()
                    || !manager(*provider)
                    || *expires <= *created
                    || *expires > i64::MAX as u64
                {
                    return Err(PolicyError::Rejected);
                }
                self.guests.insert(
                    id,
                    Guest {
                        status: GuestStatus {
                            invitation: id,
                            issuer: header.verifying_key,
                            provider: *provider,
                            service: *service,
                            created: *created,
                            expires: *expires,
                            guest: None,
                            ended: false,
                        },
                        token_hash: *token_hash,
                        authority: auth
                            .authorization_origin_at(
                                header.verifying_key,
                                &e.management,
                                header.verifying_key != *provider,
                            )
                            .ok_or(PolicyError::Rejected)?,
                        binding: None,
                        ended_by: None,
                        revision: id,
                    },
                );
            }
            ServiceAction::BindGuest { invitation, guest } => {
                let entry = self
                    .guests
                    .get_mut(invitation)
                    .ok_or(PolicyError::History)?;
                if header.verifying_key != entry.status.issuer
                    || !manager(entry.status.provider)
                    || entry.status.ended
                    || entry.status.guest.is_some()
                    || member(*guest)
                {
                    return Err(PolicyError::Rejected);
                }
                entry.status.guest = Some(*guest);
                entry.binding = Some(id);
                entry.revision = id;
            }
            _ => unreachable!("guest termination and virtual actions already handled"),
        }
        self.ids.insert(id);
        self.management.insert(id, e.management.clone());
        self.legacy_records.push(LegacyRecord::new(bytes, header));
        Ok(())
    }
    pub fn redeem(
        &self,
        invitation: Hash,
        token: &[u8; 32],
        guest: VerifyingKey,
        auth: &ManagementAuth,
        now: u64,
    ) -> Result<bool, PolicyError> {
        let entry = self.guests.get(&invitation).ok_or(PolicyError::Rejected)?;
        if entry.token_hash != Hash::digest(token)
            || !self.invitation_live(entry, auth, now)
            || match entry.status.guest {
                Some(bound) => bound != guest,
                None => {
                    self.rules
                        .get(&(entry.status.provider, entry.status.service))
                        .is_none_or(|h| h.reduced.denied.contains(&guest))
                        || auth.target_access(guest).is_some()
                        || auth.known_removed(guest)
                }
            }
        {
            return Err(PolicyError::Rejected);
        }
        Ok(entry.status.guest.is_none())
    }
    fn invitation_live(&self, entry: &Guest, auth: &ManagementAuth, now: u64) -> bool {
        self.rules
            .get(&(entry.status.provider, entry.status.service))
            .is_some_and(|history| Self::live_under_rule(entry, auth, now, &history.reduced))
    }

    fn live_under_rule(entry: &Guest, auth: &ManagementAuth, now: u64, rule: &ServiceRule) -> bool {
        let s = &entry.status;
        // Losing the issuing role or membership invalidates its old invitations.
        let issuer_live = if s.issuer == s.provider {
            auth.membership_authorization_valid(entry.authority, s.issuer)
        } else {
            auth.administrator_authorization_valid(entry.authority, s.issuer)
        };
        !s.ended
            && now < s.expires
            && issuer_live
            && auth.target_access(s.provider).is_some()
            && rule.guests
            && s.guest.is_none_or(|guest| {
                // Removing a member cannot bring an old guest grant back to life.
                !rule.denied.contains(&guest)
                    && auth.target_access(guest).is_none()
                    && !auth.known_removed(guest)
            })
    }
    pub fn guest_access(
        &self,
        provider: VerifyingKey,
        service: Service,
        guest: VerifyingKey,
        auth: &ManagementAuth,
        now: u64,
    ) -> bool {
        if !service.guest_supported() {
            return false;
        }
        self.guests.values().any(|entry| {
            entry.status.provider == provider
                && entry.status.service == service
                && entry.status.guest == Some(guest)
                && self.invitation_live(entry, auth, now)
        })
    }
    pub fn allows(
        &self,
        provider: VerifyingKey,
        service: Service,
        peer: VerifyingKey,
        auth: &ManagementAuth,
        now: u64,
    ) -> bool {
        if auth.target_access(provider).is_none() {
            return false;
        }
        if auth.target_access(peer).is_some() {
            self.rules
                .get(&(provider, service))
                .is_some_and(|h| h.reduced.allows_member(peer))
        } else {
            self.guest_access(provider, service, peer, auth, now)
        }
    }
}

pub fn now() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() / 1000.0) as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{
        GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };

    fn test_auth(root: &SigningKey, provider: &SigningKey) -> (NetworkAnchor, ManagementAuth) {
        let header = Header::<ManagementExtension>::builder()
            .build(
                root,
                ManagementExtension {
                    version: 1,
                    log_id: [1; 16],
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        action: GroupAction::Create {
                            initial_members: vec![
                                (
                                    GroupMember::Individual(root.verifying_key()),
                                    Access::manage(),
                                ),
                                (
                                    GroupMember::Individual(provider.verifying_key()),
                                    Access::manage(),
                                ),
                            ],
                        },
                        dependencies: vec![],
                    },
                },
            )
            .encode();
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&header),
        };
        let mut auth = ManagementAuth::new(anchor);
        auth.accept(&header).unwrap();
        (anchor, auth)
    }

    #[test]
    fn guest_consumer_fit_does_not_change_protocol_support_or_bind_the_invitation() {
        let provider = SigningKey::generate();
        let guest = SigningKey::generate().verifying_key();
        let (anchor, auth) = test_auth(&SigningKey::generate(), &provider);
        let provider_id = provider.verifying_key();
        let address = iroh::EndpointAddr::new(
            iroh_base::EndpointId::from_bytes(provider_id.as_bytes()).unwrap(),
        );
        for service in [Service::Clipboard, Service::TcpForward] {
            let ledger = ServiceLedger::for_network(anchor);
            let rule = ledger
                .author(
                    anchor,
                    &auth,
                    &provider,
                    ServiceAction::SetRule {
                        provider: provider_id,
                        service,
                        previous: None,
                        rule: ServiceRule {
                            guests: true,
                            ..Default::default()
                        },
                    },
                )
                .unwrap();
            let ledger = ledger.merge(anchor, &auth, &[rule]).unwrap();
            let token = [7; 32];
            let record = ledger
                .author(
                    anchor,
                    &auth,
                    &provider,
                    ServiceAction::InviteGuest {
                        provider: provider_id,
                        service,
                        token_hash: Hash::digest(token),
                        created: 1,
                        expires: 60,
                    },
                )
                .unwrap();
            let ledger = ledger
                .merge(anchor, &auth, std::slice::from_ref(&record))
                .unwrap();
            let invitation = GuestInvitation {
                anchor,
                issuer: address.clone(),
                provider: address.clone(),
                bootstrap: Default::default(),
                record,
                token,
            };
            let link = invitation.text().unwrap();
            let invitation = GuestInvitation::decode(link.as_bytes()).unwrap();

            let limited = invitation
                .consumer_scope(|s| s == Service::TcpForward)
                .unwrap();
            assert_eq!(
                limited.map(|scope| scope.service),
                (service == Service::TcpForward).then_some(service)
            );
            let capable = invitation.consumer_scope(|_| true).unwrap().unwrap();
            assert_eq!(capable.service, service);
            assert_eq!(capable.expires, 60);
            assert!(
                ledger
                    .redeem(invitation.id(), &token, guest, &auth, 2)
                    .unwrap()
            );
            assert!(
                ledger
                    .redeem(invitation.id(), &token, guest, &auth, 60)
                    .is_err()
            );
        }
    }

    #[test]
    fn notification_invitation_and_guest_rule_rejected_on_author_and_merge() {
        let signer = SigningKey::generate();
        let other = SigningKey::generate();
        let (anchor, auth) = test_auth(&other, &signer);
        let ledger = ServiceLedger::default();
        let provider = signer.verifying_key();
        let service = Service::Notifications;
        assert_eq!(serde_json::to_value(service).unwrap(), "notifications");
        assert!(!service.guest_supported());
        for command in [
            ServiceAction::InviteGuest {
                provider,
                service,
                token_hash: Hash::digest([7u8; 32]),
                created: 1,
                expires: 2,
            },
            ServiceAction::SetRule {
                provider,
                service,
                previous: None,
                rule: ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            },
        ] {
            assert!(matches!(
                ledger.author(anchor, &auth, &signer, command.clone()),
                Err(PolicyError::Rejected)
            ));
            let bytes = Header::<Extension>::builder()
                .build(
                    &signer,
                    Extension {
                        version: 1,
                        anchor,
                        nonce: [1; 16],
                        management: auth.tips(),
                        command,
                        dependencies: vec![],
                        dependency_chunks: None,
                    },
                )
                .encode();
            assert!(ledger.merge(anchor, &auth, &[bytes]).is_err());
        }
    }

    #[test]
    fn old_signed_services_do_not_grant_notifications() {
        use crate::notifications::{Direction, NotificationScope};
        let signer = SigningKey::generate();
        let other = SigningKey::generate();
        let (anchor, mut auth) = test_auth(&SigningKey::generate(), &signer);
        let grant = crate::management_auth::ManagementRecord::author(
            &auth,
            &signer,
            crate::management_action::ManagementAction::AddMember(other.verifying_key()),
            None,
        )
        .unwrap();
        auth.accept(grant.header()).unwrap();
        let provider = signer.verifying_key();
        let mut ledger = ServiceLedger::default();
        let mut history = vec![];
        for service in [
            Service::Files,
            Service::Clipboard,
            Service::TcpForward,
            Service::UdpForward,
            Service::Web,
            Service::Terminal,
            Service::DesktopInput,
            Service::DesktopStream,
        ] {
            let bytes = ledger
                .author(
                    anchor,
                    &auth,
                    &signer,
                    ServiceAction::Declare {
                        provider,
                        service,
                        previous: None,
                        capable: true,
                        enabled: true,
                    },
                )
                .unwrap();
            ledger = ledger
                .merge(anchor, &auth, std::slice::from_ref(&bytes))
                .unwrap();
            history.push(bytes);
        }
        let ledger = ServiceLedger::replay(anchor, &auth, &history).unwrap();
        assert_eq!(ledger.declarations().len(), 8);
        let mut access = ServiceAccess {
            local: provider,
            auth,
            ledger,
        };
        let service = Service::Notifications;
        assert!(access.current_declaration(provider, service).is_none());
        assert_eq!(
            access.ledger.rule(provider, service).rule,
            ServiceRule::default()
        );
        let scope = NotificationScope {
            peer: miocube_types::NodeId::from_bytes(*other.verifying_key().as_bytes()),
            direction: Direction::Provide,
            user_session: miocube_types::notifications::NotificationCounter(1),
            generation: miocube_types::notifications::NotificationCounter(1),
        };
        let consent = miocube_types::notifications::NotificationPreferencesDto {
            enabled: true,
            ..Default::default()
        };
        assert!(access.notification_access(scope, Some(&consent)).is_none());
        let mut rule = ServiceRule::default();
        rule.set_peer_allowed(other.verifying_key(), true);
        for cmd in [
            ServiceAction::Declare {
                provider,
                service,
                previous: None,
                capable: true,
                enabled: true,
            },
            ServiceAction::SetRule {
                provider,
                service,
                previous: None,
                rule,
            },
        ] {
            let record = access
                .ledger
                .author(anchor, &access.auth, &signer, cmd)
                .unwrap();
            access.ledger = access
                .ledger
                .merge(anchor, &access.auth, &[record])
                .unwrap();
        }
        assert!(access.notification_permitted(scope));
        assert!(access.notification_access(scope, None).is_none());
        assert!(
            access
                .notification_access(scope, Some(&Default::default()))
                .is_none()
        );
        assert!(access.notification_access(scope, Some(&consent)).is_some());
        assert!(
            access
                .notification_access(
                    NotificationScope {
                        direction: Direction::Receive,
                        ..scope
                    },
                    Some(&consent)
                )
                .is_none()
        );
    }

    #[test]
    fn guest_contact_keys_must_match_their_distinct_signed_roles() {
        use crate::{management_action::ManagementAction, management_auth::ManagementRecord};

        let issuer = SigningKey::generate();
        let provider = SigningKey::generate();
        let (anchor, mut auth) = test_auth(&SigningKey::generate(), &issuer);
        let grant = ManagementRecord::author(
            &auth,
            &issuer,
            ManagementAction::AddMember(provider.verifying_key()),
            None,
        )
        .unwrap();
        auth.accept(grant.header()).unwrap();
        let token = [7u8; 32];
        let record = ServiceLedger::default()
            .author(
                anchor,
                &auth,
                &issuer,
                ServiceAction::InviteGuest {
                    provider: provider.verifying_key(),
                    service: Service::Files,
                    token_hash: Hash::digest(token),
                    created: 1,
                    expires: 2,
                },
            )
            .unwrap();
        let contact = |key: &SigningKey| {
            serde_json::json!({
                "node": hex::encode(key.verifying_key().as_bytes()),
                "relays": [], "ips": [], "custom": []
            })
        };
        let mut wire = serde_json::json!({
            "anchor": anchor, "record": record, "token": token,
            "issuer": contact(&issuer), "provider": contact(&provider),
            "bootstrap": {"relays": []}
        });
        let decode =
            |wire: &serde_json::Value| GuestInvitation::decode(&serde_json::to_vec(wire).unwrap());
        let guest = decode(&wire).unwrap();
        assert_eq!(serde_json::to_value(&guest).unwrap(), wire);
        assert_eq!(guest.ordinary_contact().unwrap().address(), &guest.issuer);
        let mut forged = Header::<Extension>::decode(&guest.record)
            .unwrap()
            .extensions;
        if let ServiceAction::InviteGuest { service, .. } = &mut forged.command {
            *service = Service::Notifications;
        }
        let mut invalid = wire.clone();
        invalid["record"] = serde_json::json!(
            Header::<Extension>::builder()
                .build(&issuer, forged)
                .encode()
        );
        assert!(decode(&invalid).is_err());
        wire["provider"] = contact(&issuer);
        assert!(decode(&wire).is_err());
        wire["provider"] = contact(&provider);
        wire["issuer"] = contact(&provider);
        assert!(decode(&wire).is_err());
    }

    #[test]
    fn guest_status_evaluates_queried_invitation_without_borrowing_from_sibling() {
        let root = SigningKey::generate();
        let provider = SigningKey::generate();
        let guest = SigningKey::generate();
        let (anchor, auth) = test_auth(&root, &provider);

        let created = now().saturating_sub(10);
        let expires = now().saturating_add(3600);
        let mut ledger = ServiceLedger::default();
        let rule = ledger
            .author(
                anchor,
                &auth,
                &provider,
                ServiceAction::SetRule {
                    provider: provider.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        ledger = ledger.merge(anchor, &auth, &[rule]).unwrap();

        let token_a = [1u8; 32];
        let token_b = [2u8; 32];
        let inv_a_record = ledger
            .author(
                anchor,
                &auth,
                &provider,
                ServiceAction::InviteGuest {
                    provider: provider.verifying_key(),
                    service: Service::Files,
                    token_hash: Hash::digest(token_a),
                    created,
                    expires,
                },
            )
            .unwrap();
        ledger = ledger
            .merge(anchor, &auth, &[inv_a_record.clone()])
            .unwrap();
        let inv_a_id = Hash::digest(&inv_a_record);

        let inv_b_record = ledger
            .author(
                anchor,
                &auth,
                &provider,
                ServiceAction::InviteGuest {
                    provider: provider.verifying_key(),
                    service: Service::Files,
                    token_hash: Hash::digest(token_b),
                    created,
                    expires,
                },
            )
            .unwrap();
        ledger = ledger
            .merge(anchor, &auth, &[inv_b_record.clone()])
            .unwrap();
        let inv_b_id = Hash::digest(&inv_b_record);

        let provider_addr = iroh::EndpointAddr::new(
            iroh_base::EndpointId::from_bytes(&provider.verifying_key().as_bytes()).unwrap(),
        );
        let inv_a = GuestInvitation {
            anchor,
            issuer: provider_addr.clone(),
            provider: provider_addr.clone(),
            bootstrap: Default::default(),
            record: inv_a_record,
            token: token_a,
        };
        let inv_b = GuestInvitation {
            anchor,
            issuer: provider_addr.clone(),
            provider: provider_addr,
            bootstrap: Default::default(),
            record: inv_b_record,
            token: token_b,
        };

        let mut access = ServiceAccess {
            local: guest.verifying_key(),
            auth,
            ledger,
        };
        let assert_phase = |access: &ServiceAccess,
                            invitation: &GuestInvitation,
                            phase,
                            stage,
                            bound: bool,
                            ended| {
            let fact = access.local_guest_status(invitation).unwrap();
            assert_eq!(fact.phase, phase);
            let mut scope = invitation.details().unwrap();
            scope.guest = bound.then(|| guest.verifying_key());
            scope.ended = ended;
            assert_eq!(
                access.guest_status(invitation).unwrap(),
                serde_json::json!({"stage": stage, "role": "guest", "scope": scope})
            );
        };
        for invitation in [&inv_a, &inv_b] {
            assert_phase(
                &access,
                invitation,
                GuestPhase::Pending,
                "GuestPending",
                false,
                false,
            );
        }

        let bind_a = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &provider,
                ServiceAction::BindGuest {
                    invitation: inv_a_id,
                    guest: guest.verifying_key(),
                },
            )
            .unwrap();
        let bind_b = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &provider,
                ServiceAction::BindGuest {
                    invitation: inv_b_id,
                    guest: guest.verifying_key(),
                },
            )
            .unwrap();
        access.ledger = access
            .ledger
            .merge(anchor, &access.auth, &[bind_a, bind_b])
            .unwrap();
        for invitation in [&inv_a, &inv_b] {
            assert_phase(
                &access,
                invitation,
                GuestPhase::Active,
                "GuestActive",
                true,
                false,
            );
        }

        let end_a = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &provider,
                ServiceAction::EndGuest {
                    invitation: inv_a_id,
                },
            )
            .unwrap();
        access.ledger = access.ledger.merge(anchor, &access.auth, &[end_a]).unwrap();

        assert_phase(&access, &inv_a, GuestPhase::Ended, "GuestEnded", true, true);
        assert_phase(
            &access,
            &inv_b,
            GuestPhase::Active,
            "GuestActive",
            true,
            false,
        );
        assert_eq!(access.ledger.next_guest_expiry(expires - 1), Some(expires));
        assert_eq!(access.ledger.next_guest_expiry(expires), None);
        let manager = ServiceAccess {
            local: provider.verifying_key(),
            ..access.clone()
        };
        let rows = |time| {
            manager
                .guest_inventory_at(time)
                .map(|row| (row.grant.invitation, (row.phase, row.can_revoke)))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            rows(expires - 1)[&inv_b_id],
            (InvitationPhase::Active, true)
        );
        assert_eq!(rows(expires)[&inv_a_id], (InvitationPhase::Ended, false));
        assert_eq!(rows(expires)[&inv_b_id], (InvitationPhase::Expired, false));
        assert!(access.local_guest_exit(inv_a_id).is_none());
        assert!(access.local_guest_exit(inv_b_id).is_none());
        let expired = access.local_guest_status_at(&inv_b, expires).unwrap();
        assert_eq!(expired.phase, GuestPhase::Expired);
        assert_eq!(expired.to_json()["stage"], "GuestExpired");
        assert_eq!(
            access.local_guest_status_at(&inv_a, expires).unwrap().phase,
            GuestPhase::Ended
        );
        let exit = access
            .ledger
            .author(
                anchor,
                &access.auth,
                &guest,
                ServiceAction::EndGuest {
                    invitation: inv_b_id,
                },
            )
            .unwrap();
        access.ledger = access
            .ledger
            .merge(anchor, &access.auth, &[exit.clone()])
            .unwrap();
        let mut retry = access.local_guest_exit(inv_b_id).unwrap();
        let receipt = retry.receipt();
        assert_eq!(receipt.delivery.len(), 1);
        assert_eq!(
            receipt.delivery[0].target,
            GuestDepartureTarget::IssuerAndProvider
        );
        assert!(!receipt.delivery[0].saved);
        assert_eq!(receipt.record.as_bytes(), Hash::digest(&exit).as_bytes());
        assert_eq!(retry.record(), exit.as_slice());
        assert!(retry.acknowledge(NodeId::from_bytes([0; 32])).is_err());
        retry
            .acknowledge(NodeId::from_bytes(*provider.verifying_key().as_bytes()))
            .unwrap();
        assert!(retry.receipt().delivery[0].saved);
    }
}

#[cfg(test)]
mod virtual_network_tests {
    use super::*;
    use crate::virtual_network::{
        ip_pool::encode_via6,
        route_table::{LocalRouteAcceptance, SubnetRoutingTable},
    };
    use p2panda_auth::{
        GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };

    struct Network {
        anchor: NetworkAnchor,
        auth: ManagementAuth,
        ledger: ServiceLedger,
        root: SigningKey,
        admin: SigningKey,
        provider: SigningKey,
        peer: SigningKey,
        guest: SigningKey,
    }

    impl Network {
        fn new() -> Self {
            // Stable genesis makes the derived site IDs reproducible.
            let root = SigningKey::from_bytes(&[1; 32]);
            let admin = SigningKey::from_bytes(&[2; 32]);
            let provider = SigningKey::generate();
            let peer = SigningKey::generate();
            let genesis = Header::builder().build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [0; 16],
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        dependencies: Vec::new(),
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
                genesis: genesis.hash(),
            };
            let mut auth = ManagementAuth::new(anchor);
            auth.accept(&genesis.encode()).unwrap();
            for (index, key) in [&provider, &peer].into_iter().enumerate() {
                let add = Header::builder().build(
                    &admin,
                    ManagementExtension {
                        version: 1,
                        log_id: [index as u8; 16],
                        group: GroupsExtensionArgs {
                            group_id: anchor.root,
                            dependencies: auth.tips(),
                            action: GroupAction::Add {
                                member: GroupMember::Individual(key.verifying_key()),
                                access: Access::read(),
                            },
                        },
                    },
                );
                auth.accept(&add.encode()).unwrap();
            }
            let ledger = ServiceLedger::replay(anchor, &auth, &[]).unwrap();
            Self {
                anchor,
                auth,
                ledger,
                root,
                admin,
                provider,
                peer,
                guest: SigningKey::generate(),
            }
        }

        fn access(&self, key: &SigningKey) -> ServiceAccess {
            ServiceAccess {
                local: key.verifying_key(),
                auth: self.auth.clone(),
                ledger: self.ledger.clone(),
            }
        }

        fn raw(&self, actor: &SigningKey, command: ServiceAction) -> Vec<u8> {
            self.raw_with_parents(actor, command, Vec::new())
        }

        fn raw_with_parents(
            &self,
            actor: &SigningKey,
            command: ServiceAction,
            dependencies: Vec<Hash>,
        ) -> Vec<u8> {
            Header::builder()
                .build(
                    actor,
                    Extension {
                        version: 1,
                        anchor: self.anchor,
                        nonce: rand::random(),
                        management: self.auth.tips(),
                        command,
                        dependencies,
                        dependency_chunks: None,
                    },
                )
                .encode()
        }

        fn append(&mut self, bytes: Vec<u8>) -> Hash {
            let id = Header::<Extension>::decode(&bytes).unwrap().hash();
            self.ledger = self
                .ledger
                .merge(self.anchor, &self.auth, &[bytes])
                .unwrap();
            id
        }

        fn office_offer(&self, owner: &SigningKey) -> Vec<u8> {
            self.raw(
                owner,
                ServiceAction::AdvertiseSubnetOffer {
                    provider: owner.verifying_key(),
                    prefix: "192.168.10.0/24".parse().unwrap(),
                    site_label: None,
                    backup_for_route_id: None,
                    priority: 1,
                    label: None,
                },
            )
        }

        fn l1(&self, effect: Option<VnRuleEffect>) -> ServiceAction {
            ServiceAction::SetVirtualIpRule {
                provider: self.provider.verifying_key(),
                peer: self.peer.verifying_key(),
                selector: VirtualIpSelector::default(),
                effect,
            }
        }

        fn l3(&self, effect: Option<VnRuleEffect>) -> ServiceAction {
            ServiceAction::SetSubnetRule {
                provider: self.provider.verifying_key(),
                peer: self.peer.verifying_key(),
                route_id: "office".into(),
                site_id: Some(derive_site_id(&self.anchor, "office")),
                approved_prefix: Some("192.168.10.0/24".parse().unwrap()),
                sub_prefix: None,
                selector: VirtualIpSelector::default(),
                effect,
            }
        }

        fn l1_allowed(&self, ledger: &ServiceLedger) -> bool {
            ledger
                .effective_virtual_ip_acl(self.provider.verifying_key(), self.peer.verifying_key())
                .is_allowed(VnProto::Tcp, Some(443))
        }

        fn l3_allowed(&self, ledger: &ServiceLedger) -> bool {
            ledger
                .effective_subnet_acl(
                    self.provider.verifying_key(),
                    "office",
                    self.peer.verifying_key(),
                )
                .is_allowed("192.168.10.11".parse().unwrap(), VnProto::Tcp, Some(443))
        }
    }

    #[test]
    fn only_a_valid_root_signature_can_replace_the_default_pool() {
        let mut network = Network::new();
        assert!(!network.access(&network.admin).member(network.anchor.root));
        assert_eq!(
            network.ledger.virtual_network_pool(),
            VirtualNetworkPool::for_anchor(&network.anchor)
        );
        let provider = network.provider.verifying_key();
        let before = network.ledger.virtual_ip_assignments(&[provider])[&provider];
        let ipv4 = "10.0.5.0/24".parse().unwrap();
        let ipv6_ula = "fd23:45::/48".parse().unwrap();
        let access = network.access(&network.admin);
        assert!(
            access
                .sign_virtual_network_pool(&network.admin, ipv4, ipv6_ula)
                .is_err()
        );
        let signed_by_admin = network.raw(
            &network.admin,
            ServiceAction::SetVirtualNetworkPool { ipv4, ipv6_ula },
        );
        assert!(matches!(
            ServiceLedger::replay(network.anchor, &network.auth, &[signed_by_admin]),
            Err(PolicyError::Rejected)
        ));
        let record = access
            .sign_virtual_network_pool(&network.root, ipv4, ipv6_ula)
            .unwrap();
        let mut wrong_signature = record.clone();
        let last = wrong_signature.last_mut().unwrap();
        *last ^= 1;
        assert!(ServiceLedger::replay(network.anchor, &network.auth, &[wrong_signature]).is_err());
        network.append(record);
        assert_eq!(
            network.ledger.virtual_network_pool(),
            VirtualNetworkPool { ipv4, ipv6_ula }
        );
        assert_ne!(
            before,
            network.ledger.virtual_ip_assignments(&[provider])[&provider]
        );
        let access = network.access(&network.admin);
        assert!(
            access
                .sign_virtual_network_pool(
                    &network.root,
                    "192.168.0.0/25".parse().unwrap(),
                    ipv6_ula
                )
                .is_err()
        );
        let next = access
            .sign_virtual_network_pool(&network.root, "172.16.0.0/12".parse().unwrap(), ipv6_ula)
            .unwrap();
        network.append(next);
        assert_eq!(
            network.ledger.virtual_network_pool().ipv4.to_string(),
            "172.16.0.0/12"
        );
    }

    #[test]
    fn guest_service_invitation_never_grants_a_virtual_session_policy_or_ingress() {
        let mut network = Network::new();
        let provider = network.provider.verifying_key();
        let guest = network.guest.verifying_key();
        let current = now();
        let rule = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        network.append(rule);
        let invite = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                ServiceAction::InviteGuest {
                    provider,
                    service: Service::Files,
                    token_hash: Hash::digest([7; 32]),
                    created: current,
                    expires: current + 300,
                },
            )
            .unwrap();
        let invitation = network.append(invite);
        let bind = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                ServiceAction::BindGuest { invitation, guest },
            )
            .unwrap();
        network.append(bind);
        let access = network.access(&network.provider);
        let guest_access = network.access(&network.guest);
        let peer = network.peer.verifying_key();
        assert!(access.permits_service(Service::Files, guest));
        assert!(access.can_negotiate_virtual_network(peer));
        assert!(access.can_receive_virtual_network_from(peer));
        assert!(!access.can_negotiate_virtual_network(guest));
        assert!(!guest_access.can_negotiate_virtual_network(provider));
        assert!(!access.can_receive_virtual_network_from(guest));
        assert!(!guest_access.can_receive_virtual_network_from(provider));
        assert!(!access.permits_virtual_ip(guest, VnProto::Tcp, Some(443)));
        assert!(!access.permits_subnet(
            guest,
            "office",
            "192.168.10.11".parse().unwrap(),
            VnProto::Tcp,
            Some(443)
        ));
        assert!(
            !network
                .ledger
                .virtual_ip_assignments(&[guest, provider])
                .contains_key(&guest)
        );

        let selector = VirtualIpSelector::default();
        for (actor, action) in [
            (&network.guest, network.l1(Some(VnRuleEffect::Allow))),
            (
                &network.provider,
                ServiceAction::SetVirtualIpRule {
                    provider,
                    peer: guest,
                    selector,
                    effect: Some(VnRuleEffect::Allow),
                },
            ),
            (
                &network.admin,
                ServiceAction::SetVirtualIpRule {
                    provider: guest,
                    peer,
                    selector,
                    effect: Some(VnRuleEffect::Allow),
                },
            ),
            (
                &network.admin,
                ServiceAction::ClaimVirtualIpConflict {
                    peer: guest,
                    salt: 3,
                },
            ),
            (
                &network.admin,
                ServiceAction::AdvertiseSubnetOffer {
                    provider: guest,
                    prefix: "10.0.0.0/24".parse().unwrap(),
                    site_label: None,
                    backup_for_route_id: None,
                    priority: 1,
                    label: None,
                },
            ),
            (
                &network.provider,
                ServiceAction::SetSubnetRule {
                    provider,
                    route_id: "office".into(),
                    peer: guest,
                    site_id: None,
                    approved_prefix: None,
                    sub_prefix: None,
                    selector,
                    effect: Some(VnRuleEffect::Allow),
                },
            ),
        ] {
            let record = network.raw(actor, action);
            assert!(matches!(
                ServiceLedger::replay(network.anchor, &network.auth, &[record]),
                Err(PolicyError::Rejected)
            ));
        }
        assert!(serde_json::from_str::<Service>(r#""virtual_network""#).is_err());
    }

    #[test]
    fn concurrent_l1_and_l3_writes_merge_deny_first_until_causally_superseded() {
        let mut network = Network::new();
        let ad = network
            .access(&network.provider)
            .sign_advertise_subnet_offer(
                &network.provider,
                network.provider.verifying_key(),
                "192.168.10.0/24".parse().unwrap(),
                None,
                1,
                None,
            )
            .unwrap();
        let offer_id = network.append(ad);
        let approval = network
            .access(&network.admin)
            .sign_approve_subnet_offer(
                &network.admin,
                offer_id,
                "office".into(),
                derive_site_id(&network.anchor, "office"),
                1,
            )
            .unwrap();
        network.append(approval);
        let write = |ledger: &ServiceLedger, key, action| {
            ledger
                .author(network.anchor, &network.auth, key, action)
                .unwrap()
        };
        let l1_allow = write(
            &network.ledger,
            &network.provider,
            network.l1(Some(VnRuleEffect::Allow)),
        );
        let l1_deny = write(
            &network.ledger,
            &network.admin,
            network.l1(Some(VnRuleEffect::Deny)),
        );
        let l3_allow = write(
            &network.ledger,
            &network.provider,
            network.l3(Some(VnRuleEffect::Allow)),
        );
        let l3_deny = write(
            &network.ledger,
            &network.admin,
            network.l3(Some(VnRuleEffect::Deny)),
        );
        let l1_clear_concurrent = write(&network.ledger, &network.admin, network.l1(None));
        let concurrent_allow_and_clear = ServiceLedger::replay(
            network.anchor,
            &network.auth,
            &[l1_allow.clone(), l1_clear_concurrent],
        )
        .unwrap();
        assert!(network.l1_allowed(&concurrent_allow_and_clear));
        let left = ServiceLedger::replay(
            network.anchor,
            &network.auth,
            std::slice::from_ref(&l1_allow),
        )
        .unwrap();
        let supersede_only_left = write(
            &left,
            &network.provider,
            network.l1(Some(VnRuleEffect::Allow)),
        );
        for order in [
            vec![
                l1_allow.clone(),
                l1_deny.clone(),
                l3_allow.clone(),
                l3_deny.clone(),
                supersede_only_left.clone(),
            ],
            vec![l3_deny, l3_allow, l1_allow, supersede_only_left, l1_deny],
        ] {
            let denied = network
                .ledger
                .merge(network.anchor, &network.auth, &order)
                .unwrap();
            assert!(!network.l1_allowed(&denied));
            assert!(!network.l3_allowed(&denied));
            let allow_now = [
                write(
                    &denied,
                    &network.provider,
                    network.l1(Some(VnRuleEffect::Allow)),
                ),
                write(
                    &denied,
                    &network.admin,
                    network.l3(Some(VnRuleEffect::Allow)),
                ),
            ];
            let allowed = denied
                .merge(network.anchor, &network.auth, &allow_now)
                .unwrap();
            assert!(network.l1_allowed(&allowed));
            assert!(network.l3_allowed(&allowed));
            let clear_now = write(&allowed, &network.provider, network.l1(None));
            let cleared = allowed
                .merge(network.anchor, &network.auth, &[clear_now])
                .unwrap();
            assert!(
                cleared
                    .virtual_ip_rules_for_provider(network.provider.verifying_key())
                    .is_empty()
            );
        }
    }

    #[test]
    fn signed_route_lifecycle_and_acl_are_independent_and_round_trip() {
        let mut network = Network::new();
        let provider = network.provider.verifying_key();
        let peer = network.peer.verifying_key();
        let selector = VirtualIpSelector::default();
        let prefix: Ipv4Cidr = "192.168.10.0/24".parse().unwrap();
        let site = derive_site_id(&network.anchor, "office");
        let initial_pool = network.ledger.virtual_network_pool();
        let change_pool = network
            .access(&network.admin)
            .sign_virtual_network_pool(
                &network.root,
                "10.0.5.0/24".parse().unwrap(),
                initial_pool.ipv6_ula,
            )
            .unwrap();
        network.append(change_pool);
        let pool = network.ledger.virtual_network_pool();

        let claim = network
            .access(&network.peer)
            .sign_claim_virtual_ip_conflict(&network.peer, peer, 42)
            .unwrap();
        network.append(claim);
        assert_eq!(network.ledger.virtual_ip_conflict_claims()[&peer].salt, 42);
        assert_eq!(
            network.ledger.virtual_ip_assignments(&[peer])[&peer].ipv4,
            Some(
                crate::virtual_network::ip_pool::derive_raw_vips(&network.anchor, &pool, peer, 42)
                    .0
            )
        );
        assert!(
            network
                .access(&network.peer)
                .sign_claim_virtual_ip_conflict(&network.peer, provider, 42)
                .is_err()
        );
        assert!(
            network
                .access(&network.peer)
                .sign_set_virtual_ip_rule(
                    &network.peer,
                    provider,
                    peer,
                    selector,
                    Some(VnRuleEffect::Allow)
                )
                .is_err()
        );

        let impersonated = ServiceAction::AdvertiseSubnetOffer {
            provider,
            prefix,
            site_label: None,
            backup_for_route_id: None,
            priority: 1,
            label: None,
        };
        assert!(
            network
                .ledger
                .author(
                    network.anchor,
                    &network.auth,
                    &network.admin,
                    impersonated.clone()
                )
                .is_err()
        );
        let signed = network.raw(&network.admin, impersonated);
        assert!(
            network
                .ledger
                .merge(network.anchor, &network.auth, std::slice::from_ref(&signed))
                .is_err()
        );
        assert!(ServiceLedger::replay(network.anchor, &network.auth, &[signed]).is_err());

        let advertised = network
            .access(&network.provider)
            .sign_advertise_subnet_offer(
                &network.provider,
                provider,
                prefix,
                Some("office".into()),
                10,
                Some("Office LAN".into()),
            )
            .unwrap();
        let offer = network.append(advertised);
        assert!(network.ledger.subnet_offers()[0].approval.is_none());
        assert!(
            network
                .access(&network.provider)
                .sign_approve_subnet_offer(&network.provider, offer, "office".into(), site, 10)
                .is_err()
        );
        assert!(
            network
                .access(&network.admin)
                .sign_approve_subnet_offer(&network.admin, offer, "INVALID".into(), site, 10)
                .is_err()
        );
        let approved = network
            .access(&network.admin)
            .sign_approve_subnet_offer(&network.admin, offer, "office".into(), site, 10)
            .unwrap();
        network.append(approved);

        let prefs = BTreeMap::from([(
            "office".into(),
            LocalRouteAcceptance {
                enabled: true,
                via6: true,
                accepted_prefix: Some(prefix),
                accepted_site_id: Some(site),
            },
        )]);
        let online = BTreeSet::from([offer]);
        let make_table = |ledger: &ServiceLedger| {
            SubnetRoutingTable::from_ledger(
                ledger,
                &prefs,
                &crate::virtual_network::route_table::PhysicalPrefixes {
                    ipv4: vec![prefix],
                    ..Default::default()
                },
                &online,
                &pool,
                true,
            )
        };
        let table = make_table(&network.ledger);
        let dest = "192.168.10.11".parse().unwrap();
        let alias = encode_via6(&pool, site, dest);
        let (route, original) = table.lookup_via6_destination(alias).unwrap();
        assert_eq!(original, dest);
        assert!(!network.access(&network.provider).permits_subnet(
            peer,
            &route.route_id,
            original,
            VnProto::Tcp,
            Some(443)
        ));

        let acl = network
            .access(&network.admin)
            .sign_set_subnet_rule(
                &network.admin,
                provider,
                "office".into(),
                peer,
                Some(prefix),
                selector,
                Some(VnRuleEffect::Allow),
            )
            .unwrap();
        network.append(acl);
        let virtual_rule = network
            .access(&network.provider)
            .sign_set_virtual_ip_rule(
                &network.provider,
                provider,
                peer,
                selector,
                Some(VnRuleEffect::Allow),
            )
            .unwrap();
        network.append(virtual_rule);
        assert!(network.access(&network.provider).permits_subnet(
            peer,
            "office",
            dest,
            VnProto::Tcp,
            Some(443)
        ));
        assert!(
            network
                .access(&network.provider)
                .permits_virtual_ip(peer, VnProto::Icmp, None)
        );

        let another = network
            .access(&network.provider)
            .sign_advertise_subnet_offer(
                &network.provider,
                provider,
                "192.168.11.0/24".parse().unwrap(),
                None,
                100,
                None,
            )
            .unwrap();
        let inconsistent_offer = network.append(another);
        assert!(
            network
                .access(&network.admin)
                .sign_approve_subnet_offer(
                    &network.admin,
                    inconsistent_offer,
                    "office".into(),
                    site,
                    100
                )
                .is_err()
        );

        let revoked = network
            .access(&network.admin)
            .sign_revoke_subnet_offer(&network.admin, offer)
            .unwrap();
        network.append(revoked);
        assert!(
            make_table(&network.ledger)
                .lookup_via6_destination(alias)
                .is_none()
        );
        assert!(!network.l3_allowed(&network.ledger)); // no approved identity
        assert!(!network.access(&network.provider).permits_subnet(
            peer,
            "office",
            dest,
            VnProto::Tcp,
            Some(443)
        ));
        let withdrawn = network
            .access(&network.provider)
            .sign_withdraw_subnet_offer(&network.provider, provider, offer)
            .unwrap();
        network.append(withdrawn);
        assert!(
            network
                .ledger
                .subnet_offers()
                .iter()
                .find(|r| r.offer_id == offer)
                .unwrap()
                .withdrawn
        );
        assert!(
            network
                .access(&network.admin)
                .sign_approve_subnet_offer(&network.admin, offer, "office".into(), site, 10)
                .is_err()
        );
        let replacement = network
            .access(&network.admin)
            .sign_approve_subnet_offer(
                &network.admin,
                inconsistent_offer,
                "office".into(),
                site,
                100,
            )
            .unwrap();
        network.append(replacement);
        let new_dest = "192.168.11.11".parse().unwrap();
        assert!(
            network
                .ledger
                .effective_subnet_acl(provider, "office", peer)
                .rules()
                .is_empty()
        );
        let fresh = network
            .access(&network.provider)
            .sign_set_subnet_rule(
                &network.provider,
                provider,
                "office".into(),
                peer,
                None,
                selector,
                Some(VnRuleEffect::Allow),
            )
            .unwrap();
        network.append(fresh);
        assert!(network.access(&network.provider).permits_subnet(
            peer,
            "office",
            new_dest,
            VnProto::Tcp,
            Some(443)
        ));
        let json = serde_json::to_vec(network.ledger.records()).unwrap();
        let history: Vec<Vec<u8>> = serde_json::from_slice(&json).unwrap();
        let replayed = ServiceLedger::replay(network.anchor, &network.auth, &history).unwrap();
        assert_eq!(replayed.records(), network.ledger.records());
        assert_eq!(replayed.virtual_network_pool(), pool);
        assert_eq!(replayed.subnet_offers(), network.ledger.subnet_offers());
        assert!(network.l1_allowed(&replayed));
        assert!(!network.l3_allowed(&replayed));
    }

    #[test]
    fn replay_uses_signed_management_heads_and_effective_projection_excludes_removed_members() {
        let mut network = Network::new();
        let allow = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                network.l1(Some(VnRuleEffect::Allow)),
            )
            .unwrap();
        let wrong_head = Header::builder()
            .build(
                &network.provider,
                Extension {
                    version: 1,
                    anchor: network.anchor,
                    nonce: [0; 16],
                    management: vec![network.anchor.genesis],
                    command: network.l1(Some(VnRuleEffect::Allow)),
                    dependencies: Vec::new(),
                    dependency_chunks: None,
                },
            )
            .encode();
        assert!(matches!(
            ServiceLedger::replay(network.anchor, &network.auth, &[wrong_head]),
            Err(PolicyError::Rejected)
        ));
        network.append(allow.clone());
        let remove = Header::builder().build(
            &network.admin,
            ManagementExtension {
                version: 1,
                log_id: [8; 16],
                group: GroupsExtensionArgs {
                    group_id: network.anchor.root,
                    dependencies: network.auth.tips(),
                    action: GroupAction::Remove {
                        member: GroupMember::Individual(network.peer.verifying_key()),
                    },
                },
            },
        );
        network.auth.accept(&remove.encode()).unwrap();
        let replayed =
            ServiceLedger::replay(network.anchor, &network.auth, &[allow.clone()]).unwrap();
        assert!(!network.l1_allowed(&replayed));
        assert!(
            !network
                .access(&network.provider)
                .can_receive_virtual_network_from(network.peer.verifying_key())
        );
        assert!(
            ServiceLedger::for_network(network.anchor)
                .merge(network.anchor, &network.auth, &[allow])
                .is_err()
        );
    }

    #[test]
    fn unrelated_current_policy_cannot_activate_a_stale_administrator_write() {
        let mut network = Network::new();
        let old = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.admin,
                network.l1(Some(VnRuleEffect::Allow)),
            )
            .unwrap();
        let old_id = network.append(old.clone());
        assert!(network.l1_allowed(&network.ledger));
        let demote = Header::builder().build(
            &network.root,
            ManagementExtension {
                version: 1,
                log_id: [8; 16],
                group: GroupsExtensionArgs {
                    group_id: network.anchor.root,
                    dependencies: network.auth.tips(),
                    action: GroupAction::Demote {
                        member: GroupMember::Individual(network.admin.verifying_key()),
                        access: Access::read(),
                    },
                },
            },
        );
        network.auth.accept(&demote.encode()).unwrap();
        let early = network
            .ledger
            .merge(network.anchor, &network.auth, &[])
            .unwrap();
        let (late, error) = ServiceLedger::for_network(network.anchor).reconcile(
            network.anchor,
            &network.auth,
            std::slice::from_ref(&old),
        );
        assert!(matches!(error, Some(PolicyError::Rejected)));
        assert_eq!(early.records(), late.records());
        assert!(!network.l1_allowed(&early));
        assert!(!network.l1_allowed(&late));
        let attempted_carry = Header::builder()
            .build(
                &network.peer,
                Extension {
                    version: 1,
                    anchor: network.anchor,
                    nonce: [8; 16],
                    management: network.auth.tips(),
                    command: ServiceAction::SetVirtualIpRule {
                        provider: network.peer.verifying_key(),
                        peer: network.provider.verifying_key(),
                        selector: VirtualIpSelector::default(),
                        effect: Some(VnRuleEffect::Allow),
                    },
                    dependencies: vec![old_id],
                    dependency_chunks: None,
                },
            )
            .encode();
        let empty = ServiceLedger::for_network(network.anchor);
        let (unchanged, error) = empty.reconcile(
            network.anchor,
            &network.auth,
            &[old.clone(), attempted_carry],
        );
        assert!(matches!(error, Some(PolicyError::Rejected)));
        assert!(!network.l1_allowed(&unchanged));
        assert!(
            unchanged
                .virtual_ip_rules_for_provider(network.peer.verifying_key())
                .is_empty()
        );

        let replacement = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                network.l1(None),
            )
            .unwrap();
        let merged = empty
            .merge(network.anchor, &network.auth, &[replacement, old])
            .unwrap();
        assert_eq!(merged.records().len(), 2);
        assert!(
            merged
                .virtual_ip_rules_for_provider(network.provider.verifying_key())
                .is_empty()
        );
    }

    #[test]
    fn signed_children_can_arrive_before_their_parents_in_one_or_two_batches() {
        let network = Network::new();
        let parent = network.raw(&network.provider, network.l1(Some(VnRuleEffect::Deny)));
        let child = network.raw_with_parents(
            &network.provider,
            network.l1(Some(VnRuleEffect::Allow)),
            vec![Hash::digest(&parent)],
        );
        let grandchild = network.raw_with_parents(
            &network.provider,
            network.l1(None),
            vec![Hash::digest(&child)],
        );
        let ordered = [parent.clone(), child.clone(), grandchild.clone()];
        let shuffled = [grandchild.clone(), child.clone(), parent.clone()];
        let a = ServiceLedger::replay(network.anchor, &network.auth, &ordered).unwrap();
        let b = network
            .ledger
            .merge(network.anchor, &network.auth, &shuffled)
            .unwrap();
        let pending = network
            .ledger
            .merge(network.anchor, &network.auth, &[grandchild, child])
            .unwrap();
        assert!(pending.records().is_empty());
        let c = pending
            .merge(network.anchor, &network.auth, &[parent])
            .unwrap();
        assert_eq!(a.records(), b.records());
        assert_eq!(a.records(), c.records());
        assert!(
            c.virtual_ip_rules_for_provider(network.provider.verifying_key())
                .is_empty()
        );
    }

    #[test]
    fn unverified_members_forged_site_ids_and_control_character_labels_fail_closed() {
        let mut network = Network::new();
        let provider = network.provider.verifying_key();
        assert!(
            ServiceLedger::for_network(network.anchor)
                .virtual_ip_assignments(&[provider, network.guest.verifying_key()])
                .is_empty()
        );
        assert_eq!(
            network
                .ledger
                .virtual_ip_assignments(&[provider, network.guest.verifying_key()])
                .len(),
            1
        );
        let advertise = |label| ServiceAction::AdvertiseSubnetOffer {
            provider,
            prefix: "192.168.10.0/24".parse().unwrap(),
            site_label: None,
            backup_for_route_id: None,
            priority: 1,
            label,
        };
        for label in ["office\n", "off\x7fice", "off\u{85}ice"] {
            let record = network.raw(&network.provider, advertise(Some(label.into())));
            assert!(matches!(
                ServiceLedger::replay(network.anchor, &network.auth, &[record]),
                Err(PolicyError::Rejected)
            ));
        }
        let ad = network.raw(&network.provider, advertise(None));
        let offer_id = network.append(ad);
        let fake_site = if derive_site_id(&network.anchor, "office") == 1 {
            2
        } else {
            1
        };
        let record = network.raw(
            &network.admin,
            ServiceAction::ApproveSubnetOffer {
                backup_for_route_id: None,
                offer_id,
                route_id: "office".into(),
                site_id: fake_site,
                priority: 1,
            },
        );
        assert!(matches!(
            network
                .ledger
                .merge(network.anchor, &network.auth, &[record]),
            Err(PolicyError::Rejected)
        ));
    }

    #[test]
    fn trial_packing_matches_exact_witness_bytes_without_materializing() {
        let mut expected = Vec::new();
        let mut block = Vec::new();
        let mut cost = Packing::new(false);
        let mut actual = Packing::new(true);
        for n in [
            11,
            4096,
            MAX_RECORD_BYTES - 1,
            500,
            23,
            MAX_RECORD_BYTES,
            100,
        ] {
            let record = vec![1; n];
            pack_witness(&mut expected, &mut block, &record);
            cost.witness(&record);
            actual.witness(&record);
        }
        flush_witnesses(&mut expected, &mut block);
        cost.flush();
        actual.flush();
        assert_eq!(cost.slots, expected.len());
        assert_eq!(cost.bytes, expected.iter().map(Vec::len).sum::<usize>());
        assert_eq!(actual.output.unwrap(), expected);
        assert!(cost.output.is_none() && cost.block.capacity() == 0);
    }

    #[test]
    fn provider_receipts_target_the_same_originals_received_singly_or_packed() {
        use ServiceAction::*;
        let n = Network::new();
        let offer = n.office_offer(&n.provider);
        let offer_id = Hash::digest(&offer);
        let other_offer = n.office_offer(&n.peer);
        let other_id = Hash::digest(&other_offer);
        let approval = n.raw(
            &n.admin,
            ApproveSubnetOffer {
                offer_id,
                route_id: "office".into(),
                site_id: derive_site_id(&n.anchor, "office"),
                priority: 1,
                backup_for_route_id: None,
            },
        );
        let l1 = n.raw(&n.admin, n.l1(Some(VnRuleEffect::Deny)));
        let l3 = n.raw_with_parents(
            &n.admin,
            n.l3(Some(VnRuleEffect::Deny)),
            vec![Hash::digest(&approval)],
        );
        let revoke = n.raw(&n.admin, RevokeSubnetOffer { offer_id });
        let expected =
            BTreeSet::from([Hash::digest(&l1), Hash::digest(&l3), Hash::digest(&revoke)]);
        let provider = n.provider.verifying_key();
        let originals = [
            offer,
            approval,
            l1,
            l3,
            revoke,
            other_offer,
            n.raw(&n.admin, RevokeSubnetOffer { offer_id: other_id }),
            n.raw(&n.provider, n.l1(Some(VnRuleEffect::Allow))),
            n.raw(&n.provider, WithdrawSubnetOffer { provider, offer_id }),
            n.raw(
                &n.admin,
                SetSubnetRule {
                    provider,
                    route_id: "office".into(),
                    site_id: None,
                    approved_prefix: None,
                    peer: n.peer.verifying_key(),
                    sub_prefix: None,
                    selector: Default::default(),
                    effect: Some(VnRuleEffect::Deny),
                },
            ),
        ];
        let mut single = n.access(&n.provider);
        let mut packed = Vec::new();
        let mut block = Vec::new();
        for record in &originals {
            single.ledger = single
                .ledger
                .merge(n.anchor, &n.auth, std::slice::from_ref(record))
                .unwrap();
            pack_witness(&mut packed, &mut block, record);
        }
        flush_witnesses(&mut packed, &mut block);
        assert_eq!(packed.len(), 1);
        let mut compact = n.access(&n.provider);
        compact.ledger = compact.ledger.merge(n.anchor, &n.auth, &packed).unwrap();

        for mut access in [single, compact] {
            assert!(access.add_provider_receipts(&n.provider).unwrap());
            let targets: BTreeSet<_> = access
                .ledger
                .virtual_history
                .values()
                .filter_map(|record| match record.header.extensions.command {
                    RevocationReceipt {
                        provider: owner,
                        revocation,
                    } => {
                        assert_eq!(owner, provider);
                        Some(revocation)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(targets, expected);
            assert_eq!(
                access.ledger.signed_record_count(),
                originals.len() + expected.len()
            );
            let saved = access.ledger.records().to_vec();
            access.ledger = access.ledger.merge(n.anchor, &n.auth, &packed).unwrap();
            assert!(!access.add_provider_receipts(&n.provider).unwrap());
            assert_eq!(access.ledger.records(), saved);
        }
    }

    #[test]
    fn rejoined_provider_does_not_receipt_a_revoke_of_its_former_offer() {
        let mut n = Network::new();
        let offer_id = n.append(n.office_offer(&n.provider));
        let revoke = n.raw(&n.admin, ServiceAction::RevokeSubnetOffer { offer_id });
        let id = n.append(revoke);
        let provider = n.provider.verifying_key();
        for action in [
            GroupAction::Remove {
                member: GroupMember::Individual(provider),
            },
            GroupAction::Add {
                member: GroupMember::Individual(provider),
                access: Access::read(),
            },
        ] {
            let change = Header::builder().build(
                &n.admin,
                ManagementExtension {
                    version: 1,
                    log_id: rand::random(),
                    group: GroupsExtensionArgs {
                        group_id: n.anchor.root,
                        dependencies: n.auth.tips(),
                        action,
                    },
                },
            );
            n.auth.accept(&change.encode()).unwrap();
            n.ledger = ServiceLedger::replay(n.anchor, &n.auth, n.ledger.records()).unwrap();
            let mut access = n.access(&n.provider);
            assert_eq!(
                access.ledger.virtual_network.revocation_owners.get(&id),
                Some(&provider)
            );
            assert!(access.ledger.subnet_offers().is_empty());
            assert!(!access.add_provider_receipts(&n.provider).unwrap());
            assert_eq!(access.ledger.records(), n.ledger.records());
        }
        assert!(n.access(&n.provider).member(provider));
    }

    #[test]
    fn certified_deny_survives_demotion_and_reopens_only_after_observation() {
        for with_cutoff in [true, false] {
            let mut n = Network::new();
            let allow = n.raw(&n.provider, n.l1(Some(VnRuleEffect::Allow)));
            n.append(allow);
            let deny = n
                .ledger
                .author(n.anchor, &n.auth, &n.admin, n.l1(Some(VnRuleEffect::Deny)))
                .unwrap();
            n.append(deny);
            let cutoff = if with_cutoff {
                Some(n.ledger.service_frontier_cutoff().unwrap())
            } else {
                let mut provider = n.access(&n.provider);
                assert!(provider.add_provider_receipts(&n.provider).unwrap());
                n.ledger = provider.ledger;
                None
            };
            let demotion = ManagementExtension {
                version: 1,
                log_id: [19; 16],
                group: GroupsExtensionArgs {
                    group_id: n.anchor.root,
                    dependencies: n.auth.tips(),
                    action: GroupAction::Demote {
                        member: GroupMember::Individual(n.admin.verifying_key()),
                        access: Access::read(),
                    },
                },
            }
            .sign_with_service_cutoff(&n.root, cutoff)
            .unwrap();
            n.auth.accept(&demotion).unwrap();
            let mut history = n.ledger.records().to_vec();
            history.reverse();
            let denied_ledger = ServiceLedger::replay(n.anchor, &n.auth, &history).unwrap();
            assert!(!n.l1_allowed(&denied_ledger));
            let mut provider = ServiceAccess {
                ledger: denied_ledger.clone(),
                ..n.access(&n.provider)
            };
            // Even a cutoff-certified deny cannot be newly signed for an old term.
            assert!(!provider.add_provider_receipts(&n.provider).unwrap());
            assert_eq!(provider.ledger.records(), denied_ledger.records());
            let clear = denied_ledger
                .author(n.anchor, &n.auth, &n.provider, n.l1(None))
                .unwrap();
            let denied_ledger = denied_ledger.merge(n.anchor, &n.auth, &[clear]).unwrap();
            let concurrent = n.raw(&n.provider, n.l1(Some(VnRuleEffect::Allow)));
            let still_denied = denied_ledger
                .merge(n.anchor, &n.auth, &[concurrent])
                .unwrap();
            assert!(!n.l1_allowed(&still_denied));
            let reopen = still_denied
                .author(
                    n.anchor,
                    &n.auth,
                    &n.provider,
                    n.l1(Some(VnRuleEffect::Allow)),
                )
                .unwrap();
            assert!(n.l1_allowed(&still_denied.merge(n.anchor, &n.auth, &[reopen]).unwrap()));
        }
    }

    #[test]
    fn approval_waits_for_the_cutoff_and_does_not_revive_on_reappointment() {
        let mut n = Network::new();
        let change_role = |n: &mut Network, log, action, cutoff| {
            let bytes = ManagementExtension {
                version: 1,
                log_id: [log; 16],
                group: GroupsExtensionArgs {
                    group_id: n.anchor.root,
                    dependencies: n.auth.tips(),
                    action,
                },
            }
            .sign_with_service_cutoff(&n.root, cutoff)
            .unwrap();
            n.auth.accept(&bytes).unwrap();
        };
        let other_admin = GroupMember::Individual(n.peer.verifying_key());
        change_role(
            &mut n,
            91,
            GroupAction::Promote {
                member: other_admin,
                access: Access::manage(),
            },
            None,
        );
        let ad = n
            .access(&n.provider)
            .sign_subnet_offer(
                &n.provider,
                n.provider.verifying_key(),
                "192.168.10.0/24".parse().unwrap(),
                None,
                None,
                1,
                None,
            )
            .unwrap();
        let offer = n.append(ad);
        let site = derive_site_id(&n.anchor, "office");
        let grant = n
            .access(&n.peer)
            .sign_approve_subnet_offer(&n.peer, offer, "office".into(), site, 1)
            .unwrap();
        n.append(grant);
        let partial = n.ledger.records().to_vec();
        let revoke = n
            .access(&n.admin)
            .sign_revoke_subnet_offer(&n.admin, offer)
            .unwrap();
        n.append(revoke.clone());
        let cutoff = n.ledger.service_frontier_cutoff().unwrap();
        let revoked_admin = GroupMember::Individual(n.admin.verifying_key());
        change_role(
            &mut n,
            92,
            GroupAction::Demote {
                member: revoked_admin.clone(),
                access: Access::read(),
            },
            Some(cutoff),
        );
        let waiting = ServiceLedger::replay(n.anchor, &n.auth, &partial).unwrap();
        assert!(waiting.subnet_offers()[0].approval.is_none());
        let closed = waiting.merge(n.anchor, &n.auth, &[revoke]).unwrap();
        assert!(!closed.has_active_raw_approval(offer));
        change_role(
            &mut n,
            93,
            GroupAction::Promote {
                member: revoked_admin,
                access: Access::manage(),
            },
            None,
        );
        n.ledger = ServiceLedger::replay(n.anchor, &n.auth, closed.records()).unwrap();
        assert!(n.ledger.subnet_offers()[0].approval.is_none());
        let mut provider = n.access(&n.provider);
        assert!(!provider.add_provider_receipts(&n.provider).unwrap());
        assert_eq!(provider.ledger.records(), closed.records());
        let fresh = n
            .access(&n.admin)
            .sign_approve_subnet_offer(&n.admin, offer, "office".into(), site, 1)
            .unwrap();
        n.append(fresh);
        assert!(n.ledger.has_active_raw_approval(offer));
    }

    #[test]
    fn wide_signed_frontiers_round_trip_at_the_cbor_boundary() {
        let n = Network::new();
        let allows: Vec<_> = (0..4096)
            .map(|_| n.raw(&n.provider, n.l1(Some(VnRuleEffect::Allow))))
            .collect();
        for count in [512, 513, 1024, 4096] {
            let ledger = n.ledger.merge(n.anchor, &n.auth, &allows[..count]).unwrap();
            let deny = ledger
                .author(
                    n.anchor,
                    &n.auth,
                    &n.provider,
                    n.l1(Some(VnRuleEffect::Deny)),
                )
                .unwrap();
            let ext = Header::<Extension>::decode(&deny).unwrap().extensions;
            assert_eq!(ext.parents().count(), count);
            assert_eq!(ext.dependency_chunks.is_some(), count > 512);
            if let Some(chunks) = &ext.dependency_chunks {
                let mut malformed = ext.clone();
                let mut duplicate = chunks.clone();
                duplicate[1][0] = duplicate[0][255];
                malformed.dependency_chunks = Some(duplicate);
                assert!(malformed.check_frontier().is_err());
                let mut short = chunks.clone();
                short[0].pop();
                malformed.dependency_chunks = Some(short);
                assert!(malformed.check_frontier().is_err());
            }
            let closed = ledger.merge(n.anchor, &n.auth, &[deny]).unwrap();
            let mut wire = closed.records().to_vec();
            wire.reverse();
            let copy = ServiceLedger::replay(n.anchor, &n.auth, &wire).unwrap();
            assert_eq!(closed.records(), copy.records());
            assert!(!n.l1_allowed(&copy));
        }
    }

    #[test]
    fn replay_keeps_the_approval_frontier_at_each_prefix_of_a_linear_chain() {
        let n = Network::new();
        let ad = n
            .access(&n.provider)
            .sign_subnet_offer(
                &n.provider,
                n.provider.verifying_key(),
                "192.168.10.0/24".parse().unwrap(),
                None,
                None,
                1,
                None,
            )
            .unwrap();
        let offer_id = Hash::digest(&ad);
        let mut history = vec![ad];
        let mut parents = Vec::new();
        let mut expected = Vec::new();
        for index in 0..256 {
            let command = if index % 2 == 0 {
                ServiceAction::ApproveSubnetOffer {
                    offer_id,
                    route_id: "office".into(),
                    site_id: derive_site_id(&n.anchor, "office"),
                    priority: 1,
                    backup_for_route_id: None,
                }
            } else {
                ServiceAction::RevokeSubnetOffer { offer_id }
            };
            let record = n.raw_with_parents(&n.admin, command, parents);
            let id = Hash::digest(&record);
            expected.push(id);
            parents = vec![id];
            history.push(record);
        }
        history.reverse();
        let ledger = ServiceLedger::replay(n.anchor, &n.auth, &history).unwrap();
        for id in expected {
            assert_eq!(
                ledger.virtual_network.approval_views[&id][&offer_id].versions,
                BTreeSet::from([id])
            );
        }
        assert!(!ledger.has_active_raw_approval(offer_id));
    }

    #[test]
    fn backup_requires_an_explicit_matching_offer_and_approval() {
        let mut n = Network::new();
        let prefix: Ipv4Cidr = "192.168.10.0/24".parse().unwrap();
        let site = derive_site_id(&n.anchor, "office");
        let primary = n
            .access(&n.provider)
            .sign_subnet_offer(
                &n.provider,
                n.provider.verifying_key(),
                prefix,
                Some("office".into()),
                None,
                1,
                None,
            )
            .unwrap();
        let primary = n.append(primary);
        let approve = n
            .access(&n.admin)
            .sign_approve_subnet_offer(&n.admin, primary, "office".into(), site, 1)
            .unwrap();
        n.append(approve);
        for backup in [false, true] {
            let ad = n
                .access(&n.peer)
                .sign_subnet_offer(
                    &n.peer,
                    n.peer.verifying_key(),
                    prefix,
                    None,
                    backup.then(|| "office".into()),
                    2,
                    None,
                )
                .unwrap();
            let ad = n.append(ad);
            let admin = n.access(&n.admin);
            assert!(
                admin
                    .sign_approve_subnet_offer(&n.admin, ad, "office".into(), site, 2)
                    .is_err()
            );
            let result = admin.sign_subnet_approval(
                &n.admin,
                ad,
                "office".into(),
                site,
                2,
                Some("office".into()),
            );
            if backup {
                n.append(result.unwrap());
            } else {
                assert!(result.is_err());
            }
        }
        assert_eq!(
            n.ledger
                .subnet_offers()
                .iter()
                .filter(|o| o.approval.is_some())
                .count(),
            2
        );
        assert!(
            n.access(&n.admin)
                .sign_subnet_offer(
                    &n.admin,
                    n.provider.verifying_key(),
                    prefix,
                    None,
                    None,
                    1,
                    None
                )
                .is_err()
        );
    }

    #[test]
    fn reserve_boundary_admits_only_verified_tightening_closures() {
        let n = Network::new();
        let provider = n.provider.verifying_key();
        let invite = || {
            n.raw(
                &n.provider,
                ServiceAction::InviteGuest {
                    provider,
                    service: Service::Files,
                    token_hash: Hash::digest([7; 32]),
                    created: 1,
                    expires: i64::MAX as u64,
                },
            )
        };
        let end = |id| n.raw(&n.provider, ServiceAction::EndGuest { invitation: id });
        let mut history = Vec::new();
        for _ in 0..(MAX_RECORDS - EMERGENCY_SLOTS - 2) / 2 {
            let open = invite();
            let close = end(Hash::digest(&open));
            history.extend([open, close]);
        }
        let live = invite();
        let live_id = Hash::digest(&live);
        history.extend([
            n.raw(
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        guests: true,
                        ..Default::default()
                    },
                },
            ),
            live,
        ]);
        let base = ServiceLedger::replay(n.anchor, &n.auth, &history).unwrap();
        assert_eq!(base.records().len(), MAX_RECORDS - EMERGENCY_SLOTS);
        // Cross the reserve boundary with an actual conflicting ACL. The
        // original guest grant and its concurrent denial must both survive.
        let deny = n.raw(
            &n.admin,
            ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous: None,
                rule: ServiceRule::default(),
            },
        );
        let (fork, error) = base.reconcile(n.anchor, &n.auth, &[deny, end(live_id)]);
        assert!(error.is_none());
        assert!(fork.guests[&live_id].status.ended);
        let status = fork.rule(provider, Service::Files);
        assert!(!status.rule.guests);
        assert_ne!(
            status.revision,
            base.rule(provider, Service::Files).revision
        );
        let copy = ServiceLedger::replay(n.anchor, &n.auth, fork.records()).unwrap();
        assert_eq!(
            copy.rule(provider, Service::Files).revision,
            status.revision
        );
        assert!(!copy.rule(provider, Service::Files).rule.guests);
        let resolution = copy
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: status.revision,
                    rule: status.rule,
                },
            )
            .unwrap();
        let resolved = copy
            .merge(n.anchor, &n.auth, std::slice::from_ref(&resolution))
            .unwrap();
        assert_eq!(
            resolved.rule(provider, Service::Files).revision,
            Some(Hash::digest(resolution))
        );
        assert!(!resolved.rule(provider, Service::Files).rule.guests);

        let new_parent = n.raw(&n.provider, n.l1(Some(VnRuleEffect::Allow)));
        let new_id = Hash::digest(&new_parent);
        let unauthorized =
            n.raw_with_parents(&n.peer, n.l1(Some(VnRuleEffect::Deny)), vec![new_id]);
        let claim = n.raw(
            &n.peer,
            ServiceAction::ClaimVirtualIpConflict {
                peer: n.peer.verifying_key(),
                salt: 1,
            },
        );
        let claim_id = Hash::digest(&claim);
        let unrelated =
            n.raw_with_parents(&n.provider, n.l1(Some(VnRuleEffect::Deny)), vec![claim_id]);
        let missing = n.raw_with_parents(&n.provider, n.l1(None), vec![Hash::digest(b"absent")]);
        let (next, error) = base.reconcile(
            n.anchor,
            &n.auth,
            &[
                unauthorized,
                new_parent.clone(),
                claim,
                unrelated,
                missing,
                end(live_id),
            ],
        );
        assert!(error.is_some());
        assert!(next.guests[&live_id].status.ended);
        let copy = ServiceLedger::replay(n.anchor, &n.auth, next.records()).unwrap();
        assert!(!copy.virtual_history.contains_key(&new_id));
        assert!(!copy.virtual_history.contains_key(&claim_id));
        let clear = n.raw_with_parents(&n.provider, n.l1(None), vec![new_id]);
        let cleared = copy
            .merge(n.anchor, &n.auth, &[clear.clone(), new_parent])
            .unwrap();
        assert!(cleared.virtual_history.contains_key(&Hash::digest(&clear)));
        assert!(!n.l1_allowed(&cleared));
        assert!(
            cleared
                .author(n.anchor, &n.auth, &n.provider, n.l1(None))
                .is_err()
        );
    }

    #[test]
    fn full_history_packs_signed_witnesses_and_admits_deny_revoke_and_root_pool_update() {
        let network = Network::new();
        let mut history = Vec::new();
        let mut parents = Vec::new();
        for _ in 0..MAX_RECORDS - 2 {
            let record = network.raw_with_parents(
                &network.provider,
                network.l1(Some(VnRuleEffect::Allow)),
                parents,
            );
            parents = vec![Hash::digest(&record)];
            history.push(record);
        }
        let advertisement = network.raw(
            &network.provider,
            ServiceAction::AdvertiseSubnetOffer {
                provider: network.provider.verifying_key(),
                prefix: "192.168.10.0/24".parse().unwrap(),
                site_label: None,
                backup_for_route_id: None,
                priority: 1,
                label: None,
            },
        );
        let offer_id = Hash::digest(&advertisement);
        let approval = network.raw(
            &network.admin,
            ServiceAction::ApproveSubnetOffer {
                backup_for_route_id: None,
                offer_id,
                route_id: "office".into(),
                site_id: derive_site_id(&network.anchor, "office"),
                priority: 1,
            },
        );
        history.extend([advertisement, approval]);
        let full = network
            .ledger
            .merge(network.anchor, &network.auth, &history)
            .unwrap();
        assert!(network.l1_allowed(&full));
        assert!(full.records().len() < MAX_RECORDS - EMERGENCY_SLOTS);
        assert!(
            full.records()
                .iter()
                .any(|entry| entry.starts_with(WITNESS_BLOCK))
        );
        assert!(full.previously_approved_subnet_offers().contains(&offer_id));
        let pool = VirtualNetworkPool {
            ipv4: "172.16.0.0/12".parse().unwrap(),
            ..full.virtual_network_pool()
        };
        let records = [
            full.author(
                network.anchor,
                &network.auth,
                &network.provider,
                network.l1(Some(VnRuleEffect::Deny)),
            )
            .unwrap(),
            full.author(
                network.anchor,
                &network.auth,
                &network.admin,
                ServiceAction::RevokeSubnetOffer { offer_id },
            )
            .unwrap(),
            full.author(
                network.anchor,
                &network.auth,
                &network.root,
                ServiceAction::SetVirtualNetworkPool {
                    ipv4: pool.ipv4,
                    ipv6_ula: pool.ipv6_ula,
                },
            )
            .unwrap(),
        ];
        let next = full.merge(network.anchor, &network.auth, &records).unwrap();
        let copied = ServiceLedger::replay(network.anchor, &network.auth, next.records()).unwrap();
        assert_eq!(next.records(), copied.records());
        assert!(!network.l1_allowed(&copied));
        assert!(copied.subnet_offers()[0].approval.is_none());
        assert!(
            copied
                .previously_approved_subnet_offers()
                .contains(&offer_id)
        );
        assert_eq!(copied.virtual_network_pool(), pool);
    }

    #[test]
    fn editing_one_peer_requires_the_displayed_revision_at_edit_and_signing() {
        let mut network = Network::new();
        let provider = network.provider.verifying_key();
        let target = RuleTarget::Peer(network.admin.verifying_key());
        let edit = |ledger: &ServiceLedger, revision, target| {
            ledger.edit_rule(provider, Service::Files, revision, target, true)
        };
        let old = edit(&network.ledger, None, target).unwrap();
        let other = network.peer.verifying_key();
        let record = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.provider,
                edit(&network.ledger, None, RuleTarget::Peer(other)).unwrap(),
            )
            .unwrap();
        let revision = network.append(record);
        assert!(matches!(
            edit(&network.ledger, None, target),
            Err(PolicyError::StaleRevision)
        ));
        assert!(matches!(
            network
                .ledger
                .author(network.anchor, &network.auth, &network.admin, old),
            Err(PolicyError::StaleRevision)
        ));
        let record = network
            .ledger
            .author(
                network.anchor,
                &network.auth,
                &network.admin,
                edit(&network.ledger, Some(revision), target).unwrap(),
            )
            .unwrap();
        network.append(record);
        let rule = network.ledger.rule(provider, Service::Files).rule;
        assert!(rule.allows_member(other));
        assert!(rule.allows_member(network.admin.verifying_key()));
    }

    #[test]
    fn a_bare_digest_cannot_shadow_another_visible_site() {
        let mut network = Network::new();
        let key = network.provider.clone();
        let provider = key.verifying_key();
        let owner = Some(VerifyingKeyId::from_bytes(*provider.as_bytes()));
        let mut publish = |label| {
            let ad = network
                .access(&key)
                .sign_subnet_offer(
                    &key,
                    provider,
                    "192.168.10.0/24".parse().unwrap(),
                    Some(label),
                    None,
                    1,
                    None,
                )
                .unwrap();
            network.append(ad)
        };
        let a = publish("branch".into());
        let b = publish(a.to_hex());
        let bare = LocalApiOfferSelector::Bare(a.to_hex());
        assert!(matches!(
            network.ledger.resolve_subnet_offer(&bare, owner),
            Err(LocalApiErrorCode::AmbiguousPeer)
        ));
        let exact = LocalApiOfferSelector::Exact(DigestId::from_bytes(*a.as_bytes()));
        assert_eq!(
            network.ledger.resolve_subnet_offer(&exact, owner).unwrap(),
            a
        );
        let withdraw = network
            .access(&key)
            .sign_withdraw_subnet_offer(&key, provider, a)
            .unwrap();
        network.append(withdraw);
        assert!(network.access(&key).reconfirm_subnet_offer(a).is_err());
        assert_eq!(
            network.ledger.resolve_subnet_offer(&bare, owner).unwrap(),
            b
        );
    }

    #[test]
    fn revocation_retains_the_offer_but_not_an_installable_route() {
        use crate::virtual_network::route_table::{ConsentState, RouteMode};
        let mut network = Network::new();
        let prefix = "192.168.10.0/24".parse().unwrap();
        let site = derive_site_id(&network.anchor, "office");
        let admin = network.admin.clone();
        let provider = network.provider.verifying_key();
        let publish = network
            .access(&network.provider)
            .sign_subnet_offer(
                &network.provider,
                provider,
                prefix,
                Some("office".into()),
                None,
                1,
                None,
            )
            .unwrap();
        let offer = network.append(publish);
        let approve = |network: &Network| {
            network
                .access(&admin)
                .sign_approve_subnet_offer(&admin, offer, "office".into(), site, 1)
                .unwrap()
        };
        let saved = LocalRouteAcceptance {
            enabled: true,
            via6: true,
            accepted_prefix: Some(prefix),
            accepted_site_id: Some(site),
        };
        let state = |ledger: &ServiceLedger| {
            let table = SubnetRoutingTable::from_ledger(
                ledger,
                &BTreeMap::from([("office".into(), saved)]),
                &Default::default(),
                &BTreeSet::from([offer]),
                &ledger.virtual_network_pool(),
                true,
            );
            saved.state(table.route("office"))
        };
        network.append(approve(&network));
        assert_eq!(
            state(&network.ledger),
            ConsentState::Matching(RouteMode::Via6)
        );
        let revoke = network
            .access(&admin)
            .sign_revoke_subnet_offer(&admin, offer)
            .unwrap();
        network.append(revoke);
        let reopened =
            ServiceLedger::replay(network.anchor, &network.auth, network.ledger.records()).unwrap();
        assert_eq!(state(&reopened), ConsentState::Dormant(RouteMode::Via6));
        assert_eq!(
            reopened.subnet_offers()[0].site_label.as_deref(),
            Some("office")
        );
        assert!(
            network
                .access(&network.provider)
                .reconfirm_subnet_offer(offer)
                .is_err()
        );
        network.append(approve(&network));
        assert_eq!(
            state(&network.ledger),
            ConsentState::Matching(RouteMode::Via6)
        );
        let withdraw = network
            .access(&network.provider)
            .sign_withdraw_subnet_offer(&network.provider, provider, offer)
            .unwrap();
        network.append(withdraw);
        assert!(
            network
                .access(&network.provider)
                .reconfirm_subnet_offer(offer)
                .is_err()
        );
        assert_eq!(network.ledger.subnet_offers().len(), 1);
    }

    #[test]
    fn named_primary_conflict_can_be_revoked_but_not_reconfirmed() {
        use miocube_types::virtual_network::SubnetOfferApproval;
        let mut network = Network::new();
        let prefix = "192.168.10.0/24".parse().unwrap();
        let site = derive_site_id(&network.anchor, "office");
        let mut ids = Vec::new();
        for key in [&network.provider, &network.peer] {
            let ad = network
                .access(key)
                .sign_subnet_offer(
                    key,
                    key.verifying_key(),
                    prefix,
                    Some("office".into()),
                    None,
                    1,
                    None,
                )
                .unwrap();
            ids.push((Hash::digest(&ad), ad));
        }
        let [(a, left), (b, right)]: [_; 2] = ids.try_into().unwrap();
        network.append(left);
        network.append(right);
        let admin = network.access(&network.admin);
        let approve = |id| {
            admin
                .sign_approve_subnet_offer(&network.admin, id, "office".into(), site, 1)
                .unwrap()
        };
        let first = approve(a);
        let second = approve(b);
        for order in [[first.clone(), second.clone()], [second, first]] {
            let ledger = admin
                .ledger
                .merge(network.anchor, &network.auth, &order)
                .unwrap();
            for offer in ledger.subnet_offers() {
                let decision = offer.decision(&ledger);
                assert_eq!(decision.approval, SubnetOfferApproval::Conflicted);
                assert!(decision.has_raw_approval);
            }
            network.ledger = ledger;
            assert!(
                network
                    .access(&network.provider)
                    .reconfirm_subnet_offer(a)
                    .is_err()
            );
            let revoke = network
                .access(&network.admin)
                .sign_revoke_subnet_offer(&network.admin, b)
                .unwrap();
            network.append(revoke);
            let owner = network.access(&network.provider);
            assert_eq!(owner.reconfirm_subnet_offer(a).unwrap().prefix, prefix);
            assert!(owner.reconfirm_subnet_offer(b).is_err());
            assert!(network.ledger.subnet_offers().iter().any(|offer| {
                offer.offer_id == b
                    && offer.decision(&network.ledger).approval == SubnetOfferApproval::Revoked
            }));
        }
    }

    #[test]
    fn two_verified_approvals_for_a_colliding_site_are_both_unusable_until_revoked() {
        let mut network = Network::new();
        let mut seen = std::collections::HashMap::new();
        let (site, left, right) = (0..500_000)
            .find_map(|index| {
                let route = format!("site-{index}");
                let site = derive_site_id(&network.anchor, &route);
                seen.insert(site, route.clone())
                    .map(|other| (site, other, route))
            })
            .expect("collision in fixed site-ID fixture");
        let provider = network.provider.verifying_key();
        let mut last_offer = None;
        for route_id in [left, right] {
            let ad = network.raw(
                &network.provider,
                ServiceAction::AdvertiseSubnetOffer {
                    provider,
                    prefix: "192.168.10.0/24".parse().unwrap(),
                    site_label: None,
                    backup_for_route_id: None,
                    priority: 1,
                    label: None,
                },
            );
            let offer_id = network.append(ad);
            if last_offer.is_some() {
                assert!(
                    network
                        .access(&network.admin)
                        .sign_approve_subnet_offer(
                            &network.admin,
                            offer_id,
                            route_id.clone(),
                            site,
                            1
                        )
                        .is_err()
                );
            }
            let approval = network.raw(
                &network.admin,
                ServiceAction::ApproveSubnetOffer {
                    offer_id,
                    route_id,
                    site_id: site,
                    priority: 1,
                    backup_for_route_id: None,
                },
            );
            network.append(approval);
            last_offer = Some(offer_id);
        }
        assert!(
            network
                .ledger
                .subnet_offers()
                .iter()
                .all(|offer| offer.conflicted && offer.approval.is_none())
        );
        assert!(network.ledger.has_active_raw_approval(last_offer.unwrap()));
        assert_eq!(
            network
                .ledger
                .raw_approval_frontier(last_offer.unwrap())
                .len(),
            2
        );
        let revoke = network
            .access(&network.admin)
            .sign_revoke_subnet_offer(&network.admin, last_offer.unwrap())
            .unwrap();
        network.append(revoke);
        assert!(!network.ledger.has_active_raw_approval(last_offer.unwrap()));
        let offers = network.ledger.subnet_offers();
        assert!(offers.iter().all(|offer| !offer.conflicted));
        assert_eq!(
            offers
                .iter()
                .filter(|offer| offer.approval.is_some())
                .count(),
            1
        );
    }

    #[test]
    fn concurrent_approval_and_revocation_converge_without_activating_an_offer() {
        let mut network = Network::new();
        let provider = network.provider.verifying_key();
        let ad = network
            .access(&network.provider)
            .sign_advertise_subnet_offer(
                &network.provider,
                provider,
                "192.168.10.0/24".parse().unwrap(),
                None,
                10,
                None,
            )
            .unwrap();
        let id = network.append(ad.clone());
        let admin = network.access(&network.admin);
        let site = derive_site_id(&network.anchor, "office");
        let approved = admin
            .sign_approve_subnet_offer(&network.admin, id, "office".into(), site, 10)
            .unwrap();
        let revoked = admin.sign_revoke_subnet_offer(&network.admin, id).unwrap();
        for history in [
            vec![ad.clone(), approved.clone(), revoked.clone()],
            vec![ad, revoked, approved],
        ] {
            let ledger = ServiceLedger::replay(network.anchor, &network.auth, &history).unwrap();
            assert!(ledger.subnet_offers()[0].approval.is_none());
            let access = ServiceAccess {
                ledger: ledger.clone(),
                ..admin.clone()
            };
            let restored = access
                .sign_approve_subnet_offer(&network.admin, id, "office".into(), site, 10)
                .unwrap();
            let ledger = ledger
                .merge(network.anchor, &network.auth, &[restored])
                .unwrap();
            assert_eq!(
                ledger.subnet_offers()[0].approval.as_ref().unwrap().site_id,
                site
            );
        }
    }

    #[test]
    fn legacy_extension_serialization_does_not_gain_virtual_fields() {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        struct LegacyExtension {
            version: u8,
            anchor: NetworkAnchor,
            nonce: [u8; 16],
            management: Vec<Hash>,
            command: ServiceAction,
        }
        let network = Network::new();
        let command = ServiceAction::Declare {
            provider: network.provider.verifying_key(),
            service: Service::Files,
            previous: None,
            capable: true,
            enabled: true,
        };
        let legacy = Header::builder()
            .build(
                &network.provider,
                LegacyExtension {
                    version: 1,
                    anchor: network.anchor,
                    nonce: [4; 16],
                    management: network.auth.tips(),
                    command: command.clone(),
                },
            )
            .encode();
        let unchanged = Header::builder()
            .build(
                &network.provider,
                Extension {
                    version: 1,
                    anchor: network.anchor,
                    nonce: [4; 16],
                    management: network.auth.tips(),
                    command,
                    dependencies: Vec::new(),
                    dependency_chunks: None,
                },
            )
            .encode();
        assert_eq!(legacy, unchanged);
        assert!(
            ServiceLedger::replay(network.anchor, &network.auth, &[legacy])
                .unwrap()
                .declaration(network.provider.verifying_key(), Service::Files)
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn guest_invitation_preserves_authenticated_relay_and_signaling_bootstrap() {
        use crate::client_invitation::{BootstrapContact, BootstrapRelay, BootstrapSignaling};

        let network = Network::new();
        let token = [0x3c; 32];
        let issuer_key = SigningKey::generate();
        let issuer_addr = iroh::EndpointAddr::new(
            iroh::EndpointId::from_bytes(issuer_key.verifying_key().as_bytes()).unwrap(),
        );
        let record = Header::builder()
            .build(
                &issuer_key,
                Extension {
                    version: 1,
                    anchor: network.anchor,
                    nonce: [9; 16],
                    management: network.auth.tips(),
                    command: ServiceAction::InviteGuest {
                        provider: issuer_key.verifying_key(),
                        service: Service::Files,
                        token_hash: Hash::digest(token.as_slice()),
                        created: 10,
                        expires: 100,
                    },
                    dependencies: Vec::new(),
                    dependency_chunks: None,
                },
            )
            .encode();
        let bootstrap = BootstrapContact {
            relays: vec![
                BootstrapRelay::new("https://relay.corp.example/")
                    .with_auth_token("guest-bootstrap-token")
                    .with_data_relay(false),
            ],
            signaling: vec![
                BootstrapSignaling::Mqtt {
                    url: "mqtts://broker.corp.example:8883".into(),
                },
                BootstrapSignaling::Irc {
                    url: "ircs://irc.corp.example:6697".into(),
                },
            ],
        };
        let invitation = GuestInvitation {
            anchor: network.anchor,
            issuer: issuer_addr.clone(),
            provider: issuer_addr,
            bootstrap: bootstrap.clone(),
            record,
            token,
        };
        let link = invitation.text().expect("encode guest link");
        let decoded = GuestInvitation::decode(link.as_bytes()).expect("decode guest link");
        assert_eq!(decoded.bootstrap, bootstrap);
        let ordinary = decoded.ordinary_contact().expect("ordinary contact");
        assert_eq!(ordinary.bootstrap(), &bootstrap);

        // Invalid signaling URL inside guest invitation bootstrap is rejected on decode.
        let mut bad = invitation;
        bad.bootstrap.signaling.push(BootstrapSignaling::Mqtt {
            url: "https://wrong-scheme.example/".into(),
        });
        assert!(bad.encode().is_err());
    }
}

#[cfg(test)]
#[path = "service_policy_tests.rs"]
mod service_policy_tests;
