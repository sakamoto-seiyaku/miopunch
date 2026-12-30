// Copyright 2025 N0, INC.
// SPDX-License-Identifier: MIT OR Apache-2.0
// Adapted from n0-computer/iroh-address-lookups, mDNS address lookup v0.5.0.
// See LICENSES/MIT.txt and LICENSES/Apache-2.0.txt.

//! An address lookup service that uses an mdns-like service to discover and lookup the addresses of local endpoints.
//!
//! This allows you to use an mdns-like swarm discovery service to find address information about endpoints that are on your local network, no relay or outside internet needed.
//! See the [`swarm-discovery`](https://crates.io/crates/swarm-discovery) crate for more details.
//!
//! When [`MdnsAddressLookup`] is enabled, it's possible to get a list of the locally discovered endpoints by filtering a list of `RemoteInfo`s.
//!
//! In order to get a list of locally discovered addresses, you must call `MdnsAddressLookup::subscribe` to subscribe
//! to a stream of discovered addresses.
//!
//! ## Filtering
//!
//! By default, [`MdnsAddressLookup`] publishes all addresses it receives:
//! direct IP addresses and up to one [`RelayUrl`]. The following constraints apply regardless
//! of any user-supplied filter:
//!
//! - Only the first [`RelayUrl`] in the address set is published.
//! - A [`RelayUrl`] longer than 249 bytes is silently dropped.
//!
//! You can supply an [`AddrFilter`] via [`MdnsAddressLookupBuilder::addr_filter`] to
//! control which addresses are published and in what order. The filter is applied before the
//! constraints above, so for example you can use it to exclude relay URLs entirely or to
//! prioritize certain addresses.
//!
//! [`AddrFilter`]: iroh::address_lookup::AddrFilter
//! [`RelayUrl`]: iroh_base::RelayUrl
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Instant,
};

use iroh::{
    Endpoint,
    address_lookup::{
        AddrFilter, AddressLookup, AddressLookupBuilder, AddressLookupBuilderError, EndpointData,
        EndpointInfo, Error as AddressLookupError, Item as AddressLookupItem, UserData,
    },
};
use iroh_base::{EndpointId, PublicKey, RelayUrl};
use n0_future::{
    Stream,
    boxed::BoxStream,
    task::{self, AbortOnDropHandle, JoinSet},
    time::{self, Duration},
};
use n0_watcher::{Watchable, Watcher as _};
use swarm_discovery::{Discoverer, DropGuard, IpClass, Peer};
use tokio::sync::{
    Notify,
    mpsc::{self, error::TrySendError},
    watch,
};
use tracing::{Instrument, debug, error, info_span, trace, warn};

/// The n0 local service name.
const N0_SERVICE_NAME: &str = "irohv1";

/// Name of this address lookup service.
///
/// Used as the `provenance` field in [`AddressLookupItem`]s.
pub const NAME: &str = "mdns";

/// The key of the attribute under which the `UserData` is stored in
/// the TXT record supported by swarm-discovery.
const USER_DATA_ATTRIBUTE: &str = "user-data";

/// How long we will wait before we stop attempting to resolve an endpoint ID to an address.
const LOOKUP_DURATION: Duration = Duration::from_secs(10);
const DISCOVERY_QUEUE_CAPACITY: usize = 1024;

/// Minimum cooldown between cache-miss or passive-triggered active mDNS refreshes.
const REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

/// The key of the attribute under which the `RelayUrl` is stored in
/// the TXT record supported by swarm-discovery.
const RELAY_URL_ATTRIBUTE: &str = "relay";

/// Address Lookup using `swarm-discovery`, a variation on mdns.
#[derive(Debug, Clone)]
pub struct MdnsAddressLookup {
    #[allow(dead_code)]
    handle: Arc<AbortOnDropHandle<()>>,
    sender: mpsc::Sender<Message>,
    /// When `local_addrs` changes, we re-publish our info.
    local_addrs: Watchable<Option<EndpointData>>,
}

type DiscoveryKey = (PublicKey, u32);
type ResolveSender = watch::Sender<Option<AddressLookupItem>>;

#[derive(Debug)]
enum Message {
    Discovery(DiscoveryUpdate<DiscoveryKey, Option<EndpointData>>),
    Resolve(EndpointId, ResolveSender),
    Timeout(EndpointId, usize),
    Subscribe(mpsc::Sender<DiscoveryEvent>),
}

#[derive(Debug, PartialEq, Eq)]
enum DiscoveryUpdate<K, V> {
    Peer(K, V),
    Reset,
}

struct PendingDiscovery<K, V> {
    entries: VecDeque<(K, V)>,
    reset: bool,
    capacity: usize,
}

impl<K: Eq, V> PendingDiscovery<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            reset: false,
            capacity,
        }
    }

    fn push(&mut self, id: K, value: V) -> bool {
        if let Some(position) = self.entries.iter().position(|(key, _)| *key == id) {
            let _ = self.entries.remove(position);
        }
        let overflow = self.entries.len() == self.capacity;
        if overflow {
            // A bounded queue cannot retain unlimited distinct peers. Reset
            // the actor's snapshots if the oldest update has to be displaced.
            let _ = self.entries.pop_front();
            self.reset = true;
        }
        self.entries.push_back((id, value));
        overflow
    }

    fn pop(&mut self) -> Option<DiscoveryUpdate<K, V>> {
        if std::mem::take(&mut self.reset) {
            Some(DiscoveryUpdate::Reset)
        } else {
            self.entries
                .pop_front()
                .map(|(id, value)| DiscoveryUpdate::Peer(id, value))
        }
    }
}

struct DiscoveryQueue {
    pending: Mutex<PendingDiscovery<DiscoveryKey, Peer>>,
    notify: Notify,
}

impl DiscoveryQueue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(PendingDiscovery::new(DISCOVERY_QUEUE_CAPACITY)),
            notify: Notify::new(),
        }
    }

    fn push(&self, id: PublicKey, peer: Peer) {
        let overflow = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, peer.receive_scope), peer);
        if overflow {
            warn!("mDNS discovery queue filled; refreshing address snapshots");
        }
        self.notify.notify_one();
    }

    async fn next(&self) -> DiscoveryUpdate<DiscoveryKey, Option<EndpointData>> {
        loop {
            let notified = self.notify.notified();
            let update = self.pending.lock().unwrap_or_else(|e| e.into_inner()).pop();
            match update {
                Some(DiscoveryUpdate::Peer(key, peer)) => {
                    let data = (!peer.is_expiry()).then(|| peer_data(&peer));
                    return DiscoveryUpdate::Peer(key, data);
                }
                Some(DiscoveryUpdate::Reset) => return DiscoveryUpdate::Reset,
                None => notified.await,
            }
        }
    }
}

