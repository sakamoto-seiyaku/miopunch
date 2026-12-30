use crate::{Peer, TxtData, sender::MdnsMsg};
use acto::{ActoCell, ActoRef, ActoRuntime};
use hickory_proto::{
    op::Message,
    rr::{DNSClass, Name, RData, RecordType},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    str::FromStr,
    sync::Arc,
    time::Instant,
};
use thiserror::Error;
use tokio::net::UdpSocket;

/// Errors that can occur when receiving on the socket.
#[derive(Debug, Error)]
#[error("Could not receive from the socket")]
pub struct ReceiverError {
    #[from]
    source: std::io::Error,
}

pub async fn receiver(
    _ctx: ActoCell<(), impl ActoRuntime>,
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) -> Result<(), ReceiverError> {
    receive(service_name, socket, target).await
}

pub async fn interface_receiver(
    mut ctx: ActoCell<(), impl ActoRuntime>,
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) -> Result<(), ReceiverError> {
    tokio::select! {
        _ = ctx.recv() => Ok(()),
        result = receive(service_name, socket, target) => result,
    }
}

async fn receive(
    service_name: Name,
    socket: Arc<UdpSocket>,
    target: ActoRef<MdnsMsg>,
) -> Result<(), ReceiverError> {
    let mut buf = [0; 1472];
    loop {
        let (len, addr) = socket
            .recv_from(&mut buf)
            .await
            .map_err(ReceiverError::from)?;
        let msg = &buf[..len];
        tracing::trace!("received {} bytes from {}", len, addr);
        if let Some(msg) = handle_msg(msg, &service_name, addr) {
            target.send(msg);
        }
    }
}

