//! Stable pipe keys for explicitly selected standalone profiles.

use std::path::{Component, Path};

/// Computes the key from an absolute path and its already validated pipe basename.
/// Pass `cfg!(windows)` for a native path. Folding affects the hash input, never the basename.
/// With no explicit profile, callers keep their default pipe and omit the key.
pub fn profile_key_for_path(path: &Path, basename: &str, case_fold: bool) -> String {
    let normalized = normalize_profile_path(path, case_fold);
    let digest = sha256(normalized.as_bytes());
    let mut short_hash = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut short_hash, "{byte:02x}");
    }
    format!("{basename}-{short_hash}")
}

fn normalize_profile_path(path: &Path, case_fold: bool) -> String {
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    let mut segments: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                let raw = p.as_os_str().to_string_lossy().replace('\\', "/");
                let cleaned = raw.strip_prefix("//?/").unwrap_or(&raw).to_owned();
                prefix = Some(cleaned);
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                segments.pop();
            }
            Component::Normal(part) => {
                segments.push(part.to_string_lossy().into_owned());
            }
        }
    }
    let mut normalized = String::new();
    if let Some(p) = prefix {
        normalized.push_str(&p);
    }
    if has_root {
        normalized.push('/');
    }
    normalized.push_str(&segments.join("/"));
    if case_fold {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest (avoids adding workspace dependencies).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_keys_include_the_parent_and_resolve_dot_segments() {
        for (path, expected) in [
            ("/alpha/work-1", "work-1-d6dd92d0f4bf"),
            ("/alpha/./discard/../work-1", "work-1-d6dd92d0f4bf"),
            ("/ALPHA/work-1", "work-1-3d2fcfa7975e"),
            ("/beta/work-1", "work-1-ba37e6570e91"),
        ] {
            assert_eq!(
                profile_key_for_path(Path::new(path), "work-1", false),
                expected
            );
        }
    }

    #[test]
    fn directory_named_default_still_has_an_explicit_profile_key() {
        assert_eq!(
            profile_key_for_path(Path::new("/profiles/default"), "default", false),
            "default-6a57641f4d50"
        );
    }

    #[test]
    fn windows_case_folding_preserves_the_supplied_basename() {
        for path in ["C:/Users/Alice/Work-1", "c:/users/alice/work-1"] {
            assert_eq!(
                profile_key_for_path(Path::new(path), "Work-1", true),
                "Work-1-da51904d4141"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_prefix_and_separators_use_the_legacy_key() {
        for path in [r"C:\Users\Alice\Work-1", r"\\?\C:\Users\Alice\Work-1"] {
            assert_eq!(
                profile_key_for_path(Path::new(path), "Work-1", true),
                "Work-1-da51904d4141"
            );
        }
    }
}
