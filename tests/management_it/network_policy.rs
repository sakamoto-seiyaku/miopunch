//! Integration tests for encrypted Genesis NetworkAccessPolicy register,
//! baggage-free invitation bootstrap, bounded Policy Rescue, and concurrent
//! custom node probing.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::Arc,
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{PortmapperConfig, presets},
};
use miocube_core::{
    admission_proof::AdmissionSecret,
    client_invitation::{BootstrapContact, BootstrapSignaling, ClientInvitation},
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
    network_policy::{
        NetworkPolicyError, NetworkPolicyRegister, SignedNetworkPolicy, project_snapshot_dto,
    },
    service_policy::{GuestInvitation, Service, ServiceAction, ServiceLedger},
};
use miocube_native::{
    node_probe::{NodeProbeOptions, probe_custom_node, probe_custom_node_with_options},
    policy_rescue::{
        MAX_RESCUE_FRAME_BYTES, POLICY_RESCUE_ALPN, PolicyRescueError, RescueRequest,
        RescueResponse, decode_rescue_frame, dial_and_request_policy_rescue, encode_rescue_frame,
        filter_dial_addr_for_rescue, relay_allowed_for_rescue, serve_policy_rescue,
    },
};
use miocube_types::{
    DigestId, NetworkId, VerifyingKeyId,
    host_ipc::LocalApiSecret,
    network_policy::{
        CustomNodeCapability, CustomNodeProbeResult, CustomNodeSpec, DataRelayRule,
        NetworkAccessPolicy, OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL,
        OFFICIAL_MQTT_SIGNALING_URL, RelayAuthProbeOutcome, SignalingRule, SignalingTransportKind,
    },
};
use p2panda_auth::{
    Access as GroupAccess, GroupsExtensionArgs,
    group::{GroupAction, GroupMember},
};
use p2panda_core::{Hash, Header, SigningKey};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
};

fn build_test_policy(token: &str) -> NetworkAccessPolicy {
    let mut policy = NetworkAccessPolicy::default_official();
    policy.updated_at_ms = 1_740_000_000_000;
    policy.custom_nodes.push(CustomNodeSpec {
        id: "corp-relay-1".into(),
        url: "https://relay.corp.internal".into(),
        label: Some("Corp Relay".into()),
        auth_token: Some(LocalApiSecret::from(token)),
        capabilities: BTreeSet::from([
            CustomNodeCapability::DataRelay,
            CustomNodeCapability::Signaling,
        ]),
    });
    policy.data_relays.insert(
        0,
        DataRelayRule::ExternalRelay {
            url: "https://relay.corp.internal".into(),
            enabled: true,
        },
    );
    policy.signaling.insert(
        0,
        SignalingRule {
            kind: SignalingTransportKind::IrohRelay,
            url: Some("https://relay.corp.internal".into()),
            enabled: true,
        },
    );
    policy
}

fn new_network_keys() -> (SigningKey, NetworkId, AdmissionSecret) {
    let genesis_key = SigningKey::generate();
    let root = VerifyingKeyId::from_bytes(*genesis_key.verifying_key().as_bytes());
    let genesis = DigestId::from_bytes([0x77; 32]);
    let network_id = NetworkId { root, genesis };
    let secret = AdmissionSecret::from_saved([0x33; 32]);
    (genesis_key, network_id, secret)
}

