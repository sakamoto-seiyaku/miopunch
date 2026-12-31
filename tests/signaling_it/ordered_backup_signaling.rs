//! Self-contained L2 integration tests for ordered backup side-channel signaling
//! (MQTT + IRC) with zero-plaintext wire encryption, single-resident failover/failback,
//! circuit-breaker cooldowns, and live policy hot-updates.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::BytesMut;
use miocube_core::{
    admission_proof::AdmissionSecret,
    irc_datagram::{Profile as IrcProfile, parse_line},
    mqtt_datagram::{MqttPacket, SideChannelKey, decode_packet, encode_packet},
};
use miocube_native::{
    contact_listener::{
        ContactListenerConfig, ContactListenerPhase, ContactListenerStatus, OrderedContactListener,
        SideChannelCircuitBreaker, SideChannelDialConfig, SideChannelKind,
        send_ordered_side_channel_contact,
    },
    mqtt_discovery::{ContactMessageKind, ContactPayload},
};
use miocube_types::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    host_ipc::LocalApiSecret,
    network_policy::{CustomNodeCapability, CustomNodeSpec, SignalingRule, SignalingTransportKind},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Lightweight local async TCP Mock MQTT Broker (zero external crates)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MqttBrokerState {
    next_client_id: usize,
    subscribers: HashMap<usize, (HashSet<String>, mpsc::UnboundedSender<Vec<u8>>)>,
    wire_topics: Vec<String>,
    wire_payloads: Vec<Vec<u8>>,
    connect_passwords: Vec<Option<String>>,
}

struct MockMqttBroker {
    addr: SocketAddr,
    cancel: CancellationToken,
    state: Arc<Mutex<MqttBrokerState>>,
    connect_count: Arc<AtomicUsize>,
    active_clients: Arc<AtomicUsize>,
}