/// Manages the list of subscribers that are subscribed to this Address Lookup.
#[derive(Debug)]
struct Subscribers(Vec<mpsc::Sender<DiscoveryEvent>>);

impl Subscribers {
    fn new() -> Self {
        Self(vec![])
    }

    /// Add the subscriber to the list of subscribers.
    fn push(&mut self, subscriber: mpsc::Sender<DiscoveryEvent>) {
        self.0.retain(|sender| !sender.is_closed());
        self.0.push(subscriber);
    }

    /// Sends the `endpoint_id` and `item` to each subscriber.
    ///
    /// Cleans up any subscribers that have been dropped.
    fn send(&mut self, item: DiscoveryEvent) {
        let mut clean_up = vec![];
        for (i, subscriber) in self.0.iter().enumerate() {
            // assume subscriber was dropped
            if let Err(err) = subscriber.try_send(item.clone()) {
                match err {
                    TrySendError::Full(_) => {
                        warn!(?item, idx = i, "mdns subscriber is blocked, dropping item")
                    }
                    TrySendError::Closed(_) => clean_up.push(i),
                }
            }
        }
        for i in clean_up.into_iter().rev() {
            self.0.swap_remove(i);
        }
    }
}

fn clear_resolve_snapshot(
    senders: &mut HashMap<PublicKey, HashMap<usize, ResolveSender>>,
    endpoint_id: &PublicKey,
) {
    if let Some(resolvers) = senders.get_mut(endpoint_id) {
        resolvers.retain(|_, sender| sender.send(None).is_ok());
        if resolvers.is_empty() {
            senders.remove(endpoint_id);
        }
    }
}

#[derive(Debug, Default)]
struct EndpointSnapshot {
    // Latest advertisement per receiving link, in receipt order.
    links: Vec<(u32, EndpointData)>,
    item: Option<AddressLookupItem>,
}

fn update_link(
    (endpoint_id, scope): DiscoveryKey,
    data: Option<EndpointData>,
    endpoint_addrs: &mut HashMap<PublicKey, EndpointSnapshot>,
    senders: &mut HashMap<PublicKey, HashMap<usize, ResolveSender>>,
    subscribers: &mut Subscribers,
) {
    let snapshot = endpoint_addrs.entry(endpoint_id).or_default();
    snapshot.links.retain(|(link, _)| *link != scope);
    if let Some(data) = data.filter(EndpointData::has_addrs) {
        snapshot.links.push((scope, data));
    }
    let Some((_, latest)) = snapshot.links.last() else {
        expire_endpoint(endpoint_id, endpoint_addrs, senders, subscribers);
        return;
    };

    // Global addresses and TXT are node facts. Only link-local addresses
    // survive a newer observation on a different interface. Sort the union
    // so refreshing a link does not publish an ordering-only change.
    let mut ips: BTreeSet<_> = latest.ip_addrs().copied().collect();
    for (_, link) in &snapshot.links {
        ips.extend(
            link.ip_addrs().copied().filter(
                |addr| matches!(addr, SocketAddr::V6(v6) if v6.ip().is_unicast_link_local()),
            ),
        );
    }
    let mut merged = EndpointData::from(ips);
    if let Some(relay) = latest.relay_urls().next() {
        merged.add_relay_url(relay.clone());
    }
    merged.set_user_data(latest.user_data().cloned());
    let info = EndpointInfo::from_parts(endpoint_id, merged);
    if snapshot
        .item
        .as_ref()
        .is_some_and(|item| item.endpoint_info() == &info)
    {
        return;
    }
    let item = AddressLookupItem::new(info, NAME, None);
    snapshot.item = Some(item.clone());
    if let Some(resolvers) = senders.get_mut(&endpoint_id) {
        resolvers.retain(|_, sender| sender.send(Some(item.clone())).is_ok());
        if !resolvers.is_empty() {
            return;
        }
    }
    // Subscribers receive only passive discoveries.
    subscribers.send(DiscoveryEvent::Discovered {
        endpoint_info: item.endpoint_info().clone(),
        last_updated: item.last_updated(),
    });
}

fn expire_endpoint(
    endpoint_id: PublicKey,
    endpoint_addrs: &mut HashMap<PublicKey, EndpointSnapshot>,
    senders: &mut HashMap<PublicKey, HashMap<usize, ResolveSender>>,
    subscribers: &mut Subscribers,
) {
    if endpoint_addrs
        .remove(&endpoint_id)
        .and_then(|s| s.item)
        .is_none()
    {
        return;
    }
    clear_resolve_snapshot(senders, &endpoint_id);
    subscribers.send(DiscoveryEvent::Expired { endpoint_id });
}

fn reset_snapshots(
    endpoint_addrs: &mut HashMap<PublicKey, EndpointSnapshot>,
    senders: &mut HashMap<PublicKey, HashMap<usize, ResolveSender>>,
    subscribers: &mut Subscribers,
) {
    for resolvers in senders.values_mut() {
        resolvers.retain(|_, sender| sender.send(None).is_ok());
    }
    senders.retain(|_, resolvers| !resolvers.is_empty());
    for (endpoint_id, _) in endpoint_addrs.drain() {
        subscribers.send(DiscoveryEvent::Expired { endpoint_id });
    }
}

/// Builder for [`MdnsAddressLookup`].
#[derive(Debug)]
pub struct MdnsAddressLookupBuilder {
    advertise: bool,
    service_name: String,
    filter: AddrFilter,
    steady_max_interval: Option<Duration>,
}

impl MdnsAddressLookupBuilder {
    /// Creates a new [`MdnsAddressLookupBuilder`] with default settings.
    fn new() -> Self {
        Self {
            advertise: true,
            service_name: N0_SERVICE_NAME.to_string(),
            filter: AddrFilter::default(),
            steady_max_interval: None,
        }
    }

    /// Sets whether this endpoint should advertise its presence.
    ///
    /// Default is true.
    pub fn advertise(mut self, advertise: bool) -> Self {
        self.advertise = advertise;
        self
    }