#[test]
fn genesis_policy_encrypt_sign_decrypt_replay_rotation_and_dto_redaction() {
    let (genesis_key, network_id, secret) = new_network_keys();
    let rogue_key = SigningKey::generate();
    let wrong_secret = AdmissionSecret::from_saved([0x99; 32]);
    let rotated_secret = AdmissionSecret::from_saved([0x55; 32]);

    let policy = build_test_policy("very-secret-relay-token-xyz");

    // Non-genesis cannot seal.
    assert_eq!(
        SignedNetworkPolicy::seal(network_id, &rogue_key, 1, 1, &secret, &policy),
        Err(NetworkPolicyError::NonGenesisSigner)
    );

    // Genesis seal hides plaintext token in wire format.
    let signed_rev1 = SignedNetworkPolicy::seal(network_id, &genesis_key, 1, 1, &secret, &policy)
        .expect("seal rev1");
    let wire_json = serde_json::to_string(&signed_rev1).unwrap();
    assert!(!wire_json.contains("very-secret-relay-token-xyz"));

    // Wrong AdmissionSecret fails decryption.
    assert_eq!(
        signed_rev1.verify_and_decrypt(network_id, network_id.root, 1, &wrong_secret),
        Err(NetworkPolicyError::DecryptionFailed)
    );

    // Tampered ciphertext fails signature check before decryption.
    let mut tampered = signed_rev1.clone();
    tampered.ciphertext[0] ^= 0xFF;
    assert_eq!(
        tampered.verify_and_decrypt(network_id, network_id.root, 1, &secret),
        Err(NetworkPolicyError::InvalidSignature)
    );

    // Register enforces strict monotonic revision.
    let mut register = NetworkPolicyRegister::new(
        network_id,
        network_id.root,
        NetworkAccessPolicy::default_official(),
    )
    .expect("init register");
    assert_eq!(register.apply_if_newer(signed_rev1.clone(), 1, &secret), Ok(true));
    assert_eq!(register.current_revision(), 1);
    assert_eq!(
        register.apply_if_newer(signed_rev1.clone(), 1, &secret),
        Err(NetworkPolicyError::StaleRevision {
            current: 1,
            incoming: 1,
        })
    );

    // Reseal for AdmissionSecret rotation increments revision and re-encrypts.
    assert_eq!(
        signed_rev1.reseal_for_secret_rotation(&rogue_key, &secret, 2, &rotated_secret),
        Err(NetworkPolicyError::NonGenesisSigner)
    );
    let signed_rev2 = signed_rev1
        .reseal_for_secret_rotation(&genesis_key, &secret, 2, &rotated_secret)
        .expect("reseal rev2");
    assert_eq!(signed_rev2.revision, 2);
    assert_eq!(signed_rev2.secret_generation, 2);
    assert_eq!(
        register.apply_if_newer(signed_rev2, 2, &rotated_secret),
        Ok(true)
    );
    assert_eq!(register.current_revision(), 2);

    // Snapshot DTO masks auth_token into has_auth_token: true.
    let mut probes = BTreeMap::new();
    probes.insert(
        "corp-relay-1".into(),
        CustomNodeProbeResult {
            canonical_url: "https://relay.corp.internal".into(),
            token_supplied: true,
            detected_capabilities: BTreeSet::from([CustomNodeCapability::Observation]),
            relay_auth: Some(RelayAuthProbeOutcome::Authenticated),
            rtt_ms: Some(15),
            observed_addr: Some("198.51.100.12:44321".into()),
            detail: None,
        },
    );
    let dto = project_snapshot_dto(register.policy(), 2, false, Some(&probes));
    assert_eq!(dto.custom_nodes.len(), 1);
    assert!(dto.custom_nodes[0].has_auth_token);
    assert!(
        dto.custom_nodes[0]
            .capabilities
            .contains(&CustomNodeCapability::Observation)
    );
    let dto_json = serde_json::to_string(&dto).unwrap();
    assert!(!dto_json.contains("very-secret-relay-token-xyz"));
}

