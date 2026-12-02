use std::{sync::Arc, time::Duration};

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

#[tokio::test]
async fn cancelled_reset_observation_can_drain_buffered_fin() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = CertificateDer::from(cert.cert);
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let config = noq::ServerConfig::with_single_cert(vec![der.clone()], key.into()).unwrap();
    let server_endpoint = noq::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client_endpoint = noq::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client_endpoint.set_default_client_config(
        noq::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        let (client, server) = tokio::join!(
            client_endpoint
                .connect(server_endpoint.local_addr().unwrap(), "localhost")
                .unwrap(),
            async { server_endpoint.accept().await.unwrap().await }
        );
        let (client, server) = (client.unwrap(), server.unwrap());
        let payload = b"buffered before reset observation";
        let mut send = client.open_uni().await.unwrap();
        send.write_all(payload).await.unwrap();
        send.finish().unwrap();
        let mut recv = server.accept_uni().await.unwrap();
        // Acknowledged FIN establishes that the bytes are buffered before the
        // reset observer registers a reader; no later arrival has to wake it.
        assert_eq!(send.stopped().await.unwrap(), None);
        {
            let reset = recv.received_reset();
            tokio::pin!(reset);
            assert!(futures_util::poll!(reset).is_pending());
        }
        assert_eq!(recv.read_to_end(1024).await.unwrap(), payload);
        drop(recv);
        client.close(0u32.into(), b"ended");
        server.close(0u32.into(), b"ended");
        tokio::join!(client_endpoint.wait_idle(), server_endpoint.wait_idle());
    })
    .await
    .unwrap();
}