    /// Sets a custom service name.
    ///
    /// The default is `irohv1`, which will show up on a record in the
    /// following form, for example:
    /// `7rutqynuzu65fcdgoerbt4uoh3p62wuto2mp56x3uvhitqzssxga._irohv1._udp.local`
    ///
    /// Any custom service name will take the form, for example:
    /// `7rutqynuzu65fcdgoerbt4uoh3p62wuto2mp56x3uvhitqzssxga._{service_name}._udp.local`
    pub fn service_name(mut self, service_name: impl Into<String>) -> Self {
        self.service_name = service_name.into();
        self
    }

    /// Sets a filter to control which addresses are published by this service.
    pub fn addr_filter(mut self, filter: AddrFilter) -> Self {
        self.filter = filter;
        self
    }

    /// Sets the maximum steady-state query interval for the underlying mDNS discoverer.
    ///
    /// Defaults to `swarm-discovery`'s interactive cap (30 seconds).
    pub fn steady_max_interval(mut self, max_interval: Duration) -> Self {
        self.steady_max_interval = Some(max_interval);
        self
    }

    /// Builds an [`MdnsAddressLookup`] instance with the configured settings.
    ///
    /// # Errors
    /// Returns an error if the network does not allow ipv4 OR ipv6.
    ///
    /// # Panics
    /// This relies on [`tokio::runtime::Handle::current`] and will panic if called outside of the context of a tokio runtime.
    pub fn build(
        self,
        endpoint_id: EndpointId,
    ) -> Result<MdnsAddressLookup, AddressLookupBuilderError> {
        MdnsAddressLookup::new(
            endpoint_id,
            self.advertise,
            self.service_name,
            self.filter,
            self.steady_max_interval,
            Vec::new(),
            None,
        )
    }
}

impl Default for MdnsAddressLookupBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AddressLookupBuilder for MdnsAddressLookupBuilder {
    fn into_address_lookup(
        self,
        endpoint: &Endpoint,
    ) -> Result<impl AddressLookup, AddressLookupBuilderError> {
        MdnsAddressLookup::new(
            endpoint.id(),
            self.advertise,
            self.service_name,
            self.filter,
            self.steady_max_interval,
            endpoint.bound_sockets(),
            Some(endpoint.interface_state()),
        )
    }
}

/// An event emitted from the [`MdnsAddressLookup`] service.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum DiscoveryEvent {
    /// A peer was discovered or it's information was updated.
    Discovered {
        /// The endpoint info for the endpoint, as discovered.
        endpoint_info: EndpointInfo,
        /// Optional timestamp when this endpoint address info was last updated.
        last_updated: Option<u64>,
    },
    /// The peer no longer has a live advertisement on any receiving link,
    /// or the discovery queue overflowed and its snapshots were reset.
    Expired {
        /// The id of the endpoint that expired.
        endpoint_id: EndpointId,
    },
}

impl MdnsAddressLookup {
    /// Returns a [`MdnsAddressLookupBuilder`] used to construct [`MdnsAddressLookup`].
    pub fn builder() -> MdnsAddressLookupBuilder {
        MdnsAddressLookupBuilder::default()
    }

