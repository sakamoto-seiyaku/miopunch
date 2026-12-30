//! Durable member route hints. A hint never establishes membership or permission.
use crate::{admission_gate::AdmissionGate, resources::ResourceConfig};
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{Connection, MemberDialSource},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
};

// A preference window, not an authorization lifetime. Older hints remain cold
// fallback candidates and have to pass the ordinary handshake again.
const RECENT_SECONDS: u64 = 300;
const MAX_PEERS: usize = 64;
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
const MAX_ROUTES: usize = 8;
const STALE_DIRECT_DOWNSAMPLE_FAILURES: u32 = 3;
const STALE_DIRECT_SAMPLE_STRIDE: u32 = 4;

/// Controls whether historical direct IP candidates are downsampled during
/// repeated offline background retries. Persisted records are never deleted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SavedCandidatePolicy {
    pub background: bool,
    pub consecutive_failures: u32,
    pub healthy_relay_reachable: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct SavedContact {
    id: EndpointId,
    routes: Vec<SavedRoute>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct SavedRoute {
    address: TransportAddr,
    observed_at: u64,
    verified: bool,
}
impl SavedRoute {
    fn is_recent(&self, now: u64) -> bool {
        now >= self.observed_at && now - self.observed_at <= RECENT_SECONDS
    }
}
// Timestamps can lag the live view by at most one renewal interval plus
// the maintenance cadence. Route and verification changes bypass the delay.
const RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
struct Persistence {
    dirty_since: Option<std::time::Instant>,
    urgent: bool,
}

pub(crate) struct MemberContacts {
    file: PathBuf,
    gate: AdmissionGate,
    config: ResourceConfig,
    saved: Mutex<BTreeMap<EndpointId, SavedContact>>,
    persistence: Mutex<Persistence>,
}
impl MemberContacts {
    #[cfg(test)]
    pub(crate) fn hold_writer(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        self.hold_writer_for(std::time::Duration::from_millis(400))
    }
    #[cfg(test)]
    pub(crate) fn hold_writer_for(
        self: &Arc<Self>,
        duration: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        let store = self.clone();
        let (entered, waiting) = std::sync::mpsc::sync_channel(0);
        let writer = std::thread::spawn(move || {
            // Inject contention at in-memory publication, never during disk I/O.
            let _writing = store.saved.lock().unwrap();
            entered.send(()).unwrap();
            std::thread::sleep(duration);
        });
        waiting.recv().unwrap();
        writer
    }
    // The explicit remember API is synchronous. Async connection/maintenance
    // callers move the entire refresh + lock + flush operation off their
    // runtime thread, so their existing deadline/cancellation can wake.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        operation: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || operation(&store))
            .await
            .map_err(io::Error::other)?
    }
    pub(crate) async fn candidates(
        self: &Arc<Self>,
        peer: EndpointId,
    ) -> io::Result<Vec<(TransportAddr, MemberDialSource)>> {
        self.candidates_with_policy(peer, SavedCandidatePolicy::default())
            .await
    }

    pub(crate) async fn candidates_with_policy(
        self: &Arc<Self>,
        peer: EndpointId,
        policy: SavedCandidatePolicy,
    ) -> io::Result<Vec<(TransportAddr, MemberDialSource)>> {
        // A contended publication must remain cancellable on a current-thread runtime.
        let entry = match self.saved.try_lock() {
            Ok(saved) => Some(saved.get(&peer).cloned()),
            Err(_) => None,
        };
        let entry = match entry {
            Some(entry) => entry,
            None => {
                self.blocking(move |store| Ok(store.saved.lock().unwrap().get(&peer).cloned()))
                    .await?
            }
        };
        Ok(if self.gate.member_contact_allowed(peer) {
            self.routes_for_with_policy(entry.as_ref(), policy)
        } else {
            Vec::new()
        })
    }
    pub(crate) async fn observe_async(self: &Arc<Self>, connection: &Connection) -> io::Result<()> {
        let connection = connection.clone();
        self.blocking(move |store| store.observe(&connection)).await
    }
    pub(crate) async fn observe_member(
        self: &Arc<Self>,
        connection: &iroh::endpoint::MemberConnection,
    ) -> io::Result<()> {
        let connection = connection.clone();
        self.blocking(move |store| {
            if store.gate.member_contact_allowed(connection.remote_id()) {
                store.record_observations([(
                    connection.remote_id(),
                    store.path_routes(connection.paths()),
                )])?;
            }
            Ok(())
        })
        .await
    }
    pub(crate) async fn observe_event(
        self: &Arc<Self>,
        peer: EndpointId,
        event: iroh::endpoint::PathEvent,
    ) -> io::Result<()> {
        let iroh::endpoint::PathEvent::Closed {
            remote_addr,
            last_stats,
            ..
        } = event
        else {
            return Ok(());
        };
        self.blocking(move |store| {
            if store.gate.member_contact_allowed(peer)
                && let Some(route) = store.verified_route(&remote_addr, *last_stats)
            {
                store.record_observations([(peer, vec![route])])?;
            }
            Ok(())
        })
        .await
    }
    pub(crate) async fn refresh_async(self: &Arc<Self>) -> io::Result<()> {
        self.blocking(Self::refresh).await
    }
    pub(crate) fn open(
        directory: PathBuf,
        gate: AdmissionGate,
        config: ResourceConfig,
    ) -> io::Result<Self> {
        let file = directory.join("member.contacts.json");
        let saved: Vec<SavedContact> = match std::fs::read(&file) {
            Ok(bytes) if bytes.len() <= MAX_SNAPSHOT_BYTES => {
                serde_json::from_slice(&bytes).map_err(io::Error::other)?
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "member contacts too large",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        if saved.len() > MAX_PEERS || saved.iter().any(|entry| entry.routes.len() > MAX_ROUTES) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "member contacts exceed node bounds",
            ));
        }
        Ok(Self {
            file,
            gate,
            config,
            persistence: Mutex::default(),
            saved: Mutex::new(saved.into_iter().map(|s| (s.id, s)).collect()),
        })
    }
    fn permitted(&self, route: &TransportAddr) -> bool {
        match route {
            TransportAddr::Ip(addr) => {
                !self.config.udp_direct_disabled && self.config.allows_direct_socket_addr(addr)
            }
            TransportAddr::Relay(url) => self
                .config
                .allows(url.as_str(), crate::resources::ResourceUse::DataRelay),
            TransportAddr::Custom(address)
                if address.id() == crate::tcp_transport::DATA_TRANSPORT_ID =>
            {
                self.config.allows_custom(address)
                    && crate::tcp_transport::TcpTransport::socket_addr(address)
                        .is_ok_and(|address| !address.ip().is_unspecified() && address.port() != 0)
            }
            // Signaling and session-scoped custom routes are not redial hints.
            _ => false,
        }
    }
    pub(crate) fn observe(&self, connection: &Connection) -> io::Result<()> {
        self.record_observations(self.connection_routes(connection))
    }
    fn connection_routes(&self, connection: &Connection) -> Option<(EndpointId, Vec<SavedRoute>)> {
        self.gate
            .allows_member_path_upgrade(connection)
            .then(|| (connection.remote_id(), self.path_routes(connection.paths())))
    }
    fn path_routes(&self, paths: iroh::endpoint::PathList<'_>) -> Vec<SavedRoute> {
        paths
            .iter()
            .filter_map(|path| self.verified_route(path.remote_addr(), path.stats()))
            .take(MAX_ROUTES)
            .collect()
    }
    fn verified_route(
        &self,
        address: &TransportAddr,
        stats: iroh::endpoint::PathStats,
    ) -> Option<SavedRoute> {
        if !self.permitted(address) {
            return None;
        }
        let ack = stats.acknowledgment?;
        Some(SavedRoute {
            address: address.clone(),
            observed_at: crate::service_policy::now()
                .saturating_sub(ack.received_at.elapsed().as_secs()),
            verified: true,
        })
    }
    pub(crate) fn advertised(
        &self,
        connection: &Connection,
        address: EndpointAddr,
    ) -> io::Result<()> {
        if address.id != connection.remote_id() || !self.gate.allows_member_path_upgrade(connection)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "contact requires its current authenticated member connection",
            ));
        }
        if address.addrs.len() > MAX_ROUTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many member contact routes",
            ));
        }
        let verified = self.path_routes(connection.paths());
        let now = crate::service_policy::now();
        let announced = address
            .addrs
            .into_iter()
            .filter(|address| self.permitted(address))
            .map(|address| SavedRoute {
                address,
                observed_at: now,
                verified: false,
            })
            .collect();
        self.record_observations([(address.id, verified), (address.id, announced)])
    }
    fn record_observations(
        &self,
        observations: impl IntoIterator<Item = (EndpointId, Vec<SavedRoute>)>,
    ) -> io::Result<()> {
        let mut disk = self.persistence.lock().unwrap();
        let now = crate::service_policy::now();
        {
            let mut saved = self.saved.lock().unwrap();
            for (id, routes) in observations {
                if routes.is_empty() {
                    continue;
                }
                let current = saved.get(&id);
                let Some(entry) = Self::updated_contact(current, id, routes, now) else {
                    continue;
                };
                disk.dirty_since.get_or_insert_with(std::time::Instant::now);
                disk.urgent |= current.is_none_or(|old| {
                    old.routes.len() != entry.routes.len()
                        || entry.routes.iter().any(|new| {
                            !old.routes.iter().any(|prior| {
                                prior.address == new.address && prior.verified == new.verified
                            })
                        })
                });
                if saved.len() >= MAX_PEERS && !saved.contains_key(&id) {
                    let oldest = *saved
                        .iter()
                        .min_by_key(|(_, s)| {
                            s.routes.iter().map(|r| r.observed_at).max().unwrap_or(0)
                        })
                        .unwrap()
                        .0;
                    saved.remove(&oldest);
                }
                saved.insert(id, entry);
            }
        }
        if disk.urgent
            || disk
                .dirty_since
                .is_some_and(|at| at.elapsed() >= RENEW_INTERVAL)
        {
            self.flush(&mut disk)?;
        }
        Ok(())
    }

    // Retain the live cache for current dials. On disk, spend bytes on
    // recent verified routes first and spread equal-quality routes over peers.
    fn snapshot(mut image: Vec<SavedContact>, now: u64) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&image).map_err(io::Error::other)?;
        if bytes.len() <= MAX_SNAPSHOT_BYTES {
            return Ok(bytes);
        }
        let mut candidates = Vec::new();
        for (index, entry) in image.iter_mut().enumerate() {
            for (rank, route) in entry.routes.drain(..).enumerate() {
                candidates.push((index, rank, route));
            }
        }
        candidates.sort_by_key(|(_, rank, route)| {
            (
                !route.is_recent(now),
                !route.verified,
                *rank,
                std::cmp::Reverse(route.observed_at),
            )
        });
        let mut size = 2; // JSON array brackets
        let mut peers = 0;
        for (index, _, route) in candidates {
            let entry = &mut image[index];
            let first = entry.routes.is_empty();
            let overhead = if first {
                serde_json::to_vec(entry).map_err(io::Error::other)?.len() + usize::from(peers > 0)
            } else {
                1 // separator inside routes
            };
            let added = overhead + serde_json::to_vec(&route).map_err(io::Error::other)?.len();
            if size + added <= MAX_SNAPSHOT_BYTES {
                size += added;
                peers += usize::from(first);
                entry.routes.push(route);
            }
        }
        image.retain(|entry| !entry.routes.is_empty());
        let bytes = serde_json::to_vec(&image).map_err(io::Error::other)?;
        debug_assert_eq!(bytes.len(), size);
        Ok(bytes)
    }

    fn flush(&self, disk: &mut Persistence) -> io::Result<()> {
        if disk.dirty_since.is_some() {
            let image: Vec<_> = self.saved.lock().unwrap().values().cloned().collect();
            let bytes = Self::snapshot(image, crate::service_policy::now())?;
            crate::native_files::write_private_atomic(&self.file, &bytes)?;
            *disk = Persistence::default();
        }
        Ok(())
    }

    pub(crate) async fn flush_async(self: &Arc<Self>) -> io::Result<()> {
        self.blocking(|store| store.flush(&mut store.persistence.lock().unwrap()))
            .await
    }

    fn updated_contact(
        current: Option<&SavedContact>,
        id: EndpointId,
        routes: Vec<SavedRoute>,
        now: u64,
    ) -> Option<SavedContact> {
        let mut entry = current.cloned().unwrap_or(SavedContact {
            id,
            routes: Vec::new(),
        });
        for route in routes {
            if let Some(old) = entry
                .routes
                .iter_mut()
                .find(|old| old.address == route.address)
            {
                // Expired verification can become a fresh unverified hint;
                // an announcement never renews authenticated path evidence.
                if (route.verified || !old.verified || !old.is_recent(now))
                    && route.observed_at > old.observed_at
                {
                    *old = route;
                } else if route.verified && !old.verified {
                    *old = route;
                }
            } else {
                entry.routes.push(route);
            }
        }
        entry.routes.sort_by_key(|r| {
            (
                !r.is_recent(now),
                std::cmp::Reverse(r.verified),
                std::cmp::Reverse(r.observed_at),
            )
        });
        entry.routes.truncate(MAX_ROUTES);
        if current.is_some_and(|old| old.routes == entry.routes) {
            None
        } else {
            Some(entry)
        }
    }
    pub(crate) fn refresh(&self) -> io::Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        let observations: Vec<_> = self
            .gate
            .live_member_connections()
            .into_iter()
            .chain(self.gate.maintenance().live())
            .filter(|connection| seen.insert(connection.stable_id()))
            .filter_map(|connection| self.connection_routes(&connection))
            .collect();
        self.record_observations(observations)
    }
    pub(crate) fn merge_departure(&self, target: &mut EndpointAddr) {
        if self.gate.departure_contact_allowed(target.id) {
            target.addrs.extend(
                self.saved_candidates(target.id)
                    .into_iter()
                    .map(|(address, _)| address),
            );
        }
    }

    fn saved_candidates(&self, peer: EndpointId) -> Vec<(TransportAddr, MemberDialSource)> {
        self.saved_candidates_with_policy(peer, SavedCandidatePolicy::default())
    }

    pub(crate) fn saved_candidates_with_policy(
        &self,
        peer: EndpointId,
        policy: SavedCandidatePolicy,
    ) -> Vec<(TransportAddr, MemberDialSource)> {
        let entry = self
            .saved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .cloned();
        self.routes_for_with_policy(entry.as_ref(), policy)
    }

    fn routes_for_with_policy(
        &self,
        entry: Option<&SavedContact>,
        policy: SavedCandidatePolicy,
    ) -> Vec<(TransportAddr, MemberDialSource)> {
        let Some(entry) = entry else {
            return Vec::new();
        };
        let now = crate::service_policy::now();
        let mut routes: Vec<_> = entry
            .routes
            .iter()
            .filter(|r| self.permitted(&r.address))
            .collect();
        routes.sort_by_key(|r| {
            (
                std::cmp::Reverse(r.verified),
                std::cmp::Reverse(r.observed_at),
            )
        });
        let downsample_stale_direct = policy.background
            && policy.healthy_relay_reachable
            && policy.consecutive_failures >= STALE_DIRECT_DOWNSAMPLE_FAILURES;
        let mut direct_budget = if !downsample_stale_direct {
            usize::MAX
        } else if policy.consecutive_failures % STALE_DIRECT_SAMPLE_STRIDE == 0 {
            1
        } else {
            0
        };
        routes
            .into_iter()
            .filter(|route| {
                if matches!(route.address, TransportAddr::Relay(_)) {
                    return true;
                }
                if direct_budget > 0 {
                    direct_budget -= 1;
                    true
                } else {
                    false
                }
            })
            .map(|route| {
                let source = if route.is_recent(now)
                    && (route.verified || matches!(route.address, TransportAddr::Relay(_)))
                {
                    MemberDialSource::Recent
                } else {
                    MemberDialSource::Hint
                };
                (route.address.clone(), source)
            })
            .collect()
    }
}

