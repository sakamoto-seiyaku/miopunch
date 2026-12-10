//! Portable genesis credential backup. This contains no node identity, history,
//! or admission secret. Treat the paper card and its password as secrets.
use std::{io, num::NonZeroU32};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p2panda_core::{Hash, SigningKey};
use ring::{aead, pbkdf2};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::{encrypted_envelope, management_auth::NetworkAnchor};

const PURPOSE: &str = "miocube.recovery_card.v1";
const PAPER: &str = "miopunch-recovery:1:";
const PAYLOAD_LEN: usize = 64;
const PAPER_BODY_LEN: usize = 86;
const LEGACY_ENCRYPTED: &str = "miopunch-recovery-encrypted:1:";
const LEGACY_AAD: &[u8] = b"miopunch/genesis-recovery-card/1";
const LEGACY_ITERATIONS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

/// Explicit consent to handling the full credential as plaintext in memory
/// for paper transcription. Do not send this representation to a file adapter.
pub enum PlaintextPaperConfirmation {
    Confirmed,
}

/// Complete original credential: independent Ed25519 seed and canonical Create
/// pin. No Debug or Serialize implementation: export must be an explicit action.
#[derive(ZeroizeOnDrop)]
pub struct RecoveryCard {
    seed: [u8; 32],
    #[zeroize(skip)]
    genesis: Hash,
}

impl RecoveryCard {
    pub fn new(seed: [u8; 32], genesis: Hash) -> Self {
        Self { seed, genesis }
    }

    pub fn anchor(&self) -> NetworkAnchor {
        NetworkAnchor {
            root: SigningKey::from_bytes(&self.seed).verifying_key(),
            genesis: self.genesis,
        }
    }

    /// Borrow the seed when the adapter only needs to construct a signing key.
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    /// For existing credential recovery adapters that must take an owned copy.
    pub fn credential(&self) -> ([u8; 32], Hash) {
        (self.seed, self.genesis)
    }

    /// File and clipboard export always uses a password-encrypted envelope.
    pub fn export_encrypted(&self, passphrase: &str) -> io::Result<String> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        encrypted_envelope::seal(PURPOSE, passphrase, self.payload())
    }

    /// Accept current envelopes and previously saved password-encrypted cards.
    /// A paper card must be submitted explicitly through `import_paper`.
    pub fn import_encrypted(text: &str, passphrase: &str) -> io::Result<Self> {
        encrypted_envelope::validate_passphrase(passphrase)?;
        let text = text.trim();
        if let Some(legacy) = text.strip_prefix(LEGACY_ENCRYPTED) {
            return import_legacy(legacy, passphrase);
        }
        let bytes = encrypted_envelope::open(PURPOSE, passphrase, text, PAYLOAD_LEN)?;
        Self::from_payload(&bytes)
    }

    /// Compatibility for hosts that still accept an optional password. None
    /// fails closed; only `export_paper` can produce plaintext.
    pub fn export(&self, password: Option<&str>) -> io::Result<String> {
        self.export_encrypted(password.unwrap_or_default())
    }

    pub fn import(text: &str, password: Option<&str>) -> io::Result<Self> {
        Self::import_encrypted(text, password.unwrap_or_default())
    }

    pub fn export_paper(&self, _: PlaintextPaperConfirmation) -> Zeroizing<String> {
        let bytes = self.payload();
        let mut encoded = Zeroizing::new([0; PAPER_BODY_LEN]);
        let len = URL_SAFE_NO_PAD
            .encode_slice(&*bytes, &mut *encoded)
            .expect("fixed card length");
        let body = std::str::from_utf8(&encoded[..len]).expect("base64 is ASCII");
        let mut text = Zeroizing::new(String::with_capacity(PAPER.len() + len));
        text.push_str(PAPER);
        text.push_str(body);
        text
    }

    pub fn import_paper(text: &str, _: PlaintextPaperConfirmation) -> io::Result<Self> {
        let value = text.trim().strip_prefix(PAPER).ok_or_else(invalid)?;
        if value.len() != PAPER_BODY_LEN {
            return Err(invalid());
        }
        let mut bytes = Zeroizing::new([0; PAYLOAD_LEN]);
        let len = URL_SAFE_NO_PAD
            .decode_slice(value, &mut *bytes)
            .map_err(|_| invalid())?;
        Self::from_payload(&bytes[..len])
    }

    fn payload(&self) -> Zeroizing<Vec<u8>> {
        let mut bytes = Zeroizing::new(vec![0; PAYLOAD_LEN]);
        bytes[..32].copy_from_slice(&self.seed);
        bytes[32..].copy_from_slice(self.genesis.as_bytes());
        bytes
    }

    fn from_payload(bytes: &[u8]) -> io::Result<Self> {
        let bytes: &[u8; PAYLOAD_LEN] = bytes.try_into().map_err(|_| invalid())?;
        Ok(Self::new(
            bytes[..32].try_into().unwrap(),
            Hash::from_bytes(bytes[32..].try_into().unwrap()),
        ))
    }
}

