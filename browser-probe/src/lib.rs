// The browser host uses the JavaScript runtime and the WASM adapter of the
// shared SDK. Native workspace checks must not compile it as a native host.
#![cfg(target_arch = "wasm32")]

use miocube_core::business_channel;
use miocube_core::connection_budget;
use miocube_core::maintenance_policy;
pub use miocube_core::connection_coordinator;
pub use miocube_core::control_protocol;
pub use miocube_core::credential_custody;
pub use miocube_core::custody_protocol;
mod custom_datagram;
pub use miocube_core::data_stream;
pub use miocube_core::device_operation;
pub use miocube_core::device_protocol;
pub use miocube_core::file_transfer;
pub use miocube_core::forwarding;
pub use miocube_core::web;
pub use miocube_core::terminal;
pub use miocube_core::node_backup;
pub use miocube_core::node_control_backup;
mod rtc_capability;
pub use miocube_core::service_policy;
pub use miocube_core::service_protocol;
use miocube_core::admission_request_wire;
use miocube_core::admission_history_wire;
use miocube_core::device_name;
#[cfg(feature = "probe-demo")]
use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
#[cfg(feature = "probe-demo")]
use iroh_base::{PublicKey, RelayUrl, SecretKey};
#[cfg(feature = "probe-demo")]
use p2panda_core::SigningKey;
use wasm_bindgen::prelude::*;

// Use the native verifier and admission proof unchanged on the browser platform.
use miocube_core::admission_rotation_wire;
#[allow(dead_code)] // The browser uses the client qualification from this shared module.
pub use miocube_core::admission_proof;
pub use miocube_core::client_invitation;
pub use miocube_core::clipboard;
use miocube_core::connection_recovery_core;
pub use miocube_core::invitation_pairing;
mod irc;
pub use miocube_core::irc_datagram;
#[allow(dead_code)] // Durable native-store helpers are outside this platform adapter.
pub use miocube_core::management_auth;
pub use miocube_core::management_recovery_wire;
use miocube_core::migration_progress;
mod member_data;
use miocube_core::member_data_wire;
use miocube_core::endpoint_crypto;
use miocube_core::shared_member_relay;
pub use miocube_core::member_path_protocol;
mod mqtt;
pub use miocube_core::mqtt_datagram;
mod network;
use miocube_core::path_selection;
pub use miocube_core::recovery_card;
pub(crate) use miocube_core::session_maintenance;
pub use mqtt::BrowserMqttDatagram;
pub use network::{BrowserMemberAcceptAttempt, BrowserMemberConnection, BrowserNetwork};

fn error(value: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&value.to_string())
}

#[cfg(feature = "probe-demo")]
const KEY_NAME: &str = "miopunch-browser-probe-node-key";
#[cfg(feature = "probe-demo")]
const ALPN: &[u8] = b"miopunch/browser-probe/1";

#[cfg(feature = "probe-demo")]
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
#[wasm_bindgen]
pub struct BrowserNode {
    endpoint: Endpoint,
    relay_url: RelayUrl,
}

#[cfg(feature = "probe-demo")]
#[wasm_bindgen]
impl BrowserNode {
    pub async fn start(relay_url: String) -> Result<BrowserNode, JsValue> {
        let relay_url: RelayUrl = relay_url.parse().map_err(error)?;
        let key = browser_key()?;
        let panda_key = SigningKey::from_bytes(&key.to_bytes());
        if panda_key.verifying_key().as_bytes() != key.public().as_bytes() {
            return Err(error("p2panda and iroh identities disagree"));
        }
        let endpoint = Endpoint::builder(presets::Minimal)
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

use miocube_core::codec;
use miocube_core::management_record;
use miocube_core::replica_snapshot;

use miocube_core::admission_request_id;
pub use miocube_core::admission_progress;

use miocube_core::management_action;
use miocube_core::state_observation;

use miocube_core::precode_policy;

#[cfg(feature = "rtc-probe")]
use miocube_core::rtc_association;
#[cfg(feature = "rtc-probe")]
use miocube_core::rtc_ice_profile;
#[cfg(feature = "rtc-probe")]
use miocube_core::rtc_invalidation_fixture;
#[cfg(feature = "rtc-probe")]
use miocube_core::rtc_transport;
#[cfg(feature = "rtc-probe")]
use miocube_core::rtc_wire;

use miocube_core::applied_history;
mod saved_services;
use miocube_core::pending_management;

use miocube_core::member_service;
use miocube_core::channel_stream;
use miocube_core::member_message;
