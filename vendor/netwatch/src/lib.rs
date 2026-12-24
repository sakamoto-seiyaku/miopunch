//! Networking related utilities

mod address_scope;
pub mod interfaces;
pub mod ip;
mod ip_family;
pub mod netmon;
#[cfg(not(wasm_browser))]
mod udp;

pub use self::interfaces::AddressScope;
pub use self::ip_family::IpFamily;
#[cfg(not(wasm_browser))]
pub use self::udp::{
    BindOptions, POOL_SOCKET_BUFFER_SIZE, SocketRef, UdpEgressRoute, UdpSender, UdpSocket,
    egress_udp_payload_cap, egress_udp_payload_cap_for_interface, resolve_udp_egress,
};
