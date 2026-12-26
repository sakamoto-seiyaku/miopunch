// The browser host uses the JavaScript runtime and the WASM adapter of the
// shared SDK. Native workspace checks must not compile it as a native host.
// The pure configuration contract is also compiled by native unit tests.
#[cfg(any(target_arch = "wasm32", test))]
mod config_contract;
#[cfg(any(target_arch = "wasm32", test))]
mod notifications;
#[cfg(target_arch = "wasm32")]
pub use notifications::BrowserNotifications;
#[cfg(any(target_arch = "wasm32", test))]
mod rotation_contract;
#[cfg(any(target_arch = "wasm32", test))]
mod standby_schedule;

#[cfg(target_arch = "wasm32")]
use miocube_core::business_channel;
#[cfg(target_arch = "wasm32")]
use miocube_core::connection_budget;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::connection_coordinator;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::control_protocol;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::credential_custody;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::custody_protocol;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::data_stream;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::desktop_stream_wire;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::device_operation;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::device_protocol;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::file_transfer;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::forwarding;
#[cfg(target_arch = "wasm32")]
use miocube_core::maintenance_policy;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::node_backup;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::node_control_backup;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::terminal;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::web;
#[cfg(target_arch = "wasm32")]
mod irc;
#[cfg(target_arch = "wasm32")]
mod mqtt;
#[cfg(target_arch = "wasm32")]
mod rtc_capability;
#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
use iroh_base::{PublicKey, RelayUrl, SecretKey};
#[cfg(target_arch = "wasm32")]
use miocube_core::admission_history_wire;
#[cfg(target_arch = "wasm32")]
use miocube_core::admission_request_wire;
#[cfg(target_arch = "wasm32")]
use miocube_core::device_name;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::service_policy;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::service_protocol;
#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
use p2panda_core::SigningKey;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

// Use the native verifier and admission proof unchanged on the browser platform.
#[allow(dead_code)] // The browser uses the client qualification from this shared module.
#[cfg(target_arch = "wasm32")]
pub use miocube_core::admission_proof;
#[cfg(target_arch = "wasm32")]
use miocube_core::admission_rotation_wire;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::client_invitation;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::clipboard;
#[cfg(target_arch = "wasm32")]
use miocube_core::connection_recovery_core;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::invitation_pairing;
#[allow(dead_code)] // Durable native-store helpers are outside this platform adapter.
#[cfg(target_arch = "wasm32")]
pub use miocube_core::management_auth;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::management_recovery_wire;
#[cfg(target_arch = "wasm32")]
use miocube_core::migration_progress;
#[cfg(target_arch = "wasm32")]
mod member_data;
#[cfg(target_arch = "wasm32")]
use miocube_core::endpoint_crypto;
#[cfg(target_arch = "wasm32")]
use miocube_core::member_data_wire;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::member_path_protocol;
#[cfg(target_arch = "wasm32")]
use miocube_core::shared_member_relay;
#[cfg(target_arch = "wasm32")]
mod network;
#[cfg(target_arch = "wasm32")]
use miocube_core::path_selection;
#[cfg(target_arch = "wasm32")]
pub use miocube_core::recovery_card;
#[cfg(target_arch = "wasm32")]
pub(crate) use miocube_core::session_maintenance;
#[cfg(target_arch = "wasm32")]
pub use network::{BrowserMemberAcceptAttempt, BrowserMemberConnection, BrowserNetwork};

#[cfg(target_arch = "wasm32")]
fn error(value: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&value.to_string())
}

#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
const KEY_NAME: &str = "miocube-browser-node-key";
#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
const ALPN: &[u8] = b"miocube/browser-probe/1";

#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
fn browser_key() -> Result<SecretKey, JsValue> {
    let storage = web_sys::window()
        .ok_or_else(|| error("missing browser window"))?
        .local_storage()?
        .ok_or_else(|| error("browser localStorage is unavailable"))?;
    if let Some(saved) = storage.get_item(KEY_NAME)? {
        let raw = hex::decode(saved).map_err(error)?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| error("invalid saved key length"))?;
        return Ok(SecretKey::from_bytes(&bytes));
    }

    let key = SecretKey::generate();
    storage.set_item(KEY_NAME, &hex::encode(key.to_bytes()))?;
    Ok(key)
}

