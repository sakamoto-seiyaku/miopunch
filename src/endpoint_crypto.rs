//! Adaptive TLS 1.3 cipher suite preference for MioCube product endpoints:
//! - Nodes with hardware AES acceleration prefer `TLS13_AES_128_GCM_SHA256` (with
//!   `ignore_client_order = false` on the server so peers lacking AES can still pick ChaCha20).
//! - WASM/Browser nodes and CPUs without hardware AES prefer `TLS13_CHACHA20_POLY1305_SHA256`
//!   (with `ignore_client_order = true` on the server in `iroh::tls` so ChaCha20 wins in
//!   both dial directions).
use iroh::endpoint::Builder;
use std::sync::Arc;

const TLS13_AES_128_GCM_SHA256: u16 = 0x1301;
const TLS13_AES_256_GCM_SHA384: u16 = 0x1302;
const TLS13_CHACHA20_POLY1305_SHA256: u16 = 0x1303;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn has_hardware_aes() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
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

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prefer_aes128_gcm_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = (*iroh::tls::default_provider()).clone();
    provider.cipher_suites.sort_by_key(|suite| match u16::from(suite.suite()) {
        TLS13_AES_128_GCM_SHA256 => 0u8,
        TLS13_CHACHA20_POLY1305_SHA256 => 1u8,
        TLS13_AES_256_GCM_SHA384 => 2u8,
        _ => 3u8,
    });
    Arc::new(provider)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prefer_chacha20_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = (*iroh::tls::default_provider()).clone();
    provider.cipher_suites.sort_by_key(|suite| match u16::from(suite.suite()) {
        TLS13_CHACHA20_POLY1305_SHA256 => 0u8,
        TLS13_AES_128_GCM_SHA256 => 1u8,
        TLS13_AES_256_GCM_SHA384 => 2u8,
        _ => 3u8,
    });
    Arc::new(provider)
}

