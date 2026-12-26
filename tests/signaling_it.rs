//! L2 integration suite for signaling, contact discovery, and rendezvous.

mod common;

#[path = "signaling_it/part_a.rs"]
mod part_a;
#[path = "signaling_it/part_b.rs"]
mod part_b;
#[path = "signaling_it/part_c.rs"]
mod part_c;
#[path = "signaling_it/relay_signaling_only.rs"]
mod relay_signaling_only;
#[path = "signaling_it/ordered_backup_signaling.rs"]
mod ordered_backup_signaling;
