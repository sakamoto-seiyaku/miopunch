//! MioCube-specific socket extensions.

use super::*;
use netwatch::interfaces::{
    is_excluded_virtual_ip, virtual_network_exclusion_epoch, watch_virtual_network_exclusion_epoch,
};

#[cfg(not(wasm_browser))]
pub(super) fn check_physical_udp(remote: SocketAddr, source: Option<IpAddr>) -> io::Result<()> {
    if is_excluded_virtual_ip(remote.ip()) || source.is_some_and(is_excluded_virtual_ip) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "excluded virtual UDP address",
        ));
    }
    if source.is_some_and(|src| {
        netwatch::interfaces::is_link_local_ipv6_route_mismatch(src, remote.ip())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "link-local IPv6 source cannot route to non-link-local UDP destination",
        ));
    }
    Ok(())
}

fn filter_observation_report(report: &mut Report) {
    if report
        .global_v4
        .is_some_and(|addr| is_excluded_virtual_ip((*addr.ip()).into()))
    {
        report.global_v4 = None;
        report.udp_v4 = false;
        report.mapping_varies_by_dest_ipv4 = None;
    }
    if report
        .global_v6
        .is_some_and(|addr| is_excluded_virtual_ip((*addr.ip()).into()))
    {
        report.global_v6 = None;
        report.udp_v6 = false;
        report.mapping_varies_by_dest_ipv6 = None;
    }
}

