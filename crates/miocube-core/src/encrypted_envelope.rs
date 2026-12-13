//! Versioned, purpose-bound password encryption for portable MioCube material.
//! The envelope contains no filesystem operations and is shared by native and WASM.
use std::io::{self, Write};

use argon2::{Algorithm, Argon2, Block, Params, Version};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

const VERSION: u8 = 1;
const KDF: &str = "argon2id";
const CIPHER: &str = "xchacha20-poly1305";
const TAG_LEN: usize = 16;
const MAX_HEADER_LEN: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KdfParams {
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl KdfParams {
    /// Argon2id v0x13, 64 MiB, three passes, one lane.
    pub const fn standard() -> Self {
        Self {
            m_cost: 65_536,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    version: u8,
    kdf: &'a str,
    kdf_params: KdfParams,
    cipher: &'a str,
    purpose: &'a str,
    salt: [u8; 16],
    nonce: [u8; 24],
    ciphertext: &'a str,
}

impl Envelope<'_> {
    fn aad(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "miocube.password_envelope",
            self.version,
            self.kdf,
            self.kdf_params,
            self.cipher,
            self.purpose,
            self.salt,
            self.nonce,
        ))?)
    }
}

pub fn validate_passphrase(passphrase: &str) -> io::Result<()> {
    if passphrase.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an encryption passphrase is required",
        ));
    }
    Ok(())
}

/// Maximum length of a compact JSON envelope for an application payload limit.
pub const fn max_encoded_len(max_plaintext_len: usize) -> Option<usize> {
    let Some(bytes_with_tag) = max_plaintext_len.checked_add(TAG_LEN) else {
        return None;
    };
    let Some(encoded) = base64::encoded_len(bytes_with_tag, false) else {
        return None;
    };
    encoded.checked_add(MAX_HEADER_LEN)
}

/// Encrypt application bytes in place, consuming the zeroizing plaintext buffer.
pub fn seal(purpose: &str, passphrase: &str, plaintext: Zeroizing<Vec<u8>>) -> io::Result<String> {
    seal_with_params(purpose, passphrase, plaintext, KdfParams::standard())
}

/// Serialize a secret payload directly into a bounded, zeroizing buffer.
pub(crate) fn seal_json(
    purpose: &str,
    passphrase: &str,
    value: &impl Serialize,
    max_plaintext_len: usize,
) -> io::Result<String> {
    validate_passphrase(passphrase)?;
    let mut buffer = PlaintextWriter {
        bytes: Zeroizing::new(Vec::new()),
        limit: max_plaintext_len,
    };
    serde_json::to_writer(&mut buffer, value)?;
    seal(purpose, passphrase, buffer.bytes)
}

/// Decrypt only an authenticated envelope for this purpose. Check all public
/// limits before running Argon2; v1 does not accept caller-selected KDF costs.
pub fn open(
    purpose: &str,
    passphrase: &str,
    text: &str,
    max_plaintext_len: usize,
) -> io::Result<Zeroizing<Vec<u8>>> {
    open_with_params(
        purpose,
        passphrase,
        text,
        max_plaintext_len,
        KdfParams::standard(),
    )
}

