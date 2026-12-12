//! Integration tests for MIOPUNCH-265:
//! - Unified 3-tier AddressScope (`private-lan` / `public` / `overlay`)
//! - Interface classification & ordering (default-route LAN -> local virtual bridge -> Public -> Overlay,
//!   with same-subnet virtual bridge promotion for matching peers)
//! - Early-fail advertisement filtering on real wildcard-bound endpoints (UDP + TCP)
//! - Anti-starvation of native UDP probing when direct TCP or Overlay UDP connects first.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use iroh::{
    AddressScope, Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr,
    address_scope::{
        Interface, InterfaceKind, InterfaceSpec, InterfaceState, classify_ip_scope,
        is_advertisable_ip, sort_socket_addrs_by_scope,
    },
    endpoint::{
        AdmissionOutcome, ControlConfirmation, ControlConnection, EndpointAdmission,
        LocalTransportAddr, MemberDirectPaths, MemberFusionAdmission, Path, PortmapperConfig,
        presets,
    },
};
use miocube_native::tcp_transport::{DATA_TRANSPORT_ID, TcpTransport, Traffic};
use netwatch::interfaces::{IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net};

const SHARED_ALPN: &[u8] = b"test/miocube-265-member/1";
const DEDICATED_ALPN: &[u8] = b"test/miocube-265-dedicated/1";

fn make_iface(
    name: &str,
    friendly: Option<&str>,
    description: Option<&str>,
    kind: InterfaceKind,
    is_default: bool,
    index: u32,
    addrs: Vec<IpNet>,
) -> Interface {
    Interface::from_spec(InterfaceSpec {
        name: name.to_string(),
        friendly_name: friendly.map(str::to_string),
        description: description.map(str::to_string),
        index,
        is_up: true,
        addrs,
        kind,
        is_default_route: is_default,
        ..Default::default()
    })
}

#[test]
fn overlapping_tunnel_is_only_a_hint_until_the_source_is_known() {
    let ethernet = Ipv4Addr::new(10, 1, 1, 2);
    let tunnel = Ipv4Addr::new(10, 8, 0, 1);
    let peer = IpAddr::from([10, 1, 1, 3]);
    let snapshot = |wg_ip| {
        InterfaceState::from_interfaces(
            vec![
                make_iface(
                    "eth0",
                    None,
                    None,
                    InterfaceKind::Regular,
                    true,
                    2,
                    vec![IpNet::V4(Ipv4Net::new(ethernet, 24).unwrap())],
                ),
                make_iface(
                    "wg0",
                    None,
                    None,
                    InterfaceKind::Tunnel,
                    false,
                    9,
                    vec![IpNet::V4(Ipv4Net::new(wg_ip, 8).unwrap())],
                ),
            ],
            Some("eth0".into()),
        )
    };
    let state = snapshot(tunnel);
    let lan = Some(AddressScope::PrivateLan);
    let overlay = Some(AddressScope::Overlay);
    let eth = Some(ethernet.into());
    assert_eq!(state.classify_remote_ip_scope(peer), overlay);
    assert!(state.is_private_lan_probe_target(peer));
    assert_eq!(state.classify_path_scope(eth, peer), lan);
    assert_eq!(
        state.classify_path_scope(Some(ethernet.to_ipv6_mapped().into()), peer),
        lan
    );
    for source in [
        Some(tunnel.into()),
        Some(Ipv4Addr::UNSPECIFIED.into()),
        Some(Ipv6Addr::UNSPECIFIED.into()),
        Some(IpAddr::from([10, 1, 1, 99])),
        None,
    ] {
        assert_eq!(
            state.classify_path_scope(source, peer),
            overlay,
            "{source:?}"
        );
    }
    let ambiguous = snapshot(ethernet);
    assert_eq!(ambiguous.classify_path_scope(eth, peer), overlay);
    assert!(!ambiguous.is_private_lan_probe_target(peer));
    assert_eq!(
        state.classify_path_scope(
            Some(IpAddr::from([100, 64, 0, 1])),
            IpAddr::from([192, 168, 1, 3])
        ),
        overlay
    );
    assert_eq!(
        state.classify_path_scope(Some(tunnel.into()), IpAddr::from([192, 168, 1, 3])),
        overlay
    );
    for remote in [IpAddr::from([10, 8, 0, 2]), IpAddr::from([100, 64, 0, 2])] {
        assert_eq!(state.classify_path_scope(eth, remote), overlay);
        assert!(!state.is_private_lan_probe_target(remote));
    }
    assert_eq!(
        state.classify_path_scope(eth, Ipv4Addr::LOCALHOST.into()),
        None
    );
}

