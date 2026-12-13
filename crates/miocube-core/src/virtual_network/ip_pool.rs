//! Canonical network prefixes and deterministic virtual address assignment.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

use miocube_types::virtual_network::{LocalVipConflict, LocalVipConflicts};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};

use crate::management_auth::NetworkAnchor;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid IP prefix")]
pub struct CidrError;

macro_rules! cidr {
    ($name:ident, $addr:ty, $bits:ty) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name {
            addr: $addr,
            prefix_len: u8,
        }

        impl $name {
            pub fn new(addr: $addr, prefix_len: u8) -> Result<Self, CidrError> {
                if u32::from(prefix_len) > <$bits>::BITS {
                    return Err(CidrError);
                }
                Ok(Self {
                    addr: <$addr>::from(<$bits>::from(addr) & Self::mask(prefix_len)),
                    prefix_len,
                })
            }

            fn mask(prefix_len: u8) -> $bits {
                <$bits>::MAX
                    .checked_shl(<$bits>::BITS - u32::from(prefix_len))
                    .unwrap_or(0)
            }

            pub fn addr(&self) -> $addr {
                self.addr
            }

            pub fn prefix_len(&self) -> u8 {
                self.prefix_len
            }

            pub fn contains_ip(&self, addr: $addr) -> bool {
                <$bits>::from(addr) & Self::mask(self.prefix_len) == <$bits>::from(self.addr)
            }

            pub fn overlaps(&self, other: &Self) -> bool {
                self.contains_ip(other.addr) || other.contains_ip(self.addr)
            }

            pub fn is_subnet_of(&self, other: &Self) -> bool {
                self.prefix_len >= other.prefix_len && other.contains_ip(self.addr)
            }

            /// Number of addresses, including network and broadcast addresses.
            /// Saturates at u128::MAX for the IPv6 /0.
            pub fn host_count(&self) -> u128 {
                1u128
                    .checked_shl(<$bits>::BITS - u32::from(self.prefix_len))
                    .unwrap_or(u128::MAX)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}/{}", self.addr, self.prefix_len)
            }
        }

        impl FromStr for $name {
            type Err = CidrError;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let (addr, prefix) = value.split_once('/').ok_or(CidrError)?;
                Self::new(
                    addr.parse().map_err(|_| CidrError)?,
                    prefix.parse().map_err(|_| CidrError)?,
                )
            }
        }

        impl TryFrom<String> for $name {
            type Error = CidrError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                value.parse()
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.to_string()
            }
        }
    };
}

cidr!(Ipv4Cidr, Ipv4Addr, u32);
cidr!(Ipv6Cidr, Ipv6Addr, u128);

impl Ipv4Cidr {
    /// Excludes the subnet address and directed broadcast where they exist.
    /// Both /31 endpoints and a /32 host route are usable.
    pub fn contains_unicast_host(&self, addr: Ipv4Addr) -> bool {
        if !self.contains_ip(addr) {
            return false;
        }
        let offset = u32::from(addr) - u32::from(self.addr);
        self.prefix_len >= 31 || (offset != 0 && u128::from(offset) + 1 != self.host_count())
    }

