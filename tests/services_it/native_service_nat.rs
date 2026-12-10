//! Restricted first contact across the two-gateway lab. Only the admitted outer
//! links use the WAN relay; the original inner member must qualify its own path.
use super::*;
use crate::member_signaling_fixture::{carrier, contact, join, LEASE, LINK_ALPN};
use iroh::{
    endpoint::{MemberConnection, MemberStream},
    EndpointAddr, TransportAddr,
};
use miopunch_native_probe::{admission_gate::ProtocolScope, member_transport::MemberForwarder};
use std::{env, fs, path::Path};

#[path = "../support/stun_observer.rs"]
mod stun_observer;
#[path = "../support/tcp_binding_observer.rs"]
mod tcp_binding_observer;

// Observe the packets delivered by the real carrier, rather than counting
// application dials or QUIC retransmits as distinct Initials.
#[derive(Clone, Debug)]
struct ObserveInitials {
    carrier: std::sync::Arc<miopunch_native_probe::member_transport::MemberSignalingTransport>,
    initials: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<Vec<u8>>>>,
}

use iroh::endpoint::transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo};
use std::{
    io,
    sync::Arc,
    task::{Context, Poll},
};

impl CustomTransport for ObserveInitials {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(ObserveInitialsEndpoint {
            endpoint: self.carrier.bind()?,
            observer: self.clone(),
        }))
    }
}

#[derive(Debug)]
struct ObserveInitialsEndpoint {
    endpoint: Box<dyn CustomEndpoint>,
    observer: ObserveInitials,
}

impl CustomEndpoint for ObserveInitialsEndpoint {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<iroh_base::CustomAddr>> {
        self.endpoint.watch_local_addrs()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        self.endpoint.create_sender()
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let result = self.endpoint.poll_recv(cx, bufs, metas, infos);
        if let Poll::Ready(Ok(count)) = result {
            for (buf, meta) in bufs.iter().zip(metas).take(count) {
                if let Some(id) = initial_source_id(&buf[..meta.len]) {
                    self.observer.initials.lock().unwrap().insert(id.to_vec());
                }
            }
        }
        result
    }
}

fn initial_source_id(packet: &[u8]) -> Option<&[u8]> {
    if *packet.first()? & 0xf0 != 0xc0 || packet.get(1..5)? != [0, 0, 0, 1] {
        return None;
    }
    let (_, source) = packet
        .get(6..)?
        .split_at_checked(usize::from(*packet.get(5)?))?;
    let (&len, source) = source.split_first()?;
    source.get(..usize::from(len))
}

const WAN: Ipv4Addr = Ipv4Addr::new(100, 64, 27, 1);
const PRIVATE: [Ipv4Addr; 2] = [Ipv4Addr::new(10, 27, 1, 2), Ipv4Addr::new(10, 27, 2, 2)];
const OBSERVERS: [u16; 2] = [46761, 46762];

#[tokio::test]
#[ignore = "requires the isolated two-NAT lab"]
async fn restricted_contact_delivers_the_first_native_reply_through_enhanced_udp() {
    restricted_contact_first_reply(false).await;
}