#[test]
fn unified_address_scope_classifies_tunnels_bridges_and_forbids_non_advertisable_ips() {
    // 1. Unified type re-exported from root crate matches iroh::AddressScope.
    assert_eq!(
        miocube_native::AddressScope::PrivateLan.as_str(),
        "private-lan"
    );
    assert_eq!(miocube_native::AddressScope::Public.as_str(), "public");
    assert_eq!(miocube_native::AddressScope::Overlay.as_str(), "overlay");

    // 2. Early-fail filter rejects unspecified/this-network, loopback, IPv4/IPv6 link-local,
    //    benchmark 198.18.0.0/15, documentation, multicast, reserved/broadcast, site-local,
    //    and non-advertisable IPv4-mapped IPv6 addresses.
    let forbidden: [IpAddr; 22] = [
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(127, 0, 1, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(169, 254, 12, 34)),
        IpAddr::V6("fe80::1234".parse().unwrap()),
        IpAddr::V6("fec0::1".parse().unwrap()),
        IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(198, 19, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1)),
        IpAddr::V6("2001:db8::1".parse().unwrap()),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::BROADCAST),
        IpAddr::V6("ff02::1".parse().unwrap()),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.1.1".parse().unwrap()),
        IpAddr::V6("::ffff:198.18.0.1".parse().unwrap()),
    ];
    for ip in forbidden {
        assert!(
            !is_advertisable_ip(ip),
            "forbidden IP {ip} must not be advertisable"
        );
        assert_eq!(
            classify_ip_scope(ip),
            None,
            "forbidden IP {ip} must not map to an advertisable AddressScope"
        );
    }

    // 3. 100.64.0.0/10 is strictly Overlay (neither PrivateLan nor Public).
    assert_eq!(
        classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))),
        Some(AddressScope::Overlay)
    );
    assert_eq!(
        classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))),
        Some(AddressScope::Overlay)
    );
    // 100.128.0.1 is outside 100.64.0.0/10 -> Public.
    assert_eq!(
        classify_ip_scope(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))),
        Some(AddressScope::Public)
    );
    // RFC 1918 and IPv6 ULA on non-tunnel interfaces -> PrivateLan.
    assert_eq!(
        classify_ip_scope(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))),
        Some(AddressScope::PrivateLan)
    );
    assert_eq!(
        classify_ip_scope(IpAddr::V6("fd12:3456::1".parse().unwrap())),
        Some(AddressScope::PrivateLan)
    );

    // 4. Full interface topology:
    //    - tailscale0 (100.64.0.5) -> Overlay
    //    - wg0 (10.9.0.2, RFC 1918 on Tunnel) -> Overlay (never PrivateLan!)
    //    - Cisco AnyConnect (10.30.0.2, named Tunnel) -> Overlay
    //    - vEthernet (WSL) (172.25.0.1) & docker0 (172.17.0.1) -> PrivateLan (bridge, lower than default LAN)
    //    - eth0 (default route: 192.168.10.25 + fd00:10::25 + forbidden IPs) -> PrivateLan (primary)
    //    - eth1 (public 93.184.216.8) -> Public
    let state = InterfaceState::from_interfaces(
        vec![
            make_iface(
                "tailscale0",
                Some("Tailscale"),
                Some("Tailscale Tunnel"),
                InterfaceKind::Tunnel,
                false,
                20,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 5), 32).unwrap(),
                )],
            ),
            make_iface(
                "wg0",
                None,
                Some("WireGuard Tunnel"),
                InterfaceKind::Tunnel,
                false,
                21,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 9, 0, 2), 24).unwrap(),
                )],
            ),
            make_iface(
                "utun4",
                Some("Cisco AnyConnect Secure Mobility Client Virtual Miniport Adapter"),
                None,
                InterfaceKind::Regular, // Even if OS didn't flag Tunnel, name/desc must classify as Overlay
                false,
                22,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 30, 0, 2), 24).unwrap(),
                )],
            ),
            make_iface(
                "docker0",
                None,
                None,
                InterfaceKind::VirtualBridge,
                false,
                15,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
                )],
            ),
            make_iface(
                "vEthernet (WSL)",
                Some("vEthernet (WSL)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
                InterfaceKind::Regular, // Bridge heuristic catches it even if OS reports Regular
                false,
                16,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 25, 0, 1), 20).unwrap(),
                )],
            ),
            make_iface(
                "eth1",
                None,
                None,
                InterfaceKind::Regular,
                false,
                3,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(93, 184, 216, 8), 24).unwrap(),
                )],
            ),
            make_iface(
                "eth0",
                Some("Ethernet"),
                None,
                InterfaceKind::Regular,
                true,
                2,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 10, 25), 24).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new("fd00:10::25".parse().unwrap(), 64).unwrap(),
                        scope_id: 0,
                        flags: Ipv6AddrFlags::default(),
                    },
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(169, 254, 1, 5), 16).unwrap()),
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(198, 18, 0, 1), 15).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new("fe80::25".parse().unwrap(), 64).unwrap(),
                        scope_id: 2,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
            ),
            make_iface(
                "lo",
                None,
                None,
                InterfaceKind::Regular,
                false,
                1,
                vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 8).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).unwrap(),
                        scope_id: 0,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
            ),
        ],
        Some("eth0".to_string()),
    );

    // Tunnel RFC 1918 local & peer IPs classify as Overlay, never PrivateLan.
    assert_eq!(
        state.classify_local_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 2))),
        Some(AddressScope::Overlay)
    );
    assert_eq!(
        state.classify_remote_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 99))),
        Some(AddressScope::Overlay)
    );
    assert_eq!(
        state.classify_local_ip_scope(IpAddr::V4(Ipv4Addr::new(10, 30, 0, 2))),
        Some(AddressScope::Overlay)
    );

    // Strict order: PrivateLan (default eth0 -> virtual bridges) -> Public -> Overlay.
    let ordered = state.ordered_local_ips();
    assert_eq!(
        ordered,
        vec![
            IpAddr::V4(Ipv4Addr::new(192, 168, 10, 25)),
            IpAddr::V6("fd00:10::25".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 25, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 8)),
            IpAddr::V4(Ipv4Addr::new(10, 9, 0, 2)),
            IpAddr::V4(Ipv4Addr::new(10, 30, 0, 2)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 5)),
        ]
    );

    // Same-subnet peer on docker0 promotes docker0 ahead of eth0 within PrivateLan.
    let ordered_for_docker_peer =
        state.ordered_local_ips_for_peer(Some(IpAddr::V4(Ipv4Addr::new(172, 17, 0, 42))));
    assert_eq!(
        ordered_for_docker_peer[0],
        IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1))
    );
    assert_eq!(
        ordered_for_docker_peer[1],
        IpAddr::V4(Ipv4Addr::new(192, 168, 10, 25))
    );

    // Cross-scope invariant: same-subnet Overlay peer (wg0 10.9.0.99) NEVER outranks PrivateLan!
    let ordered_for_wg_peer =
        state.ordered_local_ips_for_peer(Some(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 99))));
    assert_eq!(
        ordered_for_wg_peer[0],
        IpAddr::V4(Ipv4Addr::new(192, 168, 10, 25))
    );

    // Default-route virtual switch (Hyper-V External vEthernet) keeps top PrivateLan tier (0).
    let hyperv_default_state = InterfaceState::from_interfaces(
        vec![
            make_iface(
                "vEthernet (WSL)",
                Some("vEthernet (WSL)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
                InterfaceKind::VirtualBridge,
                false,
                16,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(172, 25, 0, 1), 20).unwrap(),
                )],
            ),
            make_iface(
                "vEthernet (External)",
                Some("vEthernet (External)"),
                Some("Hyper-V Virtual Ethernet Adapter"),
                InterfaceKind::VirtualBridge,
                true,
                17,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(192, 168, 50, 10), 24).unwrap(),
                )],
            ),
            make_iface(
                "eth2",
                None,
                None,
                InterfaceKind::Regular,
                false,
                18,
                vec![IpNet::V4(
                    Ipv4Net::new(Ipv4Addr::new(10, 20, 0, 10), 24).unwrap(),
                )],
            ),
        ],
        Some("vEthernet (External)".to_string()),
    );
    assert_eq!(
        hyperv_default_state.ordered_local_ips(),
        vec![
            IpAddr::V4(Ipv4Addr::new(192, 168, 50, 10)),
            IpAddr::V4(Ipv4Addr::new(10, 20, 0, 10)),
            IpAddr::V4(Ipv4Addr::new(172, 25, 0, 1)),
        ]
    );

    // SocketAddr sorting respects PrivateLan -> Public -> Overlay (including tunnel-subnet RFC 1918).
    let mut addrs = vec![
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 8)), 4433),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 8)), 4433),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 9)), 4433),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 8)), 4433),
    ];
    sort_socket_addrs_by_scope(&mut addrs, Some(&state), None);
    assert_eq!(
        addrs,
        vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 8)), 4433),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 9)), 4433),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 9, 0, 8)), 4433),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 8)), 4433),
        ]
    );
}

