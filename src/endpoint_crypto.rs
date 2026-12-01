//! Product peer connections include WASM nodes without AES acceleration.
use iroh::endpoint::Builder;
use std::sync::Arc;

pub(crate) fn prefer_chacha20(builder: Builder) -> Builder {
    // TLS 1.3's registered ChaCha20-Poly1305 suite. Keep all existing suites,
    // including AES-128-GCM required by QUIC Initial protection, in the provider.
    const TLS13_CHACHA20_POLY1305_SHA256: u16 = 0x1303;
    let mut provider = (*iroh::tls::default_provider()).clone();
    provider.cipher_suites.sort_by_key(|suite| {
        u16::from(suite.suite()) != TLS13_CHACHA20_POLY1305_SHA256
    });
    builder.crypto_provider(Arc::new(provider))
}