pub(crate) fn prefer_chacha20(builder: Builder) -> Builder {
    let mut provider = (*iroh::tls::default_provider()).clone();
    provider.cipher_suites.sort_by_key(|suite| match u16::from(suite.suite()) {
        TLS13_CHACHA20_POLY1305_SHA256 => 0u8,
        TLS13_AES_128_GCM_SHA256 => 1u8,
        TLS13_AES_256_GCM_SHA384 => 2u8,
        _ => 3u8,
    });
    builder.crypto_provider(Arc::new(provider))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prefer_product_cipher(builder: Builder) -> Builder {
    if has_hardware_aes() {
        builder.crypto_provider(prefer_aes128_gcm_provider())
    } else {
        builder.crypto_provider(prefer_chacha20_provider())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use iroh::endpoint::presets;

    const TEST_ALPN: &[u8] = b"miopunch/cipher-test/1";

    async fn roundtrip_between(client_provider: Arc<rustls::crypto::CryptoProvider>, server_provider: Arc<rustls::crypto::CryptoProvider>) {
        use std::net::{Ipv4Addr, SocketAddrV4};
        let server = iroh::Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback server")
            .crypto_provider(server_provider)
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .expect("bind server");
        let client = iroh::Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback client")
            .crypto_provider(client_provider)
            .bind()
            .await
            .expect("bind client");

        let server_addr = server.addr();
        let accept_task = tokio::spawn({
            let server = server.clone();
            async move {
                let incoming = server.accept().await.expect("incoming");
                let conn = incoming.await.expect("accept conn");
                let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
                let data = recv.read_to_end(64).await.expect("read");
                assert_eq!(data, b"ping-cipher");
                send.write_all(b"pong-cipher").await.expect("write");
                send.finish().expect("finish");
                let _ = send.stopped().await;
            }
        });

        let conn = client.connect(server_addr, TEST_ALPN).await.expect("connect");
        let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
        send.write_all(b"ping-cipher").await.expect("write");
        send.finish().expect("finish");
        let reply = recv.read_to_end(64).await.expect("read reply");
        assert_eq!(reply, b"pong-cipher");
        accept_task.await.expect("server task");
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn adaptive_cipher_providers_complete_quic_handshakes_in_all_directions() {
        assert_eq!(
            u16::from(prefer_aes128_gcm_provider().cipher_suites[0].suite()),
            TLS13_AES_128_GCM_SHA256
        );
        assert_eq!(
            u16::from(prefer_chacha20_provider().cipher_suites[0].suite()),
            TLS13_CHACHA20_POLY1305_SHA256
        );

        // 1. Native (AES-128-GCM) -> Native (AES-128-GCM)
        roundtrip_between(prefer_aes128_gcm_provider(), prefer_aes128_gcm_provider()).await;
        // 2. WASM/No-AES (ChaCha20) -> Native (AES-128-GCM)
        roundtrip_between(prefer_chacha20_provider(), prefer_aes128_gcm_provider()).await;
        // 3. Native (AES-128-GCM) -> WASM/No-AES (ChaCha20)
        roundtrip_between(prefer_aes128_gcm_provider(), prefer_chacha20_provider()).await;
    }

    #[test]
    fn adaptive_server_order_selects_aes128_for_native_and_chacha20_whenever_either_peer_prefers_it() {
        fn negotiate(
            client_provider: Arc<rustls::crypto::CryptoProvider>,
            server_provider: Arc<rustls::crypto::CryptoProvider>,
        ) -> rustls::CipherSuite {
            let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("cert");
            let cert_der = rustls::pki_types::CertificateDer::from(certified.cert);
            let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
                rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
            );

            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert_der.clone()).expect("root");

            let client_cfg = rustls::ClientConfig::builder_with_provider(client_provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .expect("tls13")
                .with_root_certificates(roots)
                .with_no_client_auth();

            let server_first_is_chacha = server_provider
                .cipher_suites
                .first()
                .is_some_and(|s| s.suite() == rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
            let mut server_cfg = rustls::ServerConfig::builder_with_provider(server_provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .expect("tls13")
                .with_no_client_auth()
                .with_single_cert(vec![cert_der], key_der)
                .expect("server cert");
            if server_first_is_chacha {
                server_cfg.ignore_client_order = true;
            }

            let mut client = rustls::ClientConnection::new(
                Arc::new(client_cfg),
                rustls::pki_types::ServerName::try_from("localhost").expect("name"),
            )
            .expect("client conn");
            let mut server = rustls::ServerConnection::new(Arc::new(server_cfg)).expect("server conn");

            let mut buf = Vec::new();
            while client.is_handshaking() || server.is_handshaking() {
                buf.clear();
                while client.wants_write() {
                    client.write_tls(&mut buf).unwrap();
                }
                if !buf.is_empty() {
                    let mut slice = buf.as_slice();
                    while !slice.is_empty() {
                        server.read_tls(&mut slice).unwrap();
                    }
                    server.process_new_packets().unwrap();
                }
                buf.clear();
                while server.wants_write() {
                    server.write_tls(&mut buf).unwrap();
                }
                if !buf.is_empty() {
                    let mut slice = buf.as_slice();
                    while !slice.is_empty() {
                        client.read_tls(&mut slice).unwrap();
                    }
                    client.process_new_packets().unwrap();
                }
            }
            let c = client.negotiated_cipher_suite().unwrap().suite();
            let s = server.negotiated_cipher_suite().unwrap().suite();
            assert_eq!(c, s);
            c
        }

        assert_eq!(
            negotiate(prefer_aes128_gcm_provider(), prefer_aes128_gcm_provider()),
            rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
        );
        assert_eq!(
            negotiate(prefer_chacha20_provider(), prefer_aes128_gcm_provider()),
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        );
        assert_eq!(
            negotiate(prefer_aes128_gcm_provider(), prefer_chacha20_provider()),
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        );
    }
}
