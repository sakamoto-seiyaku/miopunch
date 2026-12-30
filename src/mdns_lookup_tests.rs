// Copyright 2025 N0, INC.
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from n0-computer/iroh-address-lookups, mDNS address lookup v0.5.0.
// See LICENSES/MIT.txt and LICENSES/Apache-2.0.txt.

use iroh::address_lookup::UserData;
use iroh_base::{SecretKey, TransportAddr};
use n0_error::{AnyError as Error, Result, StdResultExt, bail_any};
use n0_future::StreamExt;
use n0_tracing_test::traced_test;
use rand::{CryptoRng, RngExt, SeedableRng};

use std::{collections::BTreeSet, time::Duration};

use iroh::address_lookup::{AddressLookup, EndpointData};
use iroh_base::PublicKey;

use crate::mdns_lookup::{DiscoveryEvent, MdnsAddressLookup};

#[tokio::test]
#[traced_test]
async fn mdns_publish_resolve() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(0u64);

    // Create Address LookupA with advertise=false (only listens)
    let (_, address_lookup_a) = make_address_lookup(&mut rng, "test-resolve", false)?;
    // Create Address LookupB with advertise=true (will broadcast)
    let (endpoint_id_b, address_lookup_b) = make_address_lookup(&mut rng, "test-resolve", true)?;

    // make addr info for discoverer b
    let user_data: UserData = "foobar".parse()?;
    let endpoint_data =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())])
            .with_user_data(user_data.clone());

    // resolve twice to ensure we can create separate streams for the same endpoint_id
    let mut s1 = address_lookup_a
        .subscribe()
        .await
        .filter(|event| match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                endpoint_info.endpoint_id == endpoint_id_b
            }
            _ => false,
        });
    let mut s2 = address_lookup_a
        .subscribe()
        .await
        .filter(|event| match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                endpoint_info.endpoint_id == endpoint_id_b
            }
            _ => false,
        });

    tracing::debug!(?endpoint_id_b, "Discovering endpoint id b");
    // publish address_lookup_b's address
    address_lookup_b.publish(&endpoint_data);
    let DiscoveryEvent::Discovered {
        endpoint_info: s1_endpoint_info,
        ..
    } = tokio::time::timeout(Duration::from_secs(5), s1.next())
        .await
        .std_context("timeout")?
        .unwrap()
    else {
        panic!("Received unexpected discovery event");
    };
    let DiscoveryEvent::Discovered {
        endpoint_info: s2_endpoint_info,
        ..
    } = tokio::time::timeout(Duration::from_secs(5), s2.next())
        .await
        .std_context("timeout")?
        .unwrap()
    else {
        panic!("Received unexpected discovery event");
    };
    assert_eq!(s1_endpoint_info.data, endpoint_data);
    assert_eq!(s2_endpoint_info.data, endpoint_data);

    Ok(())
}

#[tokio::test]
#[traced_test]
async fn mdns_publish_expire() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(1);
    let (_, address_lookup_a) = make_address_lookup_with_steady_max(
        &mut rng,
        "test-expire",
        false,
        Some(Duration::from_millis(1400)),
    )?;
    let (endpoint_id_b, address_lookup_b) = make_address_lookup_with_steady_max(
        &mut rng,
        "test-expire",
        true,
        Some(Duration::from_millis(1400)),
    )?;

    // publish address_lookup_b's address
    let endpoint_data =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())])
            .with_user_data("".parse()?);
    address_lookup_b.publish(&endpoint_data);

    let mut s1 = address_lookup_a.subscribe().await;
    tracing::debug!(?endpoint_id_b, "Discovering endpoint id b");

    // Wait for the specific endpoint to be discovered
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), s1.next())
            .await
            .std_context("timeout")?
            .expect("Stream should not be closed");

        match event {
            DiscoveryEvent::Discovered { endpoint_info, .. }
                if endpoint_info.endpoint_id == endpoint_id_b =>
            {
                break;
            }
            _ => continue, // Ignore other discovery events
        }
    }

    // Shutdown endpoint B
    drop(address_lookup_b);
    tokio::time::sleep(Duration::from_secs(5)).await;

    // Wait for the expiration event for the specific endpoint
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), s1.next())
            .await
            .std_context("timeout waiting for expiration event")?
            .expect("Stream should not be closed");

        match event {
            DiscoveryEvent::Expired {
                endpoint_id: expired_endpoint_id,
            } if expired_endpoint_id == endpoint_id_b => {
                break;
            }
            _ => continue, // Ignore other events
        }
    }

    Ok(())
}

