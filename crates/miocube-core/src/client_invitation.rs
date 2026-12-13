//! Complete invitation material, carried unchanged by text, links and QR hosts.
//! Contact hints are not authorization. No genesis seed or admission secret is
//! represented here; only a precode may contain its short-lived bearer token.
use std::io;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{EndpointAddr, RelayUrl};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, Zeroizing};

use crate::management_auth::NetworkAnchor;

pub const MAX_CONTACT_ADDRESSES: usize = 32;

pub const MAX_INVITATION_BYTES: usize = 32 * 1024;
pub const LINK: &str = "miocube://invite/";

/// Explicit relay hints shared by native and browser invitation recipients.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapContact {
    pub relays: Vec<String>,
}
impl BootstrapContact {
    pub fn validate(&self) -> io::Result<()> {
        if self.relays.len() > 16 {
            return Err(invalid());
        }
        validate_relays(&self.relays)
    }
}

pub(crate) fn validate_relays(relays: &[String]) -> io::Result<()> {
    for value in relays {
        let url: RelayUrl = value.parse().map_err(|_| invalid())?;
        if !valid_relay(&url) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_relay(url: &RelayUrl) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.port() != Some(0)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
}

/// MioCube contact hints, shared by portable materials and the native journal.
/// The enclosing format owns route budgets, identity bindings and authorization.
pub mod contact_addr {
    use super::valid_relay;
    use crate::transport_ids;
    use iroh::{EndpointAddr, EndpointId, TransportAddr};
    use iroh_base::CustomAddr;
    use miocube_types::NodeId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
    use std::net::SocketAddr;

    // Both JSON and CBOR use lowercase hex for the public key and custom bytes.
    // Each list is sorted by its wire values, independently of iroh's Ord.
    #[derive(Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct ContactAddrWire {
        node: String,
        relays: Vec<String>,
        ips: Vec<String>,
        // (transport ID, opaque payload), including native TCP candidates.
        custom: Vec<(u64, String)>,
    }

    impl TryFrom<&EndpointAddr> for ContactAddrWire {
        type Error = &'static str;

        fn try_from(address: &EndpointAddr) -> Result<Self, Self::Error> {
            let mut wire = Self {
                node: NodeId::from_bytes(*address.id.as_bytes()).to_string(),
                relays: Vec::new(),
                ips: Vec::new(),
                custom: Vec::new(),
            };
            for route in &address.addrs {
                match route {
                    TransportAddr::Relay(url) if valid_relay(url) => {
                        wire.relays.push(url.as_str().to_owned());
                    }
                    TransportAddr::Ip(socket) => {
                        // Socket text cannot preserve IPv6 flow information.
                        if socket.port() == 0
                            || matches!(socket, SocketAddr::V6(v6) if v6.flowinfo() != 0)
                        {
                            return Err("invalid contact socket");
                        }
                        wire.ips.push(socket.to_string());
                    }
                    TransportAddr::Custom(addr) => {
                        if addr.id() == transport_ids::TCP_DATA_TRANSPORT_ID {
                            transport_ids::socket_addr(addr).map_err(|_| "invalid TCP contact")?;
                        }
                        wire.custom.push((addr.id(), hex::encode(addr.data())));
                    }
                    _ => return Err("invalid or unsupported contact route"),
                }
            }
            wire.relays.sort_unstable();
            wire.ips.sort_unstable();
            wire.custom.sort_unstable();
            Ok(wire)
        }
    }

    pub fn serialize<S: Serializer>(
        address: &EndpointAddr,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ContactAddrWire::try_from(address)
            .map_err(ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<EndpointAddr, D::Error> {
        // A derived struct also accepts positional JSON arrays. Require names.
        struct ContactMap;
        impl<'de> de::Visitor<'de> for ContactMap {
            type Value = ContactAddrWire;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a MioCube contact address map")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                ContactAddrWire::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }

        let wire = decoder.deserialize_map(ContactMap)?;
        let node: NodeId = wire.node.parse().map_err(de::Error::custom)?;
        let id = EndpointId::from_bytes(node.as_bytes()).map_err(de::Error::custom)?;
        let mut address = EndpointAddr::new(id);
        for relay in &wire.relays {
            let url = relay.parse().map_err(de::Error::custom)?;
            address.addrs.insert(TransportAddr::Relay(url));
        }
        for ip in &wire.ips {
            let socket = ip.parse().map_err(de::Error::custom)?;
            address.addrs.insert(TransportAddr::Ip(socket));
        }
        for (transport, payload) in &wire.custom {
            let bytes = hex::decode(payload).map_err(de::Error::custom)?;
            let addr = CustomAddr::from_parts(*transport, &bytes);
            address.addrs.insert(TransportAddr::Custom(addr));
        }
        // Reject normalization, duplicate routes and noncanonical ordering rather
        // than silently changing the hints or the route count on import.
        if ContactAddrWire::try_from(&address).map_err(de::Error::custom)? != wire {
            return Err(de::Error::custom("noncanonical contact address"));
        }
        Ok(address)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInvitation {
    pub(crate) version: u32,
    pub(crate) invitation: String,
    #[serde(with = "contact_addr")]
    pub address: EndpointAddr,
    #[serde(
        default,
        serialize_with = "serialize_precode",
        deserialize_with = "deserialize_precode"
    )]
    pub(crate) precode: Option<Zeroizing<String>>,
    pub(crate) bootstrap: BootstrapContact,
}
impl ClientInvitation {
    pub fn new(
        material: [u8; 96],
        address: EndpointAddr,
        mut precode: Option<[u8; 128]>,
        bootstrap: BootstrapContact,
    ) -> io::Result<Self> {
        let value = Self {
            version: 2,
            invitation: hex::encode(material),
            address,
            precode: precode
                .as_ref()
                .map(|bytes| Zeroizing::new(hex::encode(bytes))),
            bootstrap,
        };
        precode.zeroize();
        value.validate()?;
        Ok(value)
    }
    /// Only the application launch adapter accepts the host-specific scheme.
    /// Clipboard, QR and CLI all use text() unchanged.
    pub fn from_launch_link(link: &str) -> io::Result<Self> {
        let link = link.trim();
        let encoded = link
            .strip_prefix(LINK)
            .or_else(|| link.strip_prefix("miocube-onboarding://invite/"))
            .ok_or_else(invalid)?;
        if encoded.len() > MAX_INVITATION_BYTES * 2 - LINK.len() {
            return Err(invalid());
        }
        let canonical = Zeroizing::new(format!("{LINK}{encoded}"));
        Self::decode(canonical.as_bytes())
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_INVITATION_BYTES * 2 {
            return Err(invalid());
        }
        let mut decoded = Zeroizing::new(Vec::new());
        let bytes = if let Some(encoded) = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .and_then(|s| s.strip_prefix(LINK))
        {
            URL_SAFE_NO_PAD
                .decode_vec(encoded, &mut decoded)
                .map_err(|_| invalid())?;
            decoded.as_slice()
        } else {
            bytes
        };
        if bytes.len() > MAX_INVITATION_BYTES {
            return Err(invalid());
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        value.validate()?;
        Ok(value)
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_INVITATION_BYTES {
            return Err(invalid());
        }
        Ok(bytes)
    }
    /// One representation for copying, links and a host's QR encoder. This
    /// method does not create UI or claim every maximum-sized invite fits a QR.
    pub fn text(&self) -> io::Result<String> {
        let bytes = Zeroizing::new(self.encode()?);
        let mut link = String::from(LINK);
        URL_SAFE_NO_PAD.encode_string(bytes.as_slice(), &mut link);
        Ok(link)
    }
    pub fn material_bytes(&self) -> io::Result<[u8; 96]> {
        hex::decode(&self.invitation)
            .map_err(|_| invalid())?
            .try_into()
            .map_err(|_| invalid())
    }
    /// Decode directly into an owner that wipes the precode on drop.
    pub fn precode_bytes(&self) -> io::Result<Option<Zeroizing<[u8; 128]>>> {
        self.precode
            .as_ref()
            .map(|value| {
                let mut bytes = Zeroizing::new([0; 128]);
                hex::decode_to_slice(value.as_bytes(), bytes.as_mut_slice())
                    .map_err(|_| invalid())?;
                Ok(bytes)
            })
            .transpose()
    }
    pub fn anchor(&self) -> io::Result<NetworkAnchor> {
        let bytes = self.material_bytes()?;
        Ok(NetworkAnchor {
            root: VerifyingKey::from_bytes(&bytes[..32].try_into().unwrap())
                .map_err(|_| invalid())?,
            genesis: Hash::from_bytes(bytes[32..64].try_into().unwrap()),
        })
    }
    pub fn contact(&self) -> iroh::EndpointId {
        self.address.id
    }
    pub fn address(&self) -> &EndpointAddr {
        &self.address
    }
    pub fn bootstrap(&self) -> &BootstrapContact {
        &self.bootstrap
    }
    fn validate(&self) -> io::Result<()> {
        let bytes = self.material_bytes()?;
        self.anchor()?;
        let contact = iroh::EndpointId::from_bytes(&bytes[64..].try_into().unwrap())
            .map_err(|_| invalid())?;
        if self.version != 2
            || self.address.id != contact
            || self.address.addrs.len() > MAX_CONTACT_ADDRESSES
            || self
                .precode_bytes()?
                .is_some_and(|code| code[..96] != bytes)
        {
            return Err(invalid());
        }
        self.bootstrap.validate()
    }
}

fn serialize_precode<S>(value: &Option<Zeroizing<String>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    value.as_deref().serialize(serializer)
}

fn deserialize_precode<'de, D>(deserializer: D) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|value| value.map(Zeroizing::new))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid complete invitation")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NODE: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

    #[derive(Serialize, Deserialize)]
    struct Contact(#[serde(with = "contact_addr")] EndpointAddr);

    #[test]
    fn contact_wire_matches_json_and_canonical_cbor_fixtures() {
        use p2panda_core::cbor::{decode_cbor_strict, encode_cbor};

        let json = r#"{"node":"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a","relays":["https://r.example/"],"ips":["192.0.2.1:9"],"custom":[[7,"00ff"]]}"#;
        let cbor = b"\xa4\x63ips\x81\x6b192.0.2.1:9\x64node\x78\x40\
            d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a\
            \x66custom\x81\x82\x07\x6400ff\x66relays\x81\x72https://r.example/";
        let address = EndpointAddr::new(NODE.parse().unwrap())
            .with_relay_url("https://r.example/".parse().unwrap())
            .with_ip_addr("192.0.2.1:9".parse().unwrap())
            .with_addrs([iroh::TransportAddr::Custom(
                iroh_base::CustomAddr::from_parts(7, &[0, 255]),
            )]);
        let from_json: Contact = serde_json::from_str(json).unwrap();
        let from_cbor: Contact = decode_cbor_strict(cbor.as_slice()).unwrap();
        assert_eq!(from_json.0, address);
        assert_eq!(from_cbor.0, address);
        assert_eq!(serde_json::to_string(&from_cbor).unwrap(), json);
        assert_eq!(encode_cbor(&from_json).unwrap(), cbor.as_slice());
    }

    #[test]
    fn contact_rejects_ambiguous_or_invalid_hints() {
        let empty = json!({"node": NODE, "relays": [], "ips": [], "custom": []});
        for invalid in [
            json!({"id": NODE, "addrs": [{"Relay": "https://r.example/"}]}),
            json!([NODE, [], [], []]),
            json!({"node": NODE, "relays": [], "ips": []}),
        ] {
            assert!(serde_json::from_value::<Contact>(invalid).is_err());
        }
        for (field, invalid) in [
            ("authority", json!(true)),
            ("node", json!(NODE.to_uppercase())),
            ("node", json!(format!("02{}", "00".repeat(31)))),
            ("relays", json!(["ftp://r.example/"])),
            ("relays", json!(["https://user@r.example/"])),
            ("relays", json!(["https://r.example/?secret"])),
            ("relays", json!(["https://r.example"])),
            ("ips", json!(["localhost:9"])),
            ("ips", json!(["192.0.2.1:0"])),
            ("ips", json!(["[::1]:9", "[::1]:9"])),
            ("ips", json!(["192.0.2.2:9", "192.0.2.10:9"])),
            ("custom", json!([[7, "0g"]])),
            ("custom", json!([[7, "FF"]])),
            (
                "custom",
                json!([[crate::transport_ids::TCP_DATA_TRANSPORT_ID, "01"]]),
            ),
        ] {
            let mut wire = empty.clone();
            wire[field] = invalid;
            assert!(
                serde_json::from_value::<Contact>(wire.clone()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn invitation_binds_the_contact_key_and_bounds_the_combined_routes() {
        let mut wire = json!({
            "version": 2,
            "invitation": format!("{NODE}{}{NODE}", "00".repeat(32)),
            "address": {
                "node": NODE,
                "relays": ["https://r.example/"],
                "ips": ["[2001:db8::1]:443"],
                "custom": []
            },
            "precode": null,
            "bootstrap": {"relays": []}
        });
        let decode = |value: &serde_json::Value| {
            ClientInvitation::decode(&serde_json::to_vec(value).unwrap())
        };
        let contact = decode(&wire).unwrap();
        assert_eq!(serde_json::to_value(&contact).unwrap(), wire);
        assert_eq!(contact.address().ip_addrs().next().unwrap().port(), 443);
        wire["address"]["node"] = json!(iroh::SecretKey::generate().public().to_string());
        assert!(decode(&wire).is_err());
        wire["address"]["node"] = json!(NODE);
        wire["address"]["custom"] = json!((0..30).map(|id| (id, "01")).collect::<Vec<_>>());
        assert!(decode(&wire).is_ok());
        wire["address"]["custom"]
            .as_array_mut()
            .unwrap()
            .push(json!([30, "01"]));
        assert!(decode(&wire).is_err());
    }

    #[test]
    fn bootstrap_contact_is_strictly_relay_only() {
        let contact = BootstrapContact {
            relays: vec![
                "http://relay.example/".into(),
                "https://relay.example/path".into(),
            ],
        };
        assert!(contact.validate().is_ok());
        assert_eq!(
            serde_json::to_value(contact).unwrap(),
            serde_json::json!({"relays": ["http://relay.example/", "https://relay.example/path"]})
        );
        assert!(
            serde_json::from_str::<BootstrapContact>(r#"{"relays":[],"unexpected":[]}"#).is_err()
        );
    }

    #[test]
    fn bootstrap_contact_requires_relays_and_rejects_retired_fields() {
        for field in ["mqtt", "irc", "native_signaling"] {
            let mut wire = json!({"relays": []});
            wire[field] = json!([]);
            assert!(serde_json::from_value::<BootstrapContact>(wire).is_err());
        }
        assert!(serde_json::from_str::<BootstrapContact>(r#"{}"#).is_err());
    }

    #[test]
    fn bootstrap_contact_enforces_relay_limit_and_url_constraints() {
        let mut contact = BootstrapContact {
            relays: (0..16)
                .map(|i| format!("https://relay{i}.example/"))
                .collect(),
        };
        assert!(contact.validate().is_ok());
        contact.relays.push("https://relay16.example/".into());
        assert!(contact.validate().is_err());
        for invalid in [
            "not a URL",
            "wss://relay.example/",
            "https://user@relay.example/",
            "https://:password@relay.example/",
            "https://relay.example/?query",
            "https://relay.example/#fragment",
        ] {
            let contact = BootstrapContact {
                relays: vec![invalid.into()],
            };
            assert!(contact.validate().is_err(), "{invalid}");
        }
    }

    #[test]
    fn ordinary_copy_and_qr_use_the_same_portable_link() {
        let contact = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let mut material = [0; 96];
        material[..32].copy_from_slice(contact.as_bytes());
        material[64..].copy_from_slice(contact.as_bytes());
        let ordinary = ClientInvitation::new(
            material,
            EndpointAddr::new(contact),
            None,
            BootstrapContact::default(),
        )
        .unwrap();
        let text = ordinary.text().unwrap();
        assert!(text.starts_with(LINK));
        let decoded = ClientInvitation::decode(text.as_bytes()).unwrap();
        assert_eq!(decoded.material_bytes().unwrap(), material);
        assert!(decoded.precode_bytes().unwrap().is_none());
        let launch = text.replacen(LINK, "miocube-onboarding://invite/", 1);
        assert_eq!(
            ClientInvitation::from_launch_link(&launch)
                .unwrap()
                .text()
                .unwrap(),
            text
        );
        assert!(ClientInvitation::from_launch_link("miocube://pair/invalid").is_err());
    }

    #[test]
    fn precode_retains_hex_wire_format_and_rejects_malformed_hex() {
        let contact = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let mut material = [0; 96];
        material[..32].copy_from_slice(contact.as_bytes());
        material[64..].copy_from_slice(contact.as_bytes());
        let mut precode = [42; 128];
        precode[..96].copy_from_slice(&material);
        let invitation = ClientInvitation::new(
            material,
            EndpointAddr::new(contact),
            Some(precode),
            BootstrapContact::default(),
        )
        .unwrap();

        let link = invitation.text().unwrap();
        let decoded = ClientInvitation::decode(link.as_bytes()).unwrap();
        assert_eq!(
            decoded.precode_bytes().unwrap().unwrap().as_slice(),
            &precode
        );

        let mut json = serde_json::to_value(&invitation).unwrap();
        assert_eq!(
            json["precode"].as_str(),
            Some(hex::encode(precode).as_str())
        );
        for malformed in ["ff".to_owned(), format!("{}xx", "ff".repeat(127))] {
            json["precode"] = malformed.into();
            assert!(ClientInvitation::decode(&serde_json::to_vec(&json).unwrap()).is_err());
        }
    }
}