fn import_legacy(encoded: &str, passphrase: &str) -> io::Result<RecoveryCard> {
    const BODY_LEN: usize = 16 + 12 + PAYLOAD_LEN + 16;
    if Some(encoded.len()) != base64::encoded_len(BODY_LEN, false) {
        return Err(invalid());
    }
    let mut bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?);
    if bytes.len() != BODY_LEN {
        return Err(invalid());
    }
    let mut key = Zeroizing::new([0; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        LEGACY_ITERATIONS,
        &bytes[..16],
        passphrase.as_bytes(),
        &mut *key,
    );
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_256_GCM, &*key).map_err(|_| invalid())?,
    );
    let nonce = bytes[16..28].try_into().map_err(|_| invalid())?;
    let payload = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(LEGACY_AAD),
            &mut bytes[28..],
        )
        .map_err(|_| invalid())?;
    RecoveryCard::from_payload(payload)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "recovery card rejected")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_card_requires_a_passphrase_and_preserves_the_anchor() {
        let card = RecoveryCard::new([42; 32], Hash::digest(b"original Create"));
        assert!(card.export(None).is_err());
        assert!(card.export_encrypted("").is_err());
        let sealed = card.export_encrypted("test passphrase").unwrap();
        assert!(RecoveryCard::import(&sealed, None).is_err());
        let restored = RecoveryCard::import_encrypted(&sealed, "test passphrase").unwrap();
        assert_eq!(restored.anchor(), card.anchor());
        assert_eq!(restored.seed(), card.seed());
    }

    #[test]
    fn only_explicit_paper_import_accepts_plaintext() {
        let card = RecoveryCard::new([42; 32], Hash::digest(b"original Create"));
        let paper = card.export_paper(PlaintextPaperConfirmation::Confirmed);
        assert!(RecoveryCard::import_encrypted(&paper, "test passphrase").is_err());
        let restored =
            RecoveryCard::import_paper(&paper, PlaintextPaperConfirmation::Confirmed).unwrap();
        assert_eq!(restored.anchor(), card.anchor());
        assert_eq!(restored.seed(), card.seed());
    }

    #[test]
    fn imports_previously_saved_password_encrypted_cards() {
        let card = RecoveryCard::new([42; 32], Hash::digest(b"original Create"));
        let passphrase = "legacy test passphrase";
        let salt = [13; 16];
        let nonce = [17; 12];
        let mut key = Zeroizing::new([0; 32]);
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            LEGACY_ITERATIONS,
            &salt,
            passphrase.as_bytes(),
            &mut *key,
        );
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &*key).unwrap());
        let mut ciphertext = card.payload();
        key.seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(LEGACY_AAD),
            &mut *ciphertext,
        )
        .unwrap();
        let mut body = salt.to_vec();
        body.extend_from_slice(&nonce);
        body.extend_from_slice(&ciphertext);
        let legacy = format!("{LEGACY_ENCRYPTED}{}", URL_SAFE_NO_PAD.encode(body));
        let restored = RecoveryCard::import_encrypted(&legacy, passphrase).unwrap();
        assert_eq!(restored.anchor(), card.anchor());
        assert_eq!(restored.seed(), card.seed());
    }
}
