//! Dedicated reverse-pairing receiver before a network has been selected.
use crate::{
    client_invitation::{BootstrapContact, ClientInvitation},
    control_protocol::{AuthenticatedControl, OwnedControl},
    invitation_pairing::{PAIRING_ALPN, PairingGate, PairingInfo},
    native_client::{ClientError, DeviceAlias, NativeClient, NativeHostCapabilities},
    native_network::{NativeNetwork, NodeError},
    resources::{ResourceConfig, ResourceUse},
    tcp_transport::TcpTransport,
};
use iroh::{EndpointAddr, TransportAddr, endpoint::presets};
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const MAX_PAIRING_HANDLERS: usize = 4;
const CANCEL_DRAIN: Duration = Duration::from_millis(500);

/// Only a confirmed absence after draining permits another pairing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingProfile {
    Fresh,
    Saved,
}

/// A receipt belongs to one listener, even if a host reuses its directory.
pub struct PairingReceipt(iroh::EndpointId);

impl PairingReceipt {
    pub fn matches(&self, pairing: &NativePairing) -> bool {
        self.0 == pairing.info.session_id()
    }
}

/// No member state is created until a capability-authorized, peer-bound full
/// invitation is durably published. `join` then opens that independent node;
/// ordinary approval/precode admission is still required.
pub struct NativePairing {
    info: PairingInfo,
    endpoint: iroh::endpoint::RestrictedEndpoint,
    config: ResourceConfig,
    acknowledged: watch::Receiver<Option<ClientInvitation>>,
    path: PathBuf,
    cancel: CancellationToken,
    _drop_cancel: tokio_util::sync::DropGuard,
    listener: JoinHandle<()>,
}
impl NativePairing {
    pub async fn start(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        config: ResourceConfig,
    ) -> Result<Self, ClientError> {
        Self::start_named(path, bind, config, None).await
    }