impl miocube_core::connection_coordinator::MemberContactBook for MemberContacts {
    fn candidates(
        self: Arc<Self>,
        peer: EndpointId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = io::Result<Vec<(TransportAddr, MemberDialSource)>>>
                + Send,
        >,
    > {
        Box::pin(async move { MemberContacts::candidates(&self, peer).await })
    }

    fn observe_async<'a>(
        self: Arc<Self>,
        connection: &'a Connection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move { MemberContacts::observe_async(&self, connection).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connection_coordinator::{AttemptContext, ConnectError, SessionPurpose},
        daily_management::ManagementAction,
        native_network::NativeNetwork,
    };
    use std::{
        net::Ipv4Addr,
        time::{Duration, Instant},
    };

    fn hold_writer(store: Arc<MemberContacts>) -> std::thread::JoinHandle<()> {
        store.hold_writer()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn refresh_publishes_all_active_members_together() {
        use crate::{native_client::NativeClient, resources::LanDiscovery};
        use rustix::fs::inotify;

        let directory = tempfile::tempdir().unwrap();
        let config = ResourceConfig {
            replacement: Some(Vec::new()),
            tcp_direct_disabled: true,
            lan_discovery: LanDiscovery::Disabled,
            ..Default::default()
        };
        let address = Ipv4Addr::LOCALHOST;
        let hub = NativeClient::create_with_resources(
            directory.path().join("hub"),
            address,
            config.clone(),
        )
        .await
        .unwrap();
        hub.export_recovery_card_to(directory.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        hub.acknowledge_recovery_saved().await.unwrap();
        let mut peers = Vec::new();
        for name in ["one", "two"] {
            let invitation = hub
                .issue_precode(crate::service_policy::now() + 300, Some(1))
                .await
                .unwrap();
            let peer = NativeClient::join_with_resources(
                directory.path().join(name),
                &invitation,
                address,
                config.clone(),
            )
            .await
            .unwrap();
            peer.request_admission(&invitation).await.unwrap();
            assert_eq!(peer.ping(hub.address()).await.unwrap()["reply"], "PONG");
            peers.push(peer);
        }
        // Use the hub's real admission sessions with an empty cache so the SDK's
        // concurrent periodic refresh cannot publish into the measured file.
        let cache = tempfile::tempdir().unwrap();
        let gate = hub
            .runtime()
            .resources
            .member_contacts
            .as_ref()
            .unwrap()
            .gate
            .clone();
        let contacts =
            MemberContacts::open(cache.path().to_owned(), gate.clone(), config.clone()).unwrap();
        let watch =
            inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(
            &watch,
            cache.path(),
            inotify::WatchFlags::MOVED_TO | inotify::WatchFlags::CREATE,
        )
        .unwrap();
        let start = Instant::now();
        contacts.refresh().unwrap();
        let elapsed = start.elapsed();

        let reopened = MemberContacts::open(cache.path().to_owned(), gate, config).unwrap();
        for peer in &peers {
            let target = peer.address();
            assert!(
                contacts.saved.lock().unwrap()[&target.id].routes
                    == reopened.saved.lock().unwrap()[&target.id].routes
            );
            assert!(
                reopened
                    .saved_candidates(target.id)
                    .iter()
                    .any(|(route, source)| target.addrs.contains(route)
                        && matches!(source, MemberDialSource::Recent))
            );
        }
        let mut buffer = [std::mem::MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(watch, &mut buffer);
        let mut replacements = 0;
        loop {
            match events.next() {
                Ok(event)
                    if event.events().contains(inotify::ReadFlags::MOVED_TO)
                        && event.file_name() == Some(c"member.contacts.json") =>
                {
                    replacements += 1
                }
                Ok(_) => {}
                Err(rustix::io::Errno::AGAIN) => break,
                Err(error) => panic!("watching contact publication: {error}"),
            }
        }
        // A newer ACK on the same verified route is visible immediately,
        // but only the explicit flush should replace the durable image.
        let id = peers[0].address().id;
        let mut route = contacts.saved.lock().unwrap()[&id].routes[0].clone();
        let image = std::fs::read(&contacts.file).unwrap();
        route.observed_at += 1;
        contacts
            .record_observations([(id, vec![route.clone()])])
            .unwrap();
        assert!(contacts.saved.lock().unwrap()[&id].routes.contains(&route));
        assert_eq!(std::fs::read(&contacts.file).unwrap(), image);
        let contacts = Arc::new(contacts);
        contacts.flush_async().await.unwrap();
        let written: Vec<SavedContact> =
            serde_json::from_slice(&std::fs::read(&contacts.file).unwrap()).unwrap();
        assert!(
            written
                .iter()
                .any(|entry| entry.id == id && entry.routes.contains(&route))
        );

        for peer in peers {
            peer.close().await.unwrap();
        }
        hub.close().await.unwrap();
        println!("contacts refresh: 2 peers, {replacements} replacement(s), {elapsed:?}");
        assert_eq!(replacements, 1, "both peers belong to one refresh");
    }

    #[tokio::test]
    async fn standby_lookup_obeys_its_deadline_and_membership_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let peer = p2panda_core::SigningKey::generate().verifying_key();
        let mut management = node.begin_management_session();
        node.manage(&mut management, ManagementAction::AddMember(peer))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = crate::resources::LanDiscovery::Disabled;
        config.port_mapping = crate::resources::PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let resources = node
            .bind_application_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let target = EndpointAddr::new(iroh::EndpointId::from_bytes(peer.as_bytes()).unwrap());

        let writer = hold_writer(resources.member_contacts.as_ref().unwrap().clone());
        let started = Instant::now();
        let result = resources
            .connect_member_background(
                target.clone(),
                tokio::time::Instant::now() + Duration::from_millis(60),
            )
            .await;
        let elapsed = started.elapsed();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        writer.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(250),
            "standby contact waited for the writer: {elapsed:?}"
        );

        resources.reset_contact(target.id, crate::resources::ContactClass::Standby);
        let writer = hold_writer(resources.member_contacts.as_ref().unwrap().clone());
        let gate = node.admission_gate().clone();
        let local = *node.status().node_id.as_bytes();
        let revoked = *peer.as_bytes();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            gate.update_authorization([local], [revoked]);
        });
        let started = Instant::now();
        let result = resources
            .connect_member_background(target, tokio::time::Instant::now() + Duration::from_secs(1))
            .await;
        let elapsed = started.elapsed();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        timer.await.unwrap();
        writer.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(250),
            "revoked standby contact waited for the writer: {elapsed:?}"
        );
        resources.close().await;
        node.close().await;
    }

    #[tokio::test]
    async fn cached_member_lookup_preserves_public_deadline_and_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let mut node = NativeNetwork::create(directory.path().join("node"))
            .await
            .unwrap();
        let peer = p2panda_core::SigningKey::generate().verifying_key();
        let mut management = node.begin_management_session();
        node.manage(&mut management, ManagementAction::AddMember(peer))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = crate::resources::LanDiscovery::Disabled;
        config.port_mapping = crate::resources::PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let raw_alpn = b"miocube/contact-clock-fixture/1";
        node.admission_gate()
            .register_protocol(raw_alpn, crate::admission_gate::ProtocolScope::Member);
        let resources = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap()
            .with_contact_timeout(Duration::from_millis(60))
            .unwrap();
        let target = EndpointAddr::new(iroh::EndpointId::from_bytes(peer.as_bytes()).unwrap())
            .with_addrs([TransportAddr::Ip("127.0.0.1:9".parse().unwrap())]);
        let writer = hold_writer(resources.member_contacts.as_ref().unwrap().clone());
        let start = Instant::now();
        assert!(resources.connect(target.clone(), raw_alpn).await.is_err());
        let elapsed = start.elapsed();
        writer.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(250),
            "raw public contact waited for the filesystem writer: {elapsed:?}"
        );

        let writer = hold_writer(resources.member_contacts.as_ref().unwrap().clone());
        let cancellation = tokio_util::sync::CancellationToken::new();
        let cancel = cancellation.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel.cancel();
        });
        let start = Instant::now();
        let result = resources
            .coordinator()
            .connect(
                target,
                SessionPurpose::MemberBusiness,
                AttemptContext::new(
                    n0_future::time::Instant::now() + Duration::from_secs(1),
                    cancellation,
                ),
            )
            .await;
        let elapsed = start.elapsed();
        timer.await.unwrap();
        writer.join().unwrap();
        assert!(matches!(result, Err(ConnectError::Cancelled)), "{result:?}");
        assert!(
            elapsed < Duration::from_millis(250),
            "SDK cancellation waited for the filesystem writer: {elapsed:?}"
        );
        println!(
            "OBSERVED cache-writer held=400ms contact-deadline=60ms cancellation_elapsed_ms={}",
            elapsed.as_millis()
        );
        resources.endpoint().close().await;
        node.close().await;
    }
}

