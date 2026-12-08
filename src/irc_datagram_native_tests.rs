use crate::irc_datagram::{Profile, Reassembly};

#[tokio::test]
async fn native_saferate_sends_a_complete_datagram_without_the_fallback_wait() {
    native_saferate_fragment_burst(false).await;
}

#[tokio::test]
async fn native_late_saferate_wakes_a_pending_fallback_fragment_wait() {
    native_saferate_fragment_burst(true).await;
}

async fn native_saferate_fragment_burst(advertise_after_first: bool) {
    use crate::{
        irc_datagram::{IrcFacility, address},
        irc_transport::IrcTransport,
    };
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let channel = "#owned-saferate";
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let nick = lines.next_line().await.unwrap().unwrap()[5..].to_string();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("USER ")
        );
        let token = if advertise_after_first {
            ""
        } else {
            "SAFERATE"
        };
        write.write_all(format!(":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 {token} :supported\r\n").as_bytes()).await.unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            format!("JOIN {channel}")
        );
        write.write_all(format!(":{nick}!~u@localhost JOIN :{channel}\r\n:fixture 366 {nick} {channel} :names complete\r\n").as_bytes()).await.unwrap();
        let first = lines.next_line().await.unwrap().unwrap();
        if advertise_after_first {
            write
                .write_all(format!(":fixture 005 {nick} SAFERATE :updated\r\n").as_bytes())
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_millis(400), async {
            let mut assembly = Reassembly::new(Profile::slow()).unwrap();
            let prefix = format!("PRIVMSG {channel} :");
            assert!(
                assembly
                    .receive(first.strip_prefix(&prefix).unwrap(), [2; 16], 0)
                    .is_none()
            );
            for _ in 1..10 {
                let line = lines.next_line().await.unwrap().unwrap();
                let body = line.strip_prefix(&format!("PRIVMSG {channel} :")).unwrap();
                if let Some((_, bytes)) = assembly.receive(body, [2; 16], 0) {
                    return bytes;
                }
            }
            panic!("bounded Base64 fragments must deliver the complete 1200-byte datagram");
        })
        .await
    });
    let facility = IrcFacility {
        logical_id: "owned-native-saferate".into(),
        native_url: format!("irc://{server}/"),
        wss_url: "wss://localhost:1/webirc".into(),
        channel: channel.into(),
    };
    let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
    let datagrams = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    datagrams
        .send(
            &address(facility.service_tag().unwrap(), [2; 16]),
            &[90; 1200],
        )
        .await
        .unwrap();
    let delivered = peer.await.unwrap();
    transport.close();
    tokio::time::timeout(Duration::from_secs(2), async {
        while transport.traffic().snapshot()["driver_active"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        delivered.expect("SAFERATE must remove the configured 600 ms fragment wait"),
        vec![90; 1200]
    );
    assert!(datagrams.local_addresses().is_empty());
}
#[tokio::test]
async fn native_ping_overtakes_a_slow_fragment_queue_and_cancel_retires_the_driver() {
    use crate::{
        irc_datagram::{IrcFacility, address},
        irc_transport::IrcTransport,
    };
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let channel = "#owned-ping";
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let nick = lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .strip_prefix("NICK ")
            .unwrap()
            .to_string();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("USER ")
        );
        write
            .write_all(
                format!(
                    ":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 :supported\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            format!("JOIN {channel}")
        );
        write.write_all(format!(":{nick}!~u@localhost JOIN :{channel}\r\n:fixture 366 {nick} {channel} :names done\r\n").as_bytes()).await.unwrap();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("PRIVMSG ")
        );
        let at = tokio::time::Instant::now();
        write
            .write_all(b"PING :owned-pacing-check\r\n")
            .await
            .unwrap();
        let pong = tokio::time::timeout(Duration::from_millis(500), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pong, "PONG :owned-pacing-check");
        assert!(at.elapsed() < Duration::from_millis(500));
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.starts_with("QUIT ") {
                return;
            }
        }
        panic!("native cancellation must send owned-channel PART and QUIT");
    });
    let facility = IrcFacility {
        logical_id: "owned-native-ping".into(),
        native_url: format!("irc://{server}/"),
        wss_url: "wss://localhost:1/webirc".into(),
        channel: channel.into(),
    };
    let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
    let datagrams = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    datagrams
        .send(
            &address(facility.service_tag().unwrap(), [2; 16]),
            &[90; 1200],
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while transport.traffic().snapshot()["protocol"]["pong_sent"] != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    transport.close();
    assert!(datagrams.local_addresses().is_empty());
    assert!(transport.wait_ready().await.is_err());
    assert!(
        datagrams
            .send(
                &address(facility.service_tag().unwrap(), [2; 16]),
                &[90; 1200]
            )
            .await
            .is_err()
    );

    tokio::time::timeout(Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while transport.traffic().snapshot()["driver_active"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(transport.traffic().pending_assemblies(), 0);
    assert_eq!(
        transport.traffic().snapshot()["protocol"]["queue_pending"],
        0
    );
    assert_eq!(transport.traffic().sent_packets(), 0);
}
#[tokio::test]
async fn native_whole_attempt_deadline_closes_a_silent_registration_and_clears_pending() {
    use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
    use std::time::Duration;
    use tokio::{io::AsyncReadExt, net::TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes).await.unwrap();
        assert!(!bytes.is_empty());
    });
    let facility = IrcFacility {
        logical_id: "owned-deadline".into(),
        native_url: format!("irc://{server}/"),
        wss_url: "wss://localhost:1/webirc".into(),
        channel: "#owned".into(),
    };
    let mut profile = Profile::slow();
    profile.attempt_ms = 200;
    let transport = IrcTransport::from_facility(&facility, &[], profile, None).unwrap();
    let mut datagrams = transport.bind_datagrams().unwrap();
    assert!(transport.wait_ready().await.is_err());
    assert!(datagrams.receive().await.is_err());
    assert!(datagrams.local_addresses().is_empty());
    tokio::time::timeout(Duration::from_secs(1), peer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transport.traffic().snapshot()["driver_active"], 0);
    assert_eq!(transport.traffic().pending_assemblies(), 0);
    assert_eq!(
        transport.traffic().snapshot()["protocol"]["queue_pending"],
        0
    );
    assert!(
        transport.traffic().snapshot()["protocol"]["failure"]
            .as_str()
            .unwrap()
            .contains("whole attempt deadline")
    );
}