fn seal_with_params(
    purpose: &str,
    passphrase: &str,
    mut plaintext: Zeroizing<Vec<u8>>,
    params: KdfParams,
) -> io::Result<String> {
    validate_passphrase(passphrase)?;
    validate_purpose(purpose)?;
    let mut envelope = Envelope {
        version: VERSION,
        kdf: KDF,
        kdf_params: params,
        cipher: CIPHER,
        purpose,
        salt: [0; 16],
        nonce: [0; 24],
        ciphertext: "",
    };
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut envelope.salt)
        .map_err(random_error)?;
    rng.try_fill_bytes(&mut envelope.nonce)
        .map_err(random_error)?;
    let key = derive_key(passphrase, &envelope.salt, params)?;
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let tag = cipher
        .encrypt_in_place_detached(
            XNonce::from_slice(&envelope.nonce),
            &envelope.aad()?,
            &mut plaintext,
        )
        .map_err(|_| invalid())?;
    // Only ciphertext can be reallocated here. The JSON writer already
    // left room for the tag; direct callers may supply a tightly sized Vec.
    plaintext
        .try_reserve_exact(TAG_LEN)
        .map_err(io::Error::other)?;
    plaintext.extend_from_slice(&tag);
    let mut json = serde_json::to_string(&envelope)?;
    // ciphertext is the final field. URL-safe base64 needs no JSON escaping.
    if !json.ends_with(r#""ciphertext":""}"#) {
        return Err(invalid());
    }
    json.try_reserve_exact(base64::encoded_len(plaintext.len(), false).ok_or_else(invalid)?)
        .map_err(io::Error::other)?;
    json.truncate(json.len() - 2);
    URL_SAFE_NO_PAD.encode_string(&*plaintext, &mut json);
    drop(plaintext);
    json.push_str("\"}");
    Ok(json)
}

fn open_with_params(
    purpose: &str,
    passphrase: &str,
    text: &str,
    max_plaintext_len: usize,
    params: KdfParams,
) -> io::Result<Zeroizing<Vec<u8>>> {
    validate_passphrase(passphrase)?;
    validate_purpose(purpose)?;
    if text.len() > max_encoded_len(max_plaintext_len).ok_or_else(invalid)? {
        return Err(invalid());
    }
    let envelope: Envelope<'_> = serde_json::from_str(text).map_err(|_| invalid())?;
    if envelope.version != VERSION
        || envelope.kdf != KDF
        || envelope.kdf_params != params
        || envelope.cipher != CIPHER
        || envelope.purpose != purpose
    {
        return Err(invalid());
    }
    let mut bytes = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(envelope.ciphertext)
            .map_err(|_| invalid())?,
    );
    let len = bytes.len().checked_sub(TAG_LEN).ok_or_else(invalid)?;
    if len > max_plaintext_len {
        return Err(invalid());
    }
    let tag = Tag::clone_from_slice(&bytes[len..]);
    bytes.truncate(len);
    let key = derive_key(passphrase, &envelope.salt, params)?;
    let cipher = XChaCha20Poly1305::new((&*key).into());
    cipher
        .decrypt_in_place_detached(
            XNonce::from_slice(&envelope.nonce),
            &envelope.aad()?,
            &mut bytes,
            &tag,
        )
        .map_err(|_| invalid())?;
    Ok(bytes)
}

fn derive_key(
    passphrase: &str,
    salt: &[u8; 16],
    costs: KdfParams,
) -> io::Result<Zeroizing<[u8; 32]>> {
    let params =
        Params::new(costs.m_cost, costs.t_cost, costs.p_cost, Some(32)).map_err(|_| invalid())?;
    let count = params.block_count();
    let mut blocks = KdfMemory(Vec::new());
    blocks
        .0
        .try_reserve_exact(count)
        .map_err(io::Error::other)?;
    blocks.0.resize(count, Block::default());
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(passphrase.as_bytes(), salt, &mut *key, &mut blocks.0)
        .map_err(|_| invalid())?;
    Ok(key)
}

struct KdfMemory(Vec<Block>);

impl Drop for KdfMemory {
    fn drop(&mut self) {
        for block in &mut self.0 {
            let words: &mut [u64] = block.as_mut();
            words.zeroize();
        }
    }
}

struct PlaintextWriter {
    bytes: Zeroizing<Vec<u8>>,
    limit: usize,
}

