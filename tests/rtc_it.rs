#![cfg(feature = "rtc-probe")]

//! L2 integration suite for RTC connection lifecycle and release.

mod common;

#[path = "rtc_it/part_a.rs"]
mod part_a;
#[path = "rtc_it/part_b.rs"]
mod part_b;