    /// Create a new [`MdnsAddressLookup`] Service.
    ///
    /// This starts a [`Discoverer`] that broadcasts your addresses (if advertise is set to true)
    /// and receives addresses from other endpoints in your local network.
    ///
    /// # Errors
    /// Returns an error if the network does not allow ipv4 OR ipv6.
    ///
    /// # Panics
    /// This relies on [`tokio::runtime::Handle::current`] and will panic if called outside of the context of a tokio runtime.
    fn new(
        endpoint_id: EndpointId,
        advertise: bool,
        service_name: String,
        filter: AddrFilter,
        steady_max_interval: Option<Duration>,
        bindings: Vec<SocketAddr>,
        interfaces: Option<n0_watcher::Direct<netwatch::interfaces::State>>,
    ) -> Result<Self, AddressLookupBuilderError> {
        debug!("Creating new Mdns service");
        let (send, mut recv) = mpsc::channel(64);
        let task_sender = send.clone();
        let discovery = Arc::new(DiscoveryQueue::new());
        let rt = tokio::runtime::Handle::current();
        let address_lookup = MdnsAddressLookup::spawn_discoverer(
            endpoint_id,
            advertise,
            discovery.clone(),
            BTreeSet::new(),
            service_name,
            steady_max_interval,
            &rt,
        )?;

        let local_addrs: Watchable<Option<EndpointData>> = Watchable::default();
        let mut addrs_change = local_addrs.watch();
        let address_lookup_fut = async move {
            // Endpoints already own the OS monitor. Standalone discovery retains
            // its own monitor for the lifetime of this actor.
            let monitor = if interfaces.is_none() {
                match netwatch::netmon::Monitor::new().await {
                    Ok(monitor) => Some(monitor),
                    Err(error) => {
                        warn!("Could not monitor mDNS interfaces: {error}");
                        None
                    }
                }
            } else {
                None
            };
            let mut interfaces =
                interfaces.or_else(|| monitor.as_ref().map(|m| m.interface_state()));
            let initial = match &mut interfaces {
                Some(state) => state.get(),
                None => netwatch::interfaces::State::new().await,
            };
            let (mut last_ifaces, _) = configure_interfaces(&address_lookup, &initial, None);
            let mut last_advertisement: Option<PublishedAdvertisement> = None;

            // A multicast round covers every endpoint. Coalesce non-forced
            // refreshes behind a 30s steady-state cooldown while allowing real
            // interface or LAN advertisement changes to refresh immediately.
            let mut refresh_throttle = RefreshThrottle::new(REFRESH_COOLDOWN);
            let mut maybe_refresh = |service: &DropGuard, network_changed: bool| {
                if refresh_throttle.should_refresh(network_changed, Instant::now()) {
                    service.refresh();
                }
            };

            let mut endpoint_addrs: HashMap<PublicKey, EndpointSnapshot> = HashMap::default();
            let mut subscribers = Subscribers::new();
            let mut last_id = 0;
            let mut senders: HashMap<PublicKey, HashMap<usize, ResolveSender>> = HashMap::default();
            let mut timeouts = JoinSet::new();
            loop {
                trace!(?endpoint_addrs, "Mdns Service loop tick");
                let msg = tokio::select! {
                    _ = timeouts.join_next(), if !timeouts.is_empty() => continue,
                    msg = recv.recv() => {
                        msg
                    }
                    update = discovery.next() => {
                        Some(Message::Discovery(update))
                    }
                    changed = async {
                        match &mut interfaces {
                            Some(state) => state.updated().await.ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        if let Some(state) = changed {
                            let (next_ifaces, ifaces_changed) =
                                configure_interfaces(&address_lookup, &state, Some(&last_ifaces));
                            last_ifaces = next_ifaces;
                            let mut adv_changed = false;
                            if advertise
                                && let Some(data) = addrs_change.get()
                            {
                                let next_adv =
                                    prepare_advertisement(data, &state, &bindings, &filter);
                                if last_advertisement.as_ref() != Some(&next_adv) {
                                    apply_advertisement(&address_lookup, &next_adv);
                                    last_advertisement = Some(next_adv);
                                    adv_changed = true;
                                }
                            }
                            if ifaces_changed || adv_changed {
                                maybe_refresh(&address_lookup, true);
                            }
                        } else {
                            interfaces = None;
                        }
                        continue;
                    }
                    Ok(Some(data)) = addrs_change.updated() => {
                        tracing::trace!(?data, "Mdns address changed");
                        if advertise {
                            let state = match &mut interfaces {
                                Some(state) => state.get(),
                                None => netwatch::interfaces::State::new().await,
                            };
                            let next_adv = prepare_advertisement(data, &state, &bindings, &filter);
                            if last_advertisement.as_ref() != Some(&next_adv) {
                                apply_advertisement(&address_lookup, &next_adv);
                                last_advertisement = Some(next_adv);
                                maybe_refresh(&address_lookup, true);
                            }
                        }
                        continue;
                    }
                };
                let msg = match msg {
                    None => {
                        error!("Mdns channel closed");
                        error!("closing Mdns");
                        timeouts.abort_all();
                        address_lookup.shutdown().await;
                        return;
                    }
                    Some(msg) => msg,
                };
                match msg {
                    Message::Discovery(DiscoveryUpdate::Reset) => {
                        reset_snapshots(&mut endpoint_addrs, &mut senders, &mut subscribers);
                        maybe_refresh(&address_lookup, false);
                    }
                    Message::Discovery(DiscoveryUpdate::Peer(key, data)) => {
                        update_link(
                            key,
                            data,
                            &mut endpoint_addrs,
                            &mut senders,
                            &mut subscribers,
                        );
                    }
                    Message::Resolve(endpoint_id, sender) => {
                        if sender.is_closed() {
                            continue;
                        }
                        let id = last_id + 1;
                        last_id = id;
                        trace!(?endpoint_id, "Mdns Message::SendAddrs");
                        if let Some(item) = endpoint_addrs
                            .get(&endpoint_id)
                            .and_then(|s| s.item.as_ref())
                        {
                            debug!(?item, "sending AddressLookupItem");
                            sender.send(Some(item.clone())).ok();
                        } else {
                            maybe_refresh(&address_lookup, false);
                        }
                        let query = sender.clone();
                        if let Some(senders_for_endpoint_id) = senders.get_mut(&endpoint_id) {
                            senders_for_endpoint_id.insert(id, sender);
                        } else {
                            let mut senders_for_endpoint_id = HashMap::new();
                            senders_for_endpoint_id.insert(id, sender);
                            senders.insert(endpoint_id, senders_for_endpoint_id);
                        }
                        let timeout_sender = task_sender.clone();
                        timeouts.spawn(async move {
                            tokio::select! {
                                _ = time::sleep(LOOKUP_DURATION) => {},
                                _ = query.closed() => {},
                            }
                            trace!(?endpoint_id, "resolution ended");
                            timeout_sender
                                .send(Message::Timeout(endpoint_id, id))
                                .await
                                .ok();
                        });
                    }
                    Message::Timeout(endpoint_id, id) => {
                        trace!(?endpoint_id, "Mdns Message::Timeout");
                        if let Some(senders_for_endpoint_id) = senders.get_mut(&endpoint_id) {
                            senders_for_endpoint_id.remove(&id);
                            if senders_for_endpoint_id.is_empty() {
                                senders.remove(&endpoint_id);
                            }
                        }
                    }
                    Message::Subscribe(subscriber) => {
                        trace!("Mdns Message::Subscribe");
                        if subscriber.is_closed() {
                            continue;
                        }
                        subscribers.push(subscriber);
                        maybe_refresh(&address_lookup, false);
                    }
                }
            }
        };
        let handle =
            task::spawn(address_lookup_fut.instrument(info_span!("swarm-discovery.actor")));
        Ok(Self {
            handle: Arc::new(AbortOnDropHandle::new(handle)),
            sender: send,
            local_addrs,
        })
    }

    /// Subscribe to discovered endpoints.
    pub async fn subscribe(&self) -> impl Stream<Item = DiscoveryEvent> + Unpin + use<> {
        let (sender, recv) = mpsc::channel(20);
        let address_lookup_sender = self.sender.clone();
        address_lookup_sender
            .send(Message::Subscribe(sender))
            .await
            .ok();
        tokio_stream::wrappers::ReceiverStream::new(recv)
    }

    fn spawn_discoverer(
        endpoint_id: PublicKey,
        advertise: bool,
        discovery: Arc<DiscoveryQueue>,
        socketaddrs: BTreeSet<SocketAddr>,
        service_name: String,
        steady_max_interval: Option<Duration>,
        rt: &tokio::runtime::Handle,
    ) -> Result<DropGuard, AddressLookupBuilderError> {
        let callback = move |discovered: &str, peer: &Peer| {
            trace!(discovered, ?peer, "Received peer information from Mdns");
            match PublicKey::from_str(discovered) {
                Ok(id) if id != endpoint_id => discovery.push(id, peer.clone()),
                Ok(_) => {}
                Err(e) => warn!(
                    discovered,
                    "couldn't parse endpoint_id from mdns Address Lookup: {e:?}"
                ),
            }
        };
        let endpoint_id_str = data_encoding::BASE32_NOPAD
            .encode(endpoint_id.as_bytes())
            .to_ascii_lowercase();
        let mut discoverer = Discoverer::new_interactive(service_name, endpoint_id_str)
            .with_callback(callback)
            .with_ip_class(IpClass::Auto);
        if let Some(steady_max_interval) = steady_max_interval {
            discoverer = discoverer.with_steady_max_interval(steady_max_interval);
        }
        if advertise {
            let addrs = MdnsAddressLookup::socketaddrs_to_addrs(socketaddrs.iter());
            for addr in addrs {
                discoverer = discoverer.with_addrs(addr.0, addr.1);
            }
        }
        discoverer
            .spawn(rt)
            .map_err(|e| AddressLookupBuilderError::from_err("mdns", e))
    }

    fn socketaddrs_to_addrs<'a>(
        socketaddrs: impl Iterator<Item = &'a SocketAddr>,
    ) -> HashMap<u16, Vec<IpAddr>> {
        let mut addrs: HashMap<u16, Vec<IpAddr>> = HashMap::default();
        for socketaddr in socketaddrs {
            addrs
                .entry(socketaddr.port())
                .and_modify(|a| a.push(socketaddr.ip()))
                .or_insert(vec![socketaddr.ip()]);
        }
        addrs
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MulticastInterfaces {
    v4: Vec<Ipv4Addr>,
    v6: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PublishedAdvertisement {
    addrs: BTreeSet<SocketAddr>,
    relay_url: Option<RelayUrl>,
    user_data: Option<UserData>,
}

#[derive(Debug)]
struct RefreshThrottle {
    cooldown: Duration,
    last_refresh: Option<Instant>,
}

impl RefreshThrottle {
    fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_refresh: None,
        }
    }

    fn should_refresh(&mut self, force: bool, now: Instant) -> bool {
        if force
            || self
                .last_refresh
                .is_none_or(|last| now.saturating_duration_since(last) >= self.cooldown)
        {
            self.last_refresh = Some(now);
            true
        } else {
            false
        }
    }
}

fn sort_interfaces_canonically(
    state: &netwatch::interfaces::State,
    ifaces: &mut [&netwatch::interfaces::Interface],
) {
    ifaces.sort_by(|a, b| {
        (!state.is_default_route_interface(a))
            .cmp(&!state.is_default_route_interface(b))
            .then_with(|| a.index().cmp(&b.index()))
            .then_with(|| a.name().cmp(b.name()))
    });
}

fn collect_multicast_interface_lists(
    interfaces: &[&netwatch::interfaces::Interface],
) -> MulticastInterfaces {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for interface in interfaces {
        let mut iface_v4 = BTreeSet::new();
        let mut has_v6 = false;
        for address in interface.addrs() {
            match address {
                netwatch::interfaces::IpNet::V4(net) => {
                    iface_v4.insert(net.addr());
                }
                netwatch::interfaces::IpNet::V6 { .. } if interface.index() != 0 => {
                    // Multicast membership names a link. Global and ULA
                    // addresses correctly have scope zero, while their link
                    // still has a usable interface index.
                    has_v6 = true;
                }
                _ => {}
            }
        }
        for addr in iface_v4 {
            if !v4.contains(&addr) {
                v4.push(addr);
            }
        }
        if has_v6 && !v6.contains(&interface.index()) {
            v6.push(interface.index());
        }
    }
    MulticastInterfaces { v4, v6 }
}

/// Selects interfaces eligible for LAN mDNS multicast in canonical order
/// (default-route link first). Falls back to running non-excluded, non-tunnel
/// interfaces when strict filtering yields no usable IPv4 or IPv6 multicast link
/// (e.g. isolated CI containers without a default route).
fn select_multicast_interfaces<'a>(
    state: &'a netwatch::interfaces::State,
) -> (Vec<&'a netwatch::interfaces::Interface>, MulticastInterfaces) {
    let mut strict: Vec<&netwatch::interfaces::Interface> = state
        .interfaces
        .values()
        .filter(|iface| state.lan_multicast_interface_eligible(iface))
        .collect();
    sort_interfaces_canonically(state, &mut strict);
    let strict_lists = collect_multicast_interface_lists(&strict);
    if !strict_lists.v4.is_empty() || !strict_lists.v6.is_empty() {
        return (strict, strict_lists);
    }

    let mut fallback: Vec<&netwatch::interfaces::Interface> = state
        .interfaces
        .values()
        .filter(|iface| {
            iface.is_running()
                && !netwatch::interfaces::is_excluded_virtual_interface(iface)
                && iface.kind() != netwatch::interfaces::InterfaceKind::Tunnel
        })
        .collect();
    sort_interfaces_canonically(state, &mut fallback);
    let fallback_lists = collect_multicast_interface_lists(&fallback);
    (fallback, fallback_lists)
}