#[tokio::test]
async fn real_wildcard_endpoint_never_advertises_forbidden_udp_or_tcp_addresses() {
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_relay_transports()
        .add_custom_transport(Arc::new(TcpTransport::new(
            Ipv4Addr::UNSPECIFIED,
            Arc::new(Traffic::default()),
        )))
        .bind()
        .await
        .expect("bind wildcard endpoint");

    // Allow interface monitor a brief tick to populate announcements.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let addr = endpoint.addr();

    for udp in addr.ip_addrs() {
        assert!(
            is_advertisable_ip(udp.ip()),
            "wildcard endpoint leaked non-advertisable UDP candidate {udp}"
        );
    }
    for transport in &addr.addrs {
        if let TransportAddr::Custom(custom) = transport
            && custom.id() == DATA_TRANSPORT_ID
            && let Ok(tcp) = TcpTransport::socket_addr(custom)
        {
            assert!(
                is_advertisable_ip(tcp.ip()),
                "wildcard endpoint leaked non-advertisable TCP candidate {tcp}"
            );
        }
    }

    endpoint.close().await;
}

#[derive(Debug)]
struct AllowBothUdpAndTcp(EndpointId);

impl MemberFusionAdmission for AllowBothUdpAndTcp {
    async fn authorize(&self, control: &ControlConnection) -> io::Result<ControlConfirmation> {
        assert_eq!(control.remote_id(), self.0);
        Ok(ControlConfirmation::new(async { Ok(()) }))
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        control.remote_id() == self.0
    }

