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

// Keep the interactive cadence for startup and for populated swarms.
// In a quiet swarm the two-interval cap stays below the three-interval
// expiry of older listeners. Incoming questions still get normal responses.
fn query_interval(tau: Duration, size: usize, quiet: usize) -> Duration {
    if tau < Duration::from_secs(1) && size <= 1 && quiet >= 4 {
        2 * tau
    } else {
        tau
    }
}

pub async fn sender(
    mut ctx: ActoCell<MdnsMsg, AcTokioRuntime>,
    sockets: Sockets,
    updater: ActoRef<updater::Input>,
    mut discoverer: Discoverer,
    service_name: Name,
) {
    let tau = discoverer.tau;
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
        let interval = query_interval(tau, swarm_size, quiet);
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
                    response = update_response(&mut discoverer, &service_name, msg);
                    // Coalesce a burst of address and TXT changes.
                    quiet = 0;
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
                    responders.extend(resp.keys().cloned());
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
                    response = update_response(&mut discoverer, &service_name, msg);
                    quiet = 0;
                }
                MdnsMsg::Refresh => refresh = true,
                MdnsMsg::QueryV4 | MdnsMsg::QueryV6 => {}
            }
        }
    }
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

fn make_response(discoverer: &Discoverer, service_name: &Name) -> Option<Message> {
    if let Some(peer) = discoverer.peers.get(&discoverer.peer_id) {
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
        AdvertisementUpdate::RemoveAll => {
            discoverer.peers.remove(&discoverer.peer_id);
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
    fn quiet_cadence_stays_below_legacy_expiry() {
        let tau = Duration::from_millis(700);
        assert_eq!(query_interval(tau, 1, 0), tau);
        assert_eq!(query_interval(tau, 1, 4), tau * 2);
        assert_eq!(query_interval(tau, 2, 4), tau);
        assert_eq!(
            query_interval(Duration::from_secs(10), 0, 10),
            Duration::from_secs(10)
        );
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

        let mut response = make_response(&discoverer, &service).unwrap();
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

        for legacy in [false, true] {
            if legacy {
                response
                    .answers
                    .retain(|record| record.record_type() != RecordType::PTR);
                for record in response.answers.iter_mut().chain(&mut response.additionals) {
                    record.ttl = 0;
                }
            }
            let Some(MdnsMsg::Response(peers)) =
                handle_msg(&response.to_vec().unwrap(), &service, source)
            else {
                panic!("expected peer discovery response");
            };
            let peer = &peers["peer"];
            assert!(!peer.is_expiry());
            assert_eq!(peer.addrs(), &[(v4, 1234), (v6, 1234)]);
            assert_eq!(peer.txt_attribute("user-data"), Some(Some("hello")));
            assert_eq!(peer.receive_scope, 7);
        }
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