#[tokio::test]
#[traced_test]
async fn mdns_subscribe() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(2);

    let num_endpoints = 5;
    let mut endpoint_ids = BTreeSet::new();
    let mut address_lookup_list = vec![];

    let (_, address_lookup) = make_address_lookup(&mut rng, "test-subscribe", false)?;
    let mut events = address_lookup.subscribe().await;
    let endpoint_data =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())]);

    for i in 0..num_endpoints {
        let (endpoint_id, address_lookup) = make_address_lookup(&mut rng, "test-subscribe", true)?;
        let user_data: UserData = format!("endpoint{i}").parse()?;
        let endpoint_data = endpoint_data.clone().with_user_data(user_data.clone());
        endpoint_ids.insert((endpoint_id, Some(user_data)));
        address_lookup.publish(&endpoint_data);
        address_lookup_list.push(address_lookup);
    }

    let test = async move {
        let mut got_ids = BTreeSet::new();
        while got_ids.len() != num_endpoints {
            if let Some(DiscoveryEvent::Discovered { endpoint_info, .. }) = events.next().await {
                let data = endpoint_info.data.user_data().cloned();
                if endpoint_ids.contains(&(endpoint_info.endpoint_id, data.clone())) {
                    got_ids.insert((endpoint_info.endpoint_id, data));
                }
            } else {
                bail_any!(
                    "no more events, only got {} ids, expected {num_endpoints}\n",
                    got_ids.len()
                );
            }
        }
        assert_eq!(got_ids, endpoint_ids);
        Ok::<_, Error>(())
    };
    tokio::time::timeout(Duration::from_secs(5), test)
        .await
        .std_context("timeout")?
}

#[tokio::test]
#[traced_test]
async fn non_advertising_endpoint_not_discovered() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(3);

    let (_, address_lookup_a) = make_address_lookup(&mut rng, "test-passive", false)?;
    let (endpoint_id_b, address_lookup_b) = make_address_lookup(&mut rng, "test-passive", false)?;

    let (endpoint_id_c, address_lookup_c) = make_address_lookup(&mut rng, "test-passive", true)?;
    let endpoint_data_c =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:22222".parse().unwrap())]);
    address_lookup_c.publish(&endpoint_data_c);

    let endpoint_data_b =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())]);
    address_lookup_b.publish(&endpoint_data_b);

    let mut stream_c = address_lookup_a.resolve(endpoint_id_c).unwrap();
    let result_c = tokio::time::timeout(Duration::from_secs(2), stream_c.next()).await;
    assert!(
        result_c.is_ok(),
        "Advertising endpoint should be discoverable"
    );

    let mut stream_b = address_lookup_a.resolve(endpoint_id_b).unwrap();
    let result_b = tokio::time::timeout(Duration::from_secs(2), stream_b.next()).await;
    assert!(
        result_b.is_err(),
        "Expected timeout since endpoint b isn't advertising"
    );

    Ok(())
}

#[tokio::test]
#[traced_test]
async fn test_service_names() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(4);

    // Create an Address Lookupusing the default
    // service name
    let id_a = SecretKey::from_bytes(&rng.random()).public();
    let address_lookup_a = MdnsAddressLookup::builder().build(id_a)?;

    // Create a Address Lookupusing a custom
    // service name
    let id_b = SecretKey::from_bytes(&rng.random()).public();
    let address_lookup_b = MdnsAddressLookup::builder()
        .service_name("different.name")
        .build(id_b)?;

    // Create an Address Lookupusing the same
    // custom service name
    let id_c = SecretKey::from_bytes(&rng.random()).public();
    let address_lookup_c = MdnsAddressLookup::builder()
        .service_name("different.name")
        .build(id_c)?;

    let endpoint_data_a =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())]);
    address_lookup_a.publish(&endpoint_data_a);

    let endpoint_data_b =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:22222".parse().unwrap())]);
    address_lookup_b.publish(&endpoint_data_b);

    let endpoint_data_c =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:33333".parse().unwrap())]);
    address_lookup_c.publish(&endpoint_data_c);

    let mut stream_a = address_lookup_a.resolve(id_b).unwrap();
    let result_a = tokio::time::timeout(Duration::from_secs(2), stream_a.next()).await;
    assert!(
        result_a.is_err(),
        "Endpoint on a different service should NOT be discoverable"
    );

    let mut stream_b = address_lookup_b.resolve(id_c).unwrap();
    let result_b = tokio::time::timeout(Duration::from_secs(2), stream_b.next()).await;
    assert!(
        result_b.is_ok(),
        "Endpoint on the same service should be discoverable"
    );

    let mut stream_b = address_lookup_b.resolve(id_a).unwrap();
    let result_b = tokio::time::timeout(Duration::from_secs(2), stream_b.next()).await;
    assert!(
        result_b.is_err(),
        "Endpoint on a different service should NOT be discoverable"
    );

    Ok(())
}

