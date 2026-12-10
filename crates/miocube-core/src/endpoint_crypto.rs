//! MioCube only accepts 256-bit TLS 1.3 traffic ciphers. Native AES acceleration
//! selects AES-256 first; otherwise and in WASM, ChaCha20 is preferred.
//! QUIC additionally needs AES-128-GCM for RFC 9001 Initial packets.
use std::sync::Arc;

use iroh::{endpoint::Builder, tls::CryptoProvider};

const TLS13_AES_128_GCM_SHA256: u16 = 0x1301;
const TLS13_AES_256_GCM_SHA384: u16 = 0x1302;
const TLS13_CHACHA20_POLY1305_SHA256: u16 = 0x1303;

#[cfg(not(target_arch = "wasm32"))]
fn has_hardware_aes() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("aes") && std::arch::is_x86_feature_detected!("pclmulqdq")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("aes")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

fn product_cipher() -> u16 {
    #[cfg(not(target_arch = "wasm32"))]
    if has_hardware_aes() {
        return TLS13_AES_256_GCM_SHA384;
    }
    TLS13_CHACHA20_POLY1305_SHA256
}

fn provider(preferred: u16, include_initial: bool) -> Arc<CryptoProvider> {
    let mut provider = (*iroh::tls::default_provider()).clone();
    provider.cipher_suites.retain(|suite| match u16::from(suite.suite()) {
        TLS13_AES_256_GCM_SHA384 | TLS13_CHACHA20_POLY1305_SHA256 => true,
        TLS13_AES_128_GCM_SHA256 => include_initial,
        _ => false,
    });
    provider.cipher_suites.sort_by_key(|suite| match u16::from(suite.suite()) {
        id if id == preferred => 0,
        TLS13_AES_128_GCM_SHA256 => 2,
        _ => 1,
    });
    Arc::new(provider)
}

/// TLS 1.3 provider for non-QUIC consumers. Only 256-bit suites are available.
pub fn tls256_provider() -> Arc<CryptoProvider> {
    provider(product_cipher(), false)
}

fn quic_provider(preferred: u16) -> Arc<CryptoProvider> {
    // rustls requires its QUIC provider to include the Initial suite. The
    // endpoint's handshake policy rejects it if selected for traffic.
    provider(preferred, true)
}

fn prefer_quic_cipher(builder: Builder, preferred: u16) -> Builder {
    builder
        .crypto_provider(quic_provider(preferred))
        .require_256bit_traffic_cipher(true)
}

/// Prefer ChaCha20-Poly1305 for QUIC traffic and require 256-bit traffic ciphers.
pub fn prefer_chacha20(builder: Builder) -> Builder {
    prefer_quic_cipher(builder, TLS13_CHACHA20_POLY1305_SHA256)
}

