use crate::{
    Discoverer, Peer,
    guardian::AdvertisementUpdate,
    socket::{Mode, Sockets},
    updater,
};
use acto::{AcTokioRuntime, ActoCell, ActoInput, ActoRef};
use hickory_proto::{
    op::{Message, MessageType, OpCode, Query},
    rr::{
        DNSClass, Name, RData, Record, RecordType,
        rdata::{self, TXT},
    },
};
use rand::{RngExt, rng};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    str::FromStr,
    time::Duration,
};

const RESPONSE_DELAY: Duration = Duration::from_millis(100);

// In mDNS, TTL zero withdraws a record (RFC 6762 §10.1). Live responses
// use upstream's 120-second TTL; swarm peer expiration is independent.
const ANNOUNCE_TTL_SECS: u32 = 120;

pub enum MdnsMsg {
    QueryV4,
    QueryV6,
    Response(BTreeMap<String, Peer>),
    Refresh,
    SizeUpdate(usize),
    Update(AdvertisementUpdate),
}

// Keep the interactive cadence for startup, network changes, and explicit
// refreshes (4 fast rounds at `tau`), then exponentially back off up to
// `steady_max_interval` regardless of swarm size. Incoming questions from
// legacy listeners still receive normal passive responses.
fn query_interval(tau: Duration, steady_max_interval: Duration, quiet: usize) -> Duration {
    let steady_cap = steady_max_interval.max(tau);
    if steady_cap <= tau || quiet < 4 {
        return tau;
    }
    let shift = (quiet - 3).min(30) as u32;
    let factor = 1u32 << shift;
    tau.saturating_mul(factor).min(steady_cap)
}

pub async fn sender(
    mut ctx: ActoCell<MdnsMsg, AcTokioRuntime>,
    sockets: Sockets,
    updater: ActoRef<updater::Input>,
    mut discoverer: Discoverer,
    service_name: Name,
) {
    let tau = discoverer.tau;
    let steady_max_interval = discoverer.effective_steady_max_interval();
    let phi = discoverer.phi;
    let cutoff = (tau.as_secs_f32() * phi).ceil() as u32;

    let query = make_query(&service_name);
    let mut response = make_response(&discoverer, &service_name);

    let mut quiet = 0usize;
    let mut refresh = false;

    updater.send(updater::Input::SizeSubscription(
        ctx.me().contramap(MdnsMsg::SizeUpdate),
    ));

    let mut swarm_size = 1;
    let mut extra_delay = Duration::ZERO;
    let mut has_responded = false;

    loop {
        let interval = query_interval(tau, steady_max_interval, quiet);
        let jitter = rng().random_range(0..1_000_000u32);
        let delay = interval + tau * swarm_size as u32 / 10 / 1_000_000 * jitter;
        let timeout = tokio::time::sleep(delay);
        tokio::pin!(timeout);
        let mode = loop {
            if refresh {
                refresh = false;
                quiet = 0;
                sockets.send_msg(&query, Mode::Any).await;
                break Mode::Any;
            }
            let msg = tokio::select! {
                biased;
                _ = &mut timeout => {
                    sockets.send_msg(&query, Mode::Any).await;
                    quiet = quiet.saturating_add(1);
                    break Mode::Any;
                }
                msg = ctx.recv() => msg,
            };
            let ActoInput::Message(msg) = msg else { return };
            match msg {
                MdnsMsg::QueryV4 => break Mode::V4,
                MdnsMsg::QueryV6 => break Mode::V6,
                MdnsMsg::Response(resp) => {
                    updater.send(updater::Input::Peers(resp));
                }
                MdnsMsg::SizeUpdate(size) => {
                    if size != swarm_size {
                        quiet = 0;
                        swarm_size = size;
                    }
                }
                MdnsMsg::Refresh => refresh = true,
                MdnsMsg::Update(msg) => {
                    handle_advertisement_update(
                        &mut discoverer,
                        &service_name,
                        &sockets,
                        &mut response,
                        &mut quiet,
                        msg,
                    )
                    .await;
                    // Coalesce a burst of address and TXT changes.
                    timeout
                        .as_mut()
                        .reset(tokio::time::Instant::now() + RESPONSE_DELAY);
                }
            }
        };

        // for fairness: if we have sent and the swarm is large, delay some more
        if has_responded {
            extra_delay = RESPONSE_DELAY * (swarm_size as u32 / cutoff).min(10);
        } else {
            extra_delay = extra_delay.checked_sub(RESPONSE_DELAY).unwrap_or_default();
        }
        let interval = RESPONSE_DELAY * swarm_size as u32 / cutoff;
        let delay = interval / 1_000_000 * rng().random_range(0..1_000_000u32) + extra_delay;
        let timeout = tokio::time::sleep(delay);
        tokio::pin!(timeout);
        let mut responders = BTreeSet::new();
        has_responded = false;
        loop {
            let msg = tokio::select! {
                biased;
                _ = &mut timeout => {
                    if let Some(response) = &response {
                        sockets.send_msg(response, mode).await;
                        has_responded = true;
                    }
                    break;
                }
                msg = ctx.recv() => msg,
            };
            let ActoInput::Message(msg) = msg else { return };
            match msg {
                MdnsMsg::Response(resp) => {
                    responders.extend(
                        resp.iter()
                            .filter(|(_, peer)| !peer.is_expiry())
                            .map(|(id, _)| id.clone()),
                    );
                    updater.send(updater::Input::Peers(resp));
                    if responders.len() >= cutoff as usize {
                        break;
                    }
                }
                MdnsMsg::SizeUpdate(size) => {
                    if swarm_size != size {
                        swarm_size = size;
                        quiet = 0;
                    }
                }
                MdnsMsg::Update(msg) => {
                    handle_advertisement_update(
                        &mut discoverer,
                        &service_name,
                        &sockets,
                        &mut response,
                        &mut quiet,
                        msg,
                    )
                    .await;
                }
                MdnsMsg::Refresh => refresh = true,
                MdnsMsg::QueryV4 | MdnsMsg::QueryV6 => {}
            }
        }
    }
}