#[cfg(test)]
#[test]
fn long_relay_hints_fit_on_reopen_without_losing_verified_peers() {
    let contacts = (0..MAX_PEERS)
        .map(|peer| {
            let mut routes = vec![SavedRoute {
                address: TransportAddr::Ip("127.0.0.1:1234".parse().unwrap()),
                verified: true,
                observed_at: 20,
            }];
            for index in 1..MAX_ROUTES {
                let url = format!("https://relay.example/{index}/{}", "x".repeat(160));
                routes.push(SavedRoute {
                    address: TransportAddr::Relay(url.parse().unwrap()),
                    verified: false,
                    observed_at: 20,
                });
            }
            SavedContact {
                id: iroh::SecretKey::from_bytes(&[peer as u8; 32]).public(),
                routes,
            }
        })
        .collect::<Vec<_>>();
    assert!(serde_json::to_vec(&contacts).unwrap().len() > MAX_SNAPSHOT_BYTES);
    let bytes = MemberContacts::snapshot(contacts, 20).unwrap();
    assert!(bytes.len() <= MAX_SNAPSHOT_BYTES);
    let reopened: Vec<SavedContact> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reopened.len(), MAX_PEERS);
    assert!(reopened.iter().all(|entry| entry.routes[0].verified));
    assert_eq!(MemberContacts::snapshot(reopened, 20).unwrap(), bytes);
}