/// Prefer AES-256-GCM where accelerated, otherwise ChaCha20-Poly1305.
pub fn prefer_product_cipher(builder: Builder) -> Builder {
    prefer_quic_cipher(builder, product_cipher())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddrV4},
        sync::OnceLock,
        time::Duration,
    };

    use iroh::{
        Endpoint,
        endpoint::{ConnectingError, presets},
    };
    use noq::{ConnectionError, TransportErrorCode, crypto::rustls::HandshakeData};
    use rustls::{AlertDescription, CipherSuite, CipherSuiteCommon, Tls13CipherSuite};

    use super::*;

    const TEST_ALPN: &[u8] = b"miopunch/cipher-test/1";
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    fn loopback_builder() -> Builder {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback address")
            .alpns(vec![TEST_ALPN.to_vec()])
    }

    fn suite_ids(provider: &CryptoProvider) -> Vec<u16> {
        provider
            .cipher_suites
            .iter()
            .map(|suite| u16::from(suite.suite()))
            .collect()
    }

    fn selected_suite(data: Box<dyn std::any::Any>) -> CipherSuite {
        data.downcast::<HandshakeData>()
            .ok()
            .expect("rustls handshake data")
            .negotiated_cipher_suite
            .expect("negotiated TLS suite")
    }

    async fn bind_strict(builder: Builder) -> Endpoint {
        let endpoint = builder.bind().await.expect("bind strict endpoint");
        let suites = suite_ids(endpoint.tls_config().crypto_provider());
        assert_eq!(suites.len(), 2);
        assert!(suites.contains(&TLS13_AES_256_GCM_SHA384));
        assert!(suites.contains(&TLS13_CHACHA20_POLY1305_SHA256));
        endpoint
    }

    async fn roundtrip_between(client: Endpoint, server: Endpoint, expected: CipherSuite) {
        let dial = async {
            let mut connecting = client
                .connect_with_opts(server.addr(), TEST_ALPN, Default::default())
                .await
                .expect("dial");
            let data = connecting
                .handshake_data()
                .await
                .expect("client handshake data");
            assert_eq!(selected_suite(data), expected);
            let conn = connecting.await.expect("connect");
            let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
            send.write_all(b"ping-cipher").await.expect("write");
            send.finish().expect("finish");
            assert_eq!(
                recv.read_to_end(64).await.expect("read reply"),
                b"pong-cipher"
            );
            conn
        };
        let accept = async {
            let incoming = server.accept().await.expect("incoming");
            let mut accepting = incoming.accept().expect("start server handshake");
            let data = accepting
                .handshake_data()
                .await
                .expect("server handshake data");
            assert_eq!(selected_suite(data), expected);
            let conn = accepting.await.expect("accept conn");
            let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
            assert_eq!(
                recv.read_to_end(64).await.expect("read request"),
                b"ping-cipher"
            );
            send.write_all(b"pong-cipher").await.expect("write reply");
            send.finish().expect("finish reply");
            assert_eq!(send.stopped().await.expect("reply acknowledged"), None);
        };
        let (_conn, ()) =
            tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(dial, accept) })
                .await
                .expect("QUIC handshake and round trip timed out");
        client.close().await;
        server.close().await;
    }

    #[test]
    fn argon2_zeroize_feature_is_enabled() {
        use zeroize::Zeroize;

        // Argon2 only implements Zeroize for Block when it also wipes its
        // internal hash buffers.
        let mut block = argon2::Block::new();
        block.as_mut().fill(u64::MAX);
        block.zeroize();
        assert!(block.as_ref().iter().all(|&word| word == 0));
    }

    #[test]
    fn only_quic_provider_contains_the_initial_suite() {
        let aes256 = TLS13_AES_256_GCM_SHA384;
        let chacha20 = TLS13_CHACHA20_POLY1305_SHA256;
        let expected_tls = if has_hardware_aes() {
            [aes256, chacha20]
        } else {
            [chacha20, aes256]
        };
        assert_eq!(suite_ids(&tls256_provider()), expected_tls);
        assert_eq!(
            suite_ids(&quic_provider(aes256)),
            [aes256, chacha20, TLS13_AES_128_GCM_SHA256]
        );
        assert_eq!(
            suite_ids(&quic_provider(chacha20)),
            [chacha20, aes256, TLS13_AES_128_GCM_SHA256]
        );
    }

    #[tokio::test]
    async fn quic_roundtrips_with_all_four_cipher_preference_pairs() {
        let aes256 = || {
            if has_hardware_aes() {
                prefer_product_cipher(loopback_builder())
            } else {
                prefer_quic_cipher(loopback_builder(), TLS13_AES_256_GCM_SHA384)
            }
        };
        let chacha20 = || prefer_chacha20(loopback_builder());

        for (client, server, expected) in [
            (aes256(), aes256(), CipherSuite::TLS13_AES_256_GCM_SHA384),
            (
                aes256(),
                chacha20(),
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            ),
            (
                chacha20(),
                aes256(),
                CipherSuite::TLS13_AES_256_GCM_SHA384,
            ),
            (
                chacha20(),
                chacha20(),
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            ),
        ] {
            roundtrip_between(bind_strict(client).await, bind_strict(server).await, expected).await;
        }

        if !has_hardware_aes() {
            roundtrip_between(
                bind_strict(prefer_product_cipher(loopback_builder())).await,
                bind_strict(chacha20()).await,
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn aes256_preferred_server_accepts_aes128_first_ring_client() {
        use rustls::crypto::ring::{cipher_suite, default_provider};

        // Reproduce the legacy ClientHello independently of ring's current defaults.
        let mut ring = default_provider();
        ring.cipher_suites = vec![
            cipher_suite::TLS13_AES_128_GCM_SHA256,
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        ];
        let client = loopback_builder()
            .crypto_provider(Arc::new(ring))
            .bind()
            .await
            .expect("bind default ring client");
        let server = bind_strict(prefer_quic_cipher(
            loopback_builder(),
            TLS13_AES_256_GCM_SHA384,
        ))
        .await;

        roundtrip_between(client, server, CipherSuite::TLS13_AES_256_GCM_SHA384).await;
    }

    #[tokio::test]
    async fn quic_rejects_aes128_only_peers_in_both_roles() {
        let mut weak_provider = (*iroh::tls::default_provider()).clone();
        // Iroh needs a 32-byte AEAD for address-validation tokens. Keep AES-256
        // available for that purpose, but omit its QUIC algorithms so rustls
        // neither offers nor selects it in a QUIC handshake.
        static TOKEN_SUITE: OnceLock<Tls13CipherSuite> = OnceLock::new();
        let token_suite = TOKEN_SUITE.get_or_init(|| {
            let aes256 = weak_provider
                .cipher_suites
                .iter()
                .find(|suite| suite.suite() == CipherSuite::TLS13_AES_256_GCM_SHA384)
                .and_then(|suite| suite.tls13())
                .expect("AES-256 TLS 1.3 suite for token protection");
            Tls13CipherSuite {
                common: CipherSuiteCommon { ..aes256.common },
                quic: None,
                ..*aes256
            }
        });
        weak_provider
            .cipher_suites
            .retain(|suite| suite.suite() == CipherSuite::TLS13_AES_128_GCM_SHA256);
        weak_provider.cipher_suites.push(token_suite.into());
        let weak_provider = Arc::new(weak_provider);
        let weak = || loopback_builder().crypto_provider(weak_provider.clone());
        let strict = || prefer_quic_cipher(loopback_builder(), TLS13_AES_256_GCM_SHA384);
        let insufficient_security =
            TransportErrorCode::crypto(AlertDescription::InsufficientSecurity.into());

        for (client, server, strict_client) in [(weak(), strict(), false), (strict(), weak(), true)] {
            let client = client.bind().await.expect("bind client");
            let server = server.bind().await.expect("bind server");
            let (client_result, server_result) = tokio::time::timeout(TEST_TIMEOUT, async {
                let dial = async {
                    client
                        .connect_with_opts(server.addr(), TEST_ALPN, Default::default())
                        .await
                        .expect("dial")
                        .await
                };
                let accept = async { server.accept().await.expect("incoming").await };
                tokio::join!(dial, accept)
            })
            .await
            .expect("AES-128-only handshake did not fail promptly");

            let client_error = client_result.expect_err("client accepted an AES-128 handshake");
            let server_error = server_result.expect_err("server accepted an AES-128 handshake");
            let (strict_error, weak_error) = if strict_client {
                (client_error, server_error)
            } else {
                (server_error, client_error)
            };
            let ConnectingError::ConnectionError {
                source: ConnectionError::TransportError(error),
                ..
            } = strict_error
            else {
                panic!("expected local QUIC crypto error, got {strict_error:?}");
            };
            assert_eq!(error.code, insufficient_security);
            assert_eq!(error.reason, "256-bit TLS 1.3 traffic cipher suite required");

            let ConnectingError::ConnectionError {
                source: ConnectionError::ConnectionClosed(close),
                ..
            } = weak_error
            else {
                panic!("expected peer's QUIC close, got {weak_error:?}");
            };
            assert_eq!(close.error_code, insufficient_security);
            client.close().await;
            server.close().await;
        }
    }
}
