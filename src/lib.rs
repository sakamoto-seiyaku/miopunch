pub use iroh::{AddressScope, address_scope};

pub mod admission_gate;
pub use miocube_core::admission_proof;
pub mod admission_rotation;
use miocube_core::admission_rotation_wire;
use miocube_core::connection_budget;
use miocube_core::maintenance_policy;
pub mod connection_coordinator;
pub mod connection_recovery;
use miocube_core::connection_recovery_core;
pub use miocube_core::control_protocol;
pub mod control_session;
pub use miocube_core::credential_custody;
pub use miocube_core::custody_protocol;
pub mod daily_management;
pub use miocube_core::data_stream;
pub mod desktop_input;
pub mod desktop_stream;
mod desktop_stream_wire;
use miocube_core::business_channel;
pub use miocube_core::device_operation;
pub use miocube_core::device_protocol;
pub use miocube_core::file_transfer;
pub use miocube_core::forwarding;
pub use miocube_core::terminal;
pub use miocube_core::web;
pub mod genesis_recovery;
mod native_terminal;
mod terminal_tmux;
#[cfg(windows)]
pub(crate) mod terminal_wsl_win;
pub use miocube_core::management_auth;
pub mod management_recovery;
pub mod protocol_types;
pub use miocube_core::management_recovery_wire;
#[cfg(not(target_arch = "wasm32"))]
pub mod mdns_lookup;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod mdns_lookup_tests;
use miocube_core::migration_progress;
mod management_orderer;
pub mod management_store;
pub mod manual_admission;
pub mod member_bootstrap;
mod sqlite_shutdown;
pub use miocube_core::member_message;
pub use miocube_core::member_path_protocol;
pub mod member_transport;
use miocube_core::endpoint_crypto;
use miocube_core::member_data_wire;
use miocube_core::shared_member_relay;
pub mod client_commands;
pub mod client_host;
#[cfg(target_os = "windows")]
mod clipboard_file_reader;
#[cfg(target_os = "linux")]
pub mod linux_clipboard;
#[cfg(target_os = "linux")]
pub mod linux_desktop_input;
#[cfg(target_os = "linux")]
pub mod linux_desktop_session;
#[cfg(target_os = "linux")]
pub mod linux_desktop_stream;
#[cfg(target_os = "linux")]
pub mod linux_notifications;

/// The desktop worker opens profile/node. Do not initialize a second identity
/// there when the daemon would open a legacy flat profile instead.
#[cfg(target_os = "linux")]
pub fn check_linux_desktop_profile(profile: &std::path::Path) -> std::io::Result<()> {
    let identity = local_api::resolve_node_directory(profile)?;
    if identity.path() == profile {
        return Err(std::io::Error::other(
            "此目录直接存有节点身份，请使用 miocube daemon 启动后再连接",
        ));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub mod local_api;
#[cfg(not(target_arch = "wasm32"))]
pub mod local_frame;
mod member_contacts;
mod member_relay_provider;
#[cfg(not(target_arch = "wasm32"))]
mod member_standby;
mod message_bootstrap;
pub mod nat_connection;
mod nat_direct;
pub mod nat_mapping;
pub mod nat_punch;
pub mod nat_scheduler;
pub mod nat_selector;
mod native_admission_rotation;
pub mod native_client;
mod native_desktop_input;
mod native_link_throughput;
mod native_member_links;
mod native_member_services;
pub mod native_notifications;
#[cfg(not(target_arch = "wasm32"))]
pub mod netcheck;
#[cfg(not(target_arch = "wasm32"))]
pub mod peer_selection;
#[cfg(not(target_arch = "wasm32"))]
pub mod spool_file;
#[cfg(unix)]
pub mod unix_local_api;
pub mod virtual_network;
#[cfg(target_os = "windows")]
mod windows_clipboard_com;
#[cfg(windows)]
mod windows_desktop_input;
#[cfg(windows)]
mod windows_file_drag;
#[cfg(windows)]
pub mod windows_notifications;
#[cfg(not(target_arch = "wasm32"))]
pub mod windows_service;
use miocube_core::state_observation;
#[cfg(windows)]
pub use windows_service::ipc::connect_authenticated_service_pipe_with_retry;
mod native_control_backup;
mod native_custody;
mod native_device_management;
mod native_device_recovery;
mod native_file_transfer;
mod native_forwarding;
#[cfg(not(target_arch = "wasm32"))]
mod native_migration;
pub mod native_network;
mod native_node_replacement;
mod native_path_adapter;
mod native_services;
mod native_web;
#[cfg(not(target_arch = "wasm32"))]
pub mod native_web_proxy;
pub mod network_migration;
pub use miocube_core::encrypted_envelope;
pub use miocube_core::irc_datagram;
pub use miocube_core::mqtt_datagram;
pub use miocube_core::network_policy;
pub use miocube_core::node_backup;
pub use miocube_core::node_control_backup;
#[cfg(not(target_arch = "wasm32"))]
pub mod contact_listener;
#[cfg(not(target_arch = "wasm32"))]
pub mod https_observation;
#[cfg(not(target_arch = "wasm32"))]
pub mod irc_transport;
#[cfg(not(target_arch = "wasm32"))]
pub mod mqtt_discovery;
#[cfg(not(target_arch = "wasm32"))]
pub mod mqtt_transport;
#[cfg(not(target_arch = "wasm32"))]
pub mod node_probe;
#[cfg(not(target_arch = "wasm32"))]
pub mod policy_rescue;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native_network_policy;
pub mod offline_replica;
pub use miocube_core::path_selection;
pub mod precode;
pub mod resources;
use miocube_core::admission_history_wire;
use miocube_core::admission_request_wire;
pub use miocube_core::service_policy;
pub use miocube_core::service_protocol;
mod admission_history_store;
use miocube_core::device_name;
mod tcp_observation;
mod tcp_punch;
pub mod tcp_transport;

pub mod network_maintenance;
pub mod network_recovery;
pub(crate) use miocube_core::session_maintenance;

pub use miocube_core::management_record;
pub use miocube_core::pending_management;
use miocube_core::replica_snapshot;

pub use miocube_core::admission_progress;
use miocube_core::admission_request_id;

use miocube_core::management_action;

use miocube_core::precode_policy;

mod native_files;

mod client_contact;
pub use miocube_core::client_invitation;
pub use miocube_core::clipboard;
#[cfg(not(target_arch = "wasm32"))]
mod clipboard_files;
pub use miocube_core::invitation_pairing;
mod native_clipboard;
pub mod native_pairing;
#[cfg(all(test, not(target_os = "windows"), not(target_arch = "wasm32")))]
mod windows_clipboard_html;
pub use miocube_core::recovery_card;
pub use miocube_core::rtc_association;
pub use miocube_core::rtc_ice_profile;
#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
pub use miocube_core::rtc_invalidation_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_member;
#[cfg(all(
    feature = "rtc-probe",
    any(test, feature = "miocube-test-hooks"),
    not(target_arch = "wasm32")
))]
pub mod rtc_packet_witness_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_probe;
pub use miocube_core::rtc_transport;
pub use miocube_core::rtc_wire;
mod system_clipboard;

#[cfg(target_os = "windows")]
pub mod windows_clipboard {
    pub use crate::system_clipboard::{ClipboardError, copy_local_only_secret_text};
}

use miocube_core::channel_stream;
use miocube_core::member_service;

#[cfg(test)]
mod admission_history_wire_tests;
#[cfg(test)]
mod rtc_ice_profile_tests;
#[cfg(test)]
mod service_protocol_tests;
