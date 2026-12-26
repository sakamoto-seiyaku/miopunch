//! Cross-platform protocol and coordination shared by the native and browser hosts.

pub use p2panda_net::codec;

pub mod admission_history_wire;
pub mod admission_progress;
pub mod admission_proof;
pub mod admission_request_id;
pub mod admission_request_wire;
pub mod admission_rotation_wire;
pub mod applied_history;
pub mod business_channel;
pub mod channel_stream;
pub mod client_invitation;
pub mod clipboard;
pub mod connection_budget;
pub mod connection_coordinator;
pub mod connection_recovery_core;
pub mod control_protocol;
pub mod credential_custody;
pub mod custody_protocol;
pub mod data_stream;
pub mod desktop_stream_wire;
pub mod device_name;
pub mod device_operation;
pub mod device_protocol;
pub mod encrypted_envelope;
pub mod endpoint_crypto;
pub mod file_transfer;
pub mod forwarding;
pub mod invitation_pairing;
pub mod irc_datagram;
pub mod maintenance_policy;
pub mod management_action;
pub mod management_auth;
pub mod management_record;
pub mod management_recovery_wire;
pub mod member_data_wire;
pub mod member_message;
pub mod member_path_protocol;
pub mod member_service;
pub mod membership_view;
pub mod migration_progress;
pub mod mqtt_datagram;
pub mod network_policy;
pub mod node_backup;
pub mod node_control_backup;
pub mod notifications;
pub mod path_selection;
pub mod precode_policy;
pub mod recovery_card;
pub mod replica_snapshot;
pub mod resource_origin;
pub mod rtc_association;
pub mod rtc_ice_profile;
#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
pub mod rtc_invalidation_fixture;
pub mod rtc_transport;
pub mod rtc_wire;
pub mod service_policy;
pub mod service_protocol;
pub mod session_maintenance;
pub mod shared_member_relay;
pub mod state_observation;
pub mod terminal;
pub mod virtual_network;
pub mod web;

pub mod pending_management;
#[cfg(all(
    feature = "rtc-probe",
    any(test, feature = "miocube-test-hooks"),
    not(target_arch = "wasm32")
))]
mod rtc_actual_dequeue_fixture;
pub mod transport_flow;
pub mod transport_ids;