impl MockMqttBroker {
    async fn start() -> Self {
        Self::start_at(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await
    }

    async fn start_at(bind_addr: SocketAddr) -> Self {
        let listener = {
            let mut attempt = 0;
            loop {
                match TcpListener::bind(bind_addr).await {
                    Ok(listener) => break listener,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::AddrInUse && attempt < 20 =>
                    {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(err) => panic!("bind mock MQTT broker at {bind_addr}: {err}"),
                }
            }
        };
        let addr = listener.local_addr().expect("mock MQTT local_addr");
        let cancel = CancellationToken::new();
        let state = Arc::new(Mutex::new(MqttBrokerState::default()));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let active_clients = Arc::new(AtomicUsize::new(0));

        let task_cancel = cancel.clone();
        let task_state = state.clone();
        let task_connects = connect_count.clone();
        let task_active = active_clients.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let client_cancel = task_cancel.child_token();
                        let client_state = task_state.clone();
                        let client_connects = task_connects.clone();
                        let client_active = task_active.clone();
                        tokio::spawn(async move {
                            handle_mqtt_client(
                                stream,
                                client_cancel,
                                client_state,
                                client_connects,
                                client_active,
                            )
                            .await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            cancel,
            state,
            connect_count,
            active_clients,
        }
    }

    fn url(&self) -> String {
        format!("mqtt://127.0.0.1:{}", self.addr.port())
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn connect_count(&self) -> usize {
        self.connect_count.load(Ordering::SeqCst)
    }

    fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::SeqCst)
    }

    fn captured_topics(&self) -> Vec<String> {
        self.state.lock().unwrap().wire_topics.clone()
    }

    fn captured_payloads(&self) -> Vec<Vec<u8>> {
        self.state.lock().unwrap().wire_payloads.clone()
    }

    fn captured_passwords(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().connect_passwords.clone()
    }

    fn kill(&self) {
        self.cancel.cancel();
    }
}

impl Drop for MockMqttBroker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn handle_mqtt_client(
    stream: TcpStream,
    cancel: CancellationToken,
    state: Arc<Mutex<MqttBrokerState>>,
    connect_count: Arc<AtomicUsize>,
    active_clients: Arc<AtomicUsize>,
) {
    connect_count.fetch_add(1, Ordering::SeqCst);
    active_clients.fetch_add(1, Ordering::SeqCst);

    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let client_id = {
        let mut guard = state.lock().unwrap();
        let id = guard.next_client_id;
        guard.next_client_id += 1;
        guard.subscribers.insert(id, (HashSet::new(), tx.clone()));
        id
    };

    let write_cancel = cancel.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = write_cancel.cancelled() => break,
                maybe_bytes = rx.recv() => {
                    let Some(bytes) = maybe_bytes else { break; };
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                    let _ = writer.flush().await;
                }
            }
        }
    });

    let mut buf = BytesMut::with_capacity(4096);
    'conn: loop {
        let read_res = tokio::select! {
            _ = cancel.cancelled() => break 'conn,
            res = reader.read_buf(&mut buf) => res,
        };
        let Ok(n) = read_res else { break 'conn; };
        if n == 0 {
            break 'conn;
        }
        while let Ok(Some((packet, consumed))) = decode_packet(&buf) {
            let _ = buf.split_to(consumed);
            match packet {
                MqttPacket::Connect(params) => {
                    state
                        .lock()
                        .unwrap()
                        .connect_passwords
                        .push(params.password.clone());
                    if let Ok(ack) = encode_packet(&MqttPacket::ConnAck {
                        session_present: false,
                        return_code: 0,
                    }) {
                        let _ = tx.send(ack);
                    }
                }
                MqttPacket::Subscribe { packet_id, topics } => {
                    let mut codes = Vec::with_capacity(topics.len());
                    {
                        let mut guard = state.lock().unwrap();
                        for (topic, _) in &topics {
                            guard.wire_topics.push(topic.clone());
                            codes.push(0u8);
                        }
                        if let Some((subs, _)) = guard.subscribers.get_mut(&client_id) {
                            for (topic, _) in topics {
                                subs.insert(topic);
                            }
                        }
                    }
                    if let Ok(suback) = encode_packet(&MqttPacket::SubAck {
                        packet_id,
                        return_codes: codes,
                    }) {
                        let _ = tx.send(suback);
                    }
                }
                MqttPacket::Unsubscribe { packet_id, topics } => {
                    {
                        let mut guard = state.lock().unwrap();
                        if let Some((subs, _)) = guard.subscribers.get_mut(&client_id) {
                            for topic in topics {
                                subs.remove(&topic);
                            }
                        }
                    }
                    if let Ok(unsuback) = encode_packet(&MqttPacket::UnsubAck { packet_id }) {
                        let _ = tx.send(unsuback);
                    }
                }
                MqttPacket::Publish { topic, payload, .. } => {
                    let forward_bytes = encode_packet(&MqttPacket::Publish {
                        dup: false,
                        qos: 0,
                        retain: false,
                        topic: topic.clone(),
                        packet_id: None,
                        payload: payload.clone(),
                    })
                    .expect("encode fanout publish");
                    let targets: Vec<mpsc::UnboundedSender<Vec<u8>>> = {
                        let mut guard = state.lock().unwrap();
                        guard.wire_topics.push(topic.clone());
                        guard.wire_payloads.push(payload);
                        guard
                            .subscribers
                            .values()
                            .filter(|(subs, _)| subs.contains(&topic))
                            .map(|(_, sender)| sender.clone())
                            .collect()
                    };
                    for target in targets {
                        let _ = target.send(forward_bytes.clone());
                    }
                }
                MqttPacket::PingReq => {
                    if let Ok(resp) = encode_packet(&MqttPacket::PingResp) {
                        let _ = tx.send(resp);
                    }
                }
                MqttPacket::Disconnect => {
                    break 'conn;
                }
                _ => {}
            }
        }
    }

    state.lock().unwrap().subscribers.remove(&client_id);
    writer_task.abort();
    active_clients.fetch_sub(1, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Lightweight local async TCP Mock IRC Server (zero external crates)
// ---------------------------------------------------------------------------

struct IrcClientEntry {
    nick: String,
    channels: HashSet<String>,
    tx: mpsc::UnboundedSender<String>,
}

#[derive(Default)]
struct IrcServerState {
    next_id: usize,
    clients: HashMap<usize, IrcClientEntry>,
    wire_lines: Vec<String>,
    joined_channels: Vec<String>,
    pass_tokens: Vec<String>,
}

struct MockIrcServer {
    addr: SocketAddr,
    cancel: CancellationToken,
    state: Arc<Mutex<IrcServerState>>,
    connect_count: Arc<AtomicUsize>,
    active_clients: Arc<AtomicUsize>,
}

impl MockIrcServer {
    async fn start() -> Self {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind mock IRC server");
        let addr = listener.local_addr().expect("mock IRC local_addr");
        let cancel = CancellationToken::new();
        let state = Arc::new(Mutex::new(IrcServerState::default()));
        let connect_count = Arc::new(AtomicUsize::new(0));
        let active_clients = Arc::new(AtomicUsize::new(0));

        let task_cancel = cancel.clone();
        let task_state = state.clone();
        let task_connects = connect_count.clone();
        let task_active = active_clients.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let client_cancel = task_cancel.child_token();
                        let client_state = task_state.clone();
                        let client_connects = task_connects.clone();
                        let client_active = task_active.clone();
                        tokio::spawn(async move {
                            handle_irc_client(
                                stream,
                                client_cancel,
                                client_state,
                                client_connects,
                                client_active,
                            )
                            .await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            cancel,
            state,
            connect_count,
            active_clients,
        }
    }

    fn url(&self) -> String {
        format!("irc://127.0.0.1:{}", self.addr.port())
    }

    fn connect_count(&self) -> usize {
        self.connect_count.load(Ordering::SeqCst)
    }

    fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::SeqCst)
    }

    fn captured_lines(&self) -> Vec<String> {
        self.state.lock().unwrap().wire_lines.clone()
    }

    fn captured_channels(&self) -> Vec<String> {
        self.state.lock().unwrap().joined_channels.clone()
    }

    fn captured_passwords(&self) -> Vec<String> {
        self.state.lock().unwrap().pass_tokens.clone()
    }
}

