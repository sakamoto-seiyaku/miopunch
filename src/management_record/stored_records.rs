use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, Visitor},
};
use std::fmt;

type Record = (Vec<u8>, Option<Vec<u8>>);

pub(crate) fn serialize<S: Serializer>(
    records: &[Record],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(records.iter().map(|(header, body)| {
        (
            STANDARD.encode(header),
            body.as_ref().map(|body| STANDARD.encode(body)),
        )
    }))
}

struct StoredBytes(Vec<u8>);

impl<'de> Deserialize<'de> for StoredBytes {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Bytes;
        impl<'de> Visitor<'de> for Bytes {
            type Value = StoredBytes;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a base64 string")
            }
            fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
                STANDARD.decode(value).map(StoredBytes).map_err(E::custom)
            }
        }
        de.deserialize_str(Bytes)
    }
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<Record>, D::Error> {
    let records = Vec::<(StoredBytes, Option<StoredBytes>)>::deserialize(de)?;
    Ok(records
        .into_iter()
        .map(|(h, b)| (h.0, b.map(|b| b.0)))
        .collect())
}

/// Exact serialized tuple size with padded base64, quotes and delimiters.
pub(crate) fn json_size((header, body): &Record) -> usize {
    let string_len = |n: usize| 4 * n.div_ceil(3) + 2;
    3 + string_len(header.len()) + body.as_ref().map_or(4, |b| string_len(b.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Records(#[serde(with = "super")] Vec<Record>);

    #[test]
    fn compact_storage_preserves_signed_bytes_and_optional_bodies() {
        let records = vec![(vec![0, 127, 255], None), (vec![9], Some(vec![]))];
        let compact = serde_json::to_string(&Records(records.clone())).unwrap();
        assert_eq!(
            compact.len(),
            3 + records.iter().map(json_size).sum::<usize>()
        );
        assert_eq!(
            serde_json::from_str::<Records>(&compact).unwrap().0,
            records
        );
    }
}