    fn permits_data_path(&self, remote: &TransportAddr) -> bool {
        match remote {
            TransportAddr::Ip(_) => true,
            TransportAddr::Custom(addr) => addr.id() == DATA_TRANSPORT_ID,
            _ => false,
        }
    }

    fn custom_data_transports(&self) -> Vec<u64> {
        vec![DATA_TRANSPORT_ID]
    }

    fn member_direct(&self) -> Option<&dyn MemberDirectPaths> {
        Some(self)
    }
}

impl MemberDirectPaths for AllowBothUdpAndTcp {
    fn transport_id(&self) -> u64 {
        DATA_TRANSPORT_ID
    }

    fn permits_candidate(&self, address: &iroh_base::CustomAddr) -> bool {
        address.id() == DATA_TRANSPORT_ID
    }
}

#[derive(Debug)]
struct DedicatedAllow(EndpointId);

impl EndpointAdmission for DedicatedAllow {
    async fn admit(&self, control: &ControlConnection) -> io::Result<AdmissionOutcome> {
        assert_eq!(control.alpn(), DEDICATED_ALPN);
        assert_eq!(control.remote_id(), self.0);
        Ok(AdmissionOutcome::ControlOnly)
    }

    fn is_current(&self, control: &ControlConnection) -> bool {
        control.remote_id() == self.0
    }
}

