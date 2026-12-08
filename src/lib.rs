pub use iroh::{AddressScope, address_scope};

mod applied_history;
pub mod admission_gate;
#[cfg(target_os = "android")]
extern crate self as miopunch_native_probe;
pub mod admission_proof;
pub mod admission_rotation;
mod admission_rotation_wire;
#[cfg(target_os = "android")]
#[path = "desktop_cli.rs"]
mod android_desktop_cli;
#[cfg(target_os = "android")]
mod android_shell;
#[cfg(target_os = "android")]
mod android_client_host;
mod connection_budget;
mod maintenance_policy;
pub mod connection_coordinator;
pub mod connection_recovery;
mod connection_recovery_core;
pub mod contact_listener;
pub mod control_protocol;
pub mod control_session;
pub mod credential_custody;
pub mod custody_protocol;
pub mod daily_management;
pub mod data_stream;
pub mod desktop_input;
mod desktop_stream_wire;
#[doc(hidden)]
pub mod desktop_stream_experiment;
mod business_channel;
pub mod device_operation;
pub mod device_protocol;
pub mod file_transfer;
pub mod forwarding;
pub mod web;
pub mod terminal;
mod terminal_tmux;
mod native_terminal;
pub mod genesis_recovery;
pub mod irc_datagram;
pub mod irc_transport;
pub mod management_auth;
pub mod protocol_types;
pub mod management_recovery;
pub mod management_recovery_wire;
#[cfg(not(target_arch = "wasm32"))]
pub mod mdns_lookup;
mod migration_progress;
mod management_orderer;
pub mod management_store;
mod sqlite_shutdown;
pub mod manual_admission;
pub mod member_bootstrap;
pub mod member_message;
pub mod member_path_protocol;
pub mod member_transport;
mod member_data_wire;
mod endpoint_crypto;
mod shared_member_relay;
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
#[cfg(target_os = "linux")]
pub mod headless_host;
#[cfg(not(target_arch = "wasm32"))]
pub mod windows_service;
mod state_observation;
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
pub mod node_backup;
pub mod node_control_backup;
pub mod offline_replica;
pub mod path_selection;
pub mod precode;
pub mod resources;
pub mod service_policy;
pub mod service_protocol;
mod admission_request_wire;
mod admission_history_wire;
mod admission_history_store;
mod device_name;
mod tcp_observation;
mod tcp_punch;
pub mod tcp_transport;

pub mod network_maintenance;
pub mod network_recovery;
pub(crate) mod session_maintenance;

pub mod management_record;
pub(crate) use p2panda_net::codec;
mod replica_snapshot;

mod admission_request_id;
pub mod admission_progress;

mod management_action;

mod precode_policy;

pub mod mqtt_datagram;
mod native_files;

mod client_contact;
pub mod client_invitation;
pub mod clipboard;
#[cfg(not(target_arch = "wasm32"))]
mod clipboard_files;
pub mod invitation_pairing;
mod native_clipboard;
#[cfg(all(test, not(target_os = "windows"), not(target_arch = "wasm32")))]
mod windows_clipboard_html;
pub mod native_pairing;
pub mod recovery_card;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
mod rtc_actual_dequeue_fixture;
pub mod rtc_association;
pub mod rtc_ice_profile;
#[cfg(feature = "rtc-probe")]
pub mod rtc_invalidation_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_member;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_packet_witness_fixture;
#[cfg(all(feature = "rtc-probe", not(target_arch = "wasm32")))]
pub mod rtc_probe;
pub mod rtc_transport;
pub mod rtc_wire;
mod system_clipboard;

mod member_service;
mod channel_stream;

#[cfg(test)]
#[path = "../browser-probe/src/pending_management.rs"]
mod browser_pending_management;
