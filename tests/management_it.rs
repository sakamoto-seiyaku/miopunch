//! L2 integration suite for network management, revocation, and replica sync.

mod common;

#[path = "management_it/part_a.rs"]
mod part_a;
#[path = "management_it/part_b.rs"]
mod part_b;
#[path = "management_it/part_c.rs"]
mod part_c;
#[path = "management_it/part_d.rs"]
mod part_d;
#[path = "management_it/network_policy.rs"]
mod network_policy;