fn dual_transport_builder(identity: SecretKey, bind_ip: Ipv4Addr) -> iroh::endpoint::Builder {
    let policy = miocube_core::path_selection::PathSelectionPolicy {
        reevaluation_interval_ms: 250,
        ..Default::default()
    };
    Endpoint::builder(presets::Minimal)
        .secret_key(identity)
        .connection_path_selector(policy.native_selector().unwrap())
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr(SocketAddr::from((bind_ip, 0)))
        .expect("set explicit local udp bind")
        .clear_relay_transports()
        .add_custom_transport(Arc::new(TcpTransport::new(
            bind_ip,
            Arc::new(Traffic::default()),
        )))
        .restricted_data_custom_transports(vec![DATA_TRANSPORT_ID])
}

async fn preferred_local_test_ipv4() -> Ipv4Addr {
    // Prefer a real host PrivateLan IPv4 so the live test exercises `is_private_lan == true`
    // end-to-end when the environment has a LAN interface; fall back to loopback in isolated
    // sandboxes where only `lo` exists.
    let state = InterfaceState::new().await;
    for ip in state.ordered_local_ips() {
        if let IpAddr::V4(v4) = ip
            && state.classify_local_ip_scope(ip) == Some(AddressScope::PrivateLan)
            && std::net::UdpSocket::bind(SocketAddr::from((v4, 0))).is_ok()
        {
            return v4;
        }
    }
    Ipv4Addr::LOCALHOST
}

