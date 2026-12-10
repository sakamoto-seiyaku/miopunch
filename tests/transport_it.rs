//! L2 integration suite for transport and path selection.

mod common;

#[path = "transport_it/member_signaling_fixture.rs"]
mod member_signaling_fixture;

#[path = "transport_it/part_a.rs"]
mod part_a;
#[path = "transport_it/part_b.rs"]
mod part_b;
#[path = "transport_it/part_c.rs"]
mod part_c;
#[path = "transport_it/part_d.rs"]
mod part_d;
#[path = "support/retained_pending.rs"]
mod retained_pending;