impl Write for PlaintextWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let needed = self
            .bytes
            .len()
            .checked_add(data.len())
            .ok_or_else(invalid)?;
        if needed > self.limit {
            return Err(invalid());
        }
        if needed > self.bytes.capacity().saturating_sub(TAG_LEN) {
            // Reserve in a fresh buffer so realloc never frees live plaintext.
            let capacity = needed.max(self.bytes.capacity().saturating_mul(2).min(self.limit));
            let mut next = Zeroizing::new(Vec::new());
            next.try_reserve_exact(capacity.checked_add(TAG_LEN).ok_or_else(invalid)?)
                .map_err(io::Error::other)?;
            next.extend_from_slice(&self.bytes);
            self.bytes = next;
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_purpose(purpose: &str) -> io::Result<()> {
    if purpose.is_empty()
        || purpose.len() > 128
        || !purpose
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid envelope purpose",
        ));
    }
    Ok(())
}

fn random_error(_: rand::rngs::SysError) -> io::Error {
    io::Error::other("could not obtain random bytes for password encryption")
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "encrypted envelope is invalid or the passphrase is wrong",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: KdfParams = KdfParams {
        m_cost: 32,
        t_cost: 1,
        p_cost: 1,
    };
    const PURPOSE: &str = "miocube.example.v1";
    const OTHER: &str = "miocube.other.v1";
    const PASSPHRASE: &str = "test passphrase";
    const PAYLOAD: &[u8] = b"secret payload";

    fn sealed() -> String {
        seal_with_params(PURPOSE, PASSPHRASE, Zeroizing::new(PAYLOAD.to_vec()), FAST).unwrap()
    }

    fn opened(purpose: &str, passphrase: &str, text: &str) -> io::Result<Zeroizing<Vec<u8>>> {
        open_with_params(purpose, passphrase, text, PAYLOAD.len(), FAST)
    }

    #[test]
    fn roundtrip_uses_a_fresh_salt_and_nonce() {
        let first = sealed();
        let second = sealed();
        let a: Envelope<'_> = serde_json::from_str(&first).unwrap();
        let b: Envelope<'_> = serde_json::from_str(&second).unwrap();
        assert_eq!(serde_json::to_string(&a).unwrap(), first);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(a.ciphertext).unwrap().len(),
            PAYLOAD.len() + TAG_LEN
        );
        assert_ne!(a.salt, b.salt);
        assert_ne!(a.nonce, b.nonce);
        assert_eq!(&*opened(PURPOSE, PASSPHRASE, &first).unwrap(), PAYLOAD);
    }

    #[test]
    fn rejects_wrong_and_empty_passphrases() {
        let text = sealed();
        assert!(opened(PURPOSE, "wrong passphrase", &text).is_err());
        assert_eq!(
            opened(PURPOSE, "", &text).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let empty = seal(PURPOSE, "", Zeroizing::new(Vec::new()));
        assert_eq!(empty.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rejects_ciphertext_tampering_and_cross_purpose_relabeling() {
        let text = sealed();
        assert!(opened(OTHER, PASSPHRASE, &text).is_err());
        let relabeled = text.replace(PURPOSE, OTHER);
        assert!(opened(OTHER, PASSPHRASE, &relabeled).is_err());

        let mut envelope: Envelope<'_> = serde_json::from_str(&text).unwrap();
        let mut ciphertext = URL_SAFE_NO_PAD.decode(envelope.ciphertext).unwrap();
        ciphertext[0] ^= 1;
        let tampered = URL_SAFE_NO_PAD.encode(ciphertext);
        envelope.ciphertext = &tampered;
        let tampered = serde_json::to_string(&envelope).unwrap();
        assert!(opened(PURPOSE, PASSPHRASE, &tampered).is_err());
    }

    #[test]
    fn rejects_untrusted_costs_and_oversize_payloads() {
        let text = sealed();
        let mut envelope: Envelope<'_> = serde_json::from_str(&text).unwrap();
        envelope.kdf_params.m_cost = u32::MAX;
        let invalid_costs = serde_json::to_string(&envelope).unwrap();
        assert!(opened(PURPOSE, PASSPHRASE, &invalid_costs).is_err());
        assert!(open_with_params(PURPOSE, PASSPHRASE, &text, PAYLOAD.len() - 1, FAST).is_err());
        assert!(open(PURPOSE, PASSPHRASE, &text, PAYLOAD.len()).is_err());
    }
}