async fn handle_advertisement_update(
    discoverer: &mut Discoverer,
    service_name: &Name,
    sockets: &Sockets,
    response: &mut Option<Message>,
    quiet: &mut usize,
    msg: AdvertisementUpdate,
) {
    let (send_goodbye, ack, msg) = match msg {
        AdvertisementUpdate::RemoveAll => (true, None, AdvertisementUpdate::RemoveAll),
        AdvertisementUpdate::RemoveAllAck(tx) => (true, Some(tx), AdvertisementUpdate::RemoveAll),
        other => (false, None, other),
    };
    let prev_response = response.take();
    *response = update_response(discoverer, service_name, msg);
    if send_goodbye {
        if let Some(goodbye) = prev_response.and_then(make_goodbye) {
            sockets.send_msg(&goodbye, Mode::Any).await;
        }
    }
    if let Some(ack) = ack {
        let _ = ack.send(());
    }
    *quiet = 0;
}

fn make_query(service_name: &Name) -> Message {
    let mut msg = Message::new(0, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_query_class(DNSClass::IN);
    query.set_query_type(RecordType::PTR);
    query.set_name(service_name.clone());
    msg.add_query(query);
    msg
}

/// Builds an RFC 6762 §10.1 goodbye packet (TTL = 0) withdrawing all records
/// from a previously announced non-empty response.
fn make_goodbye(mut response: Message) -> Option<Message> {
    if response.answers.is_empty() {
        return None;
    }
    for record in response.answers.iter_mut().chain(&mut response.additionals) {
        record.ttl = 0;
    }
    Some(response)
}

fn make_response(discoverer: &Discoverer, service_name: &Name) -> Option<Message> {
    if let Some(peer) = discoverer
        .peers
        .get(&discoverer.peer_id)
        .filter(|peer| !peer.addrs.is_empty() || !peer.txt.is_empty())
    {
        let mut msg = Message::new(0, MessageType::Response, OpCode::Query);
        msg.metadata.authoritative = true;

        let my_srv_name = Name::from_str(&discoverer.peer_id)
            .expect("PeerId was checked in spawn()")
            .append_domain(service_name)
            .expect("was checked in spawn()");

        // DNS-SD browsers enumerate instances via a PTR under the service
        // type. Do not list a peer without a resolvable SRV and address.
        if !peer.addrs.is_empty() {
            msg.add_answer(Record::from_rdata(
                service_name.clone(),
                ANNOUNCE_TTL_SECS,
                RData::PTR(rdata::PTR(my_srv_name.clone())),
            ));
        }

        let mut srv_map = BTreeMap::new();
        for (ip, port) in &peer.addrs {
            srv_map.entry(*port).or_insert_with(Vec::new).push(*ip);
        }

        for (port, addrs) in srv_map {
            let target = Name::from_str(&format!("{}-{}.local.", discoverer.peer_id, port))
                .expect("PeerId was checked in spawn()");
            msg.add_answer(Record::from_rdata(
                my_srv_name.clone(),
                ANNOUNCE_TTL_SECS,
                RData::SRV(rdata::SRV::new(0, 0, port, target.clone())),
            ));
            for addr in addrs {
                match addr {
                    IpAddr::V4(addr) => {
                        msg.add_additional(Record::from_rdata(
                            target.clone(),
                            ANNOUNCE_TTL_SECS,
                            RData::A(rdata::A::from(addr)),
                        ));
                    }
                    IpAddr::V6(addr) => {
                        msg.add_additional(Record::from_rdata(
                            target.clone(),
                            ANNOUNCE_TTL_SECS,
                            RData::AAAA(rdata::AAAA::from(addr)),
                        ));
                    }
                }
            }
        }
        if !peer.txt.is_empty() {
            let parts = peer
                .txt
                .iter()
                .filter_map(|(k, v)| {
                    if k.is_empty() {
                        None
                    } else {
                        Some(match v {
                            None => k.to_string(),
                            Some(v) => format!("{k}={v}"),
                        })
                    }
                })
                .collect();
            let rdata = TXT::new(parts);
            let record = Record::from_rdata(my_srv_name, ANNOUNCE_TTL_SECS, RData::TXT(rdata));
            msg.add_answer(record);
        }
        Some(msg)
    } else {
        tracing::info!("no addresses for peer, not announcing");
        None
    }
}

fn update_response(
    discoverer: &mut Discoverer,
    service_name: &Name,
    msg: AdvertisementUpdate,
) -> Option<Message> {
    match msg {
        AdvertisementUpdate::RemoveAll | AdvertisementUpdate::RemoveAllAck(_) => {
            discoverer.peers.remove(&discoverer.peer_id);
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::ReplaceAddrs(port_addrs) => {
            let mut new_addrs = Vec::new();
            for (port, addrs) in port_addrs {
                for addr in addrs {
                    new_addrs.push((addr, port));
                }
            }
            new_addrs.sort_unstable();
            new_addrs.dedup();
            if new_addrs.is_empty() {
                if let Some(peer) = discoverer.peers.get_mut(&discoverer.peer_id) {
                    peer.addrs.clear();
                    if peer.txt.is_empty() {
                        discoverer.peers.remove(&discoverer.peer_id);
                    }
                }
            } else {
                let peer = discoverer
                    .peers
                    .entry(discoverer.peer_id.clone())
                    .or_insert_with(Peer::new);
                peer.addrs = new_addrs;
            }
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::RemovePort(port) => {
            if let Some(peers) = discoverer.peers.get_mut(&discoverer.peer_id) {
                peers.addrs.retain(|(_, p)| *p != port);
            }
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::RemoveAddr(addr) => {
            if let Some(peers) = discoverer.peers.get_mut(&discoverer.peer_id) {
                peers.addrs.retain(|(a, _)| *a != addr);
            }
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::AddAddr(port, addrs) => {
            let peer = discoverer
                .peers
                .entry(discoverer.peer_id.clone())
                .or_insert_with(Peer::new);
            for addr in addrs {
                peer.addrs.push((addr, port));
                peer.addrs.sort_unstable();
                peer.addrs.dedup();
            }
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::SetTxt(key, value) => {
            let peer = discoverer
                .peers
                .entry(discoverer.peer_id.clone())
                .or_insert_with(Peer::new);
            peer.txt.insert(key, value);
            make_response(discoverer, service_name)
        }
        AdvertisementUpdate::RemoveTxt(key) => {
            if let Some(peer) = discoverer.peers.get_mut(&discoverer.peer_id) {
                let _ = peer.txt.remove(&key);
                if peer.addrs.is_empty() && peer.txt.is_empty() {
                    discoverer.peers.remove(&discoverer.peer_id);
                }
                make_response(discoverer, service_name)
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::handle_msg;
    use std::net::SocketAddr;

    #[test]
    fn steady_state_exponential_backoff_caps_at_steady_max_even_for_populated_swarm() {
        let interactive = Discoverer::new_interactive("test".into(), "peer".into());
        assert_eq!(
            interactive.effective_steady_max_interval(),
            Duration::from_secs(30)
        );
        let tau = interactive.tau;
        let steady_max = interactive.effective_steady_max_interval();

        // First four rounds stay at interactive cadence for fast discovery.
        for quiet in 0..4 {
            assert_eq!(query_interval(tau, steady_max, quiet), tau);
        }
        // Steady state backs off exponentially (tau * 2^(quiet - 3)) regardless
        // of swarm_size >= 2 until capped at steady_max_interval.
        assert_eq!(query_interval(tau, steady_max, 4), Duration::from_millis(1400));
        assert_eq!(query_interval(tau, steady_max, 5), Duration::from_millis(2800));
        assert_eq!(query_interval(tau, steady_max, 6), Duration::from_millis(5600));
        assert_eq!(query_interval(tau, steady_max, 7), Duration::from_millis(11_200));
        assert_eq!(query_interval(tau, steady_max, 8), Duration::from_millis(22_400));
        assert_eq!(query_interval(tau, steady_max, 9), Duration::from_secs(30));
        assert_eq!(query_interval(tau, steady_max, 50), Duration::from_secs(30));

        // Short configurable cap (used by fast expiry tests).
        let short = Discoverer::new_interactive("test".into(), "peer".into())
            .with_steady_max_interval(Duration::from_millis(1400));
        assert_eq!(
            short.effective_steady_max_interval(),
            Duration::from_millis(1400)
        );
        assert_eq!(
            query_interval(tau, short.effective_steady_max_interval(), 4),
            Duration::from_millis(1400)
        );
        assert_eq!(
            query_interval(tau, short.effective_steady_max_interval(), 8),
            Duration::from_millis(1400)
        );

        // Non-interactive discoverer keeps its configured cadence when no steady cap is set.
        let non_interactive = Discoverer::new("test".into(), "peer".into());
        assert_eq!(
            query_interval(
                non_interactive.tau,
                non_interactive.effective_steady_max_interval(),
                10
            ),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn goodbye_response_sets_zero_ttl_for_all_withdrawn_records() {
        let service = Name::from_ascii("_test._udp.local.").unwrap();
        let v4: IpAddr = "192.168.1.10".parse().unwrap();
        let v6: IpAddr = "fe80::1".parse().unwrap();
        let discoverer = Discoverer::new("test".into(), "peer".into())
            .with_addrs(1234, [v4, v6])
            .with_txt_attributes([("user-data".into(), Some("hello".into()))])
            .unwrap();

        let response = make_response(&discoverer, &service).unwrap();
        let answer_count = response.answers.len();
        let additional_count = response.additionals.len();
        assert!(answer_count >= 3); // PTR + SRV + TXT
        assert_eq!(additional_count, 2); // A + AAAA
        assert!(
            response
                .answers
                .iter()
                .chain(&response.additionals)
                .all(|record| record.ttl == ANNOUNCE_TTL_SECS)
        );

        let goodbye = make_goodbye(response).expect("non-empty response yields goodbye");
        assert_eq!(goodbye.answers.len(), answer_count);
        assert_eq!(goodbye.additionals.len(), additional_count);
        assert!(
            goodbye
                .answers
                .iter()
                .chain(&goodbye.additionals)
                .all(|record| record.ttl == 0)
        );

        // Empty responses must not emit a goodbye packet.
        let empty = Message::new(0, MessageType::Response, OpCode::Query);
        assert!(make_goodbye(empty).is_none());
    }

    #[test]
    fn browsable_response_preserves_swarm_wire_compatibility() {
        let service = Name::from_ascii("_test._udp.local.").unwrap();
        let instance = Name::from_ascii("peer._test._udp.local.").unwrap();
        let v4: IpAddr = "0.0.0.0".parse().unwrap();
        let v6: IpAddr = "fe80::1".parse().unwrap();
        let source: SocketAddr = "[fe80::1%7]:5353".parse().unwrap();
        let discoverer = Discoverer::new("test".into(), "peer".into())
            .with_addrs(1234, [v4, v6])
            .with_txt_attributes([("user-data".into(), Some("hello".into()))])
            .unwrap();

        assert!(matches!(
            handle_msg(&make_query(&service).to_vec().unwrap(), &service, source),
            Some(MdnsMsg::QueryV6)
        ));

        let response = make_response(&discoverer, &service).unwrap();
        let ptr = response
            .answers
            .iter()
            .find(|record| record.record_type() == RecordType::PTR)
            .unwrap();
        assert_eq!(ptr.name, service);
        assert!(matches!(&ptr.data, RData::PTR(target) if target.0 == instance));
        assert!(
            response
                .answers
                .iter()
                .chain(&response.additionals)
                .all(|record| record.ttl == 120)
        );

        for strip_ptr in [false, true] {
            let mut candidate = make_response(&discoverer, &service).unwrap();
            if strip_ptr {
                candidate
                    .answers
                    .retain(|record| record.record_type() != RecordType::PTR);
            }
            let Some(MdnsMsg::Response(peers)) =
                handle_msg(&candidate.to_vec().unwrap(), &service, source)
            else {
                panic!("expected peer discovery response");
            };
            let peer = &peers["peer"];
            assert!(!peer.is_expiry());
            assert_eq!(peer.addrs(), &[(v4, 1234), (v6, 1234)]);
            assert_eq!(peer.txt_attribute("user-data"), Some(Some("hello")));
            assert_eq!(peer.receive_scope, 7);
        }

        // RFC 6762 §10.1 Goodbye (TTL = 0) parses as an immediate expiry record.
        let goodbye = make_goodbye(response).expect("non-empty response yields goodbye");
        let Some(MdnsMsg::Response(peers)) =
            handle_msg(&goodbye.to_vec().unwrap(), &service, source)
        else {
            panic!("expected goodbye expiry response");
        };
        let expired = &peers["peer"];
        assert!(expired.is_expiry());
        assert!(expired.addrs().is_empty());
        assert_eq!(expired.txt_attribute("user-data"), None);
        assert_eq!(expired.receive_scope, 7);
    }

    #[tokio::test]
    async fn replace_addrs_skips_goodbye_and_remove_all_ack_broadcasts_goodbye() {
        let service = Name::from_ascii("_replace_ack._udp.local.").unwrap();
        let source: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let v4_old: IpAddr = "192.168.1.10".parse().unwrap();
        let v4_new: IpAddr = "192.168.1.20".parse().unwrap();

        let sockets = Sockets::new(crate::IpClass::V4Only, vec![std::net::Ipv4Addr::LOCALHOST])
            .expect("loopback v4 socket");
        let listener = sockets.v4().expect("v4 wildcard socket");

        let mut discoverer = Discoverer::new("replace_ack".into(), "peer".into())
            .with_addrs(8000, [v4_old])
            .with_txt_attributes([("user-data".into(), Some("v1".into()))])
            .unwrap();
        let mut response = make_response(&discoverer, &service);
        let mut quiet = 5usize;

        async fn recv_service_peers(
            socket: &tokio::net::UdpSocket,
            service: &Name,
            timeout: Duration,
        ) -> Option<BTreeMap<String, Peer>> {
            let mut buf = [0u8; 1472];
            tokio::time::timeout(timeout, async {
                loop {
                    let (len, addr) = socket.recv_from(&mut buf).await.unwrap();
                    if let Some(MdnsMsg::Response(peers)) = handle_msg(&buf[..len], service, addr) {
                        if !peers.is_empty() {
                            return peers;
                        }
                    }
                }
            })
            .await
            .ok()
        }

        // ReplaceAddrs atomically replaces ports/addresses, preserves TXT, and sends no Goodbye.
        handle_advertisement_update(
            &mut discoverer,
            &service,
            &sockets,
            &mut response,
            &mut quiet,
            AdvertisementUpdate::ReplaceAddrs(vec![(9000, vec![v4_new])]),
        )
        .await;
        assert_eq!(quiet, 0);
        assert!(
            recv_service_peers(&listener, &service, Duration::from_millis(80))
                .await
                .is_none(),
            "ReplaceAddrs must not emit a Goodbye packet"
        );
        let updated = response.as_ref().expect("updated response");
        let Some(MdnsMsg::Response(peers)) =
            handle_msg(&updated.to_vec().unwrap(), &service, source)
        else {
            panic!("expected live updated response");
        };
        let peer = &peers["peer"];
        assert!(!peer.is_expiry());
        assert_eq!(peer.addrs(), &[(v4_new, 9000)]);
        assert_eq!(peer.txt_attribute("user-data"), Some(Some("v1")));

        // RemoveAllAck clears the advertisement, broadcasts TTL=0 Goodbye, and signals ack.
        let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
        handle_advertisement_update(
            &mut discoverer,
            &service,
            &sockets,
            &mut response,
            &mut quiet,
            AdvertisementUpdate::RemoveAllAck(ack_tx),
        )
        .await;
        assert!(response.is_none());
        assert!(
            ack_rx.try_recv().is_ok(),
            "RemoveAllAck must complete ack after sending Goodbye"
        );
        let peers = recv_service_peers(&listener, &service, Duration::from_secs(2))
            .await
            .expect("expected Goodbye packet on loopback multicast");
        assert!(peers["peer"].is_expiry());
    }

    #[test]
    fn no_browse_ptr_without_addresses() {
        let service = Name::from_ascii("_test._udp.local.").unwrap();
        let listener = Discoverer::new("test".into(), "peer".into());
        assert!(make_response(&listener, &service).is_none());
        let txt_only = listener
            .with_txt_attributes([("relay".into(), Some("https://relay.example".into()))])
            .unwrap();
        let response = make_response(&txt_only, &service).unwrap();
        assert_eq!(response.answers.len(), 1);
        assert_eq!(response.answers[0].record_type(), RecordType::TXT);
    }
}
