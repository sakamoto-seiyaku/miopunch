//! Cross-platform protocol and coordination shared by the native and browser hosts.

pub use p2panda_net::codec;

pub mod business_channel;
pub mod connection_budget;
pub mod maintenance_policy;
pub mod connection_coordinator;
pub mod control_protocol;
pub mod credential_custody;
pub mod custody_protocol;
pub mod data_stream;
pub mod device_operation;
pub mod device_protocol;
pub mod file_transfer;
pub mod forwarding;
pub mod web;
pub mod terminal;
pub mod encrypted_envelope;
pub mod node_backup;
pub mod node_control_backup;
pub mod service_policy;
pub mod service_protocol;
pub mod admission_request_wire;
pub mod admission_history_wire;
pub mod device_name;
pub mod admission_rotation_wire;
pub mod admission_proof;
pub mod client_invitation;
pub mod clipboard;
pub mod connection_recovery_core;
pub mod invitation_pairing;
pub mod management_auth;
pub mod management_recovery_wire;
pub mod migration_progress;
pub mod member_data_wire;
pub mod endpoint_crypto;
pub mod shared_member_relay;
pub mod member_path_protocol;
pub mod path_selection;
pub mod recovery_card;
pub mod session_maintenance;
pub mod management_record;
pub mod replica_snapshot;
pub mod admission_request_id;
pub mod admission_progress;
pub mod management_action;
pub mod state_observation;
pub mod precode_policy;
pub mod rtc_association;
pub mod rtc_ice_profile;
#[cfg(all(feature = "rtc-probe", any(test, feature = "miopunch-test-hooks")))]
pub mod rtc_invalidation_fixture;
pub mod rtc_transport;
pub mod rtc_wire;
pub mod applied_history;
pub mod member_service;
pub mod channel_stream;
pub mod member_message;

pub mod pending_management;
#[cfg(all(
    feature = "rtc-probe",
    any(test, feature = "miopunch-test-hooks"),
    not(target_arch = "wasm32")
))]
mod rtc_actual_dequeue_fixture;
pub mod transport_ids;
