// The browser host uses the JavaScript runtime and the WASM adapter of the
// shared SDK. Native workspace checks must not compile it as a native host.
#![cfg(target_arch = "wasm32")]

#[path = "../../src/business_channel.rs"]
mod business_channel;
#[path = "../../src/connection_budget.rs"]
mod connection_budget;
#[path = "../../src/maintenance_policy.rs"]
mod maintenance_policy;
#[path = "../../src/connection_coordinator.rs"]
pub mod connection_coordinator;
#[path = "../../src/control_protocol.rs"]
pub mod control_protocol;
#[path = "../../src/credential_custody.rs"]
pub mod credential_custody;
#[path = "../../src/custody_protocol.rs"]
pub mod custody_protocol;
mod custom_datagram;
#[path = "../../src/data_stream.rs"]
pub mod data_stream;
#[path = "../../src/device_operation.rs"]
pub mod device_operation;
#[path = "../../src/device_protocol.rs"]
pub mod device_protocol;
#[path = "../../src/file_transfer.rs"]
pub mod file_transfer;
#[path = "../../src/forwarding.rs"]
pub mod forwarding;
#[path = "../../src/web.rs"]
pub mod web;
#[path = "../../src/terminal.rs"]
pub mod terminal;
#[path = "../../src/node_backup.rs"]
pub mod node_backup;
#[path = "../../src/node_control_backup.rs"]
pub mod node_control_backup;
mod rtc_capability;
#[path = "../../src/service_policy.rs"]
pub mod service_policy;
#[path = "../../src/service_protocol.rs"]
pub mod service_protocol;
#[path = "../../src/admission_request_wire.rs"]
mod admission_request_wire;
#[path = "../../src/admission_history_wire.rs"]
mod admission_history_wire;
#[path = "../../src/device_name.rs"]
mod device_name;
use iroh::{Endpoint, EndpointAddr, RelayMode, endpoint::presets};
use iroh_base::{PublicKey, RelayUrl, SecretKey};
use p2panda_core::SigningKey;
use wasm_bindgen::prelude::*;

// Use the native verifier and admission proof unchanged on the browser platform.
#[path = "../../src/admission_rotation_wire.rs"]
mod admission_rotation_wire;
#[path = "../../src/admission_proof.rs"]
#[allow(dead_code)] // The browser uses the client qualification from this shared module.
pub mod admission_proof;
#[path = "../../src/client_invitation.rs"]
pub mod client_invitation;
#[path = "../../src/clipboard.rs"]
pub mod clipboard;
#[path = "../../src/connection_recovery_core.rs"]
mod connection_recovery_core;
#[path = "../../src/invitation_pairing.rs"]
pub mod invitation_pairing;
mod irc;
#[path = "../../src/irc_datagram.rs"]
pub mod irc_datagram;
#[path = "../../src/management_auth.rs"]
#[allow(dead_code)] // Durable native-store helpers are outside this platform adapter.
pub mod management_auth;
#[path = "../../src/management_recovery_wire.rs"]
pub mod management_recovery_wire;
#[path = "../../src/migration_progress.rs"]
mod migration_progress;
mod member_data;
#[path = "../../src/member_data_wire.rs"]
mod member_data_wire;
#[path = "../../src/endpoint_crypto.rs"]
mod endpoint_crypto;
#[path = "../../src/shared_member_relay.rs"]
mod shared_member_relay;
#[path = "../../src/member_path_protocol.rs"]
pub mod member_path_protocol;
mod mqtt;
#[path = "../../src/mqtt_datagram.rs"]
pub mod mqtt_datagram;
mod network;
#[path = "../../src/path_selection.rs"]
mod path_selection;
#[path = "../../src/recovery_card.rs"]
pub mod recovery_card;
#[path = "../../src/session_maintenance.rs"]
pub(crate) mod session_maintenance;
pub use mqtt::BrowserMqttDatagram;
pub use network::{BrowserMemberAcceptAttempt, BrowserMemberConnection, BrowserNetwork};

const KEY_NAME: &str = "miopunch-browser-probe-node-key";
const ALPN: &[u8] = b"miopunch/browser-probe/1";

fn error(value: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&value.to_string())
}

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

#[wasm_bindgen]
pub struct BrowserNode {
    endpoint: Endpoint,
    relay_url: RelayUrl,
}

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

#[path = "../../vendor/p2panda-net/src/codec.rs"]
#[allow(dead_code)]
mod codec;
#[path = "../../src/management_record.rs"]
mod management_record;
#[path = "../../src/replica_snapshot.rs"]
mod replica_snapshot;

#[path = "../../src/admission_request_id.rs"]
mod admission_request_id;
#[path = "../../src/admission_progress.rs"]
pub mod admission_progress;

#[path = "../../src/management_action.rs"]
mod management_action;
#[path = "../../src/state_observation.rs"]
mod state_observation;

#[path = "../../src/precode_policy.rs"]
mod precode_policy;

#[cfg(feature = "rtc-probe")]
#[path = "../../src/rtc_association.rs"]
mod rtc_association;
#[cfg(feature = "rtc-probe")]
#[path = "../../src/rtc_ice_profile.rs"]
mod rtc_ice_profile;
#[cfg(feature = "rtc-probe")]
#[path = "../../src/rtc_invalidation_fixture.rs"]
mod rtc_invalidation_fixture;
#[cfg(feature = "rtc-probe")]
#[path = "../../src/rtc_transport.rs"]
mod rtc_transport;
#[cfg(feature = "rtc-probe")]
#[path = "../../src/rtc_wire.rs"]
mod rtc_wire;

#[path = "../../src/applied_history.rs"]
mod applied_history;
mod saved_services;
mod pending_management;

#[path = "../../src/member_service.rs"]
mod member_service;
#[path = "../../src/channel_stream.rs"]
mod channel_stream;
#[path = "../../src/member_message.rs"]
mod member_message;