#[test]
fn invitation_and_guest_roundtrip_carry_relay_tokens_and_signaling() {
    let mut policy = build_test_policy("invite-relay-secret-77");
    policy.signaling.push(SignalingRule {
        kind: SignalingTransportKind::IrohRelay,
        url: Some("https://signal-only.corp.internal".into()),
        enabled: true,
    });

    let bootstrap = BootstrapContact::from_policy(&policy);
    assert!(bootstrap.validate().is_ok());
    assert!(bootstrap.relays.iter().any(|r| {
        r.url == "https://relay.corp.internal"
            && r.auth_token.as_deref() == Some("invite-relay-secret-77")
            && r.data_relay
    }));
    assert!(bootstrap.relays.iter().any(|r| {
        r.url == "https://signal-only.corp.internal" && r.auth_token.is_none() && !r.data_relay
    }));
    assert!(bootstrap.signaling.iter().any(|s| matches!(
        s,
        BootstrapSignaling::Mqtt { url } if url == OFFICIAL_MQTT_SIGNALING_URL
    )));
    assert!(bootstrap.signaling.iter().any(|s| matches!(
        s,
        BootstrapSignaling::Irc { url } if url == OFFICIAL_IRC_SIGNALING_URL
    )));

    // Cold-start policy preserves relay auth token and validates cleanly.
    let initial = bootstrap.to_initial_policy();
    assert_eq!(initial.validate(), Ok(()));
    assert_eq!(
        initial
            .relay_auth_token("https://relay.corp.internal/")
            .map(|s| s.as_str()),
        Some("invite-relay-secret-77")
    );

    // ClientInvitation link roundtrip preserves full bootstrap.
    let contact = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let mut material = [0u8; 96];
    material[..32].copy_from_slice(contact.as_bytes());
    material[64..].copy_from_slice(contact.as_bytes());
    let invite = ClientInvitation::new(
        material,
        EndpointAddr::new(contact),
        None,
        bootstrap.clone(),
    )
    .expect("create client invitation");
    let link = invite.text().expect("encode client invitation");
    let decoded_invite = ClientInvitation::decode(link.as_bytes()).expect("decode invitation");
    assert_eq!(decoded_invite.bootstrap(), &bootstrap);

    // GuestInvitation link roundtrip preserves full bootstrap as well.
    let root_key = SigningKey::generate();
    let member_key = SigningKey::generate();
    let genesis_bytes = Header::<ManagementExtension>::builder()
        .build(
            &root_key,
            ManagementExtension {
                version: 1,
                log_id: [0x21; 16],
                group: GroupsExtensionArgs {
                    group_id: root_key.verifying_key(),
                    action: GroupAction::Create {
                        initial_members: vec![
                            (
                                GroupMember::Individual(root_key.verifying_key()),
                                GroupAccess::manage(),
                            ),
                            (
                                GroupMember::Individual(member_key.verifying_key()),
                                GroupAccess::manage(),
                            ),
                        ],
                    },
                    dependencies: vec![],
                },
            },
        )
        .encode();
    let anchor = NetworkAnchor {
        root: root_key.verifying_key(),
        genesis: Hash::digest(&genesis_bytes),
    };
    let mut auth = ManagementAuth::new(anchor);
    auth.accept(&genesis_bytes).expect("accept genesis");
    let ledger = ServiceLedger::default();
    let token = [0x44; 32];
    let record = ledger
        .author(
            anchor,
            &auth,
            &member_key,
            ServiceAction::InviteGuest {
                provider: member_key.verifying_key(),
                service: Service::Files,
                token_hash: Hash::digest(token.as_slice()),
                created: 100,
                expires: 500,
            },
        )
        .expect("author guest invite");
    let issuer_id =
        iroh::EndpointId::from_bytes(member_key.verifying_key().as_bytes()).expect("endpoint id");
    let issuer_addr = EndpointAddr::new(issuer_id);
    let guest_invite = GuestInvitation {
        anchor,
        issuer: issuer_addr.clone(),
        provider: issuer_addr,
        bootstrap: bootstrap.clone(),
        record,
        token,
    };
    let guest_link = guest_invite.text().expect("encode guest invite");
    let decoded_guest = GuestInvitation::decode(guest_link.as_bytes()).expect("decode guest");
    assert_eq!(decoded_guest.bootstrap, bootstrap);
    assert_eq!(
        decoded_guest.ordinary_contact().unwrap().bootstrap(),
        &bootstrap
    );
}

