//! Platform-independent L3 unicast and signed virtual network policy.
//!
//! Hosts authenticate an active member before accepting VN frames, parse and
//! authorize only reassembled packets, and own TUN, transport and route changes.

pub mod acl_conntrack;
pub mod fragment;
pub mod ip_pool;
pub mod packet;
pub mod route_table;
