//! The service entry refuses a desktop without an on-demand clipboard adapter.
#![cfg(not(windows))]

use crate::common::local_direct_resource_config;
use miopunch_native_probe::native_client::NativeClient;
use std::net::Ipv4Addr;

#[tokio::test]
async fn unsupported_clipboard_rejects_enable_and_stays_disabled() {
    let state = tempfile::tempdir().unwrap();
    let client = NativeClient::create_with_resources(
        state.path().join("node"),
        Ipv4Addr::LOCALHOST,
        local_direct_resource_config(),
    )
    .await
    .unwrap();
    let card = state.path().join("card");
    client
        .export_recovery_card_to(&card, Some("test-passphrase"))
        .await
        .unwrap();
    client.acknowledge_recovery_saved().await.unwrap();

    let failure = client.enable_clipboard().await.unwrap_err();
    assert_eq!(failure.to_string(), "clipboard_format_unsupported");
    let status = client.clipboard_status().await.unwrap();
    assert_eq!(status["enabled"], false);
    assert_eq!(status["capability"]["read"], false);
    assert_eq!(status["capability"]["write"], false);
    assert_eq!(status["capability"]["formats"], serde_json::json!([]));
    assert_eq!(status["body_bytes"], 0);

    client.close().await.unwrap();
}