#[tokio::test]
async fn policy_rescue_frame_bounds_relay_policy_and_quic_exchange() {
    // 1. Frames > 4KiB are strictly rejected.
    let huge = vec![b'a'; MAX_RESCUE_FRAME_BYTES + 1];
    assert!(matches!(
        decode_rescue_frame::<RescueRequest>(&huge),
        Err(PolicyRescueError::FrameTooLarge { .. })
    ));
    let (genesis_key, network_id, secret) = new_network_keys();
    let oversized_signed = SignedNetworkPolicy {
        network_id,
        genesis_signer: network_id.root,
        revision: 9,
        secret_generation: 1,
        nonce: [1; 24],
        ciphertext: vec![0x55; MAX_RESCUE_FRAME_BYTES],
        signature: vec![0x66; 64],
    };
    assert!(matches!(
        encode_rescue_frame(&RescueResponse {
            signed_policy: Some(oversized_signed),
        }),
        Err(PolicyRescueError::FrameTooLarge { .. })
    ));

    // 2. Relay signaling policy guard refuses relay with disabled Signaling role.
    let mut local_policy = NetworkAccessPolicy::default_official();
    for rule in &mut local_policy.data_relays {
        if let DataRelayRule::ExternalRelay { enabled, .. } = rule {
            *enabled = false;
        }
    }
    assert!(relay_allowed_for_rescue(
        &local_policy,
        OFFICIAL_IROH_RELAY_URL
    ));
    for rule in &mut local_policy.signaling {
        if rule.kind == SignalingTransportKind::IrohRelay {
            rule.enabled = false;
        }
    }
    assert!(!relay_allowed_for_rescue(
        &local_policy,
        OFFICIAL_IROH_RELAY_URL
    ));
    let fake_peer = EndpointAddr::new(iroh::SecretKey::from_bytes(&[5; 32]).public())
        .with_relay_url(OFFICIAL_IROH_RELAY_URL.parse().unwrap());
    assert!(matches!(
        filter_dial_addr_for_rescue(&fake_peer, &local_policy),
        Err(PolicyRescueError::RelaySignalingDisabled(_))
    ));

    // 3. Full QUIC rescue exchange over loopback iroh endpoints.
    let server_ep = Endpoint::builder(presets::Minimal)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .clear_relay_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![POLICY_RESCUE_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let client_ep = Endpoint::builder(presets::Minimal)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .clear_relay_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();

    let server_policy = build_test_policy("rescued-relay-token");
    let signed_rev5 =
        SignedNetworkPolicy::seal(network_id, &genesis_key, 5, 1, &secret, &server_policy)
            .expect("seal rev5");
    let server_addr = iroh::EndpointAddr::from_parts(
        server_ep.id(),
        server_ep
            .bound_sockets()
            .into_iter()
            .map(iroh::TransportAddr::Ip),
    );
    let allow_policy = NetworkAccessPolicy::default_official();

    // Serve three sequential rescue exchanges: (a) rev 2 -> gets rev 5, (b) rev 2 with wrong secret -> fails, (c) rev 5 -> None.
    let server_ep_clone = server_ep.clone();
    let server_signed = signed_rev5.clone();
    let server_allow = allow_policy.clone();
    let server_task = tokio::spawn(async move {
        for _ in 0..3 {
            let incoming = server_ep_clone.accept().await.expect("incoming conn");
            let conn = incoming.await.expect("handshake");
            serve_policy_rescue(&conn, &server_allow, Some(&server_signed))
                .await
                .expect("serve_policy_rescue");
        }
    });

    let rescued = dial_and_request_policy_rescue(
        &client_ep,
        server_addr.clone(),
        &allow_policy,
        2,
        network_id,
        network_id.root,
        1,
        &secret,
    )
    .await
    .expect("rescue succeeds")
    .expect("received newer policy");
    assert_eq!(rescued.0.revision, 5);
    assert_eq!(
        rescued
            .1
            .relay_auth_token("https://relay.corp.internal")
            .map(|s| s.as_str()),
        Some("rescued-relay-token")
    );

    let wrong_secret = AdmissionSecret::from_saved([0xEE; 32]);
    let wrong_err = dial_and_request_policy_rescue(
        &client_ep,
        server_addr.clone(),
        &allow_policy,
        2,
        network_id,
        network_id.root,
        1,
        &wrong_secret,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        wrong_err,
        PolicyRescueError::Policy(NetworkPolicyError::DecryptionFailed)
    ));

    let up_to_date = dial_and_request_policy_rescue(
        &client_ep,
        server_addr,
        &allow_policy,
        5,
        network_id,
        network_id.root,
        1,
        &secret,
    )
    .await
    .expect("up to date check");
    assert!(up_to_date.is_none());

    server_task.await.unwrap();
    client_ep.close().await;
    server_ep.close().await;
}

#[derive(Debug)]
struct StaticBearerAccess(String);

impl iroh_relay::server::AccessControl for StaticBearerAccess {
    async fn on_connect(
        &self,
        request: &iroh_relay::server::ClientRequest,
    ) -> iroh_relay::server::Access {
        if request.auth_token().as_deref() == Some(self.0.as_str()) {
            iroh_relay::server::Access::Allow
        } else {
            iroh_relay::server::Access::Deny {
                reason: Some("invalid bearer token".into()),
            }
        }
    }
}

