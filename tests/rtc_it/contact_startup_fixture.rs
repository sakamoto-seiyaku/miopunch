//! Maintained contact uses the same restricted Router and admitted member session.

use crate::{
    common::{local_custom_resource_config, spawn_local_relay_config},
    member_signaling_fixture::{admit_forwarder, contact, join, ForwardingMember},
};
use iroh::{EndpointAddr, EndpointId, RelayUrl};
use miopunch_native_probe::{
    admission_gate::{AdmissionGate, ProtocolScope, CONTROL_ALPN},
    connection_coordinator::{AttemptContext, SessionPurpose, MEMBER_ALPN},
    native_network::NativeNetwork,
    network_maintenance::{MaintainedNetwork, MaintenanceState},
};
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Debug)]
struct Control {
    gate: AdmissionGate,
    expected: iroh::EndpointId,
    observed: Arc<Mutex<serde_json::Value>>,
    closed: Arc<tokio::sync::Notify>,
}
impl iroh::protocol::ControlProtocolHandler for Control {
    async fn accept(
        &self,
        connection: iroh::endpoint::ControlConnection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        *self.observed.lock().unwrap() = serde_json::json!({
            "identityMatched":connection.remote_id()==self.expected,
            "bootstrapGate":self.gate.allows(&connection, ProtocolScope::Bootstrap),
            "ordinaryMemberGate":self.gate.allows(&connection, ProtocolScope::Member),
        });
        let exchange = connection.accept_control_exchange().await?;
        let format = iroh::endpoint::ControlMessageFormat::EndTerminated { maximum: 16 };
        if exchange.recv_message(format).await? != b"CONTROL" {
            return Err(std::io::Error::other("unexpected owned control request").into());
        }
        exchange.send_message(format, b"CONTROL-ACK").await?;
        drop(exchange);
        connection.closed().await;
        self.closed.notify_one();
        Ok(())
    }
}
#[derive(Debug)]
struct Echo {
    gate: AdmissionGate,
    expected: iroh::EndpointId,
    observed: Arc<Mutex<serde_json::Value>>,
}
impl iroh::protocol::ProtocolHandler for Echo {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        *self.observed.lock().unwrap() = serde_json::json!({
            "identityMatched":connection.remote_id()==self.expected,
            "memberGate":self.gate.allows(&connection, ProtocolScope::Member),
            "strictV1":connection.alpn()==MEMBER_ALPN,
        });
        while let Ok((send, recv)) = connection.accept_bi().await {
            if miopunch_native_probe::member_message::serve(send, recv)
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }
}

pub(super) struct StartupEndpoint {
    node: NativeNetwork,
    transport: Arc<miopunch_native_probe::member_transport::MemberSignalingTransport>,
    reserved: std::net::UdpSocket,
    control: Control,
    echo: Echo,
}

impl StartupEndpoint {
    pub(super) fn into_parts(
        self,
    ) -> (
        NativeNetwork,
        impl FnOnce(iroh::endpoint::Builder) -> iroh::endpoint::Builder,
        impl FnOnce(iroh::protocol::RestrictedRouterBuilder) -> iroh::protocol::RestrictedRouterBuilder,
    ) {
        let Self {
            node,
            transport,
            reserved,
            control,
            echo,
        } = self;
        let bind = reserved.local_addr().unwrap();
        let configure = move |builder: iroh::endpoint::Builder| {
            drop(reserved);
            builder
                .clear_ip_transports()
                .bind_addr(bind)
                .unwrap()
                .add_custom_transport(transport)
        };
        let routes = move |router: iroh::protocol::RestrictedRouterBuilder| {
            router
                .accept_control(CONTROL_ALPN, control)
                .accept(MEMBER_ALPN, echo)
        };
        (node, configure, routes)
    }
}

pub(super) async fn startup_story(maintain: impl AsyncFn(StartupEndpoint) -> MaintainedNetwork) {
    tokio::time::timeout(Duration::from_secs(30), run_startup_story(maintain))
        .await
        .expect("maintained contact and shutdown share the fixture deadline");
}

