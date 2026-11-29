#![cfg(feature = "nat-lab-test-hooks")]

use std::{net::Ipv4Addr, time::Duration};

#[tokio::test]
async fn full_relay_a_egress_preserves_healthy_b_and_pending_a() {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let server = iroh_relay::server::Server::spawn(config).await.unwrap();
    let tls = iroh_relay::tls::CaTlsConfig::insecure_skip_verify()
        .client_config(iroh_relay::tls::default_provider())
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        iroh::endpoint::test_relay_send_isolation(server.http_url().unwrap(), tls),
    )
    .await;
    server.shutdown().await.unwrap();
    result
        .expect("relay isolation fixture exceeded its deadline")
        .expect("healthy relay B must work while relay A remains full");
}
