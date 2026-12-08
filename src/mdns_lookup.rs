//! MioCube's shared local-network address lookup.
//!
//! ```no_run
//! use iroh::{Endpoint, endpoint::presets};
//! use miopunch_native_probe::mdns_lookup::{DiscoveryEvent, MdnsAddressLookup};
//! use n0_future::StreamExt;
//!
//! # async fn example() {
//! let endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
//! let mdns = MdnsAddressLookup::builder().build(endpoint.id()).unwrap();
//! endpoint.address_lookup().unwrap().add(mdns.clone());
//!
//! let mut events = mdns.subscribe().await;
//! while let Some(event) = events.next().await {
//!     match event {
//!         DiscoveryEvent::Discovered { endpoint_info, .. } => {
//!             println!("mDNS discovered: {endpoint_info:?}");
//!         }
//!         DiscoveryEvent::Expired { endpoint_id } => println!("mDNS expired: {endpoint_id}"),
//!         _ => {}
//!     }
//! }
//! # }
//! ```
pub use miocube_mdns::*;