impl Drop for MockIrcServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn handle_irc_client(
    stream: TcpStream,
    cancel: CancellationToken,
    state: Arc<Mutex<IrcServerState>>,
    connect_count: Arc<AtomicUsize>,
    active_clients: Arc<AtomicUsize>,
) {
    connect_count.fetch_add(1, Ordering::SeqCst);
    active_clients.fetch_add(1, Ordering::SeqCst);

    let (reader_half, mut writer_half) = stream.into_split();
    let mut reader = BufReader::new(reader_half);
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let client_id = {
        let mut guard = state.lock().unwrap();
        let id = guard.next_id;
        guard.next_id += 1;
        guard.clients.insert(
            id,
            IrcClientEntry {
                nick: String::new(),
                channels: HashSet::new(),
                tx: tx.clone(),
            },
        );
        id
    };

    let write_cancel = cancel.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = write_cancel.cancelled() => break,
                maybe_line = rx.recv() => {
                    let Some(line) = maybe_line else { break; };
                    if writer_half.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = writer_half.flush().await;
                }
            }
        }
    });

    let mut registered = false;
    let mut has_nick = false;
    let mut has_user = false;
    let mut current_nick = String::new();
    let mut line_buf = String::new();

    loop {
        line_buf.clear();
        let read_res = tokio::select! {
            _ = cancel.cancelled() => break,
            res = reader.read_line(&mut line_buf) => res,
        };
        let Ok(n) = read_res else { break; };
        if n == 0 {
            break;
        }
        let clean = line_buf.trim_end_matches(['\r', '\n']).to_owned();
        if clean.is_empty() {
            continue;
        }
        state.lock().unwrap().wire_lines.push(clean.clone());
        let Ok(parsed) = parse_line(&clean) else {
            continue;
        };
        match parsed.command {
            "PASS" => {
                if let Some(tok) = parsed.args.first() {
                    state.lock().unwrap().pass_tokens.push((*tok).to_owned());
                }
            }
            "NICK" => {
                if let Some(nick) = parsed.args.first() {
                    current_nick = (*nick).to_owned();
                    has_nick = true;
                    if let Some(entry) = state.lock().unwrap().clients.get_mut(&client_id) {
                        entry.nick = current_nick.clone();
                    }
                }
            }
            "USER" => {
                has_user = true;
            }
            "JOIN" => {
                if let Some(chan) = parsed.args.first() {
                    let channel = (*chan).to_owned();
                    {
                        let mut guard = state.lock().unwrap();
                        guard.joined_channels.push(channel.clone());
                        if let Some(entry) = guard.clients.get_mut(&client_id) {
                            entry.channels.insert(channel.clone());
                        }
                    }
                    let _ = tx.send(format!(":{current_nick}!u@h JOIN :{channel}\r\n"));
                    let _ = tx.send(format!(
                        ":mock.irc 366 {current_nick} {channel} :End of /NAMES list.\r\n"
                    ));
                }
            }
            "PRIVMSG" => {
                if let Some(chan) = parsed.args.first() {
                    let channel = (*chan).to_owned();
                    let relay_line = format!(
                        ":{current_nick}!u@h PRIVMSG {channel} :{}\r\n",
                        parsed.trailing
                    );
                    let targets: Vec<mpsc::UnboundedSender<String>> = {
                        let guard = state.lock().unwrap();
                        guard
                            .clients
                            .iter()
                            .filter(|(id, entry)| **id != client_id && entry.channels.contains(&channel))
                            .map(|(_, entry)| entry.tx.clone())
                            .collect()
                    };
                    for target in targets {
                        let _ = target.send(relay_line.clone());
                    }
                }
            }
            "PING" => {
                let tok = if !parsed.trailing.is_empty() {
                    parsed.trailing
                } else {
                    parsed.args.first().copied().unwrap_or("ok")
                };
                let _ = tx.send(format!(":mock.irc PONG mock.irc :{tok}\r\n"));
            }
            "PART" => {
                if let Some(chan) = parsed.args.first()
                    && let Some(entry) = state.lock().unwrap().clients.get_mut(&client_id)
                {
                    entry.channels.remove(*chan);
                }
            }
            "QUIT" => {
                break;
            }
            _ => {}
        }

        if !registered && has_nick && has_user {
            registered = true;
            let _ = tx.send(format!(":mock.irc 001 {current_nick} :Welcome\r\n"));
            let _ = tx.send(format!(
                ":mock.irc 005 {current_nick} NICKLEN=16 SAFERATE=10 :are supported\r\n"
            ));
        }
    }

    state.lock().unwrap().clients.remove(&client_id);
    writer_task.abort();
    active_clients.fetch_sub(1, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

fn test_side_channel_key() -> (NetworkId, SideChannelKey) {
    let network_id = NetworkId {
        root: VerifyingKeyId::from_bytes([0xa1; 32]),
        genesis: DigestId::from_bytes([0xb2; 32]),
    };
    let secret = AdmissionSecret::from_saved([0xc3; 32]);
    let key = SideChannelKey::from_network_id(&network_id, &secret, 1);
    (network_id, key)
}

fn sample_contact(sender_byte: u8, port: u16) -> ContactPayload {
    ContactPayload {
        kind: ContactMessageKind::Offer,
        sender: NodeId::from_bytes([sender_byte; 32]),
        target: None,
        direct_addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)), port)],
        relay_urls: vec!["https://relay.example.invalid".into()],
        nonce: [sender_byte; 16],
        issued_at_ms: 1_700_000_000_000,
        opaque_hint: b"hint-opaque-bytes".to_vec(),
    }
}