    pub async fn start_named(
        path: impl AsRef<Path>,
        bind: Ipv4Addr,
        config: ResourceConfig,
        alias: Option<DeviceAlias>,
    ) -> Result<Self, ClientError> {
        if path.as_ref().exists() {
            return Err("pairing target already exists".into());
        }
        #[cfg(test)]
        let (bind, config) = if test_delivery::is_local_receiver(path.as_ref()) {
            (Ipv4Addr::LOCALHOST, test_delivery::local_resources())
        } else {
            (bind, config)
        };
        let key = iroh_base::SecretKey::generate();
        let builder = crate::endpoint_crypto::prefer_product_cipher(iroh::Endpoint::builder(
            presets::Minimal,
        ))
        .secret_key(key.clone())
        .bind_addr((bind, 0))?
        .alpns(vec![PAIRING_ALPN.to_vec()])
        .relay_mode(iroh::RelayMode::Custom(
            config.relay_map(ResourceUse::DataRelay)?,
        ))
        .observation_servers(config.relay_map(ResourceUse::Observation)?);
        let endpoint = config
            .configure(builder)?
            .restricted_application(PairingGate)
            .bind()
            .await?;
        let bootstrap = config.bootstrap_contact()?;
        let info = PairingInfo::new(EndpointAddr::new(endpoint.id()), bootstrap);
        let info = info.with_ranked_routes(current_routes(&endpoint, &config))?;
        let saved = Arc::new(Mutex::new(None::<Vec<u8>>));
        let (acknowledge, acknowledged) = watch::channel(None);
        let cancel = CancellationToken::new();
        let path = path.as_ref().to_path_buf();
        let listener = {
            let endpoint = endpoint.clone();
            let config = config.clone();
            let cancel = cancel.clone();
            let saved = saved.clone();
            let info = info.clone();
            let path = path.clone();
            tokio::spawn(async move {
                let mut handlers = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _=cancel.cancelled()=>break,
                        incoming=endpoint.accept()=> {
                            let Some(incoming)=incoming else {break};
                            if handlers.len()>=MAX_PAIRING_HANDLERS {incoming.refuse();continue;}
                            let saved=saved.clone();
                            let acknowledge=acknowledge.clone();
                            let info=info.clone();
                            let path=path.clone();
                            let key=key.clone();
                            let config=config.clone();
                            let alias=alias.clone();
                            let local=endpoint.id();
                            handlers.spawn(async move {
                                let _=tokio::time::timeout(Duration::from_secs(30),async {
                                    let connection=Arc::new(incoming.accept()?.into_control().await?).retain_control();
                                    let result=async {
                                        let delivery=crate::invitation_pairing::receive(&connection,local,&info).await?;
                                        {
                                            // Serialize publication only. An abandoned TLS C or
                                            // a peer's delayed close must not block another retry.
                                            let mut saved=saved.lock().await;
                                            if saved.as_ref().is_some_and(|bytes|bytes!=&delivery.bytes) {return Err("paired invitation cannot be replaced".into());}
                                            if saved.is_none() {
                                                let config=crate::client_contact::import_contact(config,delivery.invitation.bootstrap())?;
                                                save_pending(&path,&delivery.invitation,&p2panda_core::SigningKey::from_bytes(&key.to_bytes()),&config,alias.as_ref()).await?;
                                                *saved=Some(delivery.bytes.clone());
                                            }
                                        }
                                        #[cfg(test)]
                                        test_delivery::before_ack(local).await?;
                                        let invitation = delivery.invitation.clone();
                                        delivery.acknowledge().await?;
                                        acknowledge.send_replace(Some(invitation));
                                        connection.revocation_handle().closed().await;
                                        Ok::<_,ClientError>(())
                                    }.await;
                                    connection.close(0u32.into(),b"invitation delivery ended");
                                    result
                                }).await;
                            });
                        },
                        _=handlers.join_next(), if !handlers.is_empty()=>{},
                    }
                }
                let _ = tokio::time::timeout(CANCEL_DRAIN, async {
                    while handlers.join_next().await.is_some() {}
                })
                .await;
                handlers.abort_all();
                while handlers.join_next().await.is_some() {}
                endpoint.close().await;
            })
        };
        let drop_cancel = cancel.clone().drop_guard();
        Ok(Self {
            info,
            endpoint,
            config,
            acknowledged,
            path,
            cancel,
            _drop_cancel: drop_cancel,
            listener,
        })
    }
    /// Private return for trusted transfer to the administrator's scanner.
    pub fn information(&self) -> &PairingInfo {
        &self.info
    }
    /// Refresh the display contact without rotating the bearer capability.
    pub fn information_snapshot(&self) -> io::Result<PairingInfo> {
        self.info
            .with_ranked_routes(current_routes(&self.endpoint, &self.config))
    }

    /// Read only this active listener's display capability. An accepted
    /// invitation can finish before the host consumes the completion receipt.
    pub fn current_information(&self) -> io::Result<Option<PairingInfo>> {
        let accepted = self.acknowledged.borrow();
        if self.cancel.is_cancelled() || self.listener.is_finished() || accepted.is_some() {
            return Ok(None);
        }
        self.information_snapshot().map(Some)
    }

    /// Register before handing the receiver to its host. The watch retains
    /// an early receipt and closes without one when the listener is drained.
    pub fn completion(&self) -> impl Future<Output = Option<PairingReceipt>> + use<> {
        let session = self.info.session_id();
        let mut ack = self.acknowledged.clone();
        async move {
            ack.wait_for(Option::is_some).await.ok()?;
            Some(PairingReceipt(session))
        }
    }

    /// The standalone controller consumes receipts on its own event loop.
    pub fn take_completed(slot: &mut Option<Self>) -> Option<Self> {
        slot.take_if(|pairing| pairing.acknowledged.borrow().is_some())
    }

    pub async fn received(&self) -> bool {
        self.acknowledged.borrow().is_some()
    }

    pub async fn invitation(&self) -> Result<ClientInvitation, ClientError> {
        self.acknowledged
            .borrow()
            .clone()
            .ok_or_else(|| "no invitation received".into())
    }

    /// Only a receipt can request activation. A failed open still owns the
    /// published profile; hosts must offer resume, never a new pairing.
    pub async fn activate(
        self,
        bind: Ipv4Addr,
        host: NativeHostCapabilities,
    ) -> Result<(NativeClient, ClientInvitation), ClientError> {
        let invitation = self.invitation().await;
        let path = self.path.clone();
        self.close().await?;
        let invitation = invitation?;
        Ok((host.open(path, bind).await?, invitation))
    }

    pub async fn join(self, bind: Ipv4Addr) -> Result<NativeClient, ClientError> {
        Ok(self.activate(bind, Default::default()).await?.0)
    }

    /// Publication is an atomic rename, not the SAVE reply. Even a handler
    /// aborted inside save_pending may have published. Never probe earlier,
    /// or treat a failed drain/inspection as permission to initialize.
    pub async fn close(self) -> Result<PairingProfile, ClientError> {
        self.cancel.cancel();
        self.listener.await?;
        if self.acknowledged.borrow().is_some() || self.path.try_exists()? {
            Ok(PairingProfile::Saved)
        } else {
            Ok(PairingProfile::Fresh)
        }
    }
}