pub(super) async fn restricted_contact_first_reply(tcp: bool) {
    let role = env::var("MIO150_WORKER").unwrap();
    let root = env::var("MIO150_ROOT").unwrap();
    let root = Path::new(&root);
    let case = env::var("MIO150_CASE").unwrap();
    fs::create_dir_all(root).unwrap();
    let sdk_fault_lab = case.starts_with("parallel-") || env::var_os("MIO164_RECOVERY").is_some();
    if role == "setup" {
        if sdk_fault_lab {
            setup_sdk_lab(root).await;
        } else {
            setup_forwarder(root, tcp).await;
        }
        return;
    }
    let visitor = env::var("MIO150_VISITOR").unwrap() == role;
    let ip = PRIVATE[usize::from(role == "b")];
    let name = if visitor { "consumer" } else { "provider" };
    if sdk_fault_lab {
        let client = NativeClient::open(root.join(name), ip).await.unwrap();
        if case.starts_with("parallel-") {
            super::native_service_parallel::lab_first_reply(root, &client, &role, visitor, &case)
                .await;
        } else {
            super::native_service_recovery::run(root, &client, &role, visitor).await;
        }
        client.close().await.unwrap();
        return;
    }
    let node = NativeNetwork::open(root.join(name)).await.unwrap();
    node.admission_gate()
        .register_protocol(LINK_ALPN, ProtocolScope::Member);
    let hub: EndpointAddr =
        serde_json::from_slice(&fs::read(root.join("forwarder.addr")).unwrap()).unwrap();
    let outer = node.bind_configured_endpoint(ip).await.unwrap();
    let link = timeout(IO, outer.endpoint().connect(hub.clone(), LINK_ALPN))
        .await
        .unwrap()
        .unwrap();
    assert!(link
        .paths()
        .iter()
        .any(|path| path.is_selected() && path.is_relay()));

    let transport = carrier(hub.id, &node);
    let observed = ObserveInitials {
        carrier: transport.clone(),
        initials: Arc::default(),
    };
    let mut config = crate::common::local_custom_resource_config(observers(root, tcp), true);
    config.member_data_relay_disabled = true;
    config.maintenance.contact_timeout_ms = 8_000;
    config.udp_direct_disabled = tcp;
    config.tcp_direct_disabled = !tcp || case == "disabled";
    if case == "observer-denied" {
        config.disabled_uses.insert(ResourceUse::Observation);
    }
    if tcp && case == "target-denied" {
        let peer = if env::var_os("MIO203_TCP_IPV6").is_some() {
            if role == "a" {
                "fd27:2::2"
            } else {
                "fd27:1::2"
            }
            .parse()
            .unwrap()
        } else {
            Ipv4Addr::new(100, 64, 27, if role == "a" { 6 } else { 2 }).into()
        };
        config.disabled_tcp_addresses.insert(SocketAddr::new(
            peer,
            if role == "a" { 43027 } else { 42027 },
        ));
    }
    if tcp && !config.tcp_direct_disabled {
        let bind = if env::var_os("MIO203_TCP_IPV6").is_some() {
            std::net::Ipv6Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::UNSPECIFIED.into()
        };
        let port = if case == "target-denied" {
            if role == "a" {
                42027
            } else {
                43027
            }
        } else {
            0
        };
        config.tcp_listen = Some(SocketAddr::new(bind, port));
    }
    node.save_resource_configuration(&config).unwrap();
    let gate = node.admission_gate();
    let inner = node
        .maintain_network_with_endpoint(
            ip,
            |builder| builder.add_custom_transport(Arc::new(observed.clone())),
            |router| router,
        )
        .await
        .unwrap();
    let mut lease = transport.attach(&link, LEASE).await.unwrap();
    let local = contact(&transport, inner.endpoint().id());
    assert!(inner.addr().relay_urls().next().is_none());
    let port = if tcp {
        inner
            .addr()
            .addrs
            .iter()
            .find_map(|route| match route {
                TransportAddr::Custom(addr) => {
                    miopunch_native_probe::tcp_transport::TcpTransport::socket_addr(addr)
                        .ok()
                        .map(|addr| addr.port())
                }
                _ => None,
            })
            .unwrap_or(0)
    } else {
        inner
            .endpoint()
            .bound_sockets()
            .into_iter()
            .find(|addr| addr.ip() == ip)
            .unwrap()
            .port()
    };
    fs::write(
        root.join(format!("contact-{role}")),
        serde_json::to_vec(&local).unwrap(),
    )
    .unwrap();
    fs::write(root.join(format!("port-{role}")), port.to_string()).unwrap();
    wait_file(&root.join("start")).await;
    let peer = if role == "a" { "b" } else { "a" };
    let peer_contact = root.join(format!("contact-{peer}"));
    wait_file(&peer_contact).await;
    let target: EndpointAddr = serde_json::from_slice(&fs::read(peer_contact).unwrap()).unwrap();

    let simultaneous = case == "simultaneous";
    let success = if tcp {
        case == "positive" || simultaneous
    } else {
        !case.ends_with("blocked")
    };
    let started = Instant::now();
    if visitor || simultaneous {
        let result = inner.connect_member(target.clone()).await;
        if success {
            let member = result.expect("signaling must qualify a native path on the original");
            assert!(gate.allows(member.connection(), ProtocolScope::Member));
            assert_eq!(member.remote_id(), target.id);
            let send = async {
                let mut stream = member.open_bi().await.unwrap();
                let (send, recv) = stream.streams();
                send.write_all(b"first request").await.unwrap();
                let mut reply = [0; 11];
                recv.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply, b"first reply");
                report_original("CONSUMER", &member, &mut stream, tcp)
            };
            if simultaneous {
                let receive = async {
                    let incoming = inner.accept_member().await.unwrap().unwrap();
                    assert_eq!(incoming.stable_id(), member.stable_id());
                    serve_first(&incoming, tcp).await
                };
                let (outgoing, incoming) = tokio::join!(send, receive);
                assert_eq!(outgoing["connection"], incoming["connection"]);
                assert_ne!(outgoing["stream"], incoming["stream"]);
                println!(
                    "MIO159 MUTUAL_ORIGINAL {}",
                    serde_json::json!([outgoing, incoming])
                );
            } else {
                send.await;
            }
        } else {
            assert!(
                result.is_err(),
                "signaling must not release blocked business"
            );
            assert!(started.elapsed() < Duration::from_secs(10));
        }
        println!(
            "MIO155 FIRST_REPLY success={success} elapsed_ms={}",
            started.elapsed().as_millis()
        );
        fs::write(root.join(format!("done-{role}")), []).unwrap();
    } else if success {
        let member = timeout(Duration::from_secs(12), inner.accept_member())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(member.remote_id(), target.id);
        assert!(gate.allows(member.connection(), ProtocolScope::Member));
        serve_first(&member, tcp).await;
        wait_file(&root.join(format!("done-{peer}"))).await;
    } else {
        let done_path = root.join(format!("done-{peer}"));
        tokio::select! {
            _ = wait_file(&done_path) => {},
            member = inner.accept_member() => panic!("blocked path delivered a business handle: {member:?}"),
        }
    }

    if simultaneous {
        wait_file(&root.join(format!("done-{peer}"))).await;
    }
    let initials = observed.initials.lock().unwrap().len();
    println!("MIO155 MEMBER_INITIALS {initials}");
    if simultaneous {
        assert!((1..=2).contains(&initials));
    } else if !tcp && !visitor {
        assert_eq!(
            initials, 1,
            "one original reached the provider over member signaling"
        );
    }
    fs::write(root.join(format!("finished-{role}")), []).unwrap();
    wait_file(&root.join("counted")).await;
    lease.close().await;
    inner.close().await;
    outer.close().await;
}