#[tokio::test]
async fn node_probe_iroh_relay_distinguishes_authenticated_and_denied() {
    let mut relay_cfg = iroh_relay::server::RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
    relay_cfg.access = Arc::new(StaticBearerAccess("probe-good-token".into()));
    let mut server_cfg = iroh_relay::server::ServerConfig::default();
    server_cfg.relay = Some(relay_cfg);
    let server = iroh_relay::server::Server::spawn(server_cfg)
        .await
        .expect("spawn local iroh-relay");

    let base_url = format!("http://{}", server.http_addr().expect("http addr"));
    // Use an unused local QAD port override so the probe never hits external port 7842.
    let opts = NodeProbeOptions {
        roots: None,
        qad_port_override: Some(1),
    };

    // Valid token (via inline ?token=...) is accepted and reports DataRelay + Signaling.
    let ok = probe_custom_node_with_options(
        &format!("{base_url}/?token=probe-good-token"),
        None,
        Duration::from_secs(4),
        &opts,
    )
    .await
    .expect("probe with good token");
    assert_eq!(ok.canonical_url, base_url);
    assert!(ok.token_supplied);
    assert_eq!(ok.relay_auth, Some(RelayAuthProbeOutcome::Authenticated));
    assert!(
        ok.detected_capabilities
            .contains(&CustomNodeCapability::DataRelay)
    );
    assert!(
        ok.detected_capabilities
            .contains(&CustomNodeCapability::Signaling)
    );

    // Wrong token is rejected with AuthDenied and grants no relay capabilities.
    let denied = probe_custom_node_with_options(
        &base_url,
        Some("wrong-token"),
        Duration::from_secs(4),
        &opts,
    )
    .await
    .expect("probe with wrong token");
    assert_eq!(denied.relay_auth, Some(RelayAuthProbeOutcome::AuthDenied));
    assert!(
        !denied
            .detected_capabilities
            .contains(&CustomNodeCapability::DataRelay)
    );

    server.shutdown().await.expect("shutdown relay");
}

#[tokio::test]
async fn node_probe_detects_http_observation_headers() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut req = [0u8; 1024];
                let n = stream.read(&mut req).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]);
                let first_line = text.lines().next().unwrap_or("");
                let resp = if first_line.starts_with("GET / ") {
                    "HTTP/1.1 200 OK\r\nx-observed-ip: 198.51.100.7\r\nx-observed-port: 49152\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let opts = NodeProbeOptions {
        roots: None,
        qad_port_override: Some(1),
    };
    let result = probe_custom_node_with_options(
        &format!("http://{addr}"),
        None,
        Duration::from_secs(3),
        &opts,
    )
    .await
    .expect("probe mock observation server");

    assert!(
        result
            .detected_capabilities
            .contains(&CustomNodeCapability::Observation)
    );
    assert_eq!(result.observed_addr.as_deref(), Some("198.51.100.7:49152"));
    assert_eq!(result.relay_auth, Some(RelayAuthProbeOutcome::NotIrohRelay));

    server.abort();
}