pub(super) fn handle_msg(buf: &[u8], service_name: &Name, addr: SocketAddr) -> Option<MdnsMsg> {
    let packet = match Message::from_vec(buf) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("error parsing mDNS packet: {}", e);
            return None;
        }
    };
    for question in &packet.queries {
        if question.query_class() != DNSClass::IN {
            tracing::trace!(
                "received mDNS query with wrong class {}",
                question.query_class()
            );
            continue;
        }
        if question.query_type() != RecordType::PTR {
            tracing::trace!(
                "received mDNS query with wrong type {}",
                question.query_type()
            );
            continue;
        }
        if question.name() != service_name {
            tracing::trace!("received mDNS query for wrong service {}", question.name());
            continue;
        }
        tracing::debug!("received mDNS query for {}", question.name());
        return Some(match addr {
            SocketAddr::V4(_) => MdnsMsg::QueryV4,
            SocketAddr::V6(_) => MdnsMsg::QueryV6,
        });
    }

    let local = Name::from_str("local.").unwrap();

    let mut peer_ports: BTreeMap<Name, Vec<(u16, String)>> = BTreeMap::new();
    let mut peer_txt: BTreeMap<String, TxtData> = BTreeMap::new();
    let mut goodbye_peers: BTreeSet<String> = BTreeSet::new();
    for response in &packet.answers {
        if response.dns_class != DNSClass::IN {
            tracing::trace!(
                "received mDNS response with wrong class {:?}",
                response.dns_class
            );
            continue;
        }
        let name = &response.name;
        if name.base_name() != *service_name {
            tracing::trace!("received mDNS response with wrong service {}", name);
            continue;
        }
        tracing::debug!("received mDNS response for {}", name);
        let Some(peer_id_bytes) = name.iter().next() else {
            continue;
        };
        let Ok(peer_id) = std::str::from_utf8(peer_id_bytes) else {
            tracing::debug!(
                "received mDNS response with invalid peer ID {:?}",
                peer_id_bytes
            );
            continue;
        };
        match &response.data {
            RData::SRV(_) | RData::TXT(_) if response.ttl == 0 => {
                goodbye_peers.insert(peer_id.to_string());
            }
            RData::SRV(srv) => {
                peer_ports
                    .entry(srv.target.clone())
                    .or_default()
                    .push((srv.port, peer_id.to_string()));
            }
            RData::TXT(txt) => {
                for s in txt.txt_data.iter() {
                    let Ok(s) = std::str::from_utf8(s) else {
                        continue;
                    };
                    if s.is_empty() {
                        continue;
                    }
                    let (key, value) = match s.split_once('=') {
                        Some((key, value)) => (key, Some(value)),
                        None => (s, None),
                    };
                    let map = peer_txt.entry(peer_id.to_string()).or_default();
                    if !map.contains_key(key) {
                        map.insert(key.to_string(), value.map(ToString::to_string));
                    }
                }
            }
            _ => {
                tracing::trace!("received mDNS response with wrong data {:?}", response.data);
            }
        }
    }

    let mut peer_addrs: BTreeMap<String, Vec<(IpAddr, u16)>> = BTreeMap::new();
    for additional in &packet.additionals {
        if additional.dns_class != DNSClass::IN {
            tracing::trace!(
                "received mDNS additional with wrong class {:?}",
                additional.dns_class
            );
            continue;
        }
        if additional.ttl == 0 {
            tracing::trace!(
                "ignoring zero-TTL mDNS additional for {}",
                additional.name
            );
            continue;
        }
        let name = &additional.name;
        if name.base_name() != local {
            tracing::trace!("received mDNS additional for wrong service {}", name);
            continue;
        }
        tracing::trace!("received mDNS additional for {}", name);
        let ip: IpAddr = match &additional.data {
            RData::A(a) => a.0.into(),
            RData::AAAA(a) => a.0.into(),
            _ => {
                tracing::debug!(
                    "received mDNS additional with wrong data {:?}",
                    additional.data
                );
                continue;
            }
        };
        for (port, peer_id) in peer_ports.get(name).map(|x| &**x).unwrap_or(&[]) {
            peer_addrs
                .entry(peer_id.clone())
                .or_default()
                .push((ip, *port));
        }
    }
    let receive_scope = match addr {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(source) => source.scope_id(),
    };
    let mut ret = BTreeMap::new();
    for (peer_id, mut addrs) in peer_addrs {
        addrs.sort_unstable();
        addrs.dedup();
        let txt = peer_txt.remove(&peer_id).unwrap_or_default();
        let last_seen = Instant::now();
        let peer = Peer {
            receive_scope,
            addrs,
            last_seen,
            txt,
        };
        ret.insert(peer_id, peer);
    }
    for peer_id in goodbye_peers {
        ret.entry(peer_id).or_insert_with(|| Peer {
            receive_scope,
            addrs: Vec::new(),
            last_seen: Instant::now(),
            txt: BTreeMap::new(),
        });
    }
    Some(MdnsMsg::Response(ret))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::{
        op::{MessageType, OpCode},
        rr::{
            Record,
            rdata::{self, TXT},
        },
    };
    use std::net::Ipv4Addr;

    #[test]
    fn zero_ttl_txt_emits_expiry_unless_packet_has_live_address() {
        let service = Name::from_ascii("_test._udp.local.").unwrap();
        let instance = Name::from_ascii("peer._test._udp.local.").unwrap();
        let target = Name::from_ascii("peer-8000.local.").unwrap();
        let source: SocketAddr = "127.0.0.1:5353".parse().unwrap();

        let mut txt_goodbye = Message::new(0, MessageType::Response, OpCode::Query);
        txt_goodbye.add_answer(Record::from_rdata(
            instance.clone(),
            0,
            RData::TXT(TXT::new(vec!["user-data=bye".to_string()])),
        ));
        let Some(MdnsMsg::Response(peers)) =
            handle_msg(&txt_goodbye.to_vec().unwrap(), &service, source)
        else {
            panic!("expected response");
        };
        let expired = &peers["peer"];
        assert!(expired.is_expiry());
        assert!(expired.addrs().is_empty());
        assert_eq!(expired.txt_attribute("user-data"), None);
        assert_eq!(expired.receive_scope, 0);

        // Mixed packet: zero-TTL SRV withdrawal plus live SRV + A for the same peer
        // keeps the live address instead of overwriting it with an expiry.
        let mut mixed = Message::new(0, MessageType::Response, OpCode::Query);
        mixed.add_answer(Record::from_rdata(
            instance.clone(),
            0,
            RData::SRV(rdata::SRV::new(
                0,
                0,
                7000,
                Name::from_ascii("peer-7000.local.").unwrap(),
            )),
        ));
        mixed.add_answer(Record::from_rdata(
            instance,
            120,
            RData::SRV(rdata::SRV::new(0, 0, 8000, target.clone())),
        ));
        mixed.add_additional(Record::from_rdata(
            target,
            120,
            RData::A(rdata::A::from(Ipv4Addr::new(192, 168, 1, 20))),
        ));
        let Some(MdnsMsg::Response(peers)) =
            handle_msg(&mixed.to_vec().unwrap(), &service, source)
        else {
            panic!("expected response");
        };
        let live = &peers["peer"];
        assert!(!live.is_expiry());
        assert_eq!(
            live.addrs(),
            &[(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 8000)]
        );
    }
}