fn fast_listener_config() -> ContactListenerConfig {
    ContactListenerConfig {
        residency_enabled: true,
        backoff_schedule: vec![
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
        ],
        keep_alive: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_secs(2),
        irc_profile: IrcProfile {
            pacing_ms: 5,
            assembly_ttl_ms: 4_000,
            queue_ttl_ms: 4_000,
            attempt_ms: 10_000,
        },
        target_node: None,
        tls_config: None,
    }
}

fn fast_dial_config() -> SideChannelDialConfig {
    SideChannelDialConfig {
        keep_alive: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        irc_profile: IrcProfile {
            pacing_ms: 5,
            assembly_ttl_ms: 4_000,
            queue_ttl_ms: 4_000,
            attempt_ms: 10_000,
        },
        tls_config: None,
    }
}

async fn wait_status(
    rx: &mut watch::Receiver<ContactListenerStatus>,
    timeout: Duration,
    predicate: impl Fn(&ContactListenerStatus) -> bool,
) -> ContactListenerStatus {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let current = rx.borrow().clone();
        if predicate(&current) {
            return current;
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for status; last status: {current:?}"
        );
        tokio::time::timeout(rem, rx.changed())
            .await
            .expect("status watch timeout")
            .expect("status watch closed");
    }
}

// ---------------------------------------------------------------------------
// Integration tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn encrypted_contact_delivery_over_mqtt_and_irc_hides_plaintext_on_wire() {
    let (network_id, key) = test_side_channel_key();
    let mqtt = MockMqttBroker::start().await;
    let irc = MockIrcServer::start().await;

    let mqtt_custom = vec![CustomNodeSpec {
        id: "local-mqtt".into(),
        url: mqtt.url(),
        label: Some("Local MQTT".into()),
        auth_token: Some(LocalApiSecret::from("mqtt-secret-token".to_owned())),
        capabilities: BTreeSet::from([CustomNodeCapability::Signaling]),
    }];
    let mqtt_rules = vec![SignalingRule {
        kind: SignalingTransportKind::Mqtt,
        url: Some(mqtt.url()),
        enabled: true,
    }];

    // (a) Encrypted MQTT contact delivery + zero plaintext on wire.
    let mut mqtt_listener =
        OrderedContactListener::spawn(mqtt_rules.clone(), mqtt_custom.clone(), key.clone(), fast_listener_config());
    let mut mqtt_status = mqtt_listener.subscribe_status();
    wait_status(&mut mqtt_status, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Mqtt)
    })
    .await;

    let payload = sample_contact(0x7e, 51820);
    let breaker = SideChannelCircuitBreaker::new();
    let outcome = send_ordered_side_channel_contact(
        &mqtt_rules,
        &mqtt_custom,
        &key,
        None,
        &payload,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("MQTT contact send");
    assert_eq!(outcome.kind, SideChannelKind::Mqtt);
    assert_eq!(outcome.attempts, 1);

    let received = tokio::time::timeout(Duration::from_secs(3), mqtt_listener.recv())
        .await
        .expect("MQTT receive timeout")
        .expect("MQTT contact");
    assert_eq!(received.via_kind, SideChannelKind::Mqtt);
    assert_eq!(received.payload, payload);

    let net_root_hex = network_id.root.to_string();
    let net_gen_hex = network_id.genesis.to_string();
    let sender_hex = payload.sender.to_string();
    for topic in mqtt.captured_topics() {
        assert!(!topic.contains(&net_root_hex), "plaintext NetworkId root in MQTT topic");
        assert!(!topic.contains(&net_gen_hex), "plaintext NetworkId genesis in MQTT topic");
        assert!(!topic.contains(&sender_hex), "plaintext NodeId in MQTT topic");
        assert!(!topic.contains("198.51.100.42"), "plaintext SocketAddr in MQTT topic");
    }
    for wire_payload in mqtt.captured_payloads() {
        let text = String::from_utf8_lossy(&wire_payload);
        assert!(!text.contains(&sender_hex), "plaintext NodeId in MQTT payload");
        assert!(!text.contains("198.51.100.42"), "plaintext SocketAddr in MQTT payload");
        assert!(!text.contains("51820"), "plaintext port in MQTT payload");
        assert!(!text.contains("relay.example.invalid"), "plaintext relay URL in MQTT payload");
    }
    assert!(
        mqtt.captured_passwords()
            .iter()
            .any(|pw| pw.as_deref() == Some("mqtt-secret-token")),
        "custom MQTT auth_token must be passed on CONNECT"
    );
    mqtt_listener.shutdown().await;

    // (b) Encrypted IRC contact delivery + zero plaintext on wire.
    let irc_custom = vec![CustomNodeSpec {
        id: "local-irc".into(),
        url: irc.url(),
        label: Some("Local IRC".into()),
        auth_token: Some(LocalApiSecret::from("irc-pass-token".to_owned())),
        capabilities: BTreeSet::from([CustomNodeCapability::Signaling]),
    }];
    let irc_rules = vec![SignalingRule {
        kind: SignalingTransportKind::Irc,
        url: Some(irc.url()),
        enabled: true,
    }];
    let mut irc_listener =
        OrderedContactListener::spawn(irc_rules.clone(), irc_custom.clone(), key.clone(), fast_listener_config());
    let mut irc_status = irc_listener.subscribe_status();
    wait_status(&mut irc_status, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Irc)
    })
    .await;

    let irc_payload = sample_contact(0x5b, 44331);
    let irc_sender_hex = irc_payload.sender.to_string();
    let irc_outcome = send_ordered_side_channel_contact(
        &irc_rules,
        &irc_custom,
        &key,
        None,
        &irc_payload,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("IRC contact send");
    assert_eq!(irc_outcome.kind, SideChannelKind::Irc);

    let irc_received = tokio::time::timeout(Duration::from_secs(3), irc_listener.recv())
        .await
        .expect("IRC receive timeout")
        .expect("IRC contact");
    assert_eq!(irc_received.via_kind, SideChannelKind::Irc);
    assert_eq!(irc_received.payload, irc_payload);

    for chan in irc.captured_channels() {
        assert!(!chan.contains(&net_root_hex), "plaintext NetworkId root in IRC channel");
        assert!(!chan.contains(&net_gen_hex), "plaintext NetworkId genesis in IRC channel");
        assert!(!chan.contains(&irc_sender_hex), "plaintext NodeId in IRC channel");
    }
    for line in irc.captured_lines() {
        assert!(!line.contains(&irc_sender_hex), "plaintext NodeId in IRC wire line");
        assert!(!line.contains("198.51.100.42"), "plaintext IP in IRC wire line");
        assert!(!line.contains("44331"), "plaintext port in IRC wire line");
        assert!(!line.contains("relay.example.invalid"), "plaintext relay URL in IRC wire line");
    }
    assert!(
        irc.captured_passwords().iter().any(|p| p == "irc-pass-token"),
        "custom IRC auth_token must be passed via PASS"
    );
    irc_listener.shutdown().await;
}