#[tokio::test]
async fn real_endpoints_probe_native_udp_after_direct_tcp_connects_first() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let bind_ip = preferred_local_test_ipv4().await;
        let [left_key, right_key] = std::array::from_fn(|_| SecretKey::generate());
        let left_id = left_key.public();
        let right_id = right_key.public();

        let (client, client_members) = dual_transport_builder(left_key, bind_ip)
            .alpns(vec![DEDICATED_ALPN.to_vec()])
            .restricted(DedicatedAllow(right_id))
            .bind_with_member_fusion(SHARED_ALPN, AllowBothUdpAndTcp(right_id), Duration::from_secs(5))
            .await
            .expect("bind client");

        let (server, server_members) = dual_transport_builder(right_key, bind_ip)
            .alpns(vec![DEDICATED_ALPN.to_vec()])
            .restricted(DedicatedAllow(left_id))
            .bind_with_member_fusion(SHARED_ALPN, AllowBothUdpAndTcp(left_id), Duration::from_secs(5))
            .await
            .expect("bind server");

        let server_tcp_only = EndpointAddr::new(right_id)
            .with_addrs(server.custom_addrs().into_iter().map(TransportAddr::Custom));
        assert!(
            server_tcp_only.addrs.iter().any(
                |addr| matches!(addr, TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)
            ),
            "server must expose explicit direct TCP address"
        );

        let (outbound, accepted) = tokio::join!(
            client_members.connect(server_tcp_only),
            async { server.accept().await.expect("incoming").await }
        );
        let client_conn = outbound.expect("connect via direct TCP first");
        let _accepted = accepted.expect("accept incoming control");
        let server_conn = server_members
            .accept()
            .await
            .expect("accept member")
            .expect("member connection");
        let ids = (client_conn.stable_id(), server_conn.stable_id());
        assert!(matches!(
            client_conn.initial_data_path(),
            TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID
        ));

        // Exchange concurrent business streams over the direct TCP path so direct TCP is healthy
        // and multi-path probing exercises the live UDP candidate exchange end-to-end.
        let mut s1 = client_conn.open_bi().await.expect("open stream 1");
        let mut incoming = server_conn.accept_bi().await.expect("accept bi 1");
        let mut s2 = client_conn.open_bi().await.expect("open stream 2");
        let mut second = server_conn.accept_bi().await.expect("accept bi 2");
        for (stream, peer) in [(&mut s1, &mut incoming), (&mut s2, &mut second)] {
            let (send, recv) = stream.streams();
            send.write_all(b"ping").await.expect("send ping");
            let mut ping = [0; 4];
            peer.streams().1.read_exact(&mut ping).await.unwrap();
            assert_eq!(&ping, b"ping");
            peer.streams().0.write_all(b"pong").await.unwrap();
            let mut reply = [0u8; 4];
            recv.read_exact(&mut reply).await.expect("read pong");
            assert_eq!(&reply, b"pong");
        }

        assert!(
            client_conn
                .paths()
                .iter()
                .any(|p| matches!(p.remote_addr(), TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)),
            "direct TCP path should be established first"
        );

        // Keep the original stream active across the lossless takeover window.
        // Count STREAM frames on the receiving side, not probes or ACKs.
        let received_on_udp = |id| {
            server_conn
                .paths()
                .get(id)
                .filter(|path| path.is_ip())
                .map(|path| path.stats().frame_rx.stream)
        };
        let udp_id = tokio::time::timeout(Duration::from_secs(9), async {
            let mut sequence = 0u32;
            loop {
                let selected_udp = client_conn
                    .paths()
                    .iter()
                    .find(|path| {
                        path.is_selected() && path.is_ip() && path.stats().acknowledgment.is_some()
                    })
                    .and_then(|path| received_on_udp(path.id()).map(|before| (path.id(), before)));
                let bytes = sequence.to_be_bytes();
                s1.streams().0.write_all(&bytes).await.unwrap();
                let mut received = [0; 4];
                incoming.streams().1.read_exact(&mut received).await.unwrap();
                assert_eq!(received, bytes);
                sequence += 1;
                if let Some((id, before)) = selected_udp {
                    assert!(received_on_udp(id).expect("selected UDP still open") > before);
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("validated native UDP must take over without closing TCP");
        if !bind_ip.is_loopback() {
            let paths = client_conn.paths();
            let udp = paths.get(udp_id).unwrap();
            let LocalTransportAddr::Ip(local) = udp.local_addr() else {
                panic!("expected native UDP binding");
            };
            let (remote, scope) = Path::observe_bound_address(
                udp.remote_addr(),
                *local,
                Some(&client.interfaces_state()),
                |_| None,
            )
            .unwrap();
            assert_eq!(remote.ip().to_canonical(), IpAddr::V4(bind_ip));
            assert_eq!(scope, Some(AddressScope::PrivateLan));
        }
        assert_eq!((client_conn.stable_id(), server_conn.stable_id()), ids);
        assert!(client_conn.paths().iter().any(|path| {
            matches!(path.remote_addr(), TransportAddr::Custom(c) if c.id() == DATA_TRANSPORT_ID)
        }));

        drop(s1);
        drop(s2);
        drop(incoming);
        drop(second);

        client.close().await;
        server.close().await;
    })
    .await
    .expect("real endpoint TCP-first -> native UDP test timed out");
}

#[test]
fn member_udp_anti_starvation_when_overlay_or_tcp_connects_first() {
    iroh::address_scope::verify_private_lan_anti_starvation_invariants();
}

#[test]
fn member_udp_additional_direct_advances_past_failing_candidate() {
    iroh::address_scope::verify_additional_direct_advances_past_failing_candidate();
}

#[test]
fn new_ip_path_probe_budget_protects_baseline_upgrade_window() {
    iroh::address_scope::verify_new_ip_path_probe_budget_covers_baseline_upgrade_delay();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_relay_updates_sync_implicit_observation_servers_only() {
    use iroh::{
        RelayConfig, RelayMap, RelayMode, RelayUrl,
        endpoint::{RelayResourcePolicy, RelayResourceUse},
    };

    // The test checks map updates, so the four distinct origins can all stay on loopback.
    let relay_a: RelayUrl = "https://127.0.0.2:9".parse().unwrap();
    let relay_b: RelayUrl = "https://127.0.0.3:9".parse().unwrap();
    let relay_blocked: RelayUrl = "https://127.0.0.4:9".parse().unwrap();
    let explicit_obs: RelayUrl = "https://127.0.0.5:9".parse().unwrap();

    let policy = RelayResourcePolicy::new({
        let relay_blocked = relay_blocked.clone();
        move |url: &RelayUrl, resource_use: RelayResourceUse| {
            !(matches!(resource_use, RelayResourceUse::Observation) && url == &relay_blocked)
        }
    });

    // 1. Implicit observation servers mirror insert_relay / remove_relay while honoring policy.
    let implicit_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(RelayMap::from(relay_a.clone())))
        .relay_resource_policy(policy.clone())
        .portmapper_config(PortmapperConfig::Disabled)
        .bind()
        .await
        .expect("bind implicit QAD endpoint");

    assert!(implicit_ep.test_observation_servers().contains(&relay_a));
    assert!(!implicit_ep.test_observation_servers().contains(&relay_b));

    implicit_ep
        .insert_relay(
            relay_b.clone(),
            Arc::new(RelayConfig::from(relay_b.clone())),
        )
        .await;
    assert!(
        implicit_ep.test_observation_servers().contains(&relay_b),
        "implicit observation servers must pick up dynamically inserted allowed relay"
    );

    implicit_ep
        .insert_relay(
            relay_blocked.clone(),
            Arc::new(RelayConfig::from(relay_blocked.clone())),
        )
        .await;
    assert!(
        !implicit_ep
            .test_observation_servers()
            .contains(&relay_blocked),
        "implicit observation servers must respect RelayResourceUse::Observation policy"
    );

    implicit_ep.remove_relay(&relay_a).await;
    assert!(
        !implicit_ep.test_observation_servers().contains(&relay_a),
        "implicit observation servers must drop dynamically removed relay"
    );
    implicit_ep.close().await;

    // 2. Explicit observation servers must remain untouched by insert_relay / remove_relay.
    let explicit_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(RelayMap::from(relay_a.clone())))
        .observation_servers(RelayMap::from(explicit_obs.clone()))
        .relay_resource_policy(policy)
        .portmapper_config(PortmapperConfig::Disabled)
        .bind()
        .await
        .expect("bind explicit QAD endpoint");

    assert!(
        explicit_ep
            .test_observation_servers()
            .contains(&explicit_obs)
    );
    assert!(!explicit_ep.test_observation_servers().contains(&relay_a));

    explicit_ep
        .insert_relay(
            relay_b.clone(),
            Arc::new(RelayConfig::from(relay_b.clone())),
        )
        .await;
    explicit_ep.remove_relay(&explicit_obs).await;
    assert!(
        explicit_ep
            .test_observation_servers()
            .contains(&explicit_obs),
        "explicit observation servers must not be removed by remove_relay"
    );
    assert!(
        !explicit_ep.test_observation_servers().contains(&relay_b),
        "explicit observation servers must not be mutated by insert_relay"
    );
    explicit_ep.close().await;
}

#[cfg(feature = "nat-lab-test-hooks")]
#[test]
fn virtual_bridge_private_lan_does_not_starve_public_candidate_in_first_window() {
    iroh::address_scope::verify_virtual_bridge_does_not_starve_public_candidate();
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn relay_send_route_does_not_substitute_other_active_relay_for_multipath_url() {
    iroh::address_scope::verify_relay_send_route_does_not_substitute_other_active_relay().await;
}
