//! The optional RTC carrier composes with the same maintained contact and router.

#[path = "contact_startup_fixture.rs"]
mod contact_startup_fixture;

use contact_startup_fixture::startup_story;
use miopunch_native_probe::rtc_transport::RtcTransport;
use std::net::Ipv4Addr;

#[tokio::test]
async fn optional_rtc_composes_with_same_maintained_contact_and_router() {
    startup_story(true, false, async |fixture| {
        let (node, contact, configure, routes) = fixture.into_parts();
        node.maintain_network_with_rtc_and_contact(
            Ipv4Addr::LOCALHOST,
            RtcTransport::new(),
            contact,
            configure,
            routes,
        )
        .await
        .unwrap()
    })
    .await;
}