impl Socket {
    /// Observe the real relay transport without keeping the shared sender locked.
    #[cfg(not(wasm_browser))]
    pub(crate) async fn wait_relay_unavailable(&self, url: RelayUrl, remote: EndpointId) {
        let unavailable = self
            .udp_probe_sender
            .lock()
            .await
            .wait_relay_unavailable(url, remote);
        unavailable.await;
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn route_direct_binding(
        &self,
        configured: SocketAddr,
        remote: SocketAddr,
    ) -> io::Result<SocketAddr> {
        if self.physical_egress_preferred()
            && configured.ip().is_unspecified()
            && !remote.ip().is_loopback()
            && configured.is_ipv6() == remote.is_ipv6()
        {
            let bypass = self
                .network_bindings
                .lock()
                .expect("network bindings")
                .state()
                .physical_bypass_for_tunnel_routed_direct(remote);
            if let Some((_, _, phys_src_ip)) = bypass {
                let phys_src_ip = phys_src_ip.to_canonical();
                if !phys_src_ip.is_unspecified()
                    && !is_excluded_virtual_ip(phys_src_ip)
                    && phys_src_ip.is_ipv6() == configured.is_ipv6()
                {
                    return Ok(SocketAddr::new(phys_src_ip, configured.port()));
                }
            }
        }
        crate::socket::binding_scope::BindingScope::route_binding(configured, remote)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn physical_bypass_source_for_direct_udp(
        &self,
        remote: SocketAddr,
    ) -> Option<IpAddr> {
        if !self.physical_egress_preferred() || remote.ip().is_loopback() {
            return None;
        }
        let (_, _, phys_src_ip) = self
            .network_bindings
            .lock()
            .expect("network bindings")
            .state()
            .physical_bypass_for_tunnel_routed_direct(remote)?;
        let phys_src_ip = phys_src_ip.to_canonical();
        (!phys_src_ip.is_unspecified()
            && !is_excluded_virtual_ip(phys_src_ip)
            && phys_src_ip.is_ipv6() == remote.is_ipv6())
        .then_some(phys_src_ip)
    }

    #[cfg(not(wasm_browser))]
    pub(super) async fn send_udp_probe(&self, remote: SocketAddr) -> io::Result<()> {
        const PROBE: &[u8] = b"\0MIOCUBE27";
        check_physical_udp(remote, None)?;
        // The fixed bit is clear, so the peer's QUIC stack discards this packet.
        // It only opens a UDP mapping for a candidate approved over control.
        let mut sender = self.udp_probe_sender.lock().await;
        let binding = sender
            .ip_binding_for(None, remote)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let source = self.route_direct_binding(binding, remote)?.ip();
        let path = transports::FourTuple::Ip {
            remote,
            local: Some(source),
        };
        let packet = transports::Transmit {
            ecn: None,
            contents: PROBE,
            segment_size: None,
        };
        poll_fn(|cx| {
            check_physical_udp(remote, Some(source))?;
            Pin::new(&mut *sender).poll_send(cx, &path, &packet)
        })
        .await
    }

    pub(crate) fn watch_local_addrs(&self) -> impl Watcher<Value = Vec<transports::Addr>> + use<> {
        self.local_addrs_watch.clone().or(watch_virtual_network_exclusion_epoch()).map(|(mut addrs, _)| {
            addrs.retain(|addr| !matches!(addr, transports::Addr::Ip(addr) if is_excluded_virtual_ip(addr.ip())));
            addrs
        })
    }

    pub(crate) fn udp_observation(&self) -> impl Watcher<Value = UdpObservation> + use<> {
        self.udp_observation
            .watch()
            .or(watch_virtual_network_exclusion_epoch())
            .map(|(state, _)| state.without_excluded_addresses())
    }

    #[cfg(feature = "unstable-net-report")]
    pub(crate) fn published_net_report(&self) -> impl Watcher<Value = Option<Report>> + use<> {
        self.net_report()
            .or(watch_virtual_network_exclusion_epoch())
            .map(|(mut report, _)| {
                if let Some(report) = &mut report {
                    filter_observation_report(report);
                }
                report
            })
    }

    #[cfg(not(wasm_browser))]
    fn publish_exclusion_filtered_lookup(&self) {
        let addrs = self
            .direct_addrs
            .sockaddrs()
            .filter(|addr| !is_excluded_virtual_ip(addr.ip()))
            .map(iroh_base::TransportAddr::Ip)
            .chain(self.my_relay().map(iroh_base::TransportAddr::Relay))
            .collect();
        let mut data = EndpointData::new(addrs);
        data.set_user_data(
            self.address_lookup_user_data
                .read()
                .expect("poisoned")
                .clone(),
        );
        // An empty update still needs to withdraw a previously advertised IP.
        self.address_lookup.publish(&data);
    }

    pub(super) fn publish_observation_unavailable(
        &self,
        state: UdpObservation,
        why: UpdateReason,
        expected_generation: Option<u64>,
    ) {
        let mut generation = self.observation_generation.lock().expect("poisoned");
        if expected_generation.is_some_and(|expected| expected != *generation) {
            return;
        }
        *generation = generation.wrapping_add(1);
        self.observation_invalidation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.udp_observation.set(state).ok();
        self.net_report.set((None, why)).ok();
    }

    /// Keep still-fresh candidates from the other family without renewing their sample.
    pub(super) fn invalidate_observation_families(&self, families: [bool; 2]) {
        if families != [true, true] {
            let mut generation = self.observation_generation.lock().expect("poisoned");
            if let (
                Some(mut report),
                UdpObservation::Fresh {
                    mut addresses,
                    observed_at,
                    valid_until,
                    validity,
                    ..
                },
            ) = (self.net_report.get().0, self.udp_observation.get())
                && std::time::Instant::now() < valid_until
                && validity.observed_generation == *generation
            {
                let previous_count = addresses.len();
                addresses.retain(|address| {
                    !is_excluded_virtual_ip(address.ip())
                        && !families[usize::from(address.is_ipv6())]
                });
                filter_observation_report(&mut report);
                if !addresses.is_empty() {
                    if families[0] {
                        report.global_v4 = None;
                        report.udp_v4 = false;
                        report.mapping_varies_by_dest_ipv4 = None;
                    }
                    if families[1] {
                        report.global_v6 = None;
                        report.udp_v6 = false;
                        report.mapping_varies_by_dest_ipv6 = None;
                    }
                    if addresses.len() != previous_count {
                        *generation = generation.wrapping_add(1);
                    }
                    self.observation_invalidation_epoch
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                    self.udp_observation
                        .set(UdpObservation::Fresh {
                            addresses,
                            observed_at,
                            valid_until,
                            mapping_varies_by_dest: report.mapping_varies_by_dest(),
                            validity: ObservationValidity {
                                generation: self.observation_generation.clone(),
                                observed_generation: *generation,
                            },
                        })
                        .ok();
                    self.net_report
                        .set((Some(report), UpdateReason::LinkChangeRetained))
                        .ok();
                    return;
                }
            }
        }
        self.publish_observation_unavailable(
            UdpObservation::Failed(UdpObservationFailure::NetworkChanged),
            UpdateReason::LinkChangeMajor,
            None,
        );
    }

    pub(super) fn publish_observation_report(&self, report: &Report) {
        let mut generation = self.observation_generation.lock().expect("poisoned");
        *generation = generation.wrapping_add(1);
        let state =
            UdpObservation::from_report(report, self.observation_generation.clone(), *generation);
        self.udp_observation.set(state).ok();
    }

    pub(crate) async fn shutdown_custom_transports(&self) {
        for handler in &self.custom_shutdown {
            let _ = time::timeout(Duration::from_secs(1), handler.close()).await;
        }
    }

    pub(crate) fn set_physical_egress_preferred(&self, preferred: bool) {
        self.physical_egress_preferred
            .store(preferred, Ordering::Release);
    }

    pub(crate) fn physical_egress_preferred(&self) -> bool {
        self.physical_egress_preferred.load(Ordering::Acquire)
    }

    pub(crate) fn set_home_relay_signaling_enabled(&self, enabled: bool) {
        self.home_relay_signaling_enabled
            .store(enabled, Ordering::Release);
        self.relay_watch.set_signaling_enabled(enabled);
    }

    pub(crate) fn home_relay_signaling_enabled(&self) -> bool {
        self.home_relay_signaling_enabled.load(Ordering::Acquire)
    }
}

impl EndpointInner {
    #[cfg(not(wasm_browser))]
    pub(crate) fn start_virtual_exclusion_refresh(&self, mut epoch: u64) {
        self.sock.publish_exclusion_filtered_lookup();
        let socket = Arc::downgrade(&self.sock);
        let mut exclusions = watch_virtual_network_exclusion_epoch();
        let closed = self.sock.shutdown.at_close_start.clone();
        let actor = self.actor_sender.clone();
        task::spawn(async move {
            loop {
                let current = exclusions.get();
                if current != epoch {
                    epoch = current;
                    let Some(sock) = socket.upgrade() else { return };
                    sock.publish_exclusion_filtered_lookup();
                    // Retire cached reflected evidence without waiting for a
                    // report or an OS notification. Local candidates rebuild
                    // using the actor's current interface and portmap state.
                    if !matches!(sock.udp_observation.get(), UdpObservation::Disabled) {
                        sock.publish_observation_unavailable(
                            UdpObservation::Failed(UdpObservationFailure::NetworkChanged),
                            UpdateReason::LinkChangeMajor,
                            None,
                        );
                    }
                    if actor.send(ActorMessage::DirectAddrRefresh).await.is_err() {
                        return;
                    }
                }
                tokio::select! {
                    _ = closed.cancelled() => return,
                    result = exclusions.updated() => if result.is_err() { return },
                }
            }
        });
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn interface_state(&self) -> n0_watcher::Direct<netmon::State> {
        self.local_interfaces_watcher.clone()
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) fn test_mapped_custom_addr(&self, addr: &iroh_base::CustomAddr) -> SocketAddr {
        self.sock
            .mapped_addrs
            .custom_addrs
            .get(addr)
            .private_socket_addr()
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn route_direct_binding(
        &self,
        configured: SocketAddr,
        remote: SocketAddr,
    ) -> io::Result<SocketAddr> {
        self.sock.route_direct_binding(configured, remote)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_punching_scope_for(
        &self,
        remote: SocketAddr,
    ) -> io::Result<(
        crate::socket::binding_scope::BindingScope,
        ObservationValidity,
    )> {
        check_physical_udp(remote, None)?;
        let sender = self
            .sock
            .udp_probe_sender
            .try_lock()
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        let configured = sender
            .ip_binding_for(None, remote)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let routed = self.route_direct_binding(configured, remote)?;
        check_physical_udp(remote, Some(routed.ip()))?;
        Ok((
            self.punching_scope(routed, false)?,
            self.binding_route_generation(routed, remote)?,
        ))
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn udp_punching_binding_for(
        &self,
        remote: SocketAddr,
    ) -> io::Result<SocketAddr> {
        check_physical_udp(remote, None)?;
        let configured = self
            .sock
            .udp_probe_sender
            .lock()
            .await
            .ip_binding_for(None, remote)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let binding = self.route_direct_binding(configured, remote)?;
        check_physical_udp(remote, Some(binding.ip()))?;
        Ok(binding)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn punching_scope(
        &self,
        binding: SocketAddr,
        tcp: bool,
    ) -> io::Result<crate::socket::binding_scope::BindingScope> {
        check_physical_udp(binding, None)?;
        crate::socket::binding_scope::BindingScope::for_binding(
            binding,
            tcp,
            &self.local_interfaces_watcher.clone().get(),
        )
    }

    /// Recheck the live carrier permission, independently of an earlier probe.
    pub(crate) async fn qualifies_admission_data_path(
        &self,
        peer: EndpointId,
        connection_id: usize,
        remote: &iroh_base::TransportAddr,
        allowed_custom_ids: &[u64],
    ) -> bool {
        use iroh_base::TransportAddr;
        match remote {
            TransportAddr::Ip(addr) => !is_excluded_virtual_ip(addr.ip()),
            TransportAddr::Relay(url) => self
                .static_config
                .relay_resource_policy
                .allows(url, crate::endpoint::RelayResourceUse::DataRelay),
            TransportAddr::Custom(address) => {
                (allowed_custom_ids.contains(&address.id())
                    || self
                        .retained_control_data_path_is_current(peer, connection_id, address.clone())
                        .await)
                    && self
                        .static_config
                        .relay_resource_policy
                        .allows_custom(address)
                    && self
                        .sock
                        .mapped_addrs
                        .permits_custom_connection(address, connection_id)
                    && self
                        .sock
                        .mapped_addrs
                        .qualifies_custom_data(address, connection_id)
            }
            _ => false,
        }
    }

    /// Actual interface addresses paired with the primary bound IPv4 ports.
    /// This intentionally excludes reflected, portmapped and configured addresses.
    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_local_ipv4_candidates(&self) -> Vec<SocketAddr> {
        self.udp_local_candidates(iroh_relay::ObservationFamily::Ipv4)
    }

    /// Returns the latest interface snapshot observed by this endpoint.
    #[cfg(not(wasm_browser))]
    pub(crate) fn interfaces_state(&self) -> netwatch::interfaces::State {
        self.local_interfaces_watcher.clone().get()
    }

    /// Classifies an IP address into the unified three-tier [`netwatch::AddressScope`]
    /// using this endpoint's live interface snapshot (detecting local virtual tunnels).
    pub(crate) fn classify_ip_scope(&self, ip: IpAddr) -> Option<netwatch::AddressScope> {
        #[cfg(not(wasm_browser))]
        {
            self.interfaces_state().classify_remote_ip_scope(ip)
        }
        #[cfg(wasm_browser)]
        {
            netwatch::interfaces::classify_ip_scope(ip)
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_local_candidates(
        &self,
        family: iroh_relay::ObservationFamily,
    ) -> Vec<SocketAddr> {
        let interfaces = self.local_interfaces_watcher.clone().get();
        let ordered_candidates = interfaces.ordered_local_candidates();
        let mut seen = std::collections::HashSet::new();
        let mut candidates = Vec::new();
        for addr in self
            .sock
            .ip_local_addrs()
            .into_iter()
            .filter(|addr| family.matches(*addr) && addr.port() != 0)
        {
            if addr.ip().is_unspecified() {
                for local in ordered_candidates.iter().filter(|local| {
                    !(local.is_virtual_bridge && !local.is_default_route)
                        && local.ip.is_ipv6() == (family == iroh_relay::ObservationFamily::Ipv6)
                        && netwatch::interfaces::is_advertisable_ip(local.ip)
                }) {
                    let candidate = SocketAddr::new(local.ip, addr.port());
                    if seen.insert(candidate) {
                        candidates.push(candidate);
                    }
                }
            } else if netwatch::interfaces::is_advertisable_ip(addr.ip()) {
                let candidate = SocketAddr::new(addr.ip().to_canonical(), addr.port());
                if seen.insert(candidate) {
                    candidates.push(candidate);
                }
            }
            if candidates.len() >= 64 {
                candidates.truncate(64);
                break;
            }
        }
        candidates
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_local_candidates_for_binding(
        &self,
        family: iroh_relay::ObservationFamily,
        binding: SocketAddr,
    ) -> Vec<SocketAddr> {
        let candidates = self.udp_local_candidates(family);
        if binding.ip().is_unspecified() {
            return candidates;
        }
        let interfaces = self.local_interfaces_watcher.clone().get();
        let binding_ip = binding.ip().to_canonical();
        let binding_scope =
            crate::socket::binding_scope::BindingScope::for_binding(binding, false, &interfaces)
                .ok();
        let filtered: Vec<SocketAddr> = candidates
            .into_iter()
            .filter(|addr| {
                let ip = addr.ip().to_canonical();
                ip == binding_ip
                    || binding_scope.as_ref().is_some_and(|scope| {
                        crate::socket::binding_scope::BindingScope::for_binding(
                            *addr,
                            false,
                            &interfaces,
                        )
                        .ok()
                        .as_ref()
                            == Some(scope)
                    })
            })
            .collect();
        if filtered.is_empty() && netwatch::interfaces::is_advertisable_ip(binding_ip) {
            vec![SocketAddr::new(binding_ip, binding.port())]
        } else {
            filtered
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_target_matches_binding(
        &self,
        binding: SocketAddr,
        remote: SocketAddr,
    ) -> bool {
        if binding.ip().is_unspecified() {
            return true;
        }
        let binding_ip = binding.ip().to_canonical();
        if remote.ip().is_loopback() && binding_ip.is_loopback() {
            return true;
        }
        let unspecified = if binding.is_ipv6() {
            SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
        };
        let Ok(routed) = self.route_direct_binding(unspecified, remote) else {
            return false;
        };
        let routed_ip = routed.ip().to_canonical();
        if routed_ip == binding_ip {
            return true;
        }
        let interfaces = self.local_interfaces_watcher.clone().get();
        let Ok(binding_scope) =
            crate::socket::binding_scope::BindingScope::for_binding(binding, false, &interfaces)
        else {
            return false;
        };
        crate::socket::binding_scope::BindingScope::for_binding(routed, false, &interfaces)
            .ok()
            .as_ref()
            == Some(&binding_scope)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_observation_generation(&self) -> ObservationValidity {
        ObservationValidity {
            generation: self.sock.observation_generation.clone(),
            observed_generation: *self.sock.observation_generation.lock().expect("poisoned"),
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn udp_network_generation(&self) -> ObservationValidity {
        ObservationValidity {
            generation: self.sock.network_generation.clone(),
            observed_generation: *self.sock.network_generation.lock().expect("network epoch"),
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn binding_network_generation(
        &self,
        binding: SocketAddr,
    ) -> io::Result<ObservationValidity> {
        self.sock
            .network_bindings
            .lock()
            .expect("network bindings")
            .capture_route(
                binding.ip(),
                None,
                &self.local_interfaces_watcher.clone().get(),
                &self.sock.network_generation_changed,
            )
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn binding_route_generation(
        &self,
        binding: SocketAddr,
        destination: SocketAddr,
    ) -> io::Result<ObservationValidity> {
        self.sock
            .network_bindings
            .lock()
            .expect("network bindings")
            .capture_route(
                binding.ip(),
                Some(destination),
                &self.local_interfaces_watcher.clone().get(),
                &self.sock.network_generation_changed,
            )
    }

    /// Scope a newly learned hint. Physical work with a selected source instead
    /// carries its binding_route_generation through validation and commit.
    #[cfg(not(wasm_browser))]
    pub(crate) fn validation_scope(
        &self,
        address: &TransportAddr,
        direct: Option<u64>,
    ) -> Option<ObservationValidity> {
        match address {
            TransportAddr::Ip(remote) => Some(self.family_network_generation(remote.is_ipv6())),
            TransportAddr::Custom(remote) if Some(remote.id()) == direct => {
                Some(self.direct_validation(remote))
            }
            // Relay availability is observed by the carrier, not the IP monitor.
            _ => None,
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn direct_validation(&self, address: &iroh_base::CustomAddr) -> ObservationValidity {
        self.sock
            .network_bindings
            .lock()
            .expect("network bindings")
            .direct_validation(address)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn family_network_generation(&self, ipv6: bool) -> ObservationValidity {
        self.sock
            .network_bindings
            .lock()
            .expect("network bindings")
            .family(ipv6)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn wait_network_generation_change(&self, observed: &ObservationValidity) {
        let changed = self.sock.network_generation_changed.notified();
        if observed.is_current() {
            changed.await;
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn wait_for_binding_loss(&self, observed: &ObservationValidity) {
        while observed.is_current() {
            self.wait_network_generation_change(observed).await;
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn observe_udp_mapping_sequence(
        &self,
        observers: &RelayMap,
        qad: Option<&transports::QadSubmission>,
    ) -> io::Result<UdpMappingSequence> {
        if self.sock.shutdown.is_closed() {
            return Err(io::Error::other("endpoint closed"));
        }
        let generation = *self.sock.observation_generation.lock().expect("poisoned");
        let network_generation = *self.sock.network_generation.lock().expect("poisoned");
        let exclusion_epoch = virtual_network_exclusion_epoch();
        let observers: Vec<_> = observers
            .relays::<Vec<_>>()
            .into_iter()
            .filter(|config| {
                self.static_config
                    .relay_resource_policy
                    .allows(&config.url, crate::endpoint::RelayResourceUse::Observation)
            })
            .collect();
        let observer_map = RelayMap::from_iter(observers.iter().cloned());
        let observe = net_report::observe_mapping_sequence(
            &observer_map,
            self.qad_client.clone(),
            self.sock.dns_resolver.clone(),
            self.sock.shutdown.at_close_start.child_token(),
            qad,
        );
        let check = || {
            if virtual_network_exclusion_epoch() != exclusion_epoch
                || *self.sock.network_generation.lock().expect("poisoned") != network_generation
            {
                return Err(io::Error::other(
                    "network changed during mapping observation",
                ));
            }
            if observers.iter().any(|config| {
                !self
                    .static_config
                    .relay_resource_policy
                    .allows(&config.url, crate::endpoint::RelayResourceUse::Observation)
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "QAD observation permission changed",
                ));
            }
            Ok(())
        };
        let invalidated = async {
            loop {
                check()?;
                time::sleep(Duration::from_millis(10)).await;
            }
            #[allow(unreachable_code)]
            Err::<Vec<net_report::MappingProbeSample>, io::Error>(io::Error::other(
                "observation guard stopped",
            ))
        };
        let samples = tokio::select! {
            result = observe => { let samples = result?; check()?; samples },
            result = invalidated => result?,
        };
        let samples: Vec<_> = samples
            .into_iter()
            .filter(|sample| {
                !is_excluded_virtual_ip(sample.destination.ip())
                    && !is_excluded_virtual_ip(sample.mapped.ip())
            })
            .collect();
        let last = samples
            .last()
            .ok_or_else(|| io::Error::other("empty mapping observation"))?
            .observed_at;
        Ok(UdpMappingSequence {
            local_ips: {
                let interfaces = self.local_interfaces_watcher.clone().get();
                interfaces
                    .local_addresses
                    .regular
                    .iter()
                    .chain(interfaces.local_addresses.loopback.iter())
                    .copied()
                    .filter(|ip| !is_excluded_virtual_ip(*ip))
                    .collect()
            },
            samples: samples
                .into_iter()
                .map(|sample| UdpMappingSample {
                    observer: sample.observer,
                    destination: sample.destination,
                    mapped: sample.mapped,
                    observed_at: sample.observed_at,
                    rtt: None,
                })
                .collect(),
            valid_until: last + Duration::from_secs(2),
            validity: ObservationValidity {
                generation: self.sock.observation_generation.clone(),
                observed_generation: generation,
            },
            network_validity: ObservationValidity {
                generation: self.sock.network_generation.clone(),
                observed_generation: network_generation,
            },
            supersession_validity: None,
            traversal_deadline: None,
            closed: None,
        })
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_open_admitted_custom_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::CustomAddr,
    ) -> io::Result<()> {
        self.open_admitted_data_path(remote, conn_id, iroh_base::TransportAddr::Custom(addr))
            .await
    }

    pub(crate) async fn open_admitted_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::TransportAddr,
    ) -> io::Result<()> {
        self.request_admitted_data_path(remote, conn_id, addr, false)
            .await
            .map(|_| ())
    }

    pub(crate) async fn request_admitted_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::TransportAddr,
        own_candidate: bool,
    ) -> io::Result<Option<crate::endpoint::DataCandidatePath>> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::OpenAdmittedDataPath {
                    conn_id,
                    remote: addr,
                    own_candidate,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(|error| {
                io::Error::new(
                    if error == remote_map::PATH_IDENTIFIERS_UNAVAILABLE {
                        io::ErrorKind::WouldBlock
                    } else {
                        io::ErrorKind::Other
                    },
                    error,
                )
            })
    }

    pub(crate) async fn retain_admitted_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        address: iroh_base::CustomAddr,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::RetainAdmittedDataPath {
                    conn_id,
                    remote: address,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    pub(crate) async fn retain_control_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        address: iroh_base::CustomAddr,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::RetainControlDataPath {
                    conn_id,
                    remote: address,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    pub(super) async fn retained_control_data_path_is_current(
        &self,
        peer: EndpointId,
        conn_id: usize,
        remote: iroh_base::CustomAddr,
    ) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .sock
            .try_send_remote_state_msg(
                peer,
                RemoteStateMessage::MioCube(MioCubeMessage::HasRetainedControlDataPath {
                    conn_id,
                    remote,
                    tx,
                }),
            )
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_retirement_filter_work(
        &self,
        remote: EndpointId,
        conn_id: usize,
    ) -> io::Result<[u64; 3]> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::TestRetirementFilterWork {
                    conn_id,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_limit_transport_paths(
        &self,
        remote: EndpointId,
        conn_id: usize,
        allowed: Vec<iroh_base::TransportAddr>,
    ) -> io::Result<()> {
        self.test_hold_transport_paths(remote, conn_id, allowed, None)
            .await
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_hold_transport_paths(
        &self,
        remote: EndpointId,
        conn_id: usize,
        allowed: Vec<iroh_base::TransportAddr>,
        released: Option<Arc<AtomicBool>>,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::TestLimitTransportPaths {
                    conn_id,
                    allowed,
                    released,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_hold_path_identifiers(
        &self,
        remote: EndpointId,
        conn_id: usize,
        held: Arc<std::sync::atomic::AtomicBool>,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::TestForcePathIdRetry {
                    conn_id,
                    pressure: Some((held, attempts)),
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_force_path_id_retry_once(
        &self,
        remote: EndpointId,
        conn_id: usize,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::TestForcePathIdRetry {
                    conn_id,
                    pressure: None,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(crate) async fn test_reopen_control_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::TestReopenControlPath {
                    conn_id,
                    remote: addr,
                    tx,
                }),
            )
            .map_err(|_| std::io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| std::io::Error::other("remote state stopped"))?
            .map_err(std::io::Error::other)
    }

    pub(crate) fn relay_mapped_addr(&self, remote: EndpointId, relay: &RelayUrl) -> SocketAddr {
        self.sock
            .mapped_addrs
            .relay_addrs
            .get(&(relay.clone(), remote))
            .private_socket_addr()
    }

    pub(crate) fn custom_mapped_addr(&self, route: &iroh_base::CustomAddr) -> SocketAddr {
        self.sock
            .mapped_addrs
            .intern_custom(route)
            .private_socket_addr()
    }

    pub(crate) async fn open_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: SocketAddr,
    ) -> std::io::Result<()> {
        self.open_data_path_from(remote, conn_id, addr, None).await
    }

    pub(crate) async fn open_data_path_from(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: SocketAddr,
        #[cfg(not(wasm_browser))] local: Option<transports::LocalSocketBinding>,
        #[cfg(wasm_browser)] _local: Option<()>,
    ) -> std::io::Result<()> {
        self.request_udp_path(
            remote,
            conn_id,
            addr,
            #[cfg(not(wasm_browser))]
            local,
            #[cfg(wasm_browser)]
            None,
            false,
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn open_udp_candidate(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: SocketAddr,
    ) -> io::Result<Option<crate::endpoint::UdpCandidatePath>> {
        self.request_udp_path(remote, conn_id, addr, None, true)
            .await
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn open_udp_candidate_from(
        &self,
        remote: EndpointId,
        conn_id: usize,
        local: transports::LocalSocketBinding,
        addr: SocketAddr,
    ) -> io::Result<Option<crate::endpoint::UdpCandidatePath>> {
        self.request_udp_path(remote, conn_id, addr, Some(local), true)
            .await
    }

    pub(super) async fn request_udp_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: SocketAddr,
        #[cfg(not(wasm_browser))] local: Option<transports::LocalSocketBinding>,
        #[cfg(wasm_browser)] _local: Option<()>,
        keep_spare: bool,
    ) -> io::Result<Option<crate::endpoint::UdpCandidatePath>> {
        if is_excluded_virtual_ip(addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "excluded virtual UDP destination",
            ));
        }
        #[cfg(not(wasm_browser))]
        if local.is_some_and(|binding| {
            binding.local_addr.is_ipv6() != addr.is_ipv6()
                || binding.local_addr.ip().is_unspecified()
                || is_excluded_virtual_ip(binding.local_addr.ip())
                || (binding.id.is_primary()
                    && !self.sock.ip_local_addrs().any(|addr| {
                        addr.is_ipv6() == binding.local_addr.is_ipv6()
                            && addr.port() == binding.local_addr.port()
                    }))
        }) {
            return Err(io::Error::other("invalid actual local UDP binding"));
        }
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::OpenDataPath {
                    conn_id,
                    remote: addr,
                    #[cfg(not(wasm_browser))]
                    local,
                    keep_spare,
                    tx,
                }),
            )
            .map_err(|_| std::io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| std::io::Error::other("remote state stopped"))?
            .map_err(|message| {
                if message == remote_map::PATH_IDENTIFIERS_UNAVAILABLE {
                    std::io::Error::new(std::io::ErrorKind::WouldBlock, message)
                } else {
                    std::io::Error::other(message)
                }
            })
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn prime_udp_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: SocketAddr,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::AuthorizeUdpProbe { conn_id, tx }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)?;
        self.sock.send_udp_probe(addr).await
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(crate) async fn test_force_traversal_ttl_unavailable(&self) {
        self.sock
            .udp_probe_sender
            .lock()
            .await
            .test_force_ttl_unavailable();
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(crate) fn test_observation_servers(&self) -> RelayMap {
        self.observation_servers.clone()
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn register_udp_traversal(
        &self,
        remote: EndpointId,
        conn_id: usize,
        round: [u8; 16],
    ) -> io::Result<UdpTraversalLease> {
        if self.sock.ip_bind_addrs.is_empty() {
            return Err(io::Error::other("UDP traversal disabled"));
        }
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::AuthorizeUdpProbe { conn_id, tx }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)?;
        let (tx, rx) = mpsc::channel(32);
        let mut registrations = self.sock.udp_traversal.lock().expect("traversal registry");
        if registrations.contains_key(&round) {
            return Err(io::Error::other("traversal round already registered"));
        }
        let local_sockets = Arc::new(Mutex::new(vec![transports::LocalSocketId::PRIMARY]));
        let live = Arc::new(Mutex::new(true));
        let sources = Arc::new(Mutex::new(BTreeSet::new()));
        registrations.insert(
            round,
            UdpTraversalRegistration {
                senders: Arc::new(Mutex::new(HashMap::from([(
                    transports::LocalSocketId::PRIMARY,
                    tx,
                )]))),
                live: live.clone(),
                sources: sources.clone(),
            },
        );
        Ok(UdpTraversalLease {
            socket: self.sock.clone(),
            interfaces: self.local_interfaces_watcher.clone(),
            remote,
            connection_id: conn_id,
            round,
            rx,
            live,
            local_sockets,
            listeners: Vec::new(),
            listener_report: UdpListenerReport::default(),
            listener_rx: Vec::new(),
            recv_cursor: 0,
            sources,
            // A legacy raw round without an explicit physical scope still uses
            // its sole enabled family; member rounds replace this with the
            // actual routed binding before observation and listener allocation.
            primary_binding: self
                .sock
                .ip_local_addrs()
                .find(|addr| addr.is_ipv6())
                .filter(|_| !self.sock.ip_bind_addrs.iter().any(SocketAddr::is_ipv4)),
        })
    }

    pub(crate) async fn open_control_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::OpenControlPath {
                    conn_id,
                    remote: TransportAddr::Custom(addr),
                    tx,
                }),
            )
            .map_err(|_| std::io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| std::io::Error::other("remote state stopped"))?
            .map_err(std::io::Error::other)
    }

    pub(crate) async fn open_control_relay_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        url: RelayUrl,
    ) -> io::Result<()> {
        if !self
            .static_config
            .relay_resource_policy
            .allows(&url, crate::endpoint::RelayResourceUse::DataRelay)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "relay data resource denied",
            ));
        }
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::OpenControlPath {
                    conn_id,
                    remote: TransportAddr::Relay(url),
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    pub(crate) async fn commit_data_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
    ) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::CommitDataPath { conn_id, tx }),
            )
            .map_err(|_| std::io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| std::io::Error::other("remote state stopped"))?
            .map_err(std::io::Error::other)
    }

    pub(crate) async fn retire_control_path(
        &self,
        remote: EndpointId,
        conn_id: usize,
        addr: iroh_base::CustomAddr,
    ) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::RetireControlPath {
                    conn_id,
                    remote: addr,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    /// Release QNT candidates only after an endpoint admission hook succeeds.
    pub(crate) async fn authorize_candidates(
        &self,
        remote: EndpointId,
        conn_id: usize,
        allowed_data_custom_ids: Vec<u64>,
        member: Option<remote_map::MemberPathPolicy>,
    ) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        let relay_resource_policy = self.static_config.relay_resource_policy.clone();
        self.sock
            .try_send_remote_state_msg(
                remote,
                RemoteStateMessage::MioCube(MioCubeMessage::AuthorizeCandidates {
                    conn_id,
                    allowed_data_custom_ids,
                    member,
                    relay_resource_policy,
                    tx,
                }),
            )
            .map_err(|_| std::io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| std::io::Error::other("remote state stopped"))?
            .map_err(std::io::Error::other)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn prepare_member_udp(
        &self,
        connection: &crate::endpoint::Connection,
        policy: remote_map::MemberPathPolicy,
    ) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.sock
            .try_send_remote_state_msg(
                connection.remote_id(),
                RemoteStateMessage::MioCube(MioCubeMessage::PrepareMemberUdp {
                    conn_id: connection.stable_id(),
                    policy,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn permits_custom_bootstrap(&self, address: &iroh_base::CustomAddr) -> bool {
        self.sock.mapped_addrs.permits_custom_bootstrap(address)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn has_custom_bootstrap(&self, address: &iroh_base::CustomAddr) -> bool {
        self.sock.mapped_addrs.custom_route_senders.is_some()
            && self.permits_custom_bootstrap(address)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn custom_bootstrap_unavailable(&self, address: &iroh_base::CustomAddr) {
        let mut local_addrs = self.sock.local_addrs_watch.clone();
        while self.permits_custom_bootstrap(address) {
            if local_addrs.updated().await.is_err() {
                break;
            }
        }
    }
}

/// An ordered reflection from a configured QAD or STUN destination through the
/// endpoint's real QUIC UDP socket.
#[cfg(not(wasm_browser))]
#[derive(Debug, Clone)]
pub struct UdpMappingSample {
    /// Configured observer URL; each sample must have a distinct destination.
    pub observer: String,
    /// Resolved IP:port used by the QAD connection (not merely the URL name).
    pub destination: SocketAddr,
    /// Public address reflected by that observer.
    pub mapped: SocketAddr,
    /// Local time at which the QAD result was received.
    pub observed_at: Instant,
    /// Wire round-trip latency of this individual observation exchange when known.
    pub rtt: Option<Duration>,
}

/// A short-lived batch of UDP mapping observations.
#[cfg(not(wasm_browser))]
#[derive(Debug, Clone)]
pub struct UdpMappingSequence {
    /// Results to distinct destinations, in request order for a sequence or
    /// completion order for a concurrent observation round.
    pub samples: Vec<UdpMappingSample>,
    /// Real interface IPs at observation time, excluding reflected candidates.
    /// Used for the legacy PublicNetwork feature even with wildcard bindings.
    pub local_ips: Vec<IpAddr>,
    pub(super) valid_until: Instant,
    pub(super) validity: ObservationValidity,
    pub(super) network_validity: ObservationValidity,
    pub(super) supersession_validity: Option<ObservationValidity>,
    pub(super) traversal_deadline: Option<Instant>,
    pub(super) closed: Option<CancellationToken>,
}

#[cfg(not(wasm_browser))]
impl UdpMappingSequence {
    /// Deadline of the STUN traversal evidence. QAD's predictor refresh
    /// deadline is independent of the physical traversal lifetime.
    pub fn traversal_deadline(&self) -> Option<Instant> {
        self.traversal_deadline
    }

    /// Network changes invalidate all copies of the observation.
    pub fn is_fresh(&self) -> bool {
        Instant::now() < self.valid_until
            && self.validity.is_current()
            && self.is_current_generation()
            && self.samples.iter().all(|sample| {
                !is_excluded_virtual_ip(sample.destination.ip())
                    && !is_excluded_virtual_ip(sample.mapped.ip())
            })
    }

    /// Whether the socket/network generation that produced these samples is
    /// still current. A traversal adapter may apply a longer bounded lifetime
    /// when its legacy plan includes delays beyond the two-second predictor.
    pub fn is_current_generation(&self) -> bool {
        self.network_validity.is_current()
            && self
                .supersession_validity
                .as_ref()
                .is_none_or(ObservationValidity::is_current)
            && self
                .traversal_deadline
                .is_none_or(|end| Instant::now() < end)
            && self
                .closed
                .as_ref()
                .is_none_or(|closed| !closed.is_cancelled())
    }
}

/// Result of observing the endpoint's real UDP socket through QAD.
///
/// The addresses are suitable for use as direct-path candidates while fresh;
/// they do not prove reachability from any particular peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UdpObservation {
    /// No QAD observation server was configured.
    Disabled,
    /// The first observation has not completed.
    Pending,
    /// At least one QAD server observed these addresses.
    Fresh {
        /// Externally observed socket addresses.
        addresses: Vec<SocketAddr>,
        /// When the report completed.
        observed_at: std::time::Instant,
        /// Candidate validity deadline. Recheck before passing to a peer.
        valid_until: std::time::Instant,
        /// Whether different observation destinations reported different mappings.
        mapping_varies_by_dest: Option<bool>,
        /// Shared invalidation state for copies of this observation.
        validity: ObservationValidity,
    },
    /// The current observation cannot produce a valid candidate.
    Failed(UdpObservationFailure),
}

/// Why a fresh observed UDP candidate is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpObservationFailure {
    /// The network changed; a new observation is pending.
    NetworkChanged,
    /// No configured server returned an external address within the probe window.
    NoObservedAddress,
    /// The overall report deadline elapsed.
    TimedOut,
}

/// Tracks whether an observed candidate has been superseded.
#[derive(Debug, Clone)]
pub struct ObservationValidity {
    pub(super) generation: Arc<Mutex<u64>>,
    pub(super) observed_generation: u64,
}

impl PartialEq for ObservationValidity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.generation, &other.generation)
            && self.observed_generation == other.observed_generation
    }
}

impl Eq for ObservationValidity {}

impl ObservationValidity {
    /// Whether the original observation is still valid. A route-scoped token
    /// tracks its selected source and destination, not every endpoint change.
    /// Keep that token through confirmation instead of sampling a new epoch.
    pub fn is_current(&self) -> bool {
        *self.generation.lock().expect("poisoned") == self.observed_generation
    }
}

#[cfg(all(test, not(wasm_browser)))]
#[test]
fn route_validity_survives_an_unrelated_family_but_not_source_loss() {
    use netwatch::interfaces::{Interface, InterfaceSpec, IpNet, Ipv6AddrFlags, State};

    let mut state = State::fake();
    let mut bindings = network::Bindings::new(state.clone());
    let route = bindings
        .capture_route(
            "192.168.0.189".parse().unwrap(),
            Some("127.0.0.1:9000".parse().unwrap()),
            &state,
            &tokio::sync::Notify::new(),
        )
        .unwrap();
    let candidate = route.clone();
    let mapped = MappedAddrs::default();
    let v6 = Interface::from_spec(InterfaceSpec {
        name: "v6".into(),
        is_up: true,
        addrs: vec![IpNet::V6 {
            net: "2001:db8::1/64".parse().unwrap(),
            scope_id: 0,
            flags: Ipv6AddrFlags::default(),
        }],
        ..Default::default()
    });
    state.interfaces.insert(v6.name().to_owned(), v6);
    let change = bindings
        .update(state.clone(), true, false, std::iter::empty(), &mapped)
        .unwrap();
    assert_eq!(change.families, [false, true]);
    assert!(candidate.is_current());

    state.interfaces.remove("wifi0");
    bindings
        .update(state, true, false, std::iter::empty(), &mapped)
        .unwrap();
    assert!(!candidate.is_current());
}

impl UdpObservation {
    fn from_report(report: &Report, generation: Arc<Mutex<u64>>, observed_generation: u64) -> Self {
        let mut report = report.clone();
        filter_observation_report(&mut report);
        let addresses = report
            .global_v4
            .map(SocketAddr::V4)
            .into_iter()
            .chain(report.global_v6.map(SocketAddr::V6))
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Self::Failed(UdpObservationFailure::NoObservedAddress);
        }
        let observed_at = std::time::Instant::now();
        Self::Fresh {
            addresses,
            observed_at,
            valid_until: observed_at + std::time::Duration::from_secs(40),
            mapping_varies_by_dest: report.mapping_varies_by_dest(),
            validity: ObservationValidity {
                generation,
                observed_generation,
            },
        }
    }

    fn without_excluded_addresses(mut self) -> Self {
        if let Self::Fresh {
            addresses,
            mapping_varies_by_dest,
            ..
        } = &mut self
        {
            let count = addresses.len();
            addresses.retain(|addr| !is_excluded_virtual_ip(addr.ip()));
            if addresses.is_empty() {
                return Self::Failed(UdpObservationFailure::NoObservedAddress);
            }
            if addresses.len() != count {
                // This flag describes both families together. We cannot
                // retain the original value after removing one family.
                *mapping_varies_by_dest = None;
            }
        }
        self
    }

    /// Whether this result still contains a current candidate inside its validity window.
    /// Copies become invalid when a newer result or a network change supersedes them.
    pub fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh { addresses, valid_until, validity, .. }
            if std::time::Instant::now() < *valid_until && validity.is_current()
                && !addresses.is_empty()
                && addresses.iter().all(|addr| !is_excluded_virtual_ip(addr.ip())))
    }
}

/// A raw traversal receive event from the original Endpoint UDP socket.
#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub struct UdpTraversalPacket {
    /// Actual receiving physical binding, including the original transport.
    pub local_socket_id: transports::LocalSocketId,
    /// Actual kernel destination IP and receiving socket port.
    pub local_addr: SocketAddr,
    /// Actual observed remote source.
    pub remote: SocketAddr,
    /// Bounded raw round payload; the caller authenticates it.
    pub payload: Vec<u8>,
}

#[cfg(not(wasm_browser))]
impl UdpTraversalPacket {
    const MAGIC: &[u8] = b"\0MIOCUBE63";
    const HEADER_LEN: usize = Self::MAGIC.len() + 16;
    const MAX_PAYLOAD_LEN: usize = 256;
    pub(crate) const MAX_LEN: usize = Self::HEADER_LEN + Self::MAX_PAYLOAD_LEN;

    fn decode(bytes: &[u8]) -> Option<(&[u8; 16], &[u8])> {
        if !(Self::HEADER_LEN..=Self::MAX_LEN).contains(&bytes.len()) {
            return None;
        }
        bytes.strip_prefix(Self::MAGIC)?.split_first_chunk()
    }
}

/// A kernel datagram submission failure. Admission/round failures use the
/// normal error path and must never be treated as a target-specific miss.
#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub struct UdpDatagramSendError(io::Error);
#[cfg(not(wasm_browser))]
impl std::fmt::Display for UdpDatagramSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}
#[cfg(not(wasm_browser))]
impl std::error::Error for UdpDatagramSendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Round registration, removed synchronously on drop. This grants no QUIC path.
#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub struct UdpTraversalLease {
    socket: Arc<Socket>,
    interfaces: n0_watcher::Direct<netmon::State>,
    remote: EndpointId,
    connection_id: usize,
    round: [u8; 16],
    rx: mpsc::Receiver<UdpTraversalPacket>,
    live: Arc<Mutex<bool>>,
    local_sockets: Arc<Mutex<Vec<transports::LocalSocketId>>>,
    listeners: Vec<Arc<transports::PoolSocket>>,
    listener_report: UdpListenerReport,
    listener_rx: Vec<mpsc::Receiver<UdpTraversalPacket>>,
    recv_cursor: usize,
    primary_binding: Option<SocketAddr>,
    sources: Arc<Mutex<BTreeSet<IpAddr>>>,
}

#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub(super) struct UdpTraversalRegistration {
    pub(super) senders:
        Arc<Mutex<HashMap<transports::LocalSocketId, mpsc::Sender<UdpTraversalPacket>>>>,
    pub(super) live: Arc<Mutex<bool>>,
    pub(super) sources: Arc<Mutex<BTreeSet<IpAddr>>>,
}

/// A fixed number of legacy bind attempts; failures do not trigger replacements.
#[cfg(not(wasm_browser))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UdpListenerReport {
    /// OS bind attempts.
    pub attempted: usize,
    /// Successfully created additional IPv4 sockets.
    pub bound: usize,
    /// Failed binds, including the Endpoint's resource capacity.
    pub failed: usize,
}

/// Provisional physical winner. Until a validated original path is committed,
/// cancellation/drop closes the descriptor even if its actor already adopted it.
#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub struct UdpSocketPathLease {
    socket: Arc<transports::PoolSocket>,
    committed: bool,
}
#[cfg(not(wasm_browser))]
impl UdpSocketPathLease {
    fn is_live_on(&self, connection: &crate::endpoint::Connection) -> bool {
        connection.stable_id() == self.socket.connection_id
            && connection.remote_id() == self.socket.remote
            && connection.close_reason().is_none()
            && self.socket.is_live()
    }

    /// Check the provisional descriptor against the binding that returned the path ACK.
    pub(crate) fn check_binding(
        &self,
        connection: &crate::endpoint::Connection,
        binding: transports::LocalSocketBinding,
    ) -> io::Result<()> {
        if self.is_live_on(connection) && self.socket.binding() == binding {
            Ok(())
        } else {
            Err(io::Error::other(
                "validated UDP binding is no longer live on the original connection",
            ))
        }
    }

    /// Release this round's rollback guard. The original connection owns the socket.
    pub(crate) fn retain(&mut self) {
        self.socket.retain();
        self.committed = true;
    }

    /// Retain the winner for this exact Connection's validated selected path.
    /// This grants no admission or business permission.
    pub fn commit(&mut self, connection: &crate::endpoint::Connection) -> io::Result<()> {
        if !self.is_live_on(connection)
            || !connection
                .paths()
                .iter()
                .any(|path| path.is_selected() && path.local_socket_id() == Some(self.socket.id))
        {
            return Err(io::Error::other(
                "winner requires its validated original selected path",
            ));
        }
        self.retain();
        Ok(())
    }
}
#[cfg(not(wasm_browser))]
impl Drop for UdpSocketPathLease {
    fn drop(&mut self) {
        if !self.committed {
            self.socket.close();
        }
    }
}

/// Sender tied to a live round registration and original connection.
#[cfg(not(wasm_browser))]
#[derive(Debug, Clone)]
pub struct UdpTraversalSender {
    socket: Arc<Socket>,
    remote: EndpointId,
    connection_id: usize,
    round: [u8; 16],
    live: Arc<Mutex<bool>>,
    local_socket_id: transports::LocalSocketId,
    source_ip: Option<IpAddr>,
    sources: Arc<Mutex<BTreeSet<IpAddr>>>,
}

#[cfg(not(wasm_browser))]
impl UdpTraversalLease {
    /// Wait for the next packet registered for this round.
    pub async fn recv(&mut self) -> Option<UdpTraversalPacket> {
        poll_fn(|cx| {
            let mut pending = false;
            let count = 1 + self.listener_rx.len();
            for offset in 0..count {
                let index = (self.recv_cursor + offset) % count;
                let rx = if index == 0 {
                    &mut self.rx
                } else {
                    &mut self.listener_rx[index - 1]
                };
                loop {
                    match rx.poll_recv(cx) {
                        std::task::Poll::Ready(Some(packet))
                            if check_physical_udp(packet.remote, Some(packet.local_addr.ip()))
                                .is_ok() =>
                        {
                            self.recv_cursor = (index + 1) % count;
                            return std::task::Poll::Ready(Some(packet));
                        }
                        std::task::Poll::Ready(Some(_)) => continue,
                        std::task::Poll::Pending => pending = true,
                        _ => {}
                    }
                    break;
                }
            }
            if pending {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(None)
            }
        })
        .await
    }
    pub(crate) fn use_primary_binding(&mut self, binding: SocketAddr) {
        self.primary_binding = Some(binding);
        self.sources
            .lock()
            .expect("round sources")
            .insert(binding.ip());
    }

    /// Obtain a sender; sends fail after the lease is dropped.
    pub fn sender(&self) -> UdpTraversalSender {
        UdpTraversalSender {
            socket: self.socket.clone(),
            remote: self.remote,
            connection_id: self.connection_id,
            round: self.round,
            live: self.live.clone(),
            local_socket_id: transports::LocalSocketId::PRIMARY,
            source_ip: self.primary_binding.map(|binding| binding.ip()),
            sources: self.sources.clone(),
        }
    }

    /// Bind exactly this many additional OS-selected ports on the round family (at most 256).
    pub async fn listen_random_ports(&mut self, attempts: usize) -> io::Result<UdpListenerReport> {
        self.listen_random_ports_checked(attempts, &|| Ok(())).await
    }

    fn physical_interface_for_source(&self, source: IpAddr) -> Option<(u32, Option<String>)> {
        let source = source.to_canonical();
        if source.is_unspecified() || source.is_loopback() {
            return None;
        }
        let state = self.interfaces.clone().get();
        state.interfaces.values().find_map(|iface| {
            let matches_ip = iface.is_up()
                && !iface.is_tunnel()
                && !netwatch::interfaces::is_excluded_virtual_interface(iface)
                && iface.index() != 0
                && iface.addrs().any(|net| net.addr().to_canonical() == source);
            matches_ip.then(|| (iface.index(), Some(iface.name().to_string())))
        })
    }

    /// Recheck application admission between each OS binding attempt.
    pub async fn listen_random_ports_checked(
        &mut self,
        attempts: usize,
        check: &(dyn Fn() -> io::Result<()> + Sync),
    ) -> io::Result<UdpListenerReport> {
        if attempts > 256 || self.listener_report.attempted > 0 {
            return Err(io::Error::other(
                "invalid UDP listener attempt count or repeated pool",
            ));
        }
        self.sender().authorize().await?;
        let source = self.primary_binding.map(|binding| binding.ip());
        let mut pinned_interface = source.and_then(|ip| self.physical_interface_for_source(ip));
        for _ in 0..attempts {
            check()?;
            let live = self.live.lock().expect("traversal lease");
            if !*live {
                return Err(io::Error::other("traversal round closed"));
            }
            self.listener_report.attempted += 1;
            let bind_result = match self.socket.udp_socket_pool.bind_on_interface(
                source,
                pinned_interface.clone(),
                self.remote,
                self.connection_id,
                self.socket.metrics.socket.clone(),
            ) {
                Err(err)
                    if pinned_interface.is_some()
                        && err.kind() == io::ErrorKind::PermissionDenied =>
                {
                    pinned_interface = None;
                    self.socket.udp_socket_pool.bind_on(
                        source,
                        self.remote,
                        self.connection_id,
                        self.socket.metrics.socket.clone(),
                    )
                }
                other => other,
            };
            match bind_result {
                Ok(socket) => {
                    let (tx, rx) = mpsc::channel(32);
                    self.socket
                        .udp_traversal
                        .lock()
                        .expect("traversal registry")
                        .get(&self.round)
                        .filter(|current| Arc::ptr_eq(&current.live, &self.live))
                        .ok_or_else(|| io::Error::other("traversal round closed"))?
                        .senders
                        .lock()
                        .expect("round senders")
                        .insert(socket.id, tx);
                    self.listener_rx.push(rx);
                    self.local_sockets
                        .lock()
                        .expect("round bindings")
                        .push(socket.id);
                    self.listeners.push(socket);
                    self.listener_report.bound += 1;
                }
                Err(error) => {
                    warn!(%error, "listen random UDP binding failed");
                    self.listener_report.failed += 1;
                }
            }
        }
        Ok(self.listener_report)
    }

    /// Actual setup costs, including work completed before cancellation.
    pub fn listener_report(&self) -> UdpListenerReport {
        self.listener_report
    }

    /// Physical bindings owned by this round. Primary remains owned by Endpoint.
    pub fn local_sockets(&self) -> Vec<transports::LocalSocketBinding> {
        let mut bindings = self
            .primary_binding
            .or_else(|| self.socket.ip_local_addrs().find(|a| a.is_ipv4()))
            .map(|addr| transports::LocalSocketBinding {
                id: transports::LocalSocketId::PRIMARY,
                local_addr: addr,
            })
            .into_iter()
            .collect::<Vec<_>>();
        bindings.extend(
            self.listeners
                .iter()
                .filter(|s| s.is_live())
                .map(|s| s.binding()),
        );
        bindings.retain(|binding| !is_excluded_virtual_ip(binding.local_addr.ip()));
        bindings
    }

    /// Obtain a sender for one of this round's physical bindings.
    pub fn sender_for(
        &self,
        local_socket_id: transports::LocalSocketId,
    ) -> io::Result<UdpTraversalSender> {
        if !self
            .local_sockets
            .lock()
            .expect("round bindings")
            .contains(&local_socket_id)
        {
            return Err(io::Error::other(
                "socket does not belong to traversal round",
            ));
        }
        let mut sender = self.sender();
        sender.local_socket_id = local_socket_id;
        Ok(sender)
    }

    /// Transfer only the winner to its original Connection; close every loser.
    /// Cancellation before this returns still closes the pending descriptor.
    pub async fn retain_winner(
        &mut self,
        id: transports::LocalSocketId,
        local_addr: SocketAddr,
    ) -> io::Result<Option<UdpSocketPathLease>> {
        if !self
            .local_sockets
            .lock()
            .expect("round bindings")
            .contains(&id)
        {
            return Err(io::Error::other("winner socket does not belong to round"));
        }
        let mut retained = None;
        if !id.is_primary() {
            let socket = self
                .listeners
                .iter()
                .find(|s| s.id == id)
                .ok_or_else(|| io::Error::other("winner socket no longer owned"))?
                .clone();
            socket.pin(local_addr)?;
            let (tx, rx) = oneshot::channel();
            self.socket
                .try_send_remote_state_msg(
                    self.remote,
                    RemoteStateMessage::MioCube(MioCubeMessage::RetainUdpSocket {
                        conn_id: self.connection_id,
                        socket: socket.clone(),
                        live: self.live.clone(),
                        tx,
                    }),
                )
                .map_err(|_| io::Error::other("remote state unavailable"))?;
            rx.await
                .map_err(|_| io::Error::other("remote state stopped"))?
                .map_err(io::Error::other)?;
            retained = Some(UdpSocketPathLease {
                socket,
                committed: false,
            });
        }
        for socket in self.listeners.drain(..) {
            if socket.id != id {
                socket.close();
            }
        }
        self.local_sockets
            .lock()
            .expect("round bindings")
            .retain(|bound| *bound == id);
        Ok(retained)
    }
}
#[cfg(not(wasm_browser))]
impl UdpTraversalSender {
    /// Reply from the actual receiving interface on this same physical binding.
    pub fn with_source_ip(&self, source: IpAddr) -> io::Result<Self> {
        if source.is_unspecified() {
            return Err(io::Error::other("invalid traversal source IP"));
        }
        let mut sender = self.clone();
        sender.source_ip = Some(source);
        Ok(sender)
    }
    async fn authorize(&self) -> io::Result<()> {
        if !*self.live.lock().expect("traversal lease") {
            return Err(io::Error::other("traversal round closed"));
        }
        let (tx, rx) = oneshot::channel();
        self.socket
            .try_send_remote_state_msg(
                self.remote,
                RemoteStateMessage::MioCube(MioCubeMessage::AuthorizeUdpProbe {
                    conn_id: self.connection_id,
                    tx,
                }),
            )
            .map_err(|_| io::Error::other("remote state unavailable"))?;
        rx.await
            .map_err(|_| io::Error::other("remote state stopped"))?
            .map_err(io::Error::other)
    }

    /// Physical source binding used by this sender.
    pub fn local_socket_id(&self) -> transports::LocalSocketId {
        self.local_socket_id
    }
    /// Returns true when a requested TTL was unavailable and default was used.
    pub async fn send(&self, remote: SocketAddr, payload: &[u8], ttl: u8) -> io::Result<bool> {
        self.send_checked(remote, payload, ttl, &|| Ok(())).await
    }

    /// Revalidate caller scope at each actual socket submission after awaits.
    pub async fn send_checked(
        &self,
        remote: SocketAddr,
        payload: &[u8],
        ttl: u8,
        check: &(dyn Fn() -> io::Result<()> + Sync),
    ) -> io::Result<bool> {
        check_physical_udp(remote, self.source_ip)?;
        if self
            .source_ip
            .is_some_and(|source| source.is_ipv6() != remote.is_ipv6())
            || payload.len() > UdpTraversalPacket::MAX_PAYLOAD_LEN
        {
            return Err(io::Error::other("invalid traversal datagram"));
        }
        self.authorize().await?;
        let mut bytes = UdpTraversalPacket::MAGIC.to_vec();
        bytes.extend_from_slice(&self.round);
        bytes.extend_from_slice(payload);
        let mut sender = self.socket.udp_probe_sender.lock().await;
        let source = match self.source_ip.filter(|ip| !ip.is_unspecified()) {
            Some(ip) => ip,
            None => {
                let binding = if self.local_socket_id.is_primary() {
                    sender.ip_binding_for(None, remote)
                } else {
                    self.socket
                        .udp_socket_pool
                        .get(self.local_socket_id)
                        .map(|socket| socket.binding().local_addr)
                }
                .ok_or(io::ErrorKind::AddrNotAvailable)?;
                self.socket.route_direct_binding(binding, remote)?.ip()
            }
        };
        check_physical_udp(remote, Some(source))?;
        poll_fn(|cx| {
            let live = self.live.lock().expect("traversal lease");
            if !*live {
                return std::task::Poll::Ready(Err(io::Error::other("traversal round closed")));
            }
            if let Err(error) = check() {
                return std::task::Poll::Ready(Err(error));
            }
            check_physical_udp(remote, Some(source))?;
            // Drop holds the same lock, so a revoked lease cannot submit even
            // after waiting for actor authorization or socket readiness.
            let result = if self.local_socket_id.is_primary() {
                let binding = sender
                    .ip_binding_for(Some(source), remote)
                    .ok_or(io::ErrorKind::AddrNotAvailable)?;
                check_physical_udp(remote, Some(binding.ip()))?;
                self.sources.lock().expect("round sources").insert(source);
                sender.poll_send_probe_from(cx, remote, &bytes, ttl, Some(source))
            } else if let Some(socket) = self
                .socket
                .udp_socket_pool
                .get(self.local_socket_id)
                .filter(|s| s.remote == self.remote && s.connection_id == self.connection_id)
            {
                check_physical_udp(remote, Some(socket.binding().local_addr.ip()))?;
                self.sources.lock().expect("round sources").insert(source);
                socket.poll_probe(cx, remote, &bytes, ttl, Some(source))
            } else {
                return std::task::Poll::Ready(Err(io::Error::other("UDP binding no longer live")));
            };
            result.map(|result| {
                result.map_err(|error| io::Error::new(error.kind(), UdpDatagramSendError(error)))
            })
        })
        .await
    }
}
#[cfg(not(wasm_browser))]
impl Drop for UdpTraversalLease {
    fn drop(&mut self) {
        *self.live.lock().expect("traversal lease") = false;
        for socket in self.listeners.drain(..) {
            socket.close();
        }
        let mut registry = self
            .socket
            .udp_traversal
            .lock()
            .expect("traversal registry");
        if registry
            .get(&self.round)
            .is_some_and(|current| Arc::ptr_eq(&current.live, &self.live))
        {
            registry.remove(&self.round);
        }
    }
}

impl Socket {
    /// Process datagrams received from all the transports.
    ///
    /// All the `bufs` and `metas` should have initialized packets in them.
    ///
    /// This fixes up the datagrams to use the correct [`MultipathMappedAddr`] and extracts
    /// DISCO packets, processing them inside the socket.
    ///
    /// [`MultipathMappedAddr`]: mapped_addrs::MultipathMappedAddr
    pub(super) fn process_datagrams(
        &self,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &[transports::RecvInfo],
    ) {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");
        assert_eq!(
            bufs.len(),
            recv_infos.len(),
            "non matching bufs & recv_infos"
        );

        // zip is slow :(
        for i in 0..metas.len() {
            let noq_meta = &mut metas[i];
            let recv_info = &recv_infos[i];
            let remote_addr = recv_info.remote();
            if matches!(remote_addr, transports::Addr::Ip(remote)
                if is_excluded_virtual_ip(remote.ip()) || noq_meta.dst_ip.is_some_and(is_excluded_virtual_ip))
            {
                noq_meta.len = 0;
                continue;
            }
            let datagram_count = if noq_meta.stride == 0 {
                if noq_meta.len > 0 {
                    warn!(
                        src = ?remote_addr,
                        len = noq_meta.len,
                        "received datagram with stride=0 but len>0",
                    );
                    // fix the weird len
                    noq_meta.len = 0;
                }
                // one empty datagram
                1
            } else {
                noq_meta.len.div_ceil(noq_meta.stride)
            };
            self.metrics
                .socket
                .recv_datagrams
                .inc_by(datagram_count as _);
            if noq_meta.len > noq_meta.stride {
                trace!(
                    src = ?remote_addr,
                    len = noq_meta.len,
                    stride = %noq_meta.stride,
                    datagram_count,
                    "GRO datagram received",
                );
                self.metrics.socket.recv_gro_datagrams.inc();
            } else {
                trace!(src = ?remote_addr, len = noq_meta.len, "datagram received");
            }
            #[cfg(not(wasm_browser))]
            if let transports::Addr::Ip(remote) = remote_addr {
                for bytes in bufs[i][..noq_meta.len].chunks(noq_meta.stride.max(1)) {
                    if let Some(binding) = recv_info.ip_binding
                        && binding.id.is_primary()
                        && !is_excluded_virtual_ip(binding.local_addr.ip())
                    {
                        self.stun.receive(*remote, binding.local_addr, bytes);
                    }
                    if let Some((round, payload)) = UdpTraversalPacket::decode(bytes) {
                        if let Some(registration) = self
                            .udp_traversal
                            .lock()
                            .expect("traversal registry")
                            .get(round)
                        {
                            let Some(binding) = recv_info.ip_binding else {
                                continue;
                            };
                            if is_excluded_virtual_ip(binding.local_addr.ip()) {
                                continue;
                            }
                            let id = binding.id;
                            if let Some(tx) =
                                registration.senders.lock().expect("round senders").get(&id)
                            {
                                let local_addr = binding.local_addr;
                                registration
                                    .sources
                                    .lock()
                                    .expect("round sources")
                                    .insert(local_addr.ip());
                                let _ = tx.try_send(UdpTraversalPacket {
                                    local_socket_id: id,
                                    local_addr,
                                    remote: *remote,
                                    payload: payload.to_vec(),
                                });
                            }
                        }
                        // Fixed bit clear: Noq ignores these bytes, including
                        // stale rounds, without dropping a mixed GRO batch.
                    }
                }
            }
            match remote_addr {
                transports::Addr::Ip(SocketAddr::V4(..)) => {
                    self.metrics.socket.recv_data_ipv4.inc_by(noq_meta.len as _);
                }
                transports::Addr::Ip(SocketAddr::V6(..)) => {
                    self.metrics.socket.recv_data_ipv6.inc_by(noq_meta.len as _);
                }
                transports::Addr::Relay(src_url, src_node) => {
                    self.metrics
                        .socket
                        .recv_data_relay
                        .inc_by(noq_meta.len as _);

                    // Fill in the correct mapped address
                    let mapped_addr = self
                        .mapped_addrs
                        .relay_addrs
                        .get(&(src_url.clone(), *src_node));
                    noq_meta.addr = mapped_addr.private_socket_addr();
                }
                transports::Addr::Custom(remote) => {
                    self.metrics
                        .socket
                        .recv_data_custom
                        .inc_by(noq_meta.len as _);
                    // Fill in the correct mapped address
                    let mapped_addr = self.mapped_addrs.intern_custom(remote);
                    noq_meta.addr = mapped_addr.private_socket_addr();
                    if let Some(local) = recv_info.local() {
                        let local_mapped = self.mapped_addrs.intern_custom(local);
                        noq_meta.dst_ip = Some(local_mapped.private_socket_addr().ip());
                    }
                }
            }
        }
    }
}

impl EndpointInner {
    pub(crate) async fn insert_relay(
        &self,
        relay: RelayUrl,
        endpoint: Arc<RelayConfig>,
    ) -> Option<Arc<RelayConfig>> {
        if relay != endpoint.url {
            return None;
        }
        let policy = &self.static_config.relay_resource_policy;
        let observation_changed = !self.explicit_qad_servers && {
            if policy.allows(
                &endpoint.url,
                crate::endpoint::RelayResourceUse::Observation,
            ) {
                self.observation_servers
                    .insert(relay.clone(), endpoint.clone());
                true
            } else {
                self.observation_servers.remove(&relay).is_some()
            }
        };
        let data_allowed =
            policy.allows(&endpoint.url, crate::endpoint::RelayResourceUse::DataRelay);
        let res = if data_allowed {
            self.relay_map.insert(relay, endpoint)
        } else {
            None
        };
        if data_allowed || observation_changed {
            let _ = self.actor_sender.send(ActorMessage::RelayMapChange).await;
        }
        res
    }

    /// Publishes primary-socket UDP address observations (e.g. HTTP/3 over the
    /// endpoint's main UDP socket) into `udp_observation` and `direct_addrs`,
    /// merging only the supplied IP families while preserving any fresh
    /// observation on the other family and keeping QAD/STUN fallbacks intact.
    #[cfg(not(wasm_browser))]
    pub(crate) async fn publish_main_socket_observation(
        &self,
        ipv4: Option<std::net::SocketAddrV4>,
        ipv6: Option<std::net::SocketAddrV6>,
        mapping_varies_by_dest_ipv4: Option<bool>,
        mapping_varies_by_dest_ipv6: Option<bool>,
    ) -> bool {
        if self.sock.shutdown.is_closed() {
            return false;
        }
        let ipv4 = ipv4
            .filter(|addr| !is_excluded_virtual_ip(IpAddr::V4(*addr.ip())) && addr.port() != 0);
        let ipv6 = ipv6
            .filter(|addr| !is_excluded_virtual_ip(IpAddr::V6(*addr.ip())) && addr.port() != 0);
        if ipv4.is_none() && ipv6.is_none() {
            return false;
        }
        let mut report = self.sock.net_report.get().0.unwrap_or_default();
        let mut updated = false;
        if let Some(v4) = ipv4 {
            let preserve_coherent_v4 = report.global_v4.is_some_and(|existing| {
                (report.mapping_varies_by_dest_ipv4.is_some()
                    && mapping_varies_by_dest_ipv4.is_none())
                    || (report.mapping_varies_by_dest_ipv4 == Some(false)
                        && mapping_varies_by_dest_ipv4 != Some(false)
                        && existing.ip() != v4.ip()
                        && self
                            .sock
                            .has_current_coherent_stun(iroh_relay::ObservationFamily::Ipv4))
            });
            if !preserve_coherent_v4 {
                report.global_v4 = Some(v4);
                report.udp_v4 = true;
                report.mapping_varies_by_dest_ipv4 = mapping_varies_by_dest_ipv4;
                updated = true;
            }
        }
        if let Some(v6) = ipv6 {
            let preserve_coherent_v6 = report.global_v6.is_some_and(|existing| {
                (report.mapping_varies_by_dest_ipv6.is_some()
                    && mapping_varies_by_dest_ipv6.is_none())
                    || (report.mapping_varies_by_dest_ipv6 == Some(false)
                        && mapping_varies_by_dest_ipv6 != Some(false)
                        && existing.ip() != v6.ip()
                        && self
                            .sock
                            .has_current_coherent_stun(iroh_relay::ObservationFamily::Ipv6))
            });
            if !preserve_coherent_v6 {
                report.global_v6 = Some(v6);
                report.udp_v6 = true;
                report.mapping_varies_by_dest_ipv6 = mapping_varies_by_dest_ipv6;
                updated = true;
            }
        }
        if !updated {
            return false;
        }
        filter_observation_report(&mut report);
        if report.global_v4.is_none() && report.global_v6.is_none() {
            return false;
        }
        self.sock
            .ipv6_reported
            .store(report.udp_v6, Ordering::Relaxed);
        self.sock.publish_observation_report(&report);
        self.sock
            .net_report
            .set((Some(report), UpdateReason::Periodic))
            .ok();
        self.actor_sender
            .send(ActorMessage::DirectAddrRefresh)
            .await
            .ok();
        true
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn has_wan_ipv6_observation_interface(&self) -> bool {
        let state = self.sock.local_interfaces_watcher.clone().get();
        state.interfaces.values().any(|iface| {
            iface.is_running()
                && !iface.is_tunnel()
                && iface.addrs().any(|ip_net| match ip_net.addr() {
                    IpAddr::V6(v6) => {
                        crate::address_scope::classify_ip_scope(IpAddr::V6(v6))
                            == Some(crate::AddressScope::Public)
                    }
                    IpAddr::V4(_) => false,
                })
        })
    }

    #[cfg(not(wasm_browser))]
    pub(crate) async fn prime_main_socket_coherent_stun(&self, stun_observers: &[RelayUrl]) {
        if self.is_closed() || stun_observers.len() < 2 {
            return;
        }
        let existing = self.sock.net_report.get().0;
        let has_wan_v4 = self
            .sock
            .ip_bind_addrs
            .iter()
            .any(|a| a.is_ipv4() && !a.ip().is_loopback());
        let v4_ready = !has_wan_v4
            || (self
                .sock
                .has_current_coherent_stun(iroh_relay::ObservationFamily::Ipv4)
                && existing.as_ref().and_then(|r| r.global_v4).is_some());
        let v6_needed = self
            .sock
            .ip_bind_addrs
            .iter()
            .any(|a| a.is_ipv6() && !a.ip().is_loopback())
            && self.has_wan_ipv6_observation_interface();
        let v6_ready = !v6_needed
            || (self
                .sock
                .has_current_coherent_stun(iroh_relay::ObservationFamily::Ipv6)
                && existing.as_ref().and_then(|r| r.global_v6).is_some());
        if v4_ready && v6_ready {
            return;
        }
        let if_state = net_report::IfStateDetails {
            have_v4: !v4_ready && has_wan_v4,
            have_v6: !v6_ready && v6_needed,
        };
        if !if_state.have_v4 && !if_state.have_v6 {
            return;
        }
        let token = tokio_util::sync::CancellationToken::new();
        let pre = self
            .sock
            .pre_observe_coherent_stun(stun_observers, &if_state, true, &token)
            .await;
        if pre.v4.is_some() || pre.v6.is_some() {
            self.publish_main_socket_observation(
                pre.v4.map(|(addr, _)| addr),
                pre.v6.map(|(addr, _)| addr),
                pre.v4.and_then(|(_, varies)| varies),
                pre.v6.and_then(|(_, varies)| varies),
            )
            .await;
        }
    }
}

impl Actor {
    /// Handles a change detected in the local network conditions.
    ///
    /// This is triggered when the netmon actor detects a change in the local network
    /// interfaces, assigned IP addresses and routes.
    pub(super) fn handle_network_change(
        &mut self,
        is_major: bool,
        #[cfg_attr(wasm_browser, allow(unused_variables))] force_if_unchanged: bool,
    ) {
        #[cfg(not(wasm_browser))]
        let change = {
            let mut bindings = self.sock.network_bindings.lock().expect("network bindings");
            let rounds = self.sock.udp_traversal.lock().expect("traversal registry");
            let sources = rounds
                .values()
                .flat_map(|round| round.sources.lock().expect("round sources").clone());
            bindings.update(
                self.local_interfaces_watcher.get(),
                is_major,
                force_if_unchanged,
                sources.chain(self.sock.ip_bind_addrs.iter().map(SocketAddr::ip)),
                &self.sock.mapped_addrs,
            )
        };
        #[cfg(not(wasm_browser))]
        let Some(change) = change else { return };
        #[cfg(wasm_browser)]
        let change = network::NetworkChange {
            is_major,
            families: [true, true],
            unaffected_ips: None,
        };
        let forced = change.forced();
        let changed_families = change.families;
        debug!(is_major, "link change detected");
        self.transports_network_change.refresh_custom_addresses();
        {
            let mut generation = self.sock.network_generation.lock().expect("network epoch");
            *generation = generation.wrapping_add(1);
        }

        #[cfg(not(wasm_browser))]
        {
            self.sock.network_generation_changed.notify_waiters();
            let rounds = self
                .sock
                .udp_traversal
                .lock()
                .expect("traversal registry")
                .extract_if(|_, round| {
                    let sources = round.sources.lock().expect("round sources");
                    change.affects_round(&sources, &self.sock.ip_bind_addrs)
                })
                .map(|(_, round)| round)
                .collect::<Vec<_>>();
            for round in rounds {
                *round.live.lock().expect("traversal lease") = false;
                for id in round.senders.lock().expect("round senders").keys() {
                    if let Some(socket) = self.sock.udp_socket_pool.get(*id) {
                        socket.close_if_pending();
                    }
                }
            }
            let interfaces = self.local_interfaces_watcher.get();
            let actual_ips = interfaces
                .interfaces
                .values()
                .filter(|interface| interface.is_up())
                .flat_map(|interface| interface.addrs().map(|address| address.addr()))
                .collect();
            self.sock
                .udp_socket_pool
                .on_network_change(&actual_ips, forced);
        }

        self.sock.invalidate_observation_families(changed_families);
        #[cfg(not(wasm_browser))]
        {
            // Local addresses and retained candidates do not wait for a new report.
            let retained = self.sock.net_report.get().0;
            self.update_direct_addresses(retained.as_ref());
        }
        if is_major {
            if let Err(err) = self.transports_network_change.rebind_families(if forced {
                changed_families
            } else {
                [false, false]
            }) {
                warn!("failed to rebind transports: {err:?}");
            }
            self.transports_network_change.check_relay_connection();

            #[cfg(not(wasm_browser))]
            {
                self.sock.dns_resolver.reset();
            }
            self.re_stun(UpdateReason::LinkChangeMajor);
        } else {
            self.re_stun(UpdateReason::LinkChangeMinor);
        }
        self.remote_map.on_network_change(&change);
        let pending = match self.call_notify_quic_network_change.take() {
            Some(mut pending) => {
                pending.change.merge(change);
                pending
            }
            None => PendingNetworkChangeNotify::new(change),
        };
        if self.has_usable_network() {
            self.notify_quic_network_change(pending.change);
        } else {
            self.call_notify_quic_network_change = Some(pending);
        }
    }

    /// Notifies the QUIC stack of the network change we observed.
    ///
    /// This is decoupled from receiving the network change, because we try to debounce
    /// network changes as they often arrive in groups.
    pub(super) fn notify_quic_network_change(&mut self, change: network::NetworkChange) {
        #[derive(Debug)]
        struct Hint {
            #[cfg(not(wasm_browser))]
            unaffected_ips: Option<Arc<std::collections::HashSet<IpAddr>>>,
            #[cfg(not(wasm_browser))]
            mapped: MappedAddrs,
            local_addrs: FxHashSet<IpAddr>,
            #[cfg(not(wasm_browser))]
            udp_socket_pool: Arc<transports::SocketPool>,
        }

        impl NetworkChangeHint for Hint {
            fn is_path_affected(&self, network_path: noq_proto::FourTuple) -> bool {
                #[cfg(not(wasm_browser))]
                {
                    network::path_is_affected(
                        &self.mapped,
                        network_path,
                        self.unaffected_ips.as_deref(),
                    )
                }
                #[cfg(wasm_browser)]
                {
                    !matches!(
                        MultipathMappedAddr::from(network_path.remote()),
                        MultipathMappedAddr::Relay(_)
                    )
                }
            }
            #[cfg(not(wasm_browser))]
            fn local_ip_for_recovery(&self, network_path: noq_proto::FourTuple) -> Option<IpAddr> {
                if let Some(socket) = network_path.local_socket_id()
                    && let Some(ip) = self
                        .udp_socket_pool
                        .actual_ip(transports::LocalSocketId::from_noq(socket))
                    && self.local_addrs.contains(&ip)
                {
                    return Some(ip);
                }
                None
            }
            fn is_path_recoverable(
                &self,
                _path_id: noq::PathId,
                network_path: noq_proto::FourTuple,
            ) -> bool {
                match MultipathMappedAddr::from(network_path.remote()) {
                    MultipathMappedAddr::Mixed(_) => {
                        // This address is only ever used to send an Initial packet to, it
                        // should never appear as an established path.
                        error!("A mixed address can not be used for network changes");
                        false
                    }
                    MultipathMappedAddr::Relay(_) => {
                        // We pretend the relay path is never affected by link changes. The
                        // relay actor transparently reconnects and the addresses never
                        // change.
                        true
                    }
                    MultipathMappedAddr::Ip(_) => {
                        #[cfg(not(wasm_browser))]
                        if let Some(socket) = network_path.local_socket_id() {
                            return self
                                .udp_socket_pool
                                .actual_ip(transports::LocalSocketId::from_noq(socket))
                                .is_some_and(|ip| self.local_addrs.contains(&ip));
                        }
                        // If we no longer have a valid interface to send from for a local
                        // IP then it can not be recovered.
                        match network_path.local_ip() {
                            Some(local_ip) => self.local_addrs.contains(&local_ip),
                            None => true,
                        }
                    }
                    MultipathMappedAddr::Custom(_) => {
                        // Assume it is unrecoverable for now
                        false
                    }
                }
            }
        }

        #[cfg(wasm_browser)]
        let _ = change;
        let hint = Hint {
            #[cfg(not(wasm_browser))]
            unaffected_ips: change.unaffected_ips,
            #[cfg(not(wasm_browser))]
            mapped: self.sock.mapped_addrs.clone(),
            #[cfg(not(wasm_browser))]
            udp_socket_pool: self.sock.udp_socket_pool.clone(),
            #[cfg(not(wasm_browser))]
            local_addrs: {
                let interfaces = self.local_interfaces_watcher.get();
                interfaces
                    .local_addresses
                    .regular
                    .iter()
                    .chain(interfaces.local_addresses.loopback.iter())
                    .copied()
                    .collect()
            },
            #[cfg(wasm_browser)]
            local_addrs: Default::default(),
        };

        self.endpoint.handle_network_change(Some(Arc::new(hint)));
    }

    /// Updates the direct addresses of this socket.
    ///
    /// Updates the [`DiscoveredDirectAddrs`] of this [`Socket`] with the current set of
    /// direct addresses from:
    ///
    /// - The portmapper.
    /// - A net_report report.
    /// - The local interfaces IP addresses.
    /// - User configured addresses.
    #[cfg(not(wasm_browser))]
    pub(super) fn update_direct_addresses(
        &mut self,
        net_report_report: Option<&net_report::Report>,
    ) {
        // We only want to have one DirectAddr for each SocketAddr we have.  So we store
        // this as a map of SocketAddr -> DirectAddrType.  At the end we will construct a
        // DirectAddr from each entry.
        let mut addrs: BTreeMap<SocketAddr, (DirectAddrType, Option<Ipv6AddrFlags>)> =
            BTreeMap::new();

        // First add PortMapper provided addresses.
        let portmap_watcher = self
            .direct_addr_update_state
            .port_mapper
            .watch_external_address();
        let maybe_port_mapped = *portmap_watcher.borrow();
        if let Some(portmap_ext) = maybe_port_mapped.map(SocketAddr::V4)
            && netwatch::interfaces::is_advertisable_ip(portmap_ext.ip())
            && crate::address_scope::classify_ip_scope(portmap_ext.ip())
                == Some(crate::AddressScope::Public)
        {
            addrs
                .entry(portmap_ext)
                .or_insert((DirectAddrType::Portmapped, None));
        }

        // Next add STUN addresses from the net_report report.
        if let Some(net_report_report) = net_report_report {
            if let Some(global_v4) = net_report_report.global_v4
                && netwatch::interfaces::is_advertisable_ip(IpAddr::V4(*global_v4.ip()))
            {
                addrs
                    .entry(global_v4.into())
                    .or_insert((DirectAddrType::Qad, None));

                // If they're behind a hard NAT and are using a fixed
                // port locally, assume they might've added a static
                // port mapping on their router to the same explicit
                // port that we are running with. Worst case it's an invalid candidate mapping.
                let port = self.sock.ip_bind_addrs().iter().find_map(|addr| {
                    if addr.port() != 0 {
                        Some(addr.port())
                    } else {
                        None
                    }
                });

                if let Some(port) = port
                    && net_report_report
                        .mapping_varies_by_dest()
                        .unwrap_or_default()
                {
                    let mut addr = global_v4;
                    addr.set_port(port);
                    addrs
                        .entry(addr.into())
                        .or_insert((DirectAddrType::Qad4LocalPort, None));
                }
            }
            if let Some(global_v6) = net_report_report.global_v6
                && netwatch::interfaces::is_advertisable_ip(IpAddr::V6(*global_v6.ip()))
            {
                addrs
                    .entry(global_v6.into())
                    .or_insert((DirectAddrType::Qad, None));
            }
        }

        self.collect_local_addresses(&mut addrs);

        // Add configured external addresses.
        for addr in self.sock.configured_addrs.read().expect("poisoned").iter() {
            addrs.entry(*addr).or_insert((DirectAddrType::Config, None));
        }

        // Finally create and store store all these direct addresses
        let stored_addrs = addrs
            .into_iter()
            .filter_map(|(addr, (typ, flags))| {
                // Filter out deprecated IPs
                let is_deprecated = flags.map(|f| f.deprecated).unwrap_or(false);
                if is_deprecated || netwatch::interfaces::is_excluded_virtual_ip(addr.ip()) {
                    return None;
                }
                Some(DirectAddr { addr, typ })
            })
            .collect();
        self.sock.store_direct_addresses(stored_addrs);
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn collect_local_addresses(
        &mut self,
        addrs: &mut BTreeMap<SocketAddr, (DirectAddrType, Option<Ipv6AddrFlags>)>,
    ) {
        let netmon_state = self.local_interfaces_watcher.get();

        // Matches the addresses that have been bound vs the requested ones.
        let local_addrs: Vec<(SocketAddr, SocketAddr)> = self
            .sock
            .ip_bind_addrs()
            .iter()
            .copied()
            .zip(self.sock.ip_local_addrs())
            .collect();

        // Do we listen on any IPv4 unspecified address?
        let has_ipv4_unspecified = local_addrs.iter().find_map(|(_, a)| {
            if a.is_ipv4() && a.ip().is_unspecified() {
                Some(a.port())
            } else {
                None
            }
        });
        // Do we listen on any IPv6 unspecified address?
        let has_ipv6_unspecified = local_addrs.iter().find_map(|(_, a)| {
            if a.is_ipv6() && a.ip().is_unspecified() {
                Some(a.port())
            } else {
                None
            }
        });

        // If a socket is bound to the unspecified address, create SocketAddrs for
        // each advertisable local IP address in unified AddressScope priority order.
        // Never fall back to loopback, link-local, or 198.18.0.0/15 for automatic discovery.
        if local_addrs
            .iter()
            .any(|(_, local)| local.ip().is_unspecified())
        {
            for ip in netmon_state.ordered_local_ips() {
                if !netwatch::interfaces::is_advertisable_ip(ip)
                    || !netmon_state.is_live_global_ip_routable(ip)
                {
                    continue;
                }
                let port_if_unspecified = match ip {
                    IpAddr::V4(_) => has_ipv4_unspecified,
                    IpAddr::V6(_) => has_ipv6_unspecified,
                };
                if let Some(port) = port_if_unspecified {
                    let addr = SocketAddr::new(ip, port);
                    let flags = find_flags(&netmon_state, ip);
                    addrs.entry(addr).or_insert((DirectAddrType::Local, flags));
                }
            }
        }

        // If a socket is explicitly bound to a specific address (including explicit
        // loopback binds used by local tests), keep it unless it is a forbidden
        // link-local or benchmark address.
        for (bound, local) in local_addrs {
            if !bound.ip().is_unspecified()
                && !netwatch::interfaces::is_excluded_virtual_ip(local.ip())
                && (netwatch::interfaces::is_advertisable_ip(local.ip())
                    || local.ip().is_loopback())
                && network::has_binding(&netmon_state, local.ip())
            {
                let flags = find_flags(&netmon_state, local.ip());
                addrs.entry(local).or_insert((DirectAddrType::Local, flags));
            }
        }
    }

    pub(super) fn handle_net_report_report(
        &mut self,
        mut report: Option<net_report::Report>,
        sampled: bool,
    ) {
        if let Some(ref mut r) = report {
            filter_observation_report(r);
            self.sock.ipv6_reported.store(r.udp_v6, Ordering::Relaxed);
            if self.explicit_qad_servers {
                // QAD endpoints are not eligible data relays.
                r.preferred_relay = None;
            }
            let relay_map = &self.sock.relay_map;
            // A report that started before a relay was removed can still prefer that relay.
            r.preferred_relay.take_if(|url| !relay_map.contains(url));
            if r.preferred_relay.is_none()
                && let Some(my_relay) = self.sock.my_relay()
                && relay_map.contains(&my_relay)
            {
                r.preferred_relay.replace(my_relay);
            }

            // Notify all transports
            self.transports_network_change.on_network_change(r);
        }

        #[cfg(not(wasm_browser))]
        self.update_direct_addresses(report.as_ref());

        if sampled && let Some(ref report) = report {
            // Fresh means the candidate is already published through Endpoint::addr.
            self.sock.publish_observation_report(report);
        }
    }
}