#[cfg(test)]
#[tokio::test]
async fn saved_candidates_downsamples_stale_direct_ips_only_with_healthy_relay_and_background_failures()
{
    let dir = tempfile::tempdir().unwrap();
    let mut node = crate::native_network::NativeNetwork::create(dir.path().join("node"))
        .await
        .unwrap();
    let peer_key = p2panda_core::SigningKey::generate().verifying_key();
    let mut management = node.begin_management_session();
    node.manage(
        &mut management,
        crate::daily_management::ManagementAction::AddMember(peer_key),
    )
    .await
    .unwrap();
    let peer = EndpointId::from_bytes(peer_key.as_bytes()).unwrap();
    let relay_url: iroh::RelayUrl = "https://relay.example.test/".parse().unwrap();
    let mut config = ResourceConfig::with_defaults(crate::resources::ResourceTable {
        revision: 1,
        resources: vec![crate::resources::Resource {
            url: relay_url.to_string(),
            uses: [crate::resources::ResourceUse::DataRelay].into(),
            limitation: String::new(),
        }],
    });
    config.tcp_direct_disabled = false;
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let contacts = MemberContacts::open(cache_dir, node.admission_gate().clone(), config).unwrap();
    let now = crate::service_policy::now();
    let ip_a = TransportAddr::Ip("198.51.100.10:41001".parse().unwrap());
    let ip_b = TransportAddr::Ip("198.51.100.11:41002".parse().unwrap());
    let tcp_a = TransportAddr::Custom(crate::tcp_transport::TcpTransport::address(
        "198.51.100.12:41003".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let relay = TransportAddr::Relay(relay_url);
    contacts
        .record_observations([(
            peer,
            vec![
                SavedRoute {
                    address: ip_a.clone(),
                    observed_at: now,
                    verified: true,
                },
                SavedRoute {
                    address: ip_b.clone(),
                    observed_at: now.saturating_sub(10),
                    verified: true,
                },
                SavedRoute {
                    address: tcp_a.clone(),
                    observed_at: now.saturating_sub(20),
                    verified: false,
                },
                SavedRoute {
                    address: relay.clone(),
                    observed_at: now,
                    verified: true,
                },
            ],
        )])
        .unwrap();

    // Fewer than 3 consecutive failures retains all saved candidates.
    let early = contacts.saved_candidates_with_policy(
        peer,
        SavedCandidatePolicy {
            background: true,
            consecutive_failures: 2,
            healthy_relay_reachable: true,
        },
    );
    assert_eq!(early.len(), 4);

    // >= 3 failures with healthy relay on background dial skips stale direct IPs on non-sample rounds.
    let skipped = contacts.saved_candidates_with_policy(
        peer,
        SavedCandidatePolicy {
            background: true,
            consecutive_failures: 3,
            healthy_relay_reachable: true,
        },
    );
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].0, relay);

    // Sample round (failures % 4 == 0) keeps relays and samples at most 1 top direct route.
    let sampled = contacts.saved_candidates_with_policy(
        peer,
        SavedCandidatePolicy {
            background: true,
            consecutive_failures: 4,
            healthy_relay_reachable: true,
        },
    );
    assert_eq!(sampled.len(), 2);
    assert!(sampled.iter().any(|(addr, _)| addr == &relay));
    assert!(sampled.iter().any(|(addr, _)| addr == &ip_a));

    // Without a healthy relay, ALL direct routes remain available to avoid self-lock.
    let no_relay = contacts.saved_candidates_with_policy(
        peer,
        SavedCandidatePolicy {
            background: true,
            consecutive_failures: 6,
            healthy_relay_reachable: false,
        },
    );
    assert_eq!(no_relay.len(), 4);

    // Interactive/Foreground dials always keep all saved candidates.
    let interactive = contacts.saved_candidates_with_policy(
        peer,
        SavedCandidatePolicy {
            background: false,
            consecutive_failures: 6,
            healthy_relay_reachable: true,
        },
    );
    assert_eq!(interactive.len(), 4);

    // Persisted records are never deleted by downsampling.
    assert_eq!(contacts.saved.lock().unwrap()[&peer].routes.len(), 4);
    node.close().await;
}