#[tokio::test]
async fn node_probe_detects_stun_mqtt_and_irc_mock_servers() {
    // 1. Mock STUN UDP server
    let stun_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let stun_addr = stun_sock.local_addr().unwrap();
    let stun_task = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        let (n, peer) = stun_sock.recv_from(&mut buf).await.unwrap();
        assert_eq!(n, 20);
        assert_eq!(&buf[0..2], &0x0001u16.to_be_bytes());
        assert_eq!(&buf[4..8], &0x2112_A442u32.to_be_bytes());
        let mut resp = Vec::with_capacity(32);
        resp.extend_from_slice(&0x0101u16.to_be_bytes());
        resp.extend_from_slice(&12u16.to_be_bytes());
        resp.extend_from_slice(&0x2112_A442u32.to_be_bytes());
        resp.extend_from_slice(&buf[8..20]);
        resp.extend_from_slice(&0x0020u16.to_be_bytes()); // XOR-MAPPED-ADDRESS
        resp.extend_from_slice(&8u16.to_be_bytes());
        resp.push(0);
        resp.push(0x01);
        let xport = 54321u16 ^ 0x2112u16;
        resp.extend_from_slice(&xport.to_be_bytes());
        let ip = [203u8, 0, 113, 42];
        let cookie = 0x2112_A442u32.to_be_bytes();
        for i in 0..4 {
            resp.push(ip[i] ^ cookie[i]);
        }
        stun_sock.send_to(&resp, peer).await.unwrap();
    });

    let stun_res = probe_custom_node(
        &format!("stun://{stun_addr}"),
        None,
        Duration::from_secs(3),
    )
    .await
    .expect("stun probe");
    assert!(
        stun_res
            .detected_capabilities
            .contains(&CustomNodeCapability::Observation)
    );
    assert_eq!(
        stun_res.observed_addr.as_deref(),
        Some("203.0.113.42:54321")
    );
    stun_task.await.unwrap();

    // 2. Mock MQTT TCP broker (first accepts, second rejects with Not Authorized 0x05)
    let mqtt_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mqtt_addr = mqtt_listener.local_addr().unwrap();
    let mqtt_task = tokio::spawn(async move {
        for return_code in [0x00u8, 0x05u8] {
            let (mut stream, _) = mqtt_listener.accept().await.unwrap();
            let mut req = [0u8; 256];
            let n = stream.read(&mut req).await.unwrap();
            assert!(n >= 10 && req[0] == 0x10);
            stream
                .write_all(&[0x20, 0x02, 0x00, return_code])
                .await
                .unwrap();
            let _ = stream.flush().await;
            let mut disc = [0u8; 8];
            let _ = stream.read(&mut disc).await;
        }
    });

    let mqtt_ok = probe_custom_node(
        &format!("mqtt://{mqtt_addr}"),
        None,
        Duration::from_secs(3),
    )
    .await
    .expect("mqtt probe ok");
    assert!(
        mqtt_ok
            .detected_capabilities
            .contains(&CustomNodeCapability::Signaling)
    );

    let mqtt_denied = probe_custom_node(
        &format!("mqtt://{mqtt_addr}"),
        Some("bad-token"),
        Duration::from_secs(3),
    )
    .await
    .expect("mqtt probe denied");
    assert!(
        !mqtt_denied
            .detected_capabilities
            .contains(&CustomNodeCapability::Signaling)
    );
    mqtt_task.await.unwrap();

    // 3. Mock IRC TCP server
    let irc_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let irc_addr = irc_listener.local_addr().unwrap();
    let irc_task = tokio::spawn(async move {
        let (mut stream, _) = irc_listener.accept().await.unwrap();
        let mut req = [0u8; 256];
        let n = stream.read(&mut req).await.unwrap();
        let text = String::from_utf8_lossy(&req[..n]);
        assert!(text.contains("CAP LS"));
        stream
            .write_all(b":mock.irc PONG mock.irc :miocube-probe\r\n")
            .await
            .unwrap();
        let _ = stream.flush().await;
    });

    let irc_ok = probe_custom_node(
        &format!("irc://{irc_addr}"),
        None,
        Duration::from_secs(3),
    )
    .await
    .expect("irc probe ok");
    assert!(
        irc_ok
            .detected_capabilities
            .contains(&CustomNodeCapability::Signaling)
    );
    irc_task.await.unwrap();
}

