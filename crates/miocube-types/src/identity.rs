use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

#[derive(Debug, thiserror::Error)]
#[error("invalid {0} encoding")]
pub struct IdParseError(&'static str);

/// A transport endpoint identifier. Cryptographic validation belongs to the host.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NodeId([u8; 32]);

/// A member's signing identity. Cryptographic validation belongs to the host.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct VerifyingKeyId([u8; 32]);

/// Opaque identifier of a signed record. Parsing accepts either hex case,
/// but success does not disambiguate a bare route name from an offer digest.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DigestId([u8; 32]);

/// Wire identity of a network. The host verifies the root and its genesis record.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct NetworkId {
    pub root: VerifyingKeyId,
    pub genesis: DigestId,
}

macro_rules! id_bytes_and_display {
    ($id:ident) => {
        impl $id {
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }

        impl fmt::Display for $id {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for byte in self.0 {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }
    };
}

id_bytes_and_display!(NodeId);
id_bytes_and_display!(VerifyingKeyId);
id_bytes_and_display!(DigestId);

impl FromStr for NodeId {
    type Err = IdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = IdParseError("node ID");
        let mut bytes = [0; 32];
        match s.len() {
            64 if !s.bytes().any(|b| b.is_ascii_uppercase()) => {
                bytes = decode_hex(s).ok_or(invalid)?;
            }
            52 => {
                // Accept the same unpadded RFC 4648 base32 as the native endpoint parser.
                let mut pending = 0u16;
                let mut bits = 0;
                let mut out = bytes.iter_mut();
                for symbol in s.bytes() {
                    let value = match symbol.to_ascii_uppercase() {
                        upper @ b'A'..=b'Z' => upper - b'A',
                        b'2'..=b'7' => symbol - b'2' + 26,
                        _ => return Err(invalid),
                    };
                    pending = (pending << 5) | u16::from(value);
                    bits += 5;
                    if bits >= 8 {
                        bits -= 8;
                        *out.next().expect("52 base32 symbols encode 32 bytes") =
                            (pending >> bits) as u8;
                    }
                }
                if pending & ((1 << bits) - 1) != 0 {
                    return Err(invalid);
                }
            }
            _ => return Err(invalid),
        }
        Ok(Self(bytes))
    }
}

impl FromStr for VerifyingKeyId {
    type Err = IdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        decode_hex(s)
            .map(Self)
            .ok_or(IdParseError("verifying key ID"))
    }
}

impl FromStr for DigestId {
    type Err = IdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        decode_hex(s).map(Self).ok_or(IdParseError("record digest"))
    }
}

fn decode_hex(s: &str) -> Option<[u8; 32]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let mut bytes = [0; 32];
    if s.len() != bytes.len() * 2 {
        return None;
    }
    for (out, pair) in bytes.iter_mut().zip(s.as_bytes().chunks_exact(2)) {
        *out = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

impl Serialize for NodeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?
                .parse()
                .map_err(de::Error::custom)
        } else {
            <[u8; 32]>::deserialize(deserializer).map(Self)
        }
    }
}

macro_rules! serde_byte_id {
    ($id:ident) => {
        impl Serialize for $id {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.collect_str(self)
                } else {
                    serializer.serialize_bytes(&self.0)
                }
            }
        }

        impl<'de> Deserialize<'de> for $id {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    String::deserialize(deserializer)?
                        .parse()
                        .map_err(de::Error::custom)
                } else {
                    deserializer.deserialize_bytes(IdBytes).map(Self)
                }
            }
        }
    };
}

serde_byte_id!(VerifyingKeyId);
serde_byte_id!(DigestId);

struct IdBytes;

impl<'de> de::Visitor<'de> for IdBytes {
    type Value = [u8; 32];

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a 32-byte identifier")
    }

    fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
        bytes
            .try_into()
            .map_err(|_| E::invalid_length(bytes.len(), &self))
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        <[u8; 32]>::deserialize(de::value::SeqAccessDeserializer::new(seq))
    }
}
