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
const LINK: &str = "miopunch://invite/";

/// Explicit relay hints shared by native and browser invitation recipients.
#[derive(Clone, Default, Serialize)]
pub struct BootstrapContact {
    pub relays: Vec<String>,
}
impl<'de> Deserialize<'de> for BootstrapContact {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireContact {
            relays: Vec<String>,
            #[serde(default, rename = "mqtt")]
            _mqtt: Option<serde::de::IgnoredAny>,
            #[serde(default, rename = "irc")]
            _irc: Option<serde::de::IgnoredAny>,
            #[serde(default, rename = "native_signaling")]
            _native_signaling: Option<serde::de::IgnoredAny>,
        }
        let wire = WireContact::deserialize(deserializer)?;
        Ok(Self {
            relays: wire.relays,
        })
    }
}
impl BootstrapContact {
    pub fn validate(&self) -> io::Result<()> {
        if self.relays.len() > 16 {
            return Err(invalid());
        }
        for value in &self.relays {
            let url: RelayUrl = value.parse().map_err(|_| invalid())?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || url.query().is_some()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInvitation {
    pub(crate) version: u32,
    pub(crate) invitation: String,
    pub address: EndpointAddr,
    #[serde(
        default,
        serialize_with = "serialize_precode",
        deserialize_with = "deserialize_precode"
    )]
    pub(crate) precode: Option<Zeroizing<String>>,
    #[serde(default)]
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
        if !matches!(self.version, 1 | 2)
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
    fn bootstrap_contact_accepts_only_retired_fields_and_never_serializes_them() {
        let contact: BootstrapContact = serde_json::from_value(serde_json::json!({
            "relays": ["https://relay.example/"],
            "mqtt": {"old": [1, true, null]},
            "irc": ["legacy", {"nested": 2}],
            "native_signaling": 42
        }))
        .unwrap();
        assert_eq!(contact.relays, ["https://relay.example/"]);
        assert_eq!(
            serde_json::to_value(&contact).unwrap(),
            serde_json::json!({"relays": ["https://relay.example/"]})
        );
        assert!(serde_json::from_str::<BootstrapContact>(
            r#"{"relays":[],"mqqt":[]}"#
        )
        .is_err());
        // The original wire format required the relays field.
        assert!(serde_json::from_str::<BootstrapContact>(r#"{}"#).is_err());
    }

    #[test]
    fn bootstrap_contact_enforces_relay_limit_and_url_constraints() {
        let mut contact = BootstrapContact {
            relays: (0..16).map(|i| format!("https://relay{i}.example/")).collect(),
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