#[tokio::test]
async fn responder_stays_resident_only_on_priority_one_when_healthy() {
    let (_, key) = test_side_channel_key();
    let mqtt = MockMqttBroker::start().await;
    let irc = MockIrcServer::start().await;

    let rules = vec![
        SignalingRule {
            kind: SignalingTransportKind::IrohRelay,
            url: Some("https://relay.n0.iroh.link".into()),
            enabled: true,
        },
        SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some(mqtt.url()),
            enabled: true,
        },
        SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(irc.url()),
            enabled: true,
        },
    ];

    let mut listener =
        OrderedContactListener::spawn(rules.clone(), Vec::new(), key.clone(), fast_listener_config());
    let mut status_rx = listener.subscribe_status();
    let status = wait_status(&mut status_rx, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
    })
    .await;
    assert_eq!(
        status.active_rule.as_ref().map(|r| r.kind),
        Some(SideChannelKind::Mqtt)
    );
    assert_eq!(mqtt.active_clients(), 1);
    assert_eq!(irc.connect_count(), 0, "priority #2 IRC must not be connected while #1 MQTT is healthy");
    assert_eq!(irc.active_clients(), 0);

    let payload = sample_contact(0x11, 41001);
    let breaker = SideChannelCircuitBreaker::new();
    let outcome = send_ordered_side_channel_contact(
        &rules,
        &[],
        &key,
        None,
        &payload,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("send over priority #1 MQTT");
    assert_eq!(outcome.kind, SideChannelKind::Mqtt);
    assert_eq!(outcome.attempts, 1);

    let received = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .expect("receive timeout")
        .expect("contact");
    assert_eq!(received.payload, payload);
    assert_eq!(irc.connect_count(), 0);

    listener.shutdown().await;
}

