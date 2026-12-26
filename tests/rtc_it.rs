#![cfg(feature = "rtc-probe")]

//! L2 integration suite for RTC connection lifecycle and release.

mod common;

#[path = "transport_it/member_signaling_fixture.rs"]
mod member_signaling_fixture;

#[path = "rtc_it/part_a.rs"]
mod part_a;
#[path = "rtc_it/part_b.rs"]
mod part_b;
#[path = "rtc_it/rtc_trickle_ipv6_mtu.rs"]
mod rtc_trickle_ipv6_mtu;