fn current_routes(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    config: &ResourceConfig,
) -> Vec<TransportAddr> {
    let mut address = endpoint.addr();
    address.addrs.retain(|route| match route {
        TransportAddr::Ip(a) => {
            !config.udp_direct_disabled && !iroh::address_scope::is_excluded_virtual_ip(a.ip())
        }
        TransportAddr::Relay(url) => config.allows(url.as_str(), ResourceUse::DataRelay),
        _ => false,
    });
    address.addrs.extend(
        endpoint
            .custom_addrs()
            .into_iter()
            .filter(|a| {
                config.allows_custom(a)
                    && TcpTransport::socket_addr(a)
                        .is_ok_and(|s| !iroh::address_scope::is_excluded_virtual_ip(s.ip()))
            })
            .map(TransportAddr::Custom),
    );
    ranked_pairing_routes(address)
}

fn ranked_pairing_routes(address: EndpointAddr) -> Vec<TransportAddr> {
    let mut ranked: Vec<_> = address.addrs.into_iter().collect();
    ranked.sort_by_key(pairing_addr_priority);
    ranked
}

fn pairing_addr_priority(route: &TransportAddr) -> u8 {
    match route {
        TransportAddr::Relay(_) => 0,
        TransportAddr::Ip(addr) if !is_local_pairing_ip(addr.ip()) => {
            if addr.is_ipv4() {
                1
            } else {
                2
            }
        }
        TransportAddr::Custom(addr)
            if TcpTransport::socket_addr(addr)
                .is_ok_and(|addr| !is_local_pairing_ip(addr.ip())) =>
        {
            3
        }
        _ => 4,
    }
}

fn is_local_pairing_ip(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    ip.is_loopback()
        || match ip {
            IpAddr::V4(ip) => ip.is_link_local(),
            IpAddr::V6(ip) => ip.is_unicast_link_local(),
        }
}

