use crate::{
    Discoverer,
    receiver::{ReceiverError, interface_receiver, receiver},
    sender::{self, sender},
    socket::Sockets,
    updater::updater,
};
use acto::{AcTokioRuntime, ActoCell, ActoId, ActoInput, ActoRef};
use hickory_proto::rr::Name;
use std::{
    collections::{HashMap, HashSet},
    mem::replace,
    net::{IpAddr, Ipv4Addr},
};

pub enum Input {
    Refresh,
    Interfaces(InterfaceUpdate),
    Advertisement(AdvertisementUpdate),
}

pub enum AdvertisementUpdate {
    RemoveAll,
    RemoveAllAck(tokio::sync::oneshot::Sender<()>),
    ReplaceAddrs(Vec<(u16, Vec<IpAddr>)>),
    RemovePort(u16),
    RemoveAddr(IpAddr),
    AddAddr(u16, Vec<IpAddr>),
    SetTxt(String, Option<String>),
    RemoveTxt(String),
}

pub enum InterfaceUpdate {
    Ipv4Snapshot(Vec<Ipv4Addr>),
    Ipv6Snapshot(Vec<u32>),
    AddIpv4(Ipv4Addr),
    RemoveIpv4(Ipv4Addr),
}

pub async fn guardian(
    mut ctx: ActoCell<Input, AcTokioRuntime, Result<(), ReceiverError>>,
    mut discoverer: Discoverer,
    sockets: Sockets,
    service_name: Name,
) {
    let callback = replace(&mut discoverer.callback, Box::new(|_, _| {}));
    let tau = discoverer.tau;
    let steady_max_interval = discoverer.effective_steady_max_interval();
    let phi = discoverer.phi;
    let upd_ref = ctx.supervise(
        ctx.spawn("updater", move |ctx| {
            updater(ctx, tau, steady_max_interval, phi, callback)
        })
        .map_handle(Ok),
    );

    let sockets2 = sockets.clone();
    let sn = service_name.clone();
    let snd_ref = ctx.supervise(
        ctx.spawn("sender", move |ctx| {
            sender(ctx, sockets, upd_ref, discoverer, sn)
        })
        .map_handle(Ok),
    );

    if let Some(v4) = sockets2.v4() {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        ctx.spawn_supervised("receiver_v4", move |ctx| {
            receiver(ctx, service_name, v4, snd_ref)
        });
    }

    if let Some(v6) = sockets2.v6() {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        ctx.spawn_supervised("receiver_v6", move |ctx| {
            receiver(ctx, service_name, v6, snd_ref)
        });
    }

    let interface_sender = snd_ref.clone();
    let interfaces = ctx.spawn_supervised("interfaces", move |ctx| {
        manage_interfaces(ctx, sockets2, service_name, interface_sender)
    });
    loop {
        match ctx.recv().await {
            ActoInput::Message(Input::Refresh) => {
                snd_ref.send(sender::MdnsMsg::Refresh);
            }
            ActoInput::Message(Input::Interfaces(update)) => {
                interfaces.send(update);
            }
            ActoInput::Message(Input::Advertisement(update)) => {
                snd_ref.send(sender::MdnsMsg::Update(update));
            }
            ActoInput::NoMoreSenders => {}
            ActoInput::Supervision { id, name, result } => {
                match result {
                    Ok(Ok(())) => tracing::warn!("actor {:?} ({}) stopped", id, name),
                    Ok(Err(e)) => tracing::warn!("actor {:?} ({}) failed: {}", id, name, e),
                    Err(e) => tracing::warn!("actor {:?} ({}) aborted: {}", id, name, e),
                }
                break;
            }
        }
    }
}

// Socket setup can take several query intervals on a multi-interface host.
// Keep it off the runtime worker and off the publication path.
async fn manage_interfaces(
    mut ctx: ActoCell<InterfaceUpdate, AcTokioRuntime, Result<(), ReceiverError>>,
    sockets: Sockets,
    service_name: Name,
    sender: ActoRef<sender::MdnsMsg>,
) -> Result<(), ReceiverError> {
    let mut receivers = HashMap::new();
    let mut retired = HashSet::new();
    sync_interface_receivers(
        &mut ctx,
        &sockets,
        &service_name,
        &sender,
        &mut receivers,
        &mut retired,
    );
    loop {
        match ctx.recv().await {
            ActoInput::NoMoreSenders => return Ok(()),
            ActoInput::Supervision { id, name, result } => {
                if !retired.remove(&id) {
                    return match result {
                        Ok(result) => result,
                        Err(error) => {
                            tracing::warn!(?id, %name, %error, "interface receiver aborted");
                            Ok(())
                        }
                    };
                }
            }
            ActoInput::Message(update) => {
                let updated_sockets = sockets.clone();
                tokio::task::spawn_blocking(move || update.apply(&updated_sockets))
                    .await
                    .expect("interface socket reconciliation");
                sync_interface_receivers(
                    &mut ctx,
                    &sockets,
                    &service_name,
                    &sender,
                    &mut receivers,
                    &mut retired,
                );
                sender.send(sender::MdnsMsg::Refresh);
            }
        }
    }
}

