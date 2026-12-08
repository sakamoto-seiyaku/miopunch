//! Convert between transport/authentication values and host-facing value types.

use iroh::{EndpointId, KeyParsingError};
use miocube_types::{
    AddressHint, DigestId, EndpointAddress, MemberAccess, MemberAccessLevel, NetworkId, NodeId,
    VerifyingKeyId,
};
use p2panda_auth::{Access, AccessLevel};
use p2panda_core::{Hash, IdentityError, VerifyingKey};

use crate::management_auth::NetworkAnchor;

pub fn member_access<C>(access: Access<C>) -> MemberAccess<C> {
    let level = match access.level {
        AccessLevel::Pull => MemberAccessLevel::Pull,
        AccessLevel::Read => MemberAccessLevel::Read,
        AccessLevel::Write => MemberAccessLevel::Write,
        AccessLevel::Manage => MemberAccessLevel::Manage,
    };
    MemberAccess {
        conditions: access.conditions,
        level,
    }
}

pub fn auth_access<C>(access: MemberAccess<C>) -> Access<C> {
    let level = match access.level {
        MemberAccessLevel::Pull => AccessLevel::Pull,
        MemberAccessLevel::Read => AccessLevel::Read,
        MemberAccessLevel::Write => AccessLevel::Write,
        MemberAccessLevel::Manage => AccessLevel::Manage,
    };
    Access {
        conditions: access.conditions,
        level,
    }
}

pub fn node_id(endpoint: EndpointId) -> NodeId {
    NodeId::from_bytes(*endpoint.as_bytes())
}

pub fn endpoint_id(id: NodeId) -> Result<EndpointId, KeyParsingError> {
    EndpointId::from_bytes(id.as_bytes())
}

pub fn verifying_key_id(key: VerifyingKey) -> VerifyingKeyId {
    VerifyingKeyId::from_bytes(*key.as_bytes())
}

pub fn verifying_key(id: VerifyingKeyId) -> Result<VerifyingKey, IdentityError> {
    VerifyingKey::from_bytes(id.as_bytes())
}

pub(crate) fn endpoint_address(
    address: EndpointAddress,
) -> Result<iroh::EndpointAddr, crate::native_client::ClientError> {
    let id = endpoint_id(address.id)?;
    let mut addrs = Vec::with_capacity(address.addrs.len());
    for hint in address.addrs {
        addrs.push(match hint {
            AddressHint::Relay(url) => iroh::TransportAddr::Relay(url.parse()?),
            AddressHint::Ip(addr) => iroh::TransportAddr::Ip(addr),
            AddressHint::Custom { id, data } => {
                iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(id, &data))
            }
        });
    }
    Ok(iroh::EndpointAddr::from_parts(id, addrs))
}

pub(crate) fn digest(id: DigestId) -> Hash {
    Hash::from_bytes(*id.as_bytes())
}

impl From<NetworkAnchor> for NetworkId {
    fn from(anchor: NetworkAnchor) -> Self {
        Self {
            root: verifying_key_id(anchor.root),
            genesis: DigestId::from_bytes(*anchor.genesis.as_bytes()),
        }
    }
}

impl TryFrom<NetworkId> for NetworkAnchor {
    type Error = IdentityError;

    fn try_from(id: NetworkId) -> Result<Self, Self::Error> {
        Ok(Self {
            root: verifying_key(id.root)?,
            genesis: digest(id.genesis),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::to_value;

    use super::*;

    #[test]
    fn native_grants_and_identities_round_trip_without_changing_json() {
        for mut native in [
            Access::pull(),
            Access::read(),
            Access::write(),
            Access::manage(),
        ] {
            native.conditions = Some("/shared");
            let neutral = member_access(native.clone());
            assert_eq!(to_value(neutral).unwrap(), to_value(&native).unwrap());
            assert_eq!(auth_access(neutral), native);
        }

        let secret = [17; 32];
        let endpoint = iroh::SecretKey::from_bytes(&secret).public();
        let signing_key = p2panda_core::SigningKey::from_bytes(&secret);
        let key = signing_key.verifying_key();
        assert_eq!(endpoint_id(node_id(endpoint)).unwrap(), endpoint);
        assert_eq!(verifying_key(verifying_key_id(key)).unwrap(), key);
        assert_eq!(
            to_value(node_id(endpoint)).unwrap(),
            to_value(endpoint).unwrap()
        );
        assert_eq!(
            to_value(verifying_key_id(key)).unwrap(),
            to_value(key).unwrap()
        );

        let anchor = NetworkAnchor {
            root: key,
            genesis: Hash::from_bytes([31; 32]),
        };
        let network = NetworkId::from(anchor);
        assert_eq!(NetworkAnchor::try_from(network).unwrap(), anchor);
        assert_eq!(to_value(network).unwrap(), to_value(anchor).unwrap());
    }

    #[test]
    fn command_address_retains_all_native_address_hints() {
        let addr = iroh::EndpointAddr::from_parts(
            iroh::SecretKey::from_bytes(&[17; 32]).public(),
            [
                iroh::TransportAddr::Ip("127.0.0.1:42".parse().unwrap()),
                iroh::TransportAddr::Relay("https://example.com/".parse().unwrap()),
                iroh::TransportAddr::Custom(iroh_base::CustomAddr::from_parts(27, &[0, 3, 255])),
            ],
        );
        let wire = to_value(&addr).unwrap();
        let neutral: EndpointAddress = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(to_value(&neutral).unwrap(), wire);
        assert_eq!(endpoint_address(neutral).unwrap(), addr);
    }
}