#[tokio::test]
#[traced_test]
async fn mdns_publish_relay_url() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(5);

    // Create an mdns address lookup A that only listens
    let (_, mdns_a) = make_address_lookup(&mut rng, "test-relay", false)?;

    // Create an mdns address lookup B that includes a relay url for publishing
    let (endpoint_id_b, mdns_b) = make_address_lookup(&mut rng, "test-relay", true)?;
    let relay_url: iroh_base::RelayUrl = "https://relay.example.com".parse().unwrap();
    let endpoint_data = EndpointData::from_iter([
        TransportAddr::Ip("0.0.0.0:11111".parse().unwrap()),
        TransportAddr::Relay(relay_url.clone()),
    ]);

    // Subscribe to discovery events filtered for endpoint B
    let mut events = mdns_a.subscribe().await.filter(|event| match event {
        DiscoveryEvent::Discovered { endpoint_info, .. } => {
            endpoint_info.endpoint_id == endpoint_id_b
        }
        _ => false,
    });

    // Publish mdns_b's address with relay URL
    mdns_b.publish(&endpoint_data);

    // Wait for discovery
    let DiscoveryEvent::Discovered { endpoint_info, .. } =
        tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .std_context("timeout")?
            .unwrap()
    else {
        panic!("Received unexpected discovery event");
    };

    // Verify the relay URL was received
    let discovered_relay_urls: Vec<_> = endpoint_info.data.relay_urls().collect();
    assert_eq!(discovered_relay_urls.len(), 1);
    assert_eq!(discovered_relay_urls[0], &relay_url);

    Ok(())
}

#[tokio::test]
#[traced_test]
async fn mdns_duplicate_publish_and_cached_resolve_stay_quiet() -> Result {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(6);

    let (_, mdns_a) = make_address_lookup_with_steady_max(
        &mut rng,
        "test-steady-diff",
        false,
        Some(Duration::from_secs(30)),
    )?;
    let (endpoint_id_b, mdns_b) = make_address_lookup_with_steady_max(
        &mut rng,
        "test-steady-diff",
        true,
        Some(Duration::from_secs(30)),
    )?;

    let endpoint_data =
        EndpointData::from_iter([TransportAddr::Ip("0.0.0.0:11111".parse().unwrap())])
            .with_user_data("steady".parse()?);

    let mut events = mdns_a.subscribe().await.filter(|event| match event {
        DiscoveryEvent::Discovered { endpoint_info, .. } => {
            endpoint_info.endpoint_id == endpoint_id_b
        }
        _ => false,
    });

    mdns_b.publish(&endpoint_data);
    let DiscoveryEvent::Discovered { endpoint_info, .. } =
        tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .std_context("timeout")?
            .unwrap()
    else {
        panic!("Received unexpected discovery event");
    };
    assert_eq!(endpoint_info.data, endpoint_data);

    // Repeating an identical publish must be coalesced by the diff cache without
    // emitting spurious re-discovery events, while cached resolve still returns
    // the snapshot immediately.
    mdns_b.publish(&endpoint_data);
    mdns_b.publish(&endpoint_data);
    let mut resolved = mdns_a.resolve(endpoint_id_b).unwrap();
    let item = tokio::time::timeout(Duration::from_secs(2), resolved.next())
        .await
        .std_context("timeout resolving cached peer")?
        .unwrap()?;
    assert_eq!(item.endpoint_info().data, endpoint_data);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), events.next())
            .await
            .is_err(),
        "identical republishes must not emit duplicate Discovered events"
    );

    Ok(())
}

fn make_address_lookup<R: CryptoRng + ?Sized>(
    rng: &mut R,
    service_name: &str,
    advertise: bool,
) -> Result<(PublicKey, MdnsAddressLookup)> {
    make_address_lookup_with_steady_max(rng, service_name, advertise, None)
}

fn make_address_lookup_with_steady_max<R: CryptoRng + ?Sized>(
    rng: &mut R,
    service_name: &str,
    advertise: bool,
    steady_max_interval: Option<Duration>,
) -> Result<(PublicKey, MdnsAddressLookup)> {
    let endpoint_id = SecretKey::from_bytes(&rng.random()).public();
    let mut builder = MdnsAddressLookup::builder()
        .service_name(service_name)
        .advertise(advertise);
    if let Some(steady_max_interval) = steady_max_interval {
        builder = builder.steady_max_interval(steady_max_interval);
    }
    Ok((
        endpoint_id,
        // Isolate concurrent tests on the wire, not just by endpoint ID.
        builder.build(endpoint_id)?,
    ))
}