/// A canceled handler can have published the complete node before its in-memory
/// receipt was set. Retry may reopen that exact state, never overwrite another
/// identity or invitation that appeared at the target path.
async fn save_pending(
    path: &Path,
    invitation: &ClientInvitation,
    key: &p2panda_core::SigningKey,
    config: &ResourceConfig,
    alias: Option<&DeviceAlias>,
) -> Result<(), ClientError> {
    match NativeNetwork::publish_pairing(path, invitation, key, config, alias).await {
        Ok(()) => Ok(()),
        Err(NodeError::AlreadyExists) => {
            let node = NativeNetwork::open(path).await?;
            let matches = (|| -> Result<bool, ClientError> {
                Ok(node.node_key.verifying_key() == key.verifying_key()
                    && node.anchor == invitation.anchor()?
                    && crate::client_contact::load_invitation(&node)?
                        .and_then(|saved| saved.encode().ok())
                        == Some(invitation.encode()?))
            })();
            node.close().await;
            if !matches? {
                return Err("pairing target contains different saved materials".into());
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
pub(crate) mod test_delivery {
    use super::*;
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::Mutex,
    };
    use tokio::sync::oneshot;

    // Both hosts start pairing with production defaults. Scope the override to
    // the test's node so the listener and the published profile use the same policy.
    static LOCAL_RECEIVERS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

    pub(crate) struct LocalReceiver(PathBuf);

    impl LocalReceiver {
        pub(crate) fn new(path: PathBuf) -> Self {
            assert!(LOCAL_RECEIVERS.lock().unwrap().insert(path.clone()));
            Self(path)
        }
    }

    impl Drop for LocalReceiver {
        fn drop(&mut self) {
            LOCAL_RECEIVERS.lock().unwrap().remove(&self.0);
        }
    }

    pub(super) fn is_local_receiver(path: &Path) -> bool {
        LOCAL_RECEIVERS.lock().unwrap().contains(path)
    }

    pub(crate) fn local_resources() -> ResourceConfig {
        ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_direct_disabled: true,
            lan_discovery: crate::resources::LanDiscovery::Disabled,
            port_mapping: crate::resources::PortMapping::disabled(),
            ..Default::default()
        }
    }

    // Pause only the real delivery to the selected receiver, after SQLite
    // has closed and before any SAVE bytes can be sent.
    type Barrier = oneshot::Sender<oneshot::Sender<()>>;
    static BARRIERS: Mutex<BTreeMap<iroh::EndpointId, Barrier>> = Mutex::new(BTreeMap::new());

    tokio::task_local! {
        pub(crate) static EXTRA_HINT: std::net::SocketAddr;
    }

    pub(super) async fn before_ack(session: iroh::EndpointId) -> io::Result<()> {
        let barrier = BARRIERS.lock().unwrap().remove(&session);
        if let Some(barrier) = barrier {
            let (resume, wait) = oneshot::channel();
            let _ = barrier.send(resume);
            wait.await.map_err(|_| io::ErrorKind::TimedOut)?;
        }
        Ok(())
    }

    pub(crate) async fn issuer(path: &Path) -> Result<NativeClient, ClientError> {
        let issuer =
            NativeClient::create_with_resources(path, Ipv4Addr::LOCALHOST, local_resources())
                .await?;
        issuer.mark_recovery_exported().await?;
        issuer.acknowledge_recovery_saved().await?;
        Ok(issuer)
    }

    pub(crate) struct BlockedDelivery {
        pub node: miocube_types::NodeId,
        resume: oneshot::Sender<()>,
        delivery: JoinHandle<Result<(), ClientError>>,
    }

    impl BlockedDelivery {
        pub async fn publish(issuer: &Arc<NativeClient>, code: &str) -> Result<Self, ClientError> {
            let info = PairingInfo::decode(code.as_bytes())?;
            let node = miocube_types::NodeId::from_bytes(*info.receiver().as_bytes());
            let invitation = issuer.invitation().await?;
            for address in [info.address(), invitation.address()] {
                assert!(address.ip_addrs().any(|addr| addr.ip().is_loopback()));
                assert!(address.relay_urls().next().is_none());
            }
            let (notify, published) = oneshot::channel();
            let session = info.session_id();
            BARRIERS.lock().unwrap().insert(session, notify);
            let issuer = issuer.clone();
            let mut delivery = tokio::spawn(async move { issuer.deliver_pairing(&info).await });
            let resume = tokio::select! {
                resume = published => resume?,
                result = &mut delivery => {
                    BARRIERS.lock().unwrap().remove(&session);
                    result??;
                    panic!("SAVE bypassed the publication barrier")
                }
                _ = tokio::time::sleep(Duration::from_secs(15)) => {
                    BARRIERS.lock().unwrap().remove(&session);
                    delivery.abort();
                    panic!("invitation was not published")
                }
            };
            Ok(Self {
                node,
                resume,
                delivery,
            })
        }

        pub(super) async fn lose_ack(self) {
            drop(self.resume);
            assert!(self.delivery.await.unwrap().is_err(), "unexpected SAVE");
        }

        pub async fn cancelled(self) {
            assert!(self.resume.send(()).is_err(), "handler was not drained");
            assert!(self.delivery.await.unwrap().is_err(), "unexpected SAVE");
        }

        pub async fn acknowledge(self) -> Result<(), ClientError> {
            self.resume.send(()).unwrap();
            self.delivery.await?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_invitation::{MAX_CONTACT_ADDRESSES, MAX_INVITATION_BYTES};
    use miocube_core::transport_ids::tcp_address;

    #[tokio::test]
    async fn current_pairing_reads_the_same_listener_and_clears_on_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let pairing = NativePairing::start(
            temp.path().join("node"),
            Ipv4Addr::LOCALHOST,
            test_delivery::local_resources(),
        )
        .await
        .unwrap();
        let first = pairing.current_information().unwrap().unwrap();
        let second = pairing.current_information().unwrap().unwrap();
        assert_eq!(first.session_id(), pairing.information().session_id());
        assert_eq!(second.session_id(), first.session_id());
        pairing.cancel.cancel();
        assert!(pairing.current_information().unwrap().is_none());
        assert_eq!(pairing.close().await.unwrap(), PairingProfile::Fresh);
    }

    #[test]
    fn pairing_address_limit_prefers_relays_and_routable_addresses() {
        let id = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let bootstrap = BootstrapContact::from_relay_urls([
            "https://relay-a.example/".to_owned(),
            "https://relay-b.example/".to_owned(),
        ]);
        let mut address = EndpointAddr::from_parts(
            id,
            bootstrap
                .relays
                .iter()
                .map(|r| TransportAddr::Relay(r.url.parse().unwrap())),
        );
        for n in 1..=12 {
            address.addrs.insert(TransportAddr::Ip(
                format!("192.0.2.{n}:4433").parse().unwrap(),
            ));
            address.addrs.insert(TransportAddr::Ip(
                format!("[2001:db8::{n}]:4433").parse().unwrap(),
            ));
        }
        let mut expected = address.addrs.clone();
        for n in 1..=24 {
            let tcp =
                TransportAddr::Custom(tcp_address(format!("192.0.2.{n}:4433").parse().unwrap()));
            if n <= 6 {
                expected.insert(tcp.clone());
            }
            address.addrs.extend([
                tcp,
                TransportAddr::Ip(format!("[fe80::{n}]:4433").parse().unwrap()),
                TransportAddr::Custom(tcp_address(format!("169.254.0.{n}:4433").parse().unwrap())),
            ]);
        }
        for n in 1..=35 {
            address.addrs.insert(TransportAddr::Ip(
                format!("127.0.0.{n}:4433").parse().unwrap(),
            ));
        }
        assert_eq!(address.ip_addrs().count(), 83);

        let info = PairingInfo::new(EndpointAddr::new(id), bootstrap)
            .with_ranked_routes(ranked_pairing_routes(address))
            .unwrap();
        let exported = PairingInfo::decode(info.text().unwrap().as_bytes()).unwrap();
        assert_eq!(exported.address().addrs.len(), MAX_CONTACT_ADDRESSES);
        assert_eq!(exported.address().addrs, expected);
    }

    #[test]
    fn pairing_byte_limit_trims_non_relay_tail_below_address_limit() {
        let id = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let bootstrap =
            BootstrapContact::from_relay_urls(["https://relay.example/".to_owned()]);
        let mut address = EndpointAddr::new(id)
            .with_relay_url(bootstrap.relays[0].url.parse().unwrap())
            .with_ip_addr("192.0.2.1:4433".parse().unwrap());
        let expected = address.clone();
        address
            .addrs
            .insert(TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
                1,
                &vec![u8::MAX; MAX_INVITATION_BYTES],
            )));
        // A smaller, lower-ranked route must not jump past the one that did not fit.
        address
            .addrs
            .insert(TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
                2,
                &[0],
            )));
        assert!(
            PairingInfo::new(address.clone(), bootstrap.clone())
                .encode()
                .is_err()
        );

        let info = PairingInfo::new(EndpointAddr::new(id), bootstrap)
            .with_ranked_routes(ranked_pairing_routes(address))
            .unwrap();
        let exported = PairingInfo::decode(info.text().unwrap().as_bytes()).unwrap();
        assert_eq!(exported.address(), &expected);
    }

    #[tokio::test]
    async fn lost_save_replays_published_bytes_after_the_issuer_gains_a_route() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("receiver");
        let issuer = Arc::new(
            test_delivery::issuer(&dir.path().join("issuer"))
                .await
                .unwrap(),
        );
        let receiver = NativePairing::start(
            &target,
            Ipv4Addr::LOCALHOST,
            test_delivery::local_resources(),
        )
        .await
        .unwrap();
        let info = receiver.information_snapshot().unwrap();
        let blocked = test_delivery::BlockedDelivery::publish(&issuer, &info.text().unwrap())
            .await
            .unwrap();
        let opened_before = NativeNetwork::open(&target).await.unwrap();
        let saved_plain = crate::client_contact::load_invitation(&opened_before)
            .unwrap()
            .unwrap()
            .encode()
            .unwrap();
        opened_before.close().await;
        let saved = std::fs::read(target.join("client.invitation")).unwrap();
        blocked.lose_ack().await;
        assert!(!receiver.received().await);

        let refreshed = receiver.information_snapshot().unwrap();
        assert_eq!(refreshed.session_id(), info.session_id());
        test_delivery::EXTRA_HINT
            .scope("192.0.2.1:4444".parse().unwrap(), async {
                let fresh = issuer.invitation().await.unwrap().encode().unwrap();
                assert_ne!(fresh, saved_plain);
                issuer.deliver_pairing(&refreshed).await.unwrap();
            })
            .await;
        let receipt = tokio::time::timeout(Duration::from_secs(5), receiver.completion())
            .await
            .unwrap()
            .unwrap();
        assert!(receipt.matches(&receiver));
        assert_eq!(
            receiver.invitation().await.unwrap().encode().unwrap(),
            saved_plain
        );
        assert_eq!(
            std::fs::read(target.join("client.invitation")).unwrap(),
            saved
        );
        assert!(!issuer.retire_pairing_delivery(info.session_id()));
        assert_eq!(receiver.close().await.unwrap(), PairingProfile::Saved);
        Arc::into_inner(issuer).unwrap().close().await.unwrap();
    }

    #[tokio::test]
    async fn pairing_not_received_before_acknowledgement_and_closes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("paired-node");
        let resources = test_delivery::local_resources();
        let pairing = NativePairing::start(&target, Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
        assert!(!pairing.received().await);
        assert!(pairing.invitation().await.is_err());
        let completion = pairing.completion();
        assert_eq!(pairing.close().await.unwrap(), PairingProfile::Fresh);
        assert!(completion.await.is_none());
        assert!(!target.exists());
    }
}
