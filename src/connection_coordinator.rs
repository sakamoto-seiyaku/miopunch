pub(crate) use miocube_core::connection_coordinator::*;
pub use miocube_core::connection_coordinator::{
    ACTIVE_IMPROVEMENT_ALPN, ADMISSION_REQUEST_ALPN, AttemptContext, ConnectError,
    ConnectionCoordinator, CoordinatedAccepting, CoordinatedIncoming, MEMBER_ALPN,
    PRECODE_REQUEST_ALPN, REPLICA_ALPN, SessionPurpose, connection_diagnostic,
};

#[cfg(not(target_arch = "wasm32"))]
#[path = "connection_coordinator_native.rs"]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{
    AdmissionBeforeConnect, CoordinatorHook, MigrationWireContext, NativeAdmission, NativeControlAdapter,
};

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "connection_coordinator_active_tests.rs"]
mod active_commit_tests;