#[tokio::test]
async fn native_client_genesis_policy_sync_persistence_and_local_prefs() {
    use miocube_native::{
        manual_admission::AdmissionStage, native_client::NativeClient, service_policy,
    };
    use miocube_types::network_policy::LocalNetworkPrefs;

    let root = tempfile::tempdir().unwrap();
    let resources = crate::common::local_direct_resource_config();

    // 1. Day-0 CreateTeam + initial policy seals revision 1 on Genesis.
    let initial_policy = build_test_policy("day0-corp-relay-secret");
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await
    .expect("create host");
    host.export_recovery_card_to(root.path().join("host-card"), Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    host.save_network_policy(initial_policy)
        .await
        .expect("seal day-0 policy");

    let host_snap = host.network_policy_snapshot().await.unwrap();
    assert!(host_snap.editable_by_local);
    assert_eq!(host_snap.revision, 1);
    assert_eq!(host_snap.custom_nodes.len(), 1);
    assert!(host_snap.custom_nodes[0].has_auth_token);

    // 2. Peer joins and receives Genesis policy via live POLICY_RESCUE_ALPN sync.
    let invite = host
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let peer_dir = root.path().join("peer");
    let peer = NativeClient::join_with_resources(
        peer_dir.clone(),
        &invite,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .expect("join peer");
    assert_eq!(
        peer.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );

    // Non-genesis member must be read-only (`editable_by_local == false`) and rejected on save.
    let peer_initial = peer.network_policy_snapshot().await.unwrap();
    assert!(!peer_initial.editable_by_local);
    assert!(
        peer.save_network_policy(NetworkAccessPolicy::default_official())
            .await
            .is_err(),
        "non-genesis peer must not be allowed to author network policy"
    );

    // 3. Genesis updates policy to revision 2 -> immediate fan-out converges on peer.
    let updated_policy = build_test_policy("rev2-rotated-relay-token");
    let saved_rev2 = host
        .save_network_policy(updated_policy)
        .await
        .expect("genesis save rev2");
    assert_eq!(saved_rev2.revision, 2);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snap = peer.network_policy_snapshot().await.unwrap();
        if snap.revision >= 2 {
            assert_eq!(snap.revision, 2);
            assert_eq!(snap.custom_nodes.len(), 1);
            assert_eq!(snap.custom_nodes[0].id, "corp-relay-1");
            assert!(snap.custom_nodes[0].has_auth_token);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for peer to sync revision 2 policy (got rev {})",
            snap.revision
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 4. Local network preferences persist across reopen alongside encrypted SQLite policy.
    let saved_prefs = peer
        .save_local_network_prefs(LocalNetworkPrefs {
            listen_port: None,
            pause_member_relay_on_metered: true,
            ..Default::default()
        })
        .await
        .expect("save local network prefs");
    assert!(saved_prefs.pause_member_relay_on_metered);

    peer.close().await.unwrap();

    // Verify raw SQLite bytes on disk never leak the plaintext bearer token.
    let sqlite_bytes = std::fs::read(peer_dir.join("store.sqlite")).unwrap_or_default();
    assert!(
        !sqlite_bytes
            .windows(b"rev2-rotated-relay-token".len())
            .any(|w| w == b"rev2-rotated-relay-token"),
        "SQLite store must never contain plaintext relay auth_token"
    );

    let reopened_peer = NativeClient::open(peer_dir, Ipv4Addr::LOCALHOST)
        .await
        .expect("reopen peer");
    let reopened_snap = reopened_peer.network_policy_snapshot().await.unwrap();
    assert_eq!(reopened_snap.revision, 2);
    assert_eq!(reopened_snap.custom_nodes.len(), 1);
    assert!(reopened_snap.custom_nodes[0].has_auth_token);
    assert!(reopened_peer.local_network_prefs().pause_member_relay_on_metered);

    reopened_peer.close().await.unwrap();
    host.close().await.unwrap();
}

#[tokio::test]
async fn guest_invitation_strips_private_relay_tokens_and_daily_subprefs_defaults() {
    use miocube_native::{
        native_client::NativeClient,
        service_policy::{self, Service, ServiceRule},
    };

    let root = tempfile::tempdir().unwrap();
    let resources = crate::common::local_direct_resource_config();
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .expect("create host");

    // Lock-screen sync must default to false (opt-in) per Coding Standards security policy.
    let subprefs = host.daily_service_subprefs().await;
    assert!(subprefs.clipboard_allow_images);
    assert!(subprefs.notification_sound_enabled);
    assert!(!subprefs.desktop_input_sync_lock_screen);

    host.export_recovery_card_to(root.path().join("host-card"), Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    host.save_network_policy(build_test_policy("private-corp-relay-secret"))
        .await
        .expect("seal mixed private+official policy");

    // Member invitation preserves private authenticated relay bootstrap + side-channel signaling.
    let member_inv = host
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    assert!(
        member_inv
            .bootstrap()
            .relays
            .iter()
            .any(|r| r.auth_token.as_ref().map(|s| s.as_str()) == Some("private-corp-relay-secret")),
        "member invitation must include private relay auth_token"
    );

    // Enable guest sharing for Service::Files and issue a GuestInvitation:
    // private bearer tokens and side-channel signaling MUST be stripped when a public relay exists.
    let provider = host.status().await.node.node_id;
    host.set_service_rule(
        provider,
        Service::Files,
        None,
        ServiceRule {
            guests: true,
            ..Default::default()
        },
    )
    .await
    .expect("enable guest file sharing");
    let guest_inv = host
        .issue_service_guest(host.address(), Service::Files, service_policy::now() + 300)
        .await
        .expect("issue guest invitation");
    assert!(
        guest_inv
            .bootstrap
            .relays
            .iter()
            .all(|r| r.auth_token.is_none()),
        "guest invitation must strip private relay auth_token when public relay is available"
    );
    assert!(
        guest_inv.bootstrap.signaling.is_empty(),
        "guest invitation must strip member side-channel signaling"
    );
    assert!(
        !guest_inv.bootstrap.relays.is_empty(),
        "guest invitation must retain enabled public relay"
    );

    host.close().await.unwrap();
}

#[tokio::test]
async fn day0_create_named_with_policy_seeds_revision_one_before_bind() {
    use miocube_native::native_client::NativeClient;
    use miocube_types::{
        host_ipc::LocalApiSecret,
        network_policy::{
            CustomNodeCapability, CustomNodeSpec, NetworkAccessPolicy, ObservationRule,
            ObservationTransportKind, SignalingRule, SignalingTransportKind,
        },
    };

    let root = tempfile::tempdir().unwrap();

    // 1. Invalid Day-0 policy must fail cleanly BEFORE creating any node files on disk.
    let invalid_dir = root.path().join("invalid-day0");
    let mut bad_policy = NetworkAccessPolicy::default_official();
    bad_policy.signaling.clear(); // violates >= 1 enabled signaling rule
    let err = NativeClient::create_named_with_policy(
        &invalid_dir,
        Ipv4Addr::LOCALHOST,
        None,
        Some(bad_policy),
    )
    .await
    .err()
    .expect("invalid Day-0 policy must fail");
    assert!(
        !err.to_string().is_empty(),
        "expected non-empty validation error"
    );
    assert!(
        !invalid_dir.exists(),
        "invalid Day-0 policy must not leave half-created node directory behind"
    );

    // 2. Valid private-only Day-0 policy (official relay disabled) must be seeded at
    // revision 1 BEFORE socket bind so no official iroh.link relay is ever loaded.
    let private_dir = root.path().join("private-day0");
    let custom_url = "https://private-day0.example.invalid";
    let private_policy = NetworkAccessPolicy {
        revision: 0,
        updated_at_ms: 1_700_000_000_000,
        custom_nodes: vec![CustomNodeSpec {
            id: "priv-1".into(),
            label: Some("Private Day0 Relay".into()),
            url: custom_url.into(),
            auth_token: Some(LocalApiSecret::from("day0-secret-token")),
            capabilities: BTreeSet::from([
                CustomNodeCapability::Signaling,
                CustomNodeCapability::DataRelay,
            ]),
        }],
        observation: vec![ObservationRule {
            kind: ObservationTransportKind::IrohQad,
            url: custom_url.into(),
            enabled: false,
        }],
        signaling: vec![SignalingRule {
            kind: SignalingTransportKind::IrohRelay,
            url: Some(custom_url.into()),
            enabled: true,
        }],
        data_relays: vec![],
    };
    let host = NativeClient::create_named_with_policy(
        &private_dir,
        Ipv4Addr::LOCALHOST,
        None,
        Some(private_policy),
    )
    .await
    .expect("create host with Day-0 private policy");

    let snap = host
        .network_policy_snapshot()
        .await
        .expect("network policy snapshot");
    assert_eq!(snap.revision, 1, "Day-0 policy must start at revision 1");
    assert!(snap.editable_by_local);
    assert_eq!(snap.custom_nodes.len(), 1);
    assert!(snap.custom_nodes[0].has_auth_token);
    assert!(
        snap.signaling
            .iter()
            .all(|r| r.url.as_deref() != Some(OFFICIAL_IROH_RELAY_URL)),
        "Day-0 private policy must not include official iroh relay"
    );

    let addr = host.address();
    assert!(
        addr.relay_urls().all(|u| !u.as_str().contains("iroh.link")),
        "Day-0 private-only policy must never bind official iroh.link relays: {:?}",
        addr.relay_urls().collect::<Vec<_>>()
    );

    host.close().await.unwrap();
}
