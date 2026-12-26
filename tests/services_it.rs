//! L2 integration suite for host services, streaming, and service policy.

mod common;

#[path = "transport_it/member_signaling_fixture.rs"]
mod member_signaling_fixture;

#[path = "services_it/notifications.rs"]
mod notifications;
#[path = "services_it/part_a.rs"]
mod part_a;
#[path = "services_it/part_b.rs"]
mod part_b;
#[path = "services_it/part_c.rs"]
mod part_c;
#[path = "services_it/revocation_teardown.rs"]
mod revocation_teardown;
#[path = "services_it/virtual_network.rs"]
mod virtual_network;
#[path = "services_it/daily_subprefs_reprobe.rs"]
mod daily_subprefs_reprobe;