#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub struct BrowserNode {
    endpoint: Endpoint,
    relay_url: RelayUrl,
}

#[cfg(feature = "probe-demo")]
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl BrowserNode {
    pub async fn start(relay_url: String) -> Result<BrowserNode, JsValue> {
        let relay_url: RelayUrl = relay_url.parse().map_err(error)?;
        let key = browser_key()?;
        let panda_key = SigningKey::from_bytes(&key.to_bytes());
        if panda_key.verifying_key().as_bytes() != key.public().as_bytes() {
            return Err(error("p2panda and iroh identities disagree"));
        }
        let allowed_relay = relay_url.clone();
        let endpoint = endpoint_crypto::prefer_chacha20(Endpoint::builder(presets::Minimal))
            .relay_resource_policy(iroh::endpoint::RelayResourcePolicy::new(
                move |url, usage| {
                    matches!(usage, iroh::endpoint::RelayResourceUse::DataRelay)
                        && config_contract::same_origin(url.as_str(), allowed_relay.as_str())
                },
            ))
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .secret_key(key)
            .relay_mode(RelayMode::custom([relay_url.clone()]))
            .bind()
            .await
            .map_err(error)?;
        endpoint.online().await;
        Ok(Self {
            endpoint,
            relay_url,
        })
    }

    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }

    pub async fn ping(&self, target: String) -> Result<String, JsValue> {
        let target: PublicKey = target.parse().map_err(error)?;
        let addr = EndpointAddr::new(target).with_relay_url(self.relay_url.clone());
        let connection = self.endpoint.connect(addr, ALPN).await.map_err(error)?;
        let (mut send, mut recv) = connection.open_bi().await.map_err(error)?;
        send.write_all(b"PING").await.map_err(error)?;
        send.finish().map_err(error)?;
        let reply = recv.read_to_end(64).await.map_err(error)?;
        connection.close(0u32.into(), b"done");
        String::from_utf8(reply).map_err(error)
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}

#[cfg(target_arch = "wasm32")]
use miocube_core::codec;
#[cfg(target_arch = "wasm32")]
use miocube_core::management_record;
#[cfg(target_arch = "wasm32")]
use miocube_core::replica_snapshot;

#[cfg(target_arch = "wasm32")]
pub use miocube_core::admission_progress;
#[cfg(target_arch = "wasm32")]
use miocube_core::admission_request_id;

#[cfg(target_arch = "wasm32")]
use miocube_core::management_action;
#[cfg(target_arch = "wasm32")]
use miocube_core::state_observation;

#[cfg(target_arch = "wasm32")]
use miocube_core::precode_policy;

#[cfg(feature = "rtc-probe")]
#[cfg(target_arch = "wasm32")]
use miocube_core::rtc_association;
#[cfg(feature = "rtc-probe")]
#[cfg(target_arch = "wasm32")]
use miocube_core::rtc_ice_profile;
#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
#[cfg(target_arch = "wasm32")]
use miocube_core::rtc_invalidation_fixture;
#[cfg(feature = "rtc-probe")]
#[cfg(target_arch = "wasm32")]
use miocube_core::rtc_transport;
#[cfg(feature = "rtc-probe")]
#[cfg(target_arch = "wasm32")]
use miocube_core::rtc_wire;

#[cfg(target_arch = "wasm32")]
use miocube_core::applied_history;
#[cfg(target_arch = "wasm32")]
mod saved_services;
#[cfg(target_arch = "wasm32")]
use miocube_core::pending_management;

#[cfg(target_arch = "wasm32")]
use miocube_core::channel_stream;
#[cfg(target_arch = "wasm32")]
use miocube_core::member_message;
#[cfg(target_arch = "wasm32")]
use miocube_core::member_service;