fn prepare_advertisement(
    data: EndpointData,
    interfaces: &netwatch::interfaces::State,
    bindings: &[SocketAddr],
    filter: &AddrFilter,
) -> PublishedAdvertisement {
    let (eligible_ifaces, _) = select_multicast_interfaces(interfaces);
    let eligible_ips: BTreeSet<IpAddr> = eligible_ifaces
        .iter()
        .flat_map(|iface| iface.addrs().map(|net| net.addr().to_canonical()))
        .collect();
    let ineligible_ips: BTreeSet<IpAddr> = interfaces
        .interfaces
        .values()
        .flat_map(|iface| iface.addrs().map(|net| net.addr().to_canonical()))
        .filter(|ip| !eligible_ips.contains(ip))
        .collect();

    let mut data = data;
    for binding in bindings {
        if let SocketAddr::V6(binding) = binding
            && binding.ip().is_unspecified()
        {
            for interface in &eligible_ifaces {
                for address in interface.addrs() {
                    if let netwatch::interfaces::IpNet::V6 {
                        net,
                        scope_id,
                        flags,
                    } = address
                        && net.addr().is_unicast_link_local()
                        && !flags.tentative
                        && !flags.duplicated
                    {
                        data.add_ip_addrs(vec![SocketAddr::V6(std::net::SocketAddrV6::new(
                            net.addr(),
                            binding.port(),
                            0,
                            scope_id,
                        ))]);
                    }
                }
            }
        }
    }

    let data = data.apply_filter(filter).into_owned();
    let has_bindings = !bindings.is_empty();
    let addrs = data
        .ip_addrs()
        .copied()
        .filter(|addr| {
            let ip = addr.ip().to_canonical();
            if ip.is_unspecified() || ip.is_loopback() || eligible_ips.contains(&ip) {
                return true;
            }
            if ineligible_ips.contains(&ip) || netwatch::interfaces::is_excluded_virtual_ip(ip) {
                return false;
            }
            // When bound to a live endpoint socket, drop non-local observed
            // external addresses (e.g. QAD/STUN public IPv4 mappings) so
            // external port jitter never triggers LAN mDNS republish storms.
            !has_bindings
        })
        .collect();

    PublishedAdvertisement {
        addrs,
        relay_url: data.relay_urls().next().cloned(),
        user_data: data.user_data().cloned(),
    }
}