impl InterfaceUpdate {
    fn apply(self, sockets: &Sockets) {
        let add_v4 = |addr| {
            if let Err(error) = sockets.add_interface_v4(addr) {
                tracing::warn!("Failed to add interface {}: {}", addr, error);
            }
        };
        match self {
            Self::Ipv4Snapshot(interfaces) => {
                for previous in sockets.get_all_interface_addresses_v4() {
                    if !interfaces.contains(&previous) {
                        sockets.remove_interface_v4(previous);
                    }
                }
                // Retry additions that failed to create sockets.
                for addr in interfaces {
                    add_v4(addr);
                }
            }
            Self::Ipv6Snapshot(interfaces) => sockets.set_ipv6_interfaces(&interfaces),
            Self::AddIpv4(addr) => add_v4(addr),
            Self::RemoveIpv4(addr) => {
                sockets.remove_interface_v4(addr);
            }
        }
    }
}

fn sync_interface_receivers(
    ctx: &mut ActoCell<InterfaceUpdate, AcTokioRuntime, Result<(), ReceiverError>>,
    sockets: &Sockets,
    service_name: &Name,
    sender: &ActoRef<sender::MdnsMsg>,
    receivers: &mut HashMap<Ipv4Addr, ActoRef<()>>,
    retired: &mut HashSet<ActoId>,
) {
    let current = sockets.get_all_interface_addresses_v4();
    let removed: Vec<_> = receivers
        .keys()
        .filter(|addr| !current.contains(addr))
        .copied()
        .collect();
    for addr in removed {
        let receiver = receivers.remove(&addr).expect("known interface receiver");
        retired.insert(receiver.id());
        // interface_receiver observes its mailbox closing and releases the
        // socket. Ordinary wildcard receivers retain their original lifetime.
        drop(receiver);
    }
    for addr in current {
        receivers.entry(addr).or_insert_with(|| {
            let socket = sockets
                .get_interface_socket_v4(addr)
                .expect("registered interface socket");
            let service_name = service_name.clone();
            let sender = sender.clone();
            ctx.spawn_supervised(&format!("receiver_interface_{}", addr), move |ctx| {
                interface_receiver(ctx, service_name, socket, sender)
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acto::{AcTokio, ActoHandle, ActoRuntime};
    use std::{net::Ipv4Addr, sync::Arc, time::Duration};

    #[tokio::test]
    async fn removing_an_interface_releases_its_receiver_and_keeps_discovery_alive() {
        let sockets = Sockets::new(crate::IpClass::V4Only, vec![Ipv4Addr::LOCALHOST]).unwrap();
        let actor_sockets = sockets.clone();
        let runtime =
            AcTokio::from_handle("interface-retirement", tokio::runtime::Handle::current());
        let actor = runtime.spawn_actor("guardian", move |ctx| {
            guardian(
                ctx,
                Discoverer::new_interactive("retirement".into(), "peer".into()),
                actor_sockets,
                Name::from_ascii("_retirement._udp.local.").unwrap(),
            )
        });
        for round in 0..3 {
            let socket = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(socket) = sockets.get_interface_socket_v4(Ipv4Addr::LOCALHOST) {
                        break socket;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("healthy guardian adds the next interface");
            let old = Arc::downgrade(&socket);
            drop(socket);
            actor.me.send(Input::Interfaces(if round == 0 {
                InterfaceUpdate::RemoveIpv4(Ipv4Addr::LOCALHOST)
            } else {
                InterfaceUpdate::Ipv4Snapshot(vec![])
            }));
            tokio::time::timeout(Duration::from_secs(1), async {
                while old.strong_count() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("retired interface receiver releases its socket");
            assert!(
                !actor.handle.is_finished(),
                "planned retirement must not stop discovery"
            );
            actor.me.send(Input::Interfaces(if round == 0 {
                InterfaceUpdate::AddIpv4(Ipv4Addr::LOCALHOST)
            } else {
                InterfaceUpdate::Ipv4Snapshot(vec![Ipv4Addr::LOCALHOST])
            }));
        }
        actor.handle.abort();
    }
}