    pub(crate) fn is_unicast_route(&self) -> bool {
        (8..=32).contains(&self.prefix_len)
            && !["0.0.0.0/8", "127.0.0.0/8", "169.254.0.0/16", "224.0.0.0/3"]
                .iter()
                .any(|range| self.overlaps(&range.parse().expect("fixed IPv4 prefix")))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualNetworkPool {
    pub ipv4: Ipv4Cidr,
    pub ipv6_ula: Ipv6Cidr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PoolError {
    #[error("IPv4 pool must be an RFC 1918 or CGNAT prefix of length /8 through /24")]
    Ipv4,
    #[error("IPv6 pool must be a /48 inside fd00::/8")]
    Ipv6,
}

impl VirtualNetworkPool {
    pub fn for_anchor(anchor: &NetworkAnchor) -> Self {
        let hash = anchor_hasher(b"miocube-vn-ula-v1", anchor).finalize();
        let mut octets = [0; 16];
        octets[0] = 0xfd;
        octets[1..6].copy_from_slice(&hash.as_bytes()[..5]);
        Self {
            ipv4: "100.64.0.0/10".parse().expect("fixed CGNAT prefix"),
            ipv6_ula: Ipv6Cidr::new(octets.into(), 48).expect("fixed ULA prefix length"),
        }
    }

    pub fn validate(&self) -> Result<(), PoolError> {
        // Containment in these four ranges also excludes all reserved space
        // relevant here (including 198.18.0.0/15 and the unspecified range).
        if !(8..=24).contains(&self.ipv4.prefix_len())
            || ![
                "10.0.0.0/8",
                "172.16.0.0/12",
                "192.168.0.0/16",
                "100.64.0.0/10",
            ]
            .iter()
            .any(|range| {
                self.ipv4
                    .is_subnet_of(&range.parse().expect("fixed pool prefix"))
            })
        {
            return Err(PoolError::Ipv4);
        }
        if self.ipv6_ula.prefix_len() != 48 || self.ipv6_ula.addr().octets()[0] != 0xfd {
            return Err(PoolError::Ipv6);
        }
        Ok(())
    }
}

fn anchor_hasher(domain: &[u8], anchor: &NetworkAnchor) -> blake3::Hasher {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(anchor.root.as_bytes());
    hasher.update(anchor.genesis.as_bytes());
    hasher
}

pub const NODE_VIP_TYPE_TAG: u16 = 0x0001;
pub const VIA6_TYPE_TAG: u16 = 0x4601;

/// Derive candidates from a validated pool. CIDRs enter the hash as canonical
/// network-order address octets followed by the one-byte prefix length.
pub fn derive_raw_vips(
    anchor: &NetworkAnchor,
    pool: &VirtualNetworkPool,
    peer: VerifyingKey,
    salt: u32,
) -> (Ipv4Addr, Ipv6Addr) {
    let hash = anchor_hasher(b"miocube-vn-vip-v1", anchor)
        .update(&pool.ipv4.addr().octets())
        .update(&[pool.ipv4.prefix_len()])
        .update(&pool.ipv6_ula.addr().octets())
        .update(&[pool.ipv6_ula.prefix_len()])
        .update(peer.as_bytes())
        .update(&salt.to_be_bytes())
        .finalize();
    let bytes = hash.as_bytes();
    let v4_hash = u64::from_be_bytes(bytes[..8].try_into().unwrap());
    let offset = 1 + v4_hash % (pool.ipv4.host_count() as u64 - 2);
    let mut v6 = pool.ipv6_ula.addr().octets();
    v6[6..8].copy_from_slice(&NODE_VIP_TYPE_TAG.to_be_bytes());
    v6[8..].copy_from_slice(&bytes[8..16]);
    if v6[8..] == [0; 8] {
        v6[15] = 1;
    }
    (
        (u32::from(pool.ipv4.addr()) + offset as u32).into(),
        v6.into(),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConflictClaim {
    pub salt: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerVirtualIpAssignment {
    pub peer: VerifyingKey,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub conflict_unresolved: bool,
}

/// Physical precedence is local; it never changes the signed allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalVips {
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub conflicts: LocalVipConflicts,
}

impl PeerVirtualIpAssignment {
    pub fn local_vips(&self, overlaps: impl Fn(IpAddr) -> bool) -> LocalVips {
        let conflict = |ip: Option<IpAddr>| match ip {
            None => Some(LocalVipConflict::AllocationCollision),
            Some(ip) if overlaps(ip) => Some(LocalVipConflict::PhysicalOverlap),
            Some(_) => None,
        };
        let conflicts = LocalVipConflicts {
            ipv4: conflict(self.ipv4.map(IpAddr::V4)),
            ipv6: conflict(self.ipv6.map(IpAddr::V6)),
        };
        LocalVips {
            ipv4: self.ipv4.filter(|_| conflicts.ipv4.is_none()),
            ipv6: self.ipv6.filter(|_| conflicts.ipv6.is_none()),
            conflicts,
        }
    }
}

fn candidates(
    anchor: &NetworkAnchor,
    pool: &VirtualNetworkPool,
    members: &[VerifyingKey],
    claims: &BTreeMap<VerifyingKey, ConflictClaim>,
) -> BTreeMap<VerifyingKey, (Ipv4Addr, Ipv6Addr)> {
    members
        .iter()
        .copied()
        .map(|peer| {
            let salt = claims.get(&peer).map_or(0, |claim| claim.salt);
            (peer, derive_raw_vips(anchor, pool, peer, salt))
        })
        .collect()
}

pub fn resolve_network_vips(
    anchor: &NetworkAnchor,
    pool: &VirtualNetworkPool,
    members: &[VerifyingKey],
    conflict_claims: &BTreeMap<VerifyingKey, ConflictClaim>,
) -> BTreeMap<VerifyingKey, PeerVirtualIpAssignment> {
    let candidates = candidates(anchor, pool, members, conflict_claims);
    let (mut v4_counts, mut v6_counts) = (BTreeMap::new(), BTreeMap::new());
    for (v4, v6) in candidates.values() {
        *v4_counts.entry(*v4).or_insert(0usize) += 1;
        *v6_counts.entry(*v6).or_insert(0usize) += 1;
    }
    candidates
        .into_iter()
        .map(|(peer, (v4, v6))| {
            let ipv4 = (v4_counts[&v4] == 1).then_some(v4);
            let ipv6 = (v6_counts[&v6] == 1).then_some(v6);
            (
                peer,
                PeerVirtualIpAssignment {
                    peer,
                    ipv4,
                    ipv6,
                    conflict_unresolved: ipv4.is_none() || ipv6.is_none(),
                },
            )
        })
        .collect()
}

/// Suggestion only: it takes a replayed signed claim to change an assignment.
pub fn suggest_conflict_claim(
    anchor: &NetworkAnchor,
    pool: &VirtualNetworkPool,
    members: &[VerifyingKey],
    conflict_claims: &BTreeMap<VerifyingKey, ConflictClaim>,
    peer: VerifyingKey,
) -> Option<ConflictClaim> {
    let mut others = candidates(anchor, pool, members, conflict_claims);
    others.remove(&peer)?;
    let v4 = others.values().map(|&(ip, _)| ip).collect::<BTreeSet<_>>();
    let v6 = others.values().map(|&(_, ip)| ip).collect::<BTreeSet<_>>();
    if v4.len() as u128 >= pool.ipv4.host_count() - 2 {
        return None;
    }
    (0..=u32::MAX).find_map(|salt| {
        let (candidate_v4, candidate_v6) = derive_raw_vips(anchor, pool, peer, salt);
        (!v4.contains(&candidate_v4) && !v6.contains(&candidate_v6))
            .then_some(ConflictClaim { salt })
    })
}

pub fn derive_site_id(anchor: &NetworkAnchor, route_id: &str) -> u32 {
    let hash = anchor_hasher(b"miocube-vn-site-v1", anchor)
        .update(route_id.as_bytes())
        .finalize();
    u32::from_be_bytes(hash.as_bytes()[..4].try_into().unwrap()).max(1)
}

pub fn via6_prefix_for_site(pool: &VirtualNetworkPool, site_id: u32) -> Ipv6Cidr {
    Ipv6Cidr::new(encode_via6(pool, site_id, Ipv4Addr::UNSPECIFIED), 96)
        .expect("fixed 4via6 prefix length")
}

pub fn encode_via6(pool: &VirtualNetworkPool, site_id: u32, ipv4: Ipv4Addr) -> Ipv6Addr {
    let mut addr = pool.ipv6_ula.addr().octets();
    addr[6..8].copy_from_slice(&VIA6_TYPE_TAG.to_be_bytes());
    addr[8..12].copy_from_slice(&site_id.to_be_bytes());
    addr[12..].copy_from_slice(&ipv4.octets());
    addr.into()
}

pub fn decode_via6(pool: &VirtualNetworkPool, addr: Ipv6Addr) -> Option<(u32, Ipv4Addr)> {
    let bytes = addr.octets();
    let site = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    (pool.ipv6_ula.contains_ip(addr) && bytes[6..8] == VIA6_TYPE_TAG.to_be_bytes() && site != 0)
        .then(|| {
            (
                site,
                Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::{Hash, SigningKey};

    fn anchor() -> NetworkAnchor {
        NetworkAnchor {
            root: SigningKey::generate().verifying_key(),
            genesis: Hash::digest(b"virtual network"),
        }
    }

    #[test]
    fn canonical_prefixes_and_pool_validation() {
        let anchor = anchor();
        let pool = VirtualNetworkPool::for_anchor(&anchor);
        assert_eq!(pool, VirtualNetworkPool::for_anchor(&anchor));
        assert_eq!(pool.ipv4.to_string(), "100.64.0.0/10");
        assert_eq!(pool.ipv6_ula.addr().octets()[0], 0xfd);
        assert_eq!(pool.ipv6_ula.prefix_len(), 48);
        assert!(pool.validate().is_ok());
        let canonical: Ipv4Cidr = "192.168.2.35/24".parse().unwrap();
        assert_eq!(canonical.to_string(), "192.168.2.0/24");
        assert_eq!(canonical.host_count(), 256);
        assert_eq!(
            serde_json::from_str::<Ipv4Cidr>("\"192.168.2.35/24\"").unwrap(),
            canonical
        );
        assert!(serde_json::from_str::<Ipv6Cidr>("\"fd00::/129\"").is_err());
        for v4 in [
            "8.0.0.0/8",
            "10.0.0.0/25",
            "198.18.0.0/15",
            "0.0.0.0/8",
            "100.0.0.0/8",
        ] {
            assert_eq!(
                VirtualNetworkPool {
                    ipv4: v4.parse().unwrap(),
                    ..pool
                }
                .validate(),
                Err(PoolError::Ipv4)
            );
        }
        for v6 in ["fc00::/48", "fd00::/49", "2001:db8::/48"] {
            assert_eq!(
                VirtualNetworkPool {
                    ipv6_ula: v6.parse().unwrap(),
                    ..pool
                }
                .validate(),
                Err(PoolError::Ipv6)
            );
        }
    }

    #[test]
    fn collision_suppresses_every_conflicting_address_until_a_claim() {
        let anchor = anchor();
        let pool = VirtualNetworkPool {
            ipv4: "10.20.30.0/24".parse().unwrap(),
            ..VirtualNetworkPool::for_anchor(&anchor)
        };
        let mut seen = BTreeMap::new();
        // Pigeonhole guarantee: a /24 has only 254 usable addresses.
        let (a, b) = (0..255)
            .find_map(|_| {
                let peer = SigningKey::generate().verifying_key();
                let pair = derive_raw_vips(&anchor, &pool, peer, 0);
                assert_eq!(pair, derive_raw_vips(&anchor, &pool, peer, 0));
                assert!((1..=254).contains(&pair.0.octets()[3]));
                seen.insert(pair.0, peer).map(|other| (peer, other))
            })
            .unwrap();
        let mut claims = BTreeMap::new();
        let collided = resolve_network_vips(&anchor, &pool, &[a, b, a], &claims);
        assert_eq!(
            collided,
            resolve_network_vips(&anchor, &pool, &[b, a], &claims)
        );
        for assignment in collided.values() {
            assert_eq!(assignment.ipv4, None);
            let local = assignment.local_vips(|_| true);
            assert!(local.conflicts.needs_claim());
            assert_eq!(
                local.conflicts.ipv6,
                Some(LocalVipConflict::PhysicalOverlap)
            );
            assert!(assignment.ipv6.is_some() && assignment.conflict_unresolved);
        }
        let claim = suggest_conflict_claim(&anchor, &pool, &[a, b], &claims, a).unwrap();
        assert!(claim.salt > 0);
        claims.insert(a, claim);
        let resolved = resolve_network_vips(&anchor, &pool, &[a, b], &claims);
        assert_ne!(resolved[&a].ipv4, resolved[&b].ipv4);
        let local = resolved[&a].local_vips(|ip| ip.is_ipv4());
        assert!(!local.conflicts.needs_claim());
        assert_eq!(local.ipv4, None);
        assert_eq!(local.ipv6, resolved[&a].ipv6);
        assert_eq!(resolved[&a].local_vips(|_| false).ipv4, resolved[&a].ipv4);
        assert!(resolved.values().all(|entry| !entry.conflict_unresolved));
    }

    #[test]
    fn site_and_node_namespaces_are_disjoint() {
        let anchor = anchor();
        let pool = VirtualNetworkPool::for_anchor(&anchor);
        let site = derive_site_id(&anchor, "office");
        let ipv4 = Ipv4Addr::new(192, 168, 1, 50);
        let alias = encode_via6(&pool, site, ipv4);
        let node = derive_raw_vips(&anchor, &pool, anchor.root, 0).1;
        assert_eq!(decode_via6(&pool, alias), Some((site, ipv4)));
        assert!(via6_prefix_for_site(&pool, site).contains_ip(alias));
        assert_eq!(&node.octets()[6..8], &NODE_VIP_TYPE_TAG.to_be_bytes());
        assert_eq!(&alias.octets()[6..8], &VIA6_TYPE_TAG.to_be_bytes());
        assert_eq!(decode_via6(&pool, node), None);
        assert_eq!(decode_via6(&pool, encode_via6(&pool, 0, ipv4)), None);
    }
}