fn apply_advertisement(address_lookup: &DropGuard, adv: &PublishedAdvertisement) {
    let addrs: Vec<(u16, Vec<IpAddr>)> =
        MdnsAddressLookup::socketaddrs_to_addrs(adv.addrs.iter())
            .into_iter()
            .collect();
    address_lookup.replace_addrs(addrs);
    match &adv.relay_url {
        Some(relay) => {
            if let Err(err) = address_lookup
                .set_txt_attribute(RELAY_URL_ATTRIBUTE.to_string(), Some(relay.to_string()))
            {
                warn!("Failed to set the relay url in mDNS: {err:?}");
            }
        }
        None => address_lookup.remove_txt_attribute(RELAY_URL_ATTRIBUTE.to_string()),
    }
    match &adv.user_data {
        Some(user_data) => {
            if let Err(err) = address_lookup.set_txt_attribute(
                USER_DATA_ATTRIBUTE.to_string(),
                Some(user_data.to_string()),
            ) {
                warn!("Failed to set the user-defined data in mDNS: {err:?}");
            }
        }
        None => address_lookup.remove_txt_attribute(USER_DATA_ATTRIBUTE.to_string()),
    }
}

fn configure_interfaces(
    service: &DropGuard,
    state: &netwatch::interfaces::State,
    previous: Option<&MulticastInterfaces>,
) -> (MulticastInterfaces, bool) {
    let (_, current) = select_multicast_interfaces(state);
    let v4_changed = previous.is_none_or(|prev| prev.v4 != current.v4);
    let v6_changed = previous.is_none_or(|prev| prev.v6 != current.v6);
    if v4_changed {
        service.set_ipv4_interfaces(current.v4.clone());
    }
    if v6_changed {
        service.set_ipv6_interfaces(current.v6.clone());
    }
    (current, v4_changed || v6_changed)
}

fn peer_data(peer: &Peer) -> EndpointData {
    let ip_addrs: BTreeSet<SocketAddr> = peer
        .addrs()
        .iter()
        .filter_map(|(ip, port)| match ip {
            IpAddr::V6(ip) if ip.is_unicast_link_local() => (peer.receive_scope != 0).then(|| {
                SocketAddr::V6(std::net::SocketAddrV6::new(
                    *ip,
                    *port,
                    0,
                    peer.receive_scope,
                ))
            }),
            _ => Some(SocketAddr::new(*ip, *port)),
        })
        .collect();

    // Get the relay url from the resolved peer info. We expect an attribute that parses as
    // a `RelayUrl`. Otherwise, omit.
    let relay_url = if let Some(Some(relay_url)) = peer.txt_attribute(RELAY_URL_ATTRIBUTE) {
        match relay_url.parse() {
            Err(err) => {
                debug!("failed to parse relay url from TXT attribute: {err}");
                None
            }
            Ok(url) => Some(url),
        }
    } else {
        None
    };

    // Get the user-defined data from the resolved peer info. We expect an attribute with a value
    // that parses as `UserData`. Otherwise, omit.
    let user_data = if let Some(Some(user_data)) = peer.txt_attribute(USER_DATA_ATTRIBUTE) {
        match user_data.parse() {
            Err(err) => {
                debug!("failed to parse user data from TXT attribute: {err}");
                None
            }
            Ok(data) => Some(data),
        }
    } else {
        None
    };

    let mut data = EndpointData::from(ip_addrs);
    if let Some(relay_url) = relay_url {
        data.add_relay_url(relay_url);
    }
    data.set_user_data(user_data);
    data
}

impl AddressLookup for MdnsAddressLookup {
    /// Resolve a node snapshot for ten seconds. Slow readers coalesce updates.
    /// IPv6 link-local candidates retain their receiving scope until that link
    /// expires. Other addresses and TXT follow the latest live advertisement.
    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<BoxStream<Result<AddressLookupItem, AddressLookupError>>> {
        use futures_util::{FutureExt, StreamExt};

        let (send, recv) = watch::channel(None);
        let address_lookup_sender = self.sender.clone();
        let stream = async move {
            address_lookup_sender
                .send(Message::Resolve(endpoint_id, send))
                .await
                .ok();
            tokio_stream::wrappers::WatchStream::new(recv)
                .filter_map(|item| futures_util::future::ready(item.map(Ok)))
        };
        Some(Box::pin(stream.flatten_stream()))
    }

    fn publish(&self, data: &EndpointData) {
        // Listening-only services still need the new interface snapshot.
        // The actor keeps address and TXT announcements behind advertise.
        self.local_addrs.set(Some(data.clone())).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn item(endpoint_id: PublicKey) -> AddressLookupItem {
        AddressLookupItem::new(
            EndpointInfo::from_parts(endpoint_id, EndpointData::default()),
            NAME,
            None,
        )
    }

    #[test]
    fn discovery_queue_coalesces_in_latest_event_order_and_resets_on_overflow() {
        let mut pending = PendingDiscovery::new(2);
        assert!(!pending.push("a", "discovered"));
        assert!(!pending.push("b", "discovered"));
        assert!(!pending.push("a", "expired"));
        assert_eq!(pending.entries.len(), 2);
        assert_eq!(
            pending.pop(),
            Some(DiscoveryUpdate::Peer("b", "discovered"))
        );
        assert_eq!(pending.pop(), Some(DiscoveryUpdate::Peer("a", "expired")));
        assert!(pending.pop().is_none());

        pending.push("a", "discovered");
        pending.push("b", "expired");
        assert!(pending.push("c", "discovered"));
        assert_eq!(pending.pop(), Some(DiscoveryUpdate::Reset));
        assert_eq!(pending.pop(), Some(DiscoveryUpdate::Peer("b", "expired")));
        assert_eq!(
            pending.pop(),
            Some(DiscoveryUpdate::Peer("c", "discovered"))
        );
        assert!(pending.pop().is_none());

        pending.push("a", "expired");
        pending.push("a", "rediscovered");
        assert_eq!(
            pending.pop(),
            Some(DiscoveryUpdate::Peer("a", "rediscovered"))
        );
    }

    #[tokio::test]
    async fn slow_resolver_keeps_both_links_until_their_individual_expiry() {
        let id = iroh::SecretKey::generate().public();
        let global: SocketAddr = "192.0.2.1:99".parse().unwrap();
        let local = |scope, port| {
            SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                port,
                0,
                scope,
            ))
        };
        let data = |scope, port| EndpointData::from(BTreeSet::from([global, local(scope, port)]));
        let lookup = MdnsAddressLookup::builder()
            .advertise(false)
            .service_name("miocube-scopes")
            .build(iroh::SecretKey::generate().public())
            .unwrap();
        let mut slow = lookup.resolve(id).unwrap();
        let mut pending = PendingDiscovery::new(2);
        assert!(!pending.push((id, 7), Some(data(7, 10))));
        assert!(!pending.push((id, 9), Some(data(9, 30))));
        assert!(!pending.push((id, 7), Some(data(7, 30))));

