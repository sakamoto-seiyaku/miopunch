//! Controlled SDK startup through the actual NodeMaintenance and Router owner.

#[path = "../rtc_it/contact_startup_fixture.rs"]
mod contact_startup_fixture;

use contact_startup_fixture::{
    StartupEndpoint, member_contact_observation, member_priority_broker, startup_story,
};
use miopunch_native_probe::{
    contact_listener::ContactListenerPhase,
    mqtt_datagram::MqttFacility,
    mqtt_transport::{MqttTransport, Traffic},
    native_network::NativeNetwork,
    network_maintenance::{MaintainedNetwork, MaintenanceState},
    resources::{Resource, ResourceUse},
};
use std::{collections::BTreeSet, net::Ipv4Addr, sync::Arc};

async fn start_native(fixture: StartupEndpoint) -> MaintainedNetwork {
    let (node, contact, configure, routes) = fixture.into_parts();
    node.maintain_network_with_contact(Ipv4Addr::LOCALHOST, contact, configure, routes)
        .await
        .unwrap()
}

#[tokio::test]
async fn canonical_contact_and_routes_belong_to_real_maintained_members() {
    startup_story(false, false, start_native).await;
}

#[tokio::test]
async fn node_owned_disable_retires_ready_contact_and_preserves_same_member_session() {
    startup_story(false, true, start_native).await;
}

#[tokio::test]
async fn maintained_contact_override_preserves_disabled_and_full_facility_checks() {
    let directory = tempfile::tempdir().unwrap();
    let broker =
        member_priority_broker::Broker::new(member_contact_observation::Events::default()).await;
    for mismatch in [false, true] {
        let node = NativeNetwork::create(directory.path().join(if mismatch {
            "mapping"
        } else {
            "disabled"
        }))
        .await
        .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![Resource {
            url: format!("mqtt://{}/", broker.address),
            uses: BTreeSet::from([ResourceUse::Signaling]),
            limitation: "owned denied contact fixture".into(),
        }]);
        let traffic = Arc::new(Traffic::default());
        let contact = if mismatch {
            let saved = MqttFacility::new(
                "owned-map".into(),
                format!("mqtt://{}/", broker.address),
                "wss://127.0.0.1:443/saved".into(),
            )
            .unwrap();
            let other = MqttFacility::new(
                saved.logical_id.clone(),
                saved.native_url.clone(),
                "wss://127.0.0.1:443/other".into(),
            )
            .unwrap();
            config.mqtt_facilities = vec![saved];
            Arc::new(MqttTransport::from_facility(&other, &[], traffic.clone(), None).unwrap())
        } else {
            config.disabled_uses.insert(ResourceUse::Signaling);
            Arc::new(MqttTransport::new(broker.address, traffic.clone()))
        };
        node.save_resource_configuration(&config).unwrap();
        let result = node
            .maintain_network_with_contact(
                Ipv4Addr::LOCALHOST,
                contact,
                |builder| builder,
                |router| router,
            )
            .await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("explicit contact resource denied")
        );
        assert_eq!(traffic.snapshot()["generation"], 0);
        assert_eq!(traffic.snapshot()["driver_active"], 0);
        assert_eq!(traffic.snapshot()["queued_packets"], 0);
    }
    let retired = broker.retired().await;
    assert_eq!(retired["lateActiveSockets"], 0);
    println!(
        "MAINTAINED_CONTACT_DENIED_RECEIPT {}",
        serde_json::json!({"disabledRejected":true,"completeMappingMismatchRejected":true,"contactNeverBound":true,"mqttRetirement":retired})
    );
    broker.close().await;
}

#[tokio::test]
async fn default_wrapper_reports_absent_explicit_observer_as_unknown() {
    let directory = tempfile::tempdir().unwrap();
    let broker =
        member_priority_broker::Broker::new(member_contact_observation::Events::default()).await;
    let node = NativeNetwork::create(directory.path().join("node"))
        .await
        .unwrap();
    let mut config = node.resource_configuration().unwrap();
    config.replacement = Some(vec![Resource {
        url: format!("mqtt://{}/", broker.address),
        uses: BTreeSet::from([ResourceUse::Signaling]),
        limitation: "owned compatibility contact fixture".into(),
    }]);
    node.save_resource_configuration(&config).unwrap();
    let node = node.maintain_network(Ipv4Addr::LOCALHOST).await.unwrap();
    assert_eq!(
        node.maintenance_status().contact_listener.unwrap().phase,
        ContactListenerPhase::Ready
    );
    assert!(node.contact_listener_traffic().is_none());
    let updates = node.watch_maintenance();
    node.close().await;
    assert_eq!(updates.borrow().state, MaintenanceState::Stopped);
    let retired = broker.retired().await;
    assert_eq!(retired["lateActiveSockets"], 0);
    println!(
        "MAINTAINED_OBSERVER_UNKNOWN_RECEIPT {}",
        serde_json::json!({"defaultWrapperPreserved":true,"realListenerReady":true,"explicitObserverUnknown":true,"mqttRetirement":retired})
    );
    broker.close().await;
}
