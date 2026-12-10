pub use iroh::{AddressScope, address_scope};

pub mod admission_gate;
#[cfg(target_os = "android")]
extern crate self as miopunch_native_probe;
pub use miocube_core::admission_proof;
pub mod admission_rotation;
use miocube_core::admission_rotation_wire;
#[cfg(target_os = "android")]
#[path = "desktop_cli.rs"]
mod android_desktop_cli;
#[cfg(target_os = "android")]
mod android_shell;
#[cfg(target_os = "android")]
mod android_client_host;
use miocube_core::connection_budget;
use miocube_core::maintenance_policy;
pub mod connection_coordinator;
pub mod connection_recovery;
use miocube_core::connection_recovery_core;
pub mod contact_listener;
pub use miocube_core::control_protocol;
pub mod control_session;
pub use miocube_core::credential_custody;
pub use miocube_core::custody_protocol;
pub mod daily_management;
pub use miocube_core::data_stream;
pub mod desktop_input;
mod desktop_stream_wire;
#[doc(hidden)]
pub mod desktop_stream_experiment;
use miocube_core::business_channel;
pub use miocube_core::device_operation;
pub use miocube_core::device_protocol;
pub use miocube_core::file_transfer;
pub use miocube_core::forwarding;
pub use miocube_core::web;
pub use miocube_core::terminal;
mod terminal_tmux;
mod native_terminal;
pub mod genesis_recovery;
pub use miocube_core::irc_datagram;
pub mod irc_transport;
pub use miocube_core::management_auth;
pub mod protocol_types;
pub mod management_recovery;
pub use miocube_core::management_recovery_wire;
#[cfg(not(target_arch = "wasm32"))]
pub mod mdns_lookup;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod mdns_lookup_tests;
use miocube_core::migration_progress;
mod management_orderer;
pub mod management_store;
mod sqlite_shutdown;
pub mod manual_admission;
pub mod member_bootstrap;
pub use miocube_core::member_message;
pub use miocube_core::member_path_protocol;
pub mod member_transport;
use miocube_core::member_data_wire;
use miocube_core::endpoint_crypto;
use miocube_core::shared_member_relay;
mod member_relay_provider;
mod member_contacts;
#[cfg(not(target_arch = "wasm32"))]
mod member_standby;
mod message_bootstrap;
pub mod mqtt_discovery;
pub mod mqtt_transport;
pub mod nat_connection;
mod nat_direct;
pub mod nat_mapping;
pub mod nat_punch;
pub mod nat_scheduler;
pub mod nat_selector;
pub mod native_client;
mod native_desktop_input;
#[cfg(windows)]
mod windows_desktop_input;
#[cfg(windows)]
mod windows_file_drag;
#[cfg(target_os = "windows")]
mod windows_clipboard_com;
#[cfg(target_os = "windows")]
mod clipboard_file_reader;
mod native_admission_rotation;
mod native_link_throughput;
mod native_member_links;
mod native_member_services;
pub mod client_commands;
pub mod client_host;
#[cfg(not(target_arch = "wasm32"))]
pub mod local_api;
#[cfg(unix)]
pub mod unix_local_api;
#[cfg(target_os = "linux")]
pub mod headless_host;
#[cfg(not(target_arch = "wasm32"))]
pub mod spool_file;
#[cfg(not(target_arch = "wasm32"))]
pub mod netcheck;
#[cfg(not(target_arch = "wasm32"))]
pub mod windows_service;
use miocube_core::state_observation;
mod native_control_backup;
mod native_custody;
mod native_device_management;
mod native_device_recovery;
mod native_file_transfer;
mod native_forwarding;
mod native_web;
pub mod native_network;
mod native_node_replacement;
mod native_path_adapter;
mod native_services;
pub mod network_migration;
#[cfg(not(target_arch = "wasm32"))]
mod native_migration;
pub use miocube_core::encrypted_envelope;
pub use miocube_core::node_backup;
pub use miocube_core::node_control_backup;
pub mod offline_replica;
pub use miocube_core::path_selection;
pub mod precode;
pub mod resources;
pub use miocube_core::service_policy;
pub use miocube_core::service_protocol;
use miocube_core::admission_request_wire;
use miocube_core::admission_history_wire;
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

use miocube_core::admission_request_id;
pub use miocube_core::admission_progress;

use miocube_core::management_action;

use miocube_core::precode_policy;

pub use miocube_core::mqtt_datagram;
mod native_files;

mod client_contact;
pub use miocube_core::client_invitation;
pub use miocube_core::clipboard;
#[cfg(not(target_arch = "wasm32"))]
mod clipboard_files;
pub use miocube_core::invitation_pairing;
mod native_clipboard;
#[cfg(all(test, not(target_os = "windows"), not(target_arch = "wasm32")))]
mod windows_clipboard_html;
pub mod native_pairing;
pub use miocube_core::recovery_card;
pub use miocube_core::rtc_association;
pub use miocube_core::rtc_ice_profile;
#[cfg(feature = "rtc-probe")]
pub use miocube_core::rtc_invalidation_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_member;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_packet_witness_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_probe;
pub use miocube_core::rtc_transport;
pub use miocube_core::rtc_wire;
mod system_clipboard;

use miocube_core::member_service;
use miocube_core::channel_stream;

#[cfg(test)]
mod admission_history_wire_tests;
#[cfg(test)]
mod service_protocol_tests;
#[cfg(test)]
mod rtc_ice_profile_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod irc_datagram_native_tests;