        time::timeout(Duration::from_secs(5), async {
            // Register before delivering the burst. A fresh resolve after it
            // also serves as a barrier for the deliberately slow reader.
            assert!(futures_util::poll!(slow.next()).is_pending());
            while let Some(update) = pending.pop() {
                lookup
                    .sender
                    .send(Message::Discovery(update))
                    .await
                    .unwrap();
            }
            let mut fresh = lookup.resolve(id).unwrap();
            let both = fresh.next().await.unwrap().unwrap();
            assert_eq!(both.ip_addrs().count(), 3);
            assert_eq!(
                both.ip_addrs().copied().collect::<BTreeSet<_>>(),
                BTreeSet::from([global, local(7, 30), local(9, 30)])
            );
            let latest = slow.next().await.unwrap().unwrap();
            assert_eq!(latest.endpoint_info(), both.endpoint_info());

            let mut events = lookup.subscribe().await;
            let expire = |scope| Message::Discovery(DiscoveryUpdate::Peer((id, scope), None));
            lookup.sender.send(expire(7)).await.unwrap();
            let remaining = slow.next().await.unwrap().unwrap();
            assert_eq!(
                remaining.ip_addrs().copied().collect::<BTreeSet<_>>(),
                BTreeSet::from([global, local(9, 30)])
            );
            lookup.sender.send(expire(9)).await.unwrap();
            assert_eq!(
                events.next().await.unwrap(),
                DiscoveryEvent::Expired { endpoint_id: id }
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn subscribing_prunes_closed_senders_even_without_events() {
        let mut subscribers = Subscribers::new();
        let (old, receiver) = mpsc::channel(1);
        subscribers.push(old);
        drop(receiver);
        let (current, _receiver) = mpsc::channel(1);
        subscribers.push(current);
        assert_eq!(subscribers.0.len(), 1);
        assert!(!subscribers.0[0].is_closed());
    }

    #[tokio::test]
    async fn expiry_and_overflow_clear_slow_resolver_snapshots() {
        let endpoint_id = iroh::SecretKey::generate().public();
        let item = item(endpoint_id);
        let (sender, receiver) = watch::channel(Some(item.clone()));
        let (closed, closed_receiver) = watch::channel(Some(item.clone()));
        drop(closed_receiver);
        let mut senders = HashMap::from([(endpoint_id, HashMap::from([(1, sender), (2, closed)]))]);
        let snapshot = EndpointSnapshot {
            links: vec![],
            item: Some(item.clone()),
        };
        let mut addrs = HashMap::from([(endpoint_id, snapshot)]);
        let (subscriber, mut events) = mpsc::channel(4);
        let mut subscribers = Subscribers::new();
        subscribers.push(subscriber);

        expire_endpoint(endpoint_id, &mut addrs, &mut senders, &mut subscribers);
        assert!(addrs.is_empty());
        assert_eq!(senders[&endpoint_id].len(), 1);
        assert!(receiver.borrow().is_none());
        let mut slow = tokio_stream::wrappers::WatchStream::new(receiver);
        assert!(slow.next().await.unwrap().is_none());
        assert_eq!(
            events.try_recv().unwrap(),
            DiscoveryEvent::Expired { endpoint_id }
        );

        let (sender, receiver) = watch::channel(Some(item.clone()));
        senders.entry(endpoint_id).or_default().insert(3, sender);
        addrs.insert(
            endpoint_id,
            EndpointSnapshot {
                links: vec![],
                item: Some(item),
            },
        );
        reset_snapshots(&mut addrs, &mut senders, &mut subscribers);
        assert!(addrs.is_empty());
        assert!(receiver.borrow().is_none());
        assert_eq!(
            events.try_recv().unwrap(),
            DiscoveryEvent::Expired { endpoint_id }
        );
    }

    fn test_interface(
        name: &str,
        index: u32,
        kind: netwatch::interfaces::InterfaceKind,
        is_up: bool,
        is_default_route: bool,
        addrs: Vec<netwatch::interfaces::IpNet>,
    ) -> netwatch::interfaces::Interface {
        netwatch::interfaces::Interface::from_spec(netwatch::interfaces::InterfaceSpec {
            name: name.to_string(),
            friendly_name: None,
            description: None,
            index,
            is_up,
            mac_addr: None,
            addrs,
            kind,
            is_default_route,
        })
    }

    #[test]
    fn select_multicast_interfaces_filters_virtual_and_falls_back_when_empty() {
        use netwatch::interfaces::{InterfaceKind, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net, State};

        let eth0 = test_interface(
            "eth0",
            2,
            InterfaceKind::Regular,
            true,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 10), 24).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::10".parse().unwrap(), 64).unwrap(),
                    scope_id: 2,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let wg0 = test_interface(
            "wg0",
            3,
            InterfaceKind::Tunnel,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 2), 32).unwrap(),
            )],
        );
        let miocube0 = test_interface(
            "miocube0",
            4,
            InterfaceKind::Tunnel,
            true,
            false,
            vec![IpNet::V6 {
                net: Ipv6Net::new("fd39::2".parse().unwrap(), 64).unwrap(),
                scope_id: 4,
                flags: Ipv6AddrFlags::default(),
            }],
        );
        let docker0 = test_interface(
            "docker0",
            5,
            InterfaceKind::VirtualBridge,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
            )],
        );
        let eth1_down = test_interface(
            "eth1",
            6,
            InterfaceKind::Regular,
            false,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 2, 10), 24).unwrap(),
            )],
        );

        let state = State::from_interfaces(
            vec![docker0.clone(), wg0.clone(), miocube0.clone(), eth1_down, eth0],
            Some("eth0".to_string()),
        );
        let (selected, lists) = select_multicast_interfaces(&state);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name(), "eth0");
        assert_eq!(lists.v4, vec![Ipv4Addr::new(192, 168, 1, 10)]);
        assert_eq!(lists.v6, vec![2]);

        // Strict filter empty (e.g. CI container with only non-default bridge + tunnels):
        // falls back to running non-excluded, non-tunnel interfaces.
        let fallback_state = State::from_interfaces(vec![docker0, wg0, miocube0], None);
        let (fallback_selected, fallback_lists) = select_multicast_interfaces(&fallback_state);
        assert_eq!(fallback_selected.len(), 1);
        assert_eq!(fallback_selected[0].name(), "docker0");
        assert_eq!(fallback_lists.v4, vec![Ipv4Addr::new(172, 17, 0, 1)]);
        assert!(fallback_lists.v6.is_empty());
    }

    #[test]
    fn advertisement_diff_ignores_virtual_and_external_qad_jitter() {
        use netwatch::interfaces::{InterfaceKind, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net, State};

        let eth0 = test_interface(
            "eth0",
            2,
            InterfaceKind::Regular,
            true,
            true,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 10), 24).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::10".parse().unwrap(), 64).unwrap(),
                    scope_id: 2,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let wg0 = test_interface(
            "wg0",
            3,
            InterfaceKind::Tunnel,
            true,
            false,
            vec![
                IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 2), 32).unwrap()),
                IpNet::V6 {
                    net: Ipv6Net::new("fe80::20".parse().unwrap(), 64).unwrap(),
                    scope_id: 3,
                    flags: Ipv6AddrFlags::default(),
                },
            ],
        );
        let docker0 = test_interface(
            "docker0",
            5,
            InterfaceKind::VirtualBridge,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
            )],
        );
        let state = State::from_interfaces(vec![eth0, wg0, docker0], Some("eth0".to_string()));
        let bindings = vec![
            SocketAddr::from(([0, 0, 0, 0], 5000)),
            SocketAddr::from(([0u16; 8], 5000)),
        ];
        let filter = AddrFilter::default();
        let relay1: RelayUrl = "https://relay-a.example.com".parse().unwrap();
        let relay2: RelayUrl = "https://relay-b.example.com".parse().unwrap();

        let mut data1 = EndpointData::from(BTreeSet::from([
            "192.168.1.10:5000".parse::<SocketAddr>().unwrap(),
            "100.64.0.2:5000".parse::<SocketAddr>().unwrap(),
            "172.17.0.1:5000".parse::<SocketAddr>().unwrap(),
            "203.0.113.5:41001".parse::<SocketAddr>().unwrap(),
        ]));
        data1.add_relay_url(relay1.clone());

        let adv1 = prepare_advertisement(data1, &state, &bindings, &filter);
        let expected_v6 = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::10".parse().unwrap(),
            5000,
            0,
            2,
        ));
        assert_eq!(
            adv1.addrs,
            BTreeSet::from([
                "192.168.1.10:5000".parse::<SocketAddr>().unwrap(),
                expected_v6,
            ])
        );
        assert_eq!(adv1.relay_url, Some(relay1.clone()));

        // External QAD port jitter + extra secondary relay must not change the
        // filtered LAN advertisement.
        let mut data2 = EndpointData::from(BTreeSet::from([
            "192.168.1.10:5000".parse::<SocketAddr>().unwrap(),
            "100.64.0.2:5000".parse::<SocketAddr>().unwrap(),
            "203.0.113.5:49999".parse::<SocketAddr>().unwrap(),
        ]));
        data2.add_relay_url(relay1.clone());
        data2.add_relay_url(relay2);
        let adv2 = prepare_advertisement(data2, &state, &bindings, &filter);
        assert_eq!(adv2, adv1);

        // Actual LAN port change must produce a different advertisement.
        let mut data3 = EndpointData::from(BTreeSet::from([
            "192.168.1.10:5001".parse::<SocketAddr>().unwrap(),
        ]));
        data3.add_relay_url(relay1);
        let adv3 = prepare_advertisement(data3, &state, &bindings, &filter);
        assert_ne!(adv3, adv1);
    }

    #[test]
    fn multicast_interface_diff_ignores_order_and_virtual_churn() {
        use netwatch::interfaces::{InterfaceKind, IpNet, Ipv4Net, State};

        let eth0 = test_interface(
            "eth0",
            2,
            InterfaceKind::Regular,
            true,
            true,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 1, 10), 24).unwrap(),
            )],
        );
        let eth1 = test_interface(
            "eth1",
            3,
            InterfaceKind::Regular,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(192, 168, 2, 10), 24).unwrap(),
            )],
        );
        let docker0 = test_interface(
            "docker0",
            9,
            InterfaceKind::VirtualBridge,
            true,
            false,
            vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 17, 0, 1), 16).unwrap(),
            )],
        );

        let state_a =
            State::from_interfaces(vec![eth0.clone(), eth1.clone()], Some("eth0".to_string()));
        let state_b = State::from_interfaces(
            vec![docker0, eth1, eth0],
            Some("eth0".to_string()),
        );
        let (_, lists_a) = select_multicast_interfaces(&state_a);
        let (_, lists_b) = select_multicast_interfaces(&state_b);
        assert_eq!(lists_a, lists_b);
        // Default route interface must be ordered first.
        assert_eq!(
            lists_a.v4,
            vec![Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(192, 168, 2, 10)]
        );
    }

    #[test]
    fn refresh_throttle_enforces_30s_cooldown_unless_forced() {
        let mut throttle = RefreshThrottle::new(REFRESH_COOLDOWN);
        let t0 = Instant::now();
        assert!(throttle.should_refresh(false, t0));
        assert!(!throttle.should_refresh(false, t0 + Duration::from_secs(5)));
        assert!(!throttle.should_refresh(false, t0 + Duration::from_secs(29)));
        assert!(throttle.should_refresh(false, t0 + Duration::from_secs(30)));
        assert!(throttle.should_refresh(true, t0 + Duration::from_secs(31)));
        assert!(!throttle.should_refresh(false, t0 + Duration::from_secs(45)));
    }
}