#[tokio::test]
async fn killing_priority_one_fails_over_responder_and_initiator_and_fails_back() {
    let (_, key) = test_side_channel_key();
    let mqtt = MockMqttBroker::start().await;
    let mqtt_addr = mqtt.addr();
    let mqtt_url = mqtt.url();
    let irc = MockIrcServer::start().await;

    let rules = vec![
        SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some(mqtt_url.clone()),
            enabled: true,
        },
        SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(irc.url()),
            enabled: true,
        },
    ];

    let mut listener = OrderedContactListener::spawn(
        rules.clone(),
        Vec::new(),
        key.clone(),
        fast_listener_config(),
    );
    let mut status_rx = listener.subscribe_status();
    wait_status(&mut status_rx, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Mqtt)
    })
    .await;
    assert_eq!(irc.connect_count(), 0);

    // Kill priority #1 broker -> responder must immediately fail over to priority #2 IRC.
    mqtt.kill();
    drop(mqtt);

    let failed_over = wait_status(&mut status_rx, Duration::from_secs(4), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Irc)
            && s.failovers >= 1
    })
    .await;
    assert_eq!(failed_over.active_rule.unwrap().kind, SideChannelKind::Irc);
    assert_eq!(irc.active_clients(), 1);

    // Initiator tries priority #1 MQTT (fails, sets cooldown) -> fails over to priority #2 IRC.
    let breaker = SideChannelCircuitBreaker::with_schedule(vec![Duration::from_secs(30)]);
    let payload1 = sample_contact(0x22, 42001);
    let out1 = send_ordered_side_channel_contact(
        &rules,
        &[],
        &key,
        None,
        &payload1,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("initiator failover to IRC");
    assert_eq!(out1.kind, SideChannelKind::Irc);
    assert_eq!(out1.attempts, 2);
    assert!(breaker.is_in_cooldown(SideChannelKind::Mqtt, &mqtt_url));

    let recv1 = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .expect("IRC recv1 timeout")
        .expect("contact 1");
    assert_eq!(recv1.via_kind, SideChannelKind::Irc);
    assert_eq!(recv1.payload, payload1);

    // Second initiator send skips MQTT in cooldown and succeeds on IRC in 1 attempt.
    let payload2 = sample_contact(0x23, 42002);
    let out2 = send_ordered_side_channel_contact(
        &rules,
        &[],
        &key,
        None,
        &payload2,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("initiator skips cooled-down MQTT");
    assert_eq!(out2.kind, SideChannelKind::Irc);
    assert_eq!(out2.attempts, 1);

    let recv2 = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .expect("IRC recv2 timeout")
        .expect("contact 2");
    assert_eq!(recv2.payload, payload2);

    // Bring priority #1 MQTT back on the same port -> responder probes after cooldown and fails back!
    let mqtt_recovered = MockMqttBroker::start_at(mqtt_addr).await;
    let failed_back = wait_status(&mut status_rx, Duration::from_secs(4), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Mqtt)
            && s.failbacks >= 1
    })
    .await;
    assert_eq!(failed_back.active_rule.unwrap().kind, SideChannelKind::Mqtt);
    assert_eq!(mqtt_recovered.active_clients(), 1);

    // Give the mock IRC task a brief tick to observe QUIT/EOF and decrement active_clients.
    for _ in 0..20 {
        if irc.active_clients() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(irc.active_clients(), 0, "backup IRC session must close after MQTT failback");

    listener.shutdown().await;
}

