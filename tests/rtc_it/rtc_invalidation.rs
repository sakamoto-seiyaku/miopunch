//! Credential and resource revocation on authenticated loopback connections.
#[path = "../support/admitted_ip.rs"]
mod admitted_ip;
#[path = "../support/native_connections.rs"]
mod native_connections;

use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{Connection, RestrictedEndpoint, presets},
};
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
    manual_admission::ManualExchange,
    native_network::NativeNetwork,
    rtc_association::RtcDeadline,
    rtc_invalidation_fixture::ControlCheckpointStage,
    rtc_transport::{RtcTransport, TRANSPORT_ID},
};
use std::{io, net::Ipv4Addr, sync::Arc, time::Duration};

const MEMBER: &[u8] = b"miopunch/rtc-invalidation-sdk-test/1";
const CHECKPOINT_ALPN: &[u8] = b"miopunch/rtc-owned-control-gate-test/1";

async fn connect(
    a: &iroh::endpoint::RestrictedEndpoint,
    b: &iroh::endpoint::RestrictedEndpoint,
    alpn: &[u8],
) -> (Connection, Connection) {
    tokio::time::timeout(Duration::from_secs(3), async {
        let address = EndpointAddr::new(b.id()).with_ip_addr(*b.addr().ip_addrs().next().unwrap());
        let (local, remote) = tokio::join!(a.connect(address, alpn), async {
            b.accept().await.unwrap().await
        });
        (local.unwrap(), remote.unwrap())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn durable_current_credential_install_invalidates_old_member_proof_and_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let admin_path = directory.path().join("admin");
    let member_path = directory.path().join("member");
    let mut admin = NativeNetwork::create(&admin_path).await.unwrap();
    let mut member = NativeNetwork::join(&member_path, admin.manual_invitation().unwrap())
        .await
        .unwrap();
    for node in [&admin, &member] {
        node.save_resource_configuration(&crate::common::local_direct_resource_config())
            .unwrap();
    }
    let admission_endpoint = || {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .alpns(vec![ADMISSION_REQUEST_ALPN.to_vec()])
    };
    let admin_endpoint = admin
        .bind_endpoint_with(admission_endpoint())
        .await
        .unwrap();
    let member_endpoint = member
        .bind_endpoint_with(admission_endpoint())
        .await
        .unwrap();
    let (request, served) =
        native_connections::control_pair(&member_endpoint, &admin_endpoint, ADMISSION_REQUEST_ALPN)
            .await;
    let (requested, sent) = tokio::join!(
        member.request_manual_admission(&request),
        admin.serve_manual_admission(&served)
    );
    assert!(matches!(
        requested.unwrap(),
        ManualExchange::AwaitingApproval
    ));
    sent.unwrap();
    let pending = admin.manual_requests().await.unwrap().pop().unwrap();
    admin.approve_manual_admission(&pending).await.unwrap();
    let receive = async {
        let ManualExchange::Materials(material) =
            member.request_manual_admission(&request).await.unwrap()
        else {
            panic!("approved material");
        };
        member.complete_manual_admission(material).await.unwrap();
    };
    let (_, sent) = tokio::join!(receive, admin.serve_manual_admission(&served));
    sent.unwrap();
    request.close(0u32.into(), b"admission complete");
    served.close(0u32.into(), b"admission complete");
    for node in [&admin, &member] {
        node.admission_gate()
            .register_protocol(MEMBER, ProtocolScope::Member);
    }
    admin_endpoint.set_alpns(vec![MEMBER.to_vec()]);
    member_endpoint.set_alpns(vec![MEMBER.to_vec()]);
    let (old_member, old_admin) = connect(&member_endpoint, &admin_endpoint, MEMBER).await;
    let gate = admin.admission_gate();
    let old_generation = gate
        .proof_for(&old_admin)
        .unwrap()
        .scope()
        .secret_generation();
    let old_members = admin.status().members;
    let old_id = admin.status().node_id;
    assert!(gate.allows(&old_admin, ProtocolScope::Member));
    let installed = admin.invalidate_current_credential_fixture().await.unwrap();
    assert_eq!(installed, old_generation + 1);
    assert_eq!(
        admin.credential_generation_fixture().await.unwrap(),
        (installed, true)
    );
    assert_eq!(
        admin.status().members,
        old_members,
        "only the credential changes"
    );
    assert!(!gate.allows(&old_admin, ProtocolScope::Member));
    assert!(gate.proof_for(&old_admin).is_none());
    tokio::time::timeout(Duration::from_millis(300), async {
        tokio::join!(old_member.closed(), old_admin.closed());
    })
    .await
    .unwrap();
    tokio::join!(admin_endpoint.close(), member_endpoint.close());
    admin.close().await;
    member.close().await;
    let reopened = NativeNetwork::open(&admin_path).await.unwrap();
    assert_eq!(reopened.status().node_id, old_id);
    assert_eq!(reopened.status().members, old_members);
    assert_eq!(
        reopened.credential_generation_fixture().await.unwrap(),
        (installed, true),
        "real durable current generation"
    );
    reopened.close().await;
}

async fn checkpoint_endpoint(transport: &RtcTransport) -> RestrictedEndpoint {
    let mut config = crate::common::local_direct_resource_config();
    config.tcp_direct_disabled = true;
    config
        .configure(
            Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .clear_relay_transports(),
        )
        .unwrap()
        .add_custom_transport(Arc::new(transport.clone()))
        .alpns(vec![CHECKPOINT_ALPN.to_vec()])
        .restricted_application(admitted_ip::IpAdmission(vec![TRANSPORT_ID]))
        .bind()
        .await
        .unwrap()
}

#[tokio::test]
async fn actual_resource_retirement_wakes_the_owned_checkpoint_and_old_release_cannot_revive_it() {
    const ATTEMPT: &str = "owned-component-attempt";
    let transport = RtcTransport::new();
    let peer_transport = RtcTransport::new();
    let local = checkpoint_endpoint(&transport).await;
    let remote = checkpoint_endpoint(&peer_transport).await;
    let (left, right) = connect(&local, &remote, CHECKPOINT_ALPN).await;
    let lease = transport.reserve(&left, || true).unwrap();
    let peer = peer_transport.reserve(&right, || true).unwrap();
    lease.set_remote(peer.local_addr()).unwrap();
    peer.set_remote(lease.local_addr()).unwrap();
    lease.activate().unwrap();
    peer.activate().unwrap();

    // Park at the same transport checkpoint used by the RTC release finalizer,
    // with an actual original connection and lease but no external ICE peers.
    let stage = ControlCheckpointStage::BeforeRelease;
    transport.arm_control_fixture(stage).unwrap();
    let caller = transport.clone();
    let original = left.clone();
    let task = tokio::spawn(async move {
        let result = caller
            .control_fixture_checkpoint(
                stage,
                &original,
                &lease,
                RtcDeadline::from_caller(n0_future::time::Instant::now() + Duration::from_secs(2)),
                serde_json::json!({"attempt": ATTEMPT}),
                Arc::new(|| serde_json::json!({})),
            )
            .await;
        (result, lease)
    });
    let held = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            if let Some(snapshot) = transport.control_fixture_snapshot() {
                break snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual checkpoint observed");
    assert_eq!(held["held"], true);
    assert_eq!(held["originalOpen"], true);
    assert_eq!(held["stage"], "before-release");

    transport.set_resource_allowed(false);
    let (result, lease) = tokio::time::timeout(Duration::from_millis(100), task)
        .await
        .expect("resource retirement must wake the parked request before its deadline")
        .unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    let retired = lease.report();
    assert!(!retired.active && !retired.qualified);
    assert_eq!(retired.tx_bytes + retired.rx_bytes, 0);

    transport.set_resource_allowed(true);
    assert_eq!(
        transport
            .release_control_fixture(ATTEMPT)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(
        lease.activate().is_err(),
        "re-enabled resource cannot reopen the old lease"
    );
    assert_eq!(transport.active_associations(), 0);
    left.close(0u32.into(), b"fixture ended");
    right.close(0u32.into(), b"fixture ended");
    peer.close();
    transport.clear_control_fixture();
    tokio::join!(local.close(), remote.close());
}