async fn serve_first(member: &MemberConnection, tcp: bool) -> serde_json::Value {
    let mut stream = serve_local_first(member).await;
    report_original("PROVIDER", member, &mut stream, tcp)
}

pub(super) async fn serve_local_first(member: &MemberConnection) -> MemberStream {
    let mut stream = member.accept_bi().await.unwrap();
    let (send, recv) = stream.streams();
    let mut request = [0; 13];
    recv.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"first request");
    // Make the first application reply traverse a real service socket.
    let sink = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = sink.local_addr().unwrap();
    let backend = async {
        let (mut socket, _) = sink.accept().await.unwrap();
        let mut bytes = [0; 13];
        socket.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"first request");
        socket.write_all(b"first reply").await.unwrap();
    };
    let bridge = async {
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket.write_all(&request).await.unwrap();
        let mut reply = [0; 11];
        socket.read_exact(&mut reply).await.unwrap();
        send.write_all(&reply).await.unwrap();
        send.finish().unwrap();
    };
    tokio::join!(backend, bridge);
    stream
}

fn report_original(
    side: &str,
    member: &MemberConnection,
    stream: &mut MemberStream,
    tcp: bool,
) -> serde_json::Value {
    let initial = member.initial_data_path();
    let paths = member.paths();
    assert!(paths.iter().any(|path| path.is_selected()
        && path.remote_addr() == initial
        && path.stats().frame_rx.stream > 0));
    let stream = stream.streams().0.id().to_string();
    let mut status = serde_json::json!({
        "connection": member.stable_id(), "peer": member.remote_id(), "stream": stream,
        "initial_data_path": initial,
    });
    if tcp {
        let TransportAddr::Custom(address) = initial else {
            panic!("expected direct TCP")
        };
        let address =
            miopunch_native_probe::tcp_transport::TcpTransport::socket_addr(address).unwrap();
        let expected = if env::var_os("MIO203_TCP_IPV6").is_some() {
            ["fd27:1::2", "fd27:2::2"]
        } else {
            ["100.64.27.2", "100.64.27.6"]
        };
        assert!(expected.contains(&address.ip().to_string().as_str()));
    } else {
        assert!(initial.is_ip());
        let round = member
            .udp_traversal()
            .expect("enhanced traversal on the original");
        let (path, ack) = round
            .validated
            .expect("the enhanced winner returned an authenticated ACK");
        let (matched, matched_at) = round.first_match.unwrap();
        assert_eq!(round.connection_id, member.stable_id());
        assert_eq!(initial, &TransportAddr::Ip(matched.remote));
        assert!(ack.sent_at >= matched_at);
        assert!(paths.get(path).unwrap().is_selected());
        assert_eq!(round.outcome, Some(Ok(())));
        assert!(!round.learned);
        status["enhanced_udp"] = serde_json::json!({
            "round": hex::encode(round.round), "connection": round.connection_id,
            "path": path.to_string(), "peer": matched.remote, "binding": matched.local_addr,
            "socket": format!("{:?}", matched.local_socket_id), "fresh_ack": true,
            "selected_round": true, "learned": false,
        });
    }
    println!("MIO155 {side}_ORIGINAL {status}");
    status
}