#[tokio::test]
async fn dropping_during_tls_startup_retires_the_socket_without_waiting_for_its_timeout() {
    use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
    use std::time::Duration;
    use tokio::{io::AsyncReadExt, net::TcpListener, sync::oneshot};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let (connected, accepted) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        connected.send(()).unwrap();
        let mut data = Vec::new();
        socket.read_to_end(&mut data).await.unwrap();
    });
    let facility = IrcFacility {
        logical_id: "owned-tls-cancel".into(),
        native_url: format!("ircs://{server}/"),
        wss_url: "wss://localhost:1/webirc".into(),
        channel: "#owned".into(),
    };
    let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
    let datagrams = transport.bind_datagrams().unwrap();
    accepted.await.unwrap();
    assert!(datagrams.local_addresses().is_empty());
    drop(datagrams);
    tokio::time::timeout(Duration::from_millis(500), peer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transport.traffic().snapshot()["driver_active"], 0);
    assert_eq!(
        transport.traffic().snapshot()["protocol"]["qualification"]["ready"],
        false
    );
}

#[tokio::test]
async fn immediate_rebind_keeps_the_new_route_ready_when_the_old_driver_retires() {
    use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            workers.push(tokio::spawn(async move{
                let(read,mut write)=socket.into_split();let mut lines=BufReader::new(read).lines();
                let nick=lines.next_line().await.unwrap().unwrap().strip_prefix("NICK ").unwrap().to_string();
                assert!(lines.next_line().await.unwrap().unwrap().starts_with("USER "));
                write.write_all(format!(":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 :supported\r\n").as_bytes()).await.unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(),"JOIN #owned");
                write.write_all(format!(":{nick}!~u@localhost JOIN :#owned\r\n:fixture 366 {nick} #owned :names done\r\n").as_bytes()).await.unwrap();
                while let Some(line)=lines.next_line().await.unwrap(){if line.starts_with("QUIT "){break;}}
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
    });
    let facility = IrcFacility {
        logical_id: "owned-rebind".into(),
        native_url: format!("irc://{server}/"),
        wss_url: "wss://localhost:1/webirc".into(),
        channel: "#owned".into(),
    };
    let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
    let first = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    let old = first.local_addresses()[0].clone();
    drop(first);
    let second = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    let current = second.local_addresses()[0].clone();
    assert_ne!(old, current);
    tokio::time::timeout(Duration::from_secs(1), async {
        while transport.traffic().snapshot()["driver_active"] != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let report = transport.traffic().snapshot();
    assert!(report["protocol"]["withdraw_ms"].is_null());
    assert_eq!(report["protocol"]["qualification"]["ready"], true);
    assert_eq!(second.local_addresses(), vec![current]);
    drop(second);
    tokio::time::timeout(Duration::from_secs(1), peer)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while transport.traffic().snapshot()["driver_active"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