#[tokio::test]
async fn live_update_rules_switches_residency_and_disables_all() {
    let (_, key) = test_side_channel_key();
    let mqtt = MockMqttBroker::start().await;
    let irc = MockIrcServer::start().await;

    let mqtt_first = vec![
        SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some(mqtt.url()),
            enabled: true,
        },
        SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(irc.url()),
            enabled: true,
        },
    ];

    let mut listener =
        OrderedContactListener::spawn(mqtt_first, Vec::new(), key.clone(), fast_listener_config());
    let mut status_rx = listener.subscribe_status();
    wait_status(&mut status_rx, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Mqtt)
    })
    .await;
    assert_eq!(mqtt.active_clients(), 1);
    assert_eq!(irc.active_clients(), 0);

    // Hot-update: swap priority so IRC is #1 and MQTT is #2.
    let irc_first = vec![
        SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(irc.url()),
            enabled: true,
        },
        SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some(mqtt.url()),
            enabled: true,
        },
    ];
    listener
        .update_rules(irc_first.clone(), Vec::new())
        .await
        .expect("hot-update to IRC first");

    wait_status(&mut status_rx, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Resident
            && s.active_rule.as_ref().is_some_and(|r| r.kind == SideChannelKind::Irc)
    })
    .await;
    for _ in 0..20 {
        if mqtt.active_clients() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(mqtt.active_clients(), 0);
    assert_eq!(irc.active_clients(), 1);

    let payload = sample_contact(0x44, 44001);
    let breaker = SideChannelCircuitBreaker::new();
    let outcome = send_ordered_side_channel_contact(
        &irc_first,
        &[],
        &key,
        None,
        &payload,
        &breaker,
        &fast_dial_config(),
    )
    .await
    .expect("send over newly prioritized IRC");
    assert_eq!(outcome.kind, SideChannelKind::Irc);

    let recv = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .expect("IRC recv timeout")
        .expect("contact");
    assert_eq!(recv.via_kind, SideChannelKind::Irc);
    assert_eq!(recv.payload, payload);

    // Hot-update: toggle all side-channels OFF -> responder tears down and idles cleanly.
    let all_disabled = vec![
        SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(irc.url()),
            enabled: false,
        },
        SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some(mqtt.url()),
            enabled: false,
        },
    ];
    listener
        .update_rules(all_disabled, Vec::new())
        .await
        .expect("hot-update disable all");

    let idle = wait_status(&mut status_rx, Duration::from_secs(3), |s| {
        s.phase == ContactListenerPhase::Idle && s.active_rule.is_none()
    })
    .await;
    assert_eq!(idle.rules_count, 0);
    for _ in 0..20 {
        if irc.active_clients() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(irc.active_clients(), 0);
    assert_eq!(mqtt.active_clients(), 0);

    listener.shutdown().await;
}