async fn run_startup_story(maintain: impl AsyncFn(StartupEndpoint) -> MaintainedNetwork) {
    let directory = tempfile::tempdir().unwrap();
    let receiver_path = directory.path().join("receiver");
    let caller_path = directory.path().join("caller");
    let mut receiver = NativeNetwork::create(&receiver_path).await.unwrap();
    receiver
        .save_resource_configuration(&local_custom_resource_config(vec![], true))
        .unwrap();
    let mut caller = join(&mut receiver, &caller_path).await;
    let hub = admit_forwarder(
        &mut receiver,
        &mut caller,
        &directory.path().join("forwarder"),
    )
    .await;
    let mut forwarding = ForwardingMember::new(hub).await;
    let (relay, url, mut config) = spawn_local_relay_config(true).await;
    config
        .disabled_uses
        .remove(&miopunch_native_probe::resources::ResourceUse::Signaling);
    for node in [&receiver, &caller] {
        node.save_resource_configuration(&config).unwrap();
    }
    let receiver_id = receiver.status().node_id;
    let caller_id = caller.status().node_id;
    tokio::join!(receiver.close(), caller.close());

    let receiver = NativeNetwork::open(&receiver_path).await.unwrap();
    let caller = NativeNetwork::open(&caller_path).await.unwrap();
    assert_eq!(receiver.status().node_id, receiver_id);
    assert_eq!(caller.status().node_id, caller_id);
    let receiver_gate = receiver.admission_gate();
    let caller_gate = caller.admission_gate();
    let (rt, ct) = (forwarding.carrier(&receiver), forwarding.carrier(&caller));
    let (receiver_outer, caller_outer) = tokio::join!(
        receiver.bind_endpoint(Ipv4Addr::LOCALHOST),
        caller.bind_endpoint(Ipv4Addr::LOCALHOST),
    );
    let control_facts = Arc::new(Mutex::new(serde_json::Value::Null));
    let member_facts = Arc::new(Mutex::new(serde_json::Value::Null));
    let control_closed = Arc::new(tokio::sync::Notify::new());
    let start = async |fixture: StartupEndpoint| {
        let bound = fixture.reserved.local_addr().unwrap();
        let node = maintain(fixture).await;
        assert!(node.endpoint().bound_sockets().contains(&bound));
        (node, bound)
    };
    let (receiver, receiver_bind) = start(StartupEndpoint {
        node: receiver,
        transport: rt.clone(),
        reserved: std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        control: Control {
            gate: receiver_gate.clone(),
            expected: EndpointId::from_bytes(caller_id.as_bytes()).unwrap(),
            observed: control_facts.clone(),
            closed: control_closed.clone(),
        },
        echo: Echo {
            gate: receiver_gate,
            expected: EndpointId::from_bytes(caller_id.as_bytes()).unwrap(),
            observed: member_facts.clone(),
        },
    })
    .await;
    let (caller, caller_bind) = start(StartupEndpoint {
        node: caller,
        transport: ct.clone(),
        reserved: std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        control: Control {
            gate: caller_gate.clone(),
            expected: receiver.endpoint().id(),
            observed: Arc::default(),
            closed: Arc::default(),
        },
        echo: Echo {
            gate: caller_gate.clone(),
            expected: receiver.endpoint().id(),
            observed: Arc::default(),
        },
    })
    .await;
    forwarding
        .attach_endpoint(receiver_outer.unwrap(), &rt)
        .await;
    forwarding.attach_endpoint(caller_outer.unwrap(), &ct).await;

    let control = caller
        .endpoint()
        .connect_control(contact(&rt, receiver.endpoint().id()), CONTROL_ALPN)
        .await
        .unwrap();
    assert!(caller_gate.allows(&control, ProtocolScope::Bootstrap));
    assert!(!caller_gate.allows(&control, ProtocolScope::Member));
    let exchange = control.open_control_exchange().await.unwrap();
    let format = iroh::endpoint::ControlMessageFormat::EndTerminated { maximum: 16 };
    exchange.send_message(format, b"CONTROL").await.unwrap();
    assert_eq!(exchange.recv_message(format).await.unwrap(), b"CONTROL-ACK");
    drop(exchange);
    control.close(0u32.into(), b"owned restricted control ended");
    drop(control);
    control_closed.notified().await;
    assert_eq!(
        *control_facts.lock().unwrap(),
        serde_json::json!({"identityMatched":true,"bootstrapGate":true,"ordinaryMemberGate":false})
    );

    tokio::join!(receiver.endpoint().online(), caller.endpoint().online());
    let relay_url: RelayUrl = url.parse().unwrap();
    let target = EndpointAddr::new(receiver.endpoint().id()).with_relay_url(relay_url);
    let caller_activity = caller.business_activity();
    let receiver_activity = receiver.business_activity();
    let cancel = tokio_util::sync::CancellationToken::new();
    let member = caller
        .coordinator()
        .connect(
            target.clone(),
            SessionPurpose::MemberBusiness,
            AttemptContext::new(
                n0_future::time::Instant::now() + Duration::from_secs(10),
                cancel.clone(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(member.remote_id(), receiver.endpoint().id());
    assert!(caller_gate.allows(&member, ProtocolScope::Member));
    assert!(member
        .paths()
        .iter()
        .any(|path| path.is_selected() && path.is_relay()));
    let ping = async || {
        let (mut send, mut recv) = member.open_bi().await.unwrap();
        send.write_all(b"PING").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(64).await.unwrap(), b"PONG");
    };
    ping().await;
    assert_eq!(
        *member_facts.lock().unwrap(),
        serde_json::json!({"identityMatched":true,"memberGate":true,"strictV1":true})
    );
    assert!(!cancel.is_cancelled());
    assert_eq!(
        caller.maintenance_status().state,
        MaintenanceState::BusinessPriority
    );

    let stable = member.stable_id();
    let binding = || {
        let mut bytes = [0; 32];
        member
            .export_keying_material(&mut bytes, b"miopunch/test/signaling-retirement", &[])
            .unwrap();
        bytes
    };
    let before = binding();
    forwarding.retire().await;
    assert!(rt.address().is_err() && ct.address().is_err());
    ping().await;
    assert_eq!((member.stable_id(), binding()), (stable, before));

    caller.offer_contact(target).await.unwrap();
    drop(caller_activity);
    let mut updates = caller.watch_maintenance();
    updates
        .wait_for(|status| !status.neighbors.is_empty())
        .await
        .unwrap();
    let receiver_updates = receiver.watch_maintenance();
    member.close(0u32.into(), b"owned maintained story ended");
    // Closing a QUIC connection does not drop its transport references.
    drop(member);
    drop(receiver_activity);
    tokio::join!(caller.close(), receiver.close());
    for updates in [&updates, &receiver_updates] {
        assert_eq!(updates.borrow().state, MaintenanceState::Stopped);
    }
    for bound in [receiver_bind, caller_bind] {
        assert!(std::net::UdpSocket::bind(bound).is_ok());
    }
    forwarding.close().await;
    relay.shutdown().await.unwrap();

    let receiver = NativeNetwork::open(receiver_path).await.unwrap();
    assert_eq!(receiver.status().node_id, receiver_id);
    assert_eq!(receiver.resource_configuration().unwrap(), config);
    receiver.close().await;
}