async fn setup_forwarder(root: &Path, tcp: bool) {
    let mut hub = NativeNetwork::create(root.join("forwarder")).await.unwrap();
    hub.save_resource_configuration(&crate::common::local_custom_resource_config(vec![], true))
        .unwrap();
    let mut provider = join(&mut hub, &root.join("provider")).await;
    let consumer = join(&mut hub, &root.join("consumer")).await;
    let mut relay_config = iroh_relay::server::ServerConfig::default();
    relay_config.relay = Some(iroh_relay::server::RelayConfig::new((WAN, 0)));
    let relay = iroh_relay::server::Server::spawn(relay_config)
        .await
        .unwrap();
    let url = relay.http_url().unwrap();
    let mut outer_config =
        crate::common::local_custom_resource_config(vec![relay_resource(&url)], false);
    outer_config.member_data_relay_disabled = true;
    for record in hub.management_history().await.unwrap() {
        provider
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    for (name, node) in [
        ("provider", &provider),
        ("consumer", &consumer),
        ("forwarder", &hub),
    ] {
        node.admission_gate()
            .register_protocol(LINK_ALPN, ProtocolScope::Member);
        node.save_resource_configuration(&outer_config).unwrap();
        fs::write(
            root.join(format!("{name}.id")),
            node.status().node_id.to_string(),
        )
        .unwrap();
    }
    tokio::join!(provider.close(), consumer.close());
    let endpoint = hub.bind_configured_endpoint(WAN).await.unwrap();
    endpoint.endpoint().set_alpns(vec![LINK_ALPN.to_vec()]);
    endpoint.endpoint().online().await;
    let address = EndpointAddr::new(endpoint.endpoint().id()).with_relay_url(url);
    fs::write(
        root.join("forwarder.addr"),
        serde_json::to_vec(&address).unwrap(),
    )
    .unwrap();
    let _observers = start_observers(root, tcp, false).await;
    let forwarder = MemberForwarder::new(hub.admission_gate());
    println!("MIO150 LAB_READY");

    let attach = async || {
        let connection = endpoint.endpoint().accept().await.unwrap().await.unwrap();
        assert!(connection
            .paths()
            .iter()
            .any(|path| path.is_selected() && path.is_relay()));
        forwarder.accept_link(&connection, LEASE).await.unwrap()
    };
    let (mut a, mut b) = tokio::join!(attach(), attach());
    assert_eq!(forwarder.active_links(), 2);
    for role in ["a", "b"] {
        wait_file(&root.join(format!("finished-{role}"))).await;
    }
    fs::write(root.join("counted"), []).unwrap();
    tokio::join!(a.close(), b.close());
    endpoint.close().await;
    hub.close().await;
    relay.shutdown().await.unwrap();
}

fn observers(root: &Path, tcp: bool) -> Vec<Resource> {
    let mut resources = OBSERVERS
        .into_iter()
        .map(|port| Resource {
            url: format!("stun://{WAN}:{port}/"),
            uses: [ResourceUse::Observation].into(),
            limitation: "independent UDP mapping destination".into(),
        })
        .collect::<Vec<_>>();
    if tcp {
        resources.push(Resource {
            url: format!(
                "stun+tcp://{}/",
                fs::read_to_string(root.join("tcp-observer")).unwrap()
            ),
            uses: [ResourceUse::Observation].into(),
            limitation: "owned TCP binding observer".into(),
        });
    }
    resources
}

struct ObserverTasks {
    _udp: tokio::task::JoinSet<()>,
    _tcp: Option<tokio_util::task::AbortOnDropHandle<()>>,
}

async fn start_observers(root: &Path, tcp: bool, parallel: bool) -> ObserverTasks {
    let mut tasks = tokio::task::JoinSet::new();
    if !tcp || parallel {
        for port in OBSERVERS {
            let socket = UdpSocket::bind((WAN, port)).await.unwrap();
            tasks.spawn(async move {
                loop {
                    stun_observer::reply_one_stun(&socket).await;
                }
            });
        }
    }
    let tcp = if tcp {
        let ip = if env::var_os("MIO203_TCP_IPV6").is_some() && !parallel {
            "fd27:0::1".parse().unwrap()
        } else {
            WAN.into()
        };
        let (addr, task, _) = tcp_binding_observer::tcp_binding_observer_on(ip, None, 0).await;
        fs::write(root.join("tcp-observer"), addr.to_string()).unwrap();
        Some(tokio_util::task::AbortOnDropHandle::new(task))
    } else {
        None
    };
    ObserverTasks {
        _udp: tasks,
        _tcp: tcp,
    }
}

async fn setup_sdk_lab(root: &Path) {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((WAN, 0)));
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let relay_url = relay.http_url().unwrap();
    let pair = Pair::admit(relay_url.clone()).await;
    let _observers = start_observers(root, true, true).await;
    let mut resources = crate::common::local_custom_resource_config(
        [vec![relay_resource(&relay_url)], observers(root, true)].concat(),
        true,
    );
    resources.member_data_relay_disabled = true;
    resources.maintenance.contact_timeout_ms = 8_000;
    resources.tcp_listen = Some((Ipv4Addr::UNSPECIFIED, 0).into());
    for (name, client) in [("provider", &pair.provider), ("consumer", &pair.consumer)] {
        fs::write(
            root.join(format!("{name}.id")),
            client.status().await.node.node_id.to_string(),
        )
        .unwrap();
    }
    let Pair {
        root: pair_dir,
        provider,
        consumer,
        ..
    } = pair;
    provider.close().await.unwrap();
    consumer.close().await.unwrap();
    for name in ["provider", "consumer"] {
        let origin = pair_dir.path().join(name);
        let node = NativeNetwork::open(&origin).await.unwrap();
        node.save_resource_configuration(&resources).unwrap();
        node.close().await;
        fs::rename(origin, root.join(name)).unwrap();
    }
    println!("MIO150 LAB_READY");
    wait_file(&root.join("finished")).await;
    fs::write(root.join("counted"), []).unwrap();
    std::future::pending::<()>().await;
}

pub(super) async fn wait_file(path: &Path) {
    timeout(Duration::from_secs(18), async {
        while !path.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing lab signal {}", path.display()));
}

pub(super) fn lab_member_id(root: &Path, name: &str) -> p2panda_core::VerifyingKey {
    fs::read_to_string(root.join(format!("{name}.id")))
        .unwrap()
        .parse()
        .unwrap()
}
