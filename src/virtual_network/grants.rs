//! A host grant covers both roles. Consumer bindings outlive a handle
//! exchange, but never a provider withdrawal or a control lease.

use super::*;

#[cfg(all(test, not(target_os = "android")))]
mod tests;

#[cfg(feature = "miocube-test-hooks")]
impl crate::native_client::NativeClient {
    #[doc(hidden)]
    pub fn test_require_vn_service(&self) {
        let runtime = self.runtime();
        let mut state = runtime.virtual_network.state.lock().unwrap();
        assert!(!state.settings.enabled);
        state.requires_service = true;
    }

    /// Keep publishing the exit and renewing its lease without confirming
    /// the consumer's return handle.
    #[doc(hidden)]
    pub fn test_hold_vn_confirmations(&self, hold: bool) {
        let runtime = self.runtime();
        let vn = &runtime.virtual_network;
        vn.state.lock().unwrap().hold_confirmations = hold;
        vn.signal_control();
    }
}

impl State {
    pub(super) fn host_eligible(&self) -> bool {
        !self.requires_service || self.service_mode
    }

    pub(super) fn require_host(&self) -> Result<(), ClientError> {
        if !self.host_eligible() {
            return Err(
                "Windows virtual networking requires MioCube service mode (LocalSystem)".into(),
            );
        }
        Ok(())
    }
}

// Offer identity also binds the approved route and site. Neither a handle
// rotation nor a new session may consume a control receipt from its predecessor.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RecoveryGrant {
    peer: VerifyingKey,
    offer: Hash,
    site: u32,
    stable: usize,
    epoch: u64,
    local: u64,
    remote: u64,
    remote_epoch: u64,
}

struct BoundFlow {
    topology: u64,
    binding: ProviderBinding,
    conntrack: L3Flow,
    retired: bool,
}

/// The only owner of the L3 consumer tuple, its expiry index and any
/// terminal TCP control receipt. Mutations run under the VN state lock.
#[derive(Default)]
pub(super) struct ConsumerFlows {
    bindings: BTreeMap<FlowTuple, BoundFlow>,
    deadlines: BTreeSet<(Instant, FlowTuple)>,
    recovery: TcpRecovery<RecoveryGrant>,
}

impl ConsumerFlows {
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.deadlines
            .first()
            .map(|d| d.0)
            .into_iter()
            .chain(self.recovery.next_deadline())
            .min()
    }

    pub(super) fn active_count(
        &self,
        grants: &ConsumerGrants,
        table: &SubnetRoutingTable,
    ) -> usize {
        self.bindings
            .iter()
            .filter(|(key, flow)| grants.classify(table, key, flow) != FlowGrant::Retire)
            .count()
    }

    fn remove(&mut self, key: FlowTuple) -> Option<BoundFlow> {
        self.recovery.invalidate(key);
        let flow = self.bindings.remove(&key)?;
        self.deadlines.remove(&(flow.conntrack.deadline(), key));
        Some(flow)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        while let Some(&(deadline, key)) = self.deadlines.first() {
            if deadline > now {
                break;
            }
            self.remove(key);
        }
        self.recovery.purge_expired(now);
    }

    fn retire(&mut self, key: FlowTuple) {
        if !self.bindings.get_mut(&key).unwrap().retire(key.proto) {
            self.remove(key);
        }
    }

    fn retire_where(&mut self, mut denied: impl FnMut(&FlowTuple, &mut BoundFlow) -> bool) {
        self.bindings.retain(|key, flow| {
            if !denied(key, flow) || flow.retire(key.proto) {
                return true;
            }
            self.recovery.invalidate(*key);
            self.deadlines.remove(&(flow.conntrack.deadline(), *key));
            false
        });
    }

    fn commit(
        &mut self,
        key: FlowTuple,
        next: L3Flow,
        now: Instant,
        new: Option<(u64, ProviderBinding)>,
        final_ack: Option<(RecoveryGrant, &[u8])>,
    ) {
        if !next.alive(now) {
            if let Some(previous) = self.remove(key)
                && let Some((grant, raw)) = final_ack
            {
                self.recovery
                    .remember_final_ack(&previous.conntrack, grant, raw, now);
            }
        } else if let Some((topology, binding)) = new {
            self.recovery.invalidate(key);
            self.deadlines.insert((next.deadline(), key));
            self.bindings.insert(
                key,
                BoundFlow {
                    topology,
                    binding,
                    conntrack: next,
                    retired: false,
                },
            );
        } else {
            let flow = self.bindings.get_mut(&key).unwrap();
            if flow.conntrack.deadline() != next.deadline() {
                self.deadlines.remove(&(flow.conntrack.deadline(), key));
                self.deadlines.insert((next.deadline(), key));
            }
            flow.conntrack = next;
        }
    }
}

#[derive(Default)]
pub(super) struct ConsumerGrants {
    // The peer may also send us return handles for our own offers. Only
    // remote provider handles can match a consumer binding.
    advertised: BTreeSet<Hash>,
    pub(super) ready: BTreeSet<Hash>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FlowGrant {
    Retire,
    Suspended,
    Usable,
}

impl ConsumerGrants {
    fn classify(
        &self,
        table: &SubnetRoutingTable,
        tuple: &FlowTuple,
        flow: &BoundFlow,
    ) -> FlowGrant {
        let binding = &flow.binding;
        if flow.retired
            || !table.binding_is_valid(binding)
            || !self.advertised.contains(&binding.offer_id)
            || lookup_route(table, tuple.remote_ip)
                .is_none_or(|route| route.route_id != binding.route_id)
        {
            FlowGrant::Retire
        } else if self.ready.contains(&binding.offer_id) {
            FlowGrant::Usable
        } else {
            FlowGrant::Suspended
        }
    }
}

impl BoundFlow {
    // Only a new SYN can recreate TCP. Keep a datagram tombstone until
    // the original deadline so a backup cannot inherit the tuple.
    fn retire(&mut self, proto: VnProto) -> bool {
        self.retired = true;
        proto != VnProto::Tcp
    }
}

impl PeerDatagramSession {
    pub(super) fn remote_handle(&self, offer: Hash) -> Option<u64> {
        (Instant::now() < self.valid_until)
            .then(|| self.remote_handles.get(&offer).map(|(h, _)| *h))
            .flatten()
    }

    fn local_l1_handle(&self) -> Option<u64> {
        self.local_l1.as_ref().map(|grant| grant.value)
    }

    // Check at admission, reassembly and final TUN write, so traffic from
    // the confirmation gap cannot become valid by sitting in a queue.
    pub(super) fn receive_binding(
        &self,
        state: &State,
        handle: u64,
    ) -> Option<(Option<VnFlowBinding>, &CancellationToken)> {
        if Instant::now() >= self.valid_until {
            return None;
        }
        if let Some(grant) = &self.local_l1
            && grant.value == handle
        {
            return (state.ready && self.remote_l1.is_some()).then_some((None, &grant.lifetime));
        }
        let grant = self.local_handles.get(&handle)?;
        let binding = grant.value;
        let (_, remote) = self.remote_handles.get(&binding.offer_id)?;
        // A provider grant does not depend on the consumer driver.
        let admitted = state.exits.ready(binding.offer_id)
            || (state.ready && self.ready_offers.contains(&binding.offer_id));
        (admitted && binding.site_id == remote.site_id).then_some((Some(binding), &grant.lifetime))
    }

    pub(super) fn expire_control(&mut self, state: &mut State) {
        if self.valid_until > Instant::now()
            || (self.remote_l1.is_none() && self.remote_handles.is_empty())
        {
            return;
        }
        RevocationScope::Member.apply(self, state);
    }

    pub(super) fn is_open(&self) -> bool {
        self.connection.close_reason().is_none() && !self.connection.was_superseded()
    }
}

impl NativeVirtualNetwork {
    pub(super) fn network_enabled(&self, state: &State) -> bool {
        state.host_eligible()
            && !self.stop.is_cancelled()
            && state.settings.enabled
            && state.policy.active
            && state
                .policy
                .local_endpoint
                .is_some_and(|id| self.gate.member_contact_allowed(id))
    }

    pub(super) fn advance_epoch(&self, state: &mut State) {
        // The same mutex covers authorization through enqueue. No sender can
        // put an old frame back in a scheduler after this purge.
        self.policy_epoch.fetch_add(1, Ordering::AcqRel);
        state.epoch_cancel.cancel();
        state.epoch_cancel = CancellationToken::new();
        state.clear_flows();
        state.lease_deadlines.clear();
        self.admissions.write().unwrap().clear();
        self.signal_control();
        self.peers.write().unwrap().retain(|id, session| {
            RevocationScope::Member.recall(session, state);
            !state.policy.guest
                && state.policy.member(session.peer_verifying_key)
                && self.gate.member_contact_allowed(*id)
                && session.is_open()
        });
    }

    pub(super) fn revoke_sessions(
        &self,
        state: &mut State,
        scope_for: impl Fn(VerifyingKey) -> RevocationScope,
    ) {
        self.signal_control();
        let mut changes = BTreeMap::new();
        self.peers.write().unwrap().retain(|id, session| {
            let peer = session.peer_verifying_key;
            let live = !state.policy.guest
                && state.policy.member(peer)
                && self.gate.member_contact_allowed(*id)
                && session.is_open();
            let scope = if live {
                scope_for(peer)
            } else {
                RevocationScope::Member
            };
            if !matches!(&scope, RevocationScope::Bindings(items) if items.is_empty()) {
                scope.apply_peer(session, state);
                changes.insert(peer, scope);
            }
            if !live {
                self.admissions.write().unwrap().remove(id);
                state.lease_deadlines.remove(&(session.valid_until, *id));
            }
            live
        });
        if !changes.is_empty() {
            RevocationScope::apply_shared(state, &changes);
        }
    }

    pub fn set_service_mode(&self, service_mode: bool) {
        let mut state = self.state.lock().unwrap();
        if self.stop.is_cancelled() || state.service_mode == service_mode {
            return;
        }
        state.service_mode = service_mode;
        state.advance_config();
        state.last_error = None;
        if !state.host_eligible() {
            self.advance_epoch(&mut state);
            state.stop_data_plane();
        }
        self.reconcile_wake.notify_one();
    }

    fn publish_admission(&self, state: &State, peer: EndpointId, session: &PeerDatagramSession) {
        let mut handles = BTreeMap::new();
        if self.network_enabled(state) && state.policy.member(session.peer_verifying_key) {
            for handle in session
                .local_l1_handle()
                .into_iter()
                .chain(session.local_handles.keys().copied())
            {
                if let Some((_, lifetime)) = session.receive_binding(state, handle) {
                    handles.insert(handle, lifetime.clone());
                }
            }
        }
        let view = Arc::new(Admission {
            stable: session.connection_stable_id,
            epoch: self.policy_epoch.load(Ordering::Acquire),
            until: session.valid_until,
            handles: Arc::new(handles),
        });
        let previous = self.admissions.write().unwrap().insert(peer, view);
        drop(previous);
    }

    pub(crate) fn control_snapshot(
        &self,
        peer: EndpointId,
        stable: usize,
    ) -> Option<VnControlSnapshot> {
        let mut state = self.state.lock().unwrap();
        let mut peers = self.peers.write().unwrap();
        let session = peers
            .get_mut(&peer)
            .filter(|s| s.connection_stable_id == stable && s.is_open())?;
        session.expire_control(&mut state);
        let revision = self.control_revision.load(Ordering::Acquire);
        if let Some((version, body)) = &session.cached
            && *version == revision
            && self.network_enabled(&state)
            && state.policy.member(session.peer_verifying_key)
            && self.gate.member_contact_allowed(peer)
            && body.ready_offers.iter().all(|id| state.exits.ready(*id))
        {
            session.snapshot_sequence = session.snapshot_sequence.checked_add(1)?;
            let sequence = session.snapshot_sequence;
            let body = body.clone();
            drop(peers);
            drop(state);
            let mut snapshot = (*body).clone();
            snapshot.sequence = sequence;
            return Some(snapshot);
        }
        let mut wanted = BTreeMap::new();
        let mut ready_offers = BTreeSet::new();
        if self.network_enabled(&state)
            && !state.policy.guest
            && self.gate.member_contact_allowed(peer)
            && state.policy.member(session.peer_verifying_key)
            && state.local_addresses() != TunAddressConfig::default()
        {
            if state.ready && session.local_l1.is_none() {
                session.next_handle = session.next_handle.checked_add(1)?;
                session.local_l1 = Some(ReceiveGrant::new(session.next_handle));
            }
            let local = state.local_addresses();
            for (id, offer) in state.policy.host_offers() {
                if local.ipv4.is_some() && state.exits.ready(id) {
                    ready_offers.insert(id);
                    wanted.insert(id, offer.site_id);
                }
            }
            for (id, (provider, route_id, site, _, mode)) in consumer_bindings(&state) {
                if provider == session.peer_verifying_key
                    && local.ipv4.is_some()
                    && (mode != RouteMode::Via6 || local.ipv6.is_some())
                    && state
                        .table
                        .route(&route_id)
                        .is_some_and(|route| state.installed_subnet(route))
                {
                    wanted.insert(id, site);
                }
            }
        } else if session.local_l1.is_some() || !session.local_handles.is_empty() {
            RevocationScope::Member.apply(session, &mut state);
        }
        let removed = RevocationScope::withdrawn(
            session
                .local_handles
                .values()
                .map(|g| g.value)
                .filter(|binding| wanted.get(&binding.offer_id) != Some(&binding.site_id))
                .map(|binding| binding.offer_id),
        );
        removed.apply(session, &mut state);
        // A pending consumer configuration must not pause provider grants.
        if !state.ready {
            wanted.retain(|id, _| ready_offers.contains(id));
        }
        for grant in session.local_handles.values() {
            wanted.remove(&grant.value.offer_id);
        }
        for (offer_id, site_id) in wanted {
            session.next_handle = session.next_handle.checked_add(1)?;
            session.local_by_offer.insert(offer_id, session.next_handle);
            session.local_handles.insert(
                session.next_handle,
                ReceiveGrant::new(VnFlowBinding {
                    offer_id,
                    site_id,
                    auth_epoch: session.next_handle,
                }),
            );
        }
        session.snapshot_sequence = session.snapshot_sequence.checked_add(1)?;
        // Providers confirm the return handle. Consumers echo the provider
        // handle only after admitting that confirmation for their own grant.
        let confirmed_return_handles = ready_offers
            .iter()
            .chain(&session.ready_offers)
            .filter_map(|id| session.remote_handle(*id))
            .collect();
        #[cfg(feature = "miocube-test-hooks")]
        let confirmed_return_handles = if state.hold_confirmations {
            BTreeSet::new()
        } else {
            confirmed_return_handles
        };
        let snapshot = VnControlSnapshot {
            sequence: session.snapshot_sequence,
            l1_handle: session.local_l1_handle(),
            bindings: session
                .local_handles
                .iter()
                .map(|(&h, grant)| (h, grant.value))
                .collect(),
            confirmed_return_handles,
            ready_offers,
        };
        self.publish_admission(&state, peer, session);
        let body = Arc::new(snapshot);
        session.cached = Some((revision, body.clone()));
        drop(peers);
        drop(state);
        Some((*body).clone())
    }

    pub(crate) fn receive_control(
        &self,
        peer: EndpointId,
        stable: usize,
        snapshot: VnControlSnapshot,
    ) {
        let mut state = self.state.lock().unwrap();
        let mut peers = self.peers.write().unwrap();
        let Some(session) = peers
            .get_mut(&peer)
            .filter(|s| s.connection_stable_id == stable && s.is_open())
        else {
            return;
        };
        if !state.host_eligible()
            || state.policy.guest
            || !self.gate.member_contact_allowed(peer)
            || snapshot.sequence <= session.remote_sequence
        {
            return;
        }
        if snapshot.l1_handle == Some(0) {
            return;
        }
        let mut handles = BTreeMap::new();
        let mut ready = BTreeSet::new();
        let mut reply_ready = BTreeSet::new();
        session.expire_control(&mut state);
        let confirmed: BTreeSet<_> = snapshot
            .confirmed_return_handles
            .iter()
            .filter_map(|handle| session.local_handles.get(handle))
            .map(|local| (local.value.offer_id, local.value.site_id))
            .collect();
        for (handle, binding) in snapshot.bindings {
            if handle == 0 || Some(handle) == snapshot.l1_handle || binding.auth_epoch == 0 {
                return;
            }
            let Some(offer) = state.policy.offer(binding.offer_id).filter(|offer| {
                !offer.withdrawn
                    && !offer.conflicted
                    && offer
                        .approval
                        .as_ref()
                        .is_some_and(|a| a.site_id == binding.site_id)
            }) else {
                continue;
            };
            if offer.provider == session.peer_verifying_key {
                if !snapshot.ready_offers.contains(&binding.offer_id) {
                    continue;
                }
                if confirmed.contains(&(binding.offer_id, binding.site_id)) {
                    ready.insert(binding.offer_id);
                }
            } else if offer.provider != state.policy.access.local {
                continue;
            } else if confirmed.contains(&(binding.offer_id, binding.site_id)) {
                reply_ready.insert(binding.offer_id);
            }
            if handles
                .insert(binding.offer_id, (handle, binding))
                .is_some()
            {
                return;
            }
        }
        let changed = ready != session.ready_offers
            || handles != session.remote_handles
            || snapshot.l1_handle != session.remote_l1;
        for &id in session.ready_offers.difference(&ready) {
            state.table.set_offer_ready(id, false);
        }
        for &id in ready.difference(&session.ready_offers) {
            state.table.set_offer_ready(id, true);
        }
        let mut changes = BTreeMap::new();
        for (id, old) in &session.remote_handles {
            let change = match handles.get(id) {
                None => BindingChange::Withdrawn,
                Some(_) if session.ready_offers.contains(id) && !ready.contains(id) => {
                    BindingChange::Unconfirmed
                }
                Some(new) if new != old => BindingChange::SendHandle,
                _ => continue,
            };
            changes.insert(VnBinding::Offer(*id), change);
        }
        if snapshot.l1_handle != session.remote_l1 && session.remote_l1.is_some() {
            changes.insert(
                VnBinding::L1,
                if snapshot.l1_handle.is_none() {
                    BindingChange::Withdrawn
                } else {
                    BindingChange::SendHandle
                },
            );
        }
        // New remote handles also need a confirmation, even when there was
        // nothing queued under the previous snapshot.
        if !changes.is_empty()
            || ready != session.ready_offers
            || handles
                .keys()
                .any(|id| !session.remote_handles.contains_key(id))
        {
            RevocationScope::Bindings(changes).apply(session, &mut state);
            session.cached = None;
            session.changed.send_replace(());
        }
        session.remote_l1 = snapshot.l1_handle;
        session.remote_handles = handles;
        session.remote_sequence = snapshot.sequence;
        session.ready_offers = ready;
        session.reply_ready = reply_ready;
        state.lease_deadlines.remove(&(session.valid_until, peer));
        session.valid_until = Instant::now() + VN_CONTROL_LEASE;
        if session.remote_l1.is_some() || !session.remote_handles.is_empty() {
            state.lease_deadlines.insert((session.valid_until, peer));
        }
        if changed {
            self.publish_admission(&state, peer, session);
        } else if let Some(view) = self.admissions.write().unwrap().get_mut(&peer) {
            Arc::make_mut(view).until = session.valid_until;
        }
        let retry = state
            .first_sends
            .get(&peer)
            .is_some_and(|pending| match pending.offer {
                None => session.remote_l1.is_some(),
                Some(id) => session.ready_offers.contains(&id),
            });
        drop(peers);
        if retry
            && let Some(pending) = state.first_sends.remove(&peer)
            && Instant::now() < pending.until
            && let Ok(parsed) = parse_unicast_l3_packet(&pending.packet)
        {
            self.submit_outbound(
                &mut state,
                &parsed,
                &pending.packet,
                Some((peer, pending.offer)),
            );
        }
        self.arm_expiry(&mut state);
    }

    pub(super) fn submit_subnet(
        &self,
        state: &mut State,
        parsed: &ParsedPacket,
        raw: &[u8],
        retry: Option<(EndpointId, Option<Hash>)>,
        epoch: u64,
    ) -> Option<EndpointId> {
        let now = state.l3_now();
        let key = outbound_tuple(parsed)?;
        state.consumer.expire(now);
        let route = lookup_route(&state.table, parsed.dst)?;
        if !state.installed_subnet(route) {
            return None;
        }
        let target = state
            .policy
            .subnet_target(parsed.dst, parsed.proto, parsed.dst_port)?;
        let previous = state.consumer.bindings.get(&key);
        let mut new_binding = None;
        let binding: &ProviderBinding = if let Some(flow) = previous {
            if retry.is_some() {
                return None;
            }
            match self.grant_for(state, flow, route) {
                FlowGrant::Retire => {
                    state.consumer.retire(key);
                    return None;
                }
                FlowGrant::Suspended => return None,
                FlowGrant::Usable => &flow.binding,
            }
        } else {
            if !can_initiate(parsed) || state.consumer.bindings.len() >= MAX_CONNTRACK_FLOWS {
                return None;
            }
            let ready = {
                let peers = self.peers.read().unwrap();
                route
                    .providers
                    .iter()
                    .filter_map(|provider| {
                        let peer = state.policy.index.endpoint(provider.provider)?;
                        let session = peers.get(&peer)?;
                        (session.is_open()
                            && self.gate.member_contact_allowed(peer)
                            && state.policy.member(provider.provider)
                            && session.ready_offers.contains(&provider.offer_id)
                            && session.remote_handle(provider.offer_id).is_some())
                        .then_some(provider.offer_id)
                    })
                    .collect()
            };
            let Some(selected) = select_provider(state, &route.route_id, &ready) else {
                if retry.is_some() {
                    return None;
                }
                let preferred = preferred_provider(state, route);
                let provider = route
                    .providers
                    .iter()
                    .find(|p| Some(p.provider) == preferred)
                    .or_else(|| route.providers.first())?;
                let peer = state.policy.index.endpoint(provider.provider)?;
                if !state.policy.member(provider.provider)
                    || !self.gate.member_contact_allowed(peer)
                    || !state.policy.acl.allows_subnet(
                        provider.provider,
                        state.policy.access.local,
                        &route.route_id,
                        target,
                    )
                    || self.peers.read().unwrap().get(&peer).is_some_and(|s| {
                        s.remote_sequence != 0 && s.remote_handle(provider.offer_id).is_none()
                    })
                {
                    return None;
                }
                let offer = provider.offer_id;
                return self.wait_for_contact(state, peer, Some(offer), raw);
            };
            new_binding.insert(selected)
        };
        let peer = state.policy.index.endpoint(binding.provider)?;
        if retry.is_some_and(|identity| identity != (peer, Some(binding.offer_id)))
            || !state.policy.acl.allows_subnet(
                binding.provider,
                state.policy.access.local,
                &route.route_id,
                target,
            )
        {
            return None;
        }
        let prior = previous.map(|flow| flow.conntrack);
        let next = match prior {
            Some(flow) => flow.observe(parsed, raw, false, now),
            None => L3Flow::start(parsed, raw, now),
        };
        let Some(conntrack) = next else {
            if parsed.tcp_flags.is_some_and(|flags| flags & TCP_RST != 0)
                && let Some(flow) = prior
                && let Some(grant) = self.recovery_grant(state, binding.provider, binding.offer_id)
            {
                state.consumer.recovery.defer_abort(&flow, grant, raw, now);
            }
            return None;
        };
        if self
            .enqueue(
                peer,
                raw,
                key,
                epoch,
                Some((&state.policy, binding.offer_id, target)),
                None,
            )
            .is_err()
        {
            return None;
        }
        let final_ack = if !conntrack.alive(now) && parsed.tcp_flags == Some(TCP_ACK) {
            self.recovery_grant(state, binding.provider, binding.offer_id)
        } else {
            None
        };
        // No changes to the binding, deadline or completion receipt on queue refusal.
        state.consumer.commit(
            key,
            conntrack,
            now,
            new_binding.map(|binding| (state.table.topology_revision(), binding)),
            final_ack.map(|grant| (grant, raw)),
        );
        None
    }

    pub(super) fn accept_lan_return(
        &self,
        state: &mut State,
        sender: VerifyingKey,
        wire: VnFlowBinding,
        packet: &ParsedPacket,
        raw: &[u8],
    ) -> bool {
        let now = state.l3_now();
        let Some(key) = return_tuple(packet) else {
            return false;
        };
        let Some(route) =
            lookup_route(&state.table, key.remote_ip).filter(|route| state.installed_subnet(route))
        else {
            return false;
        };
        if !state.consumer.bindings.contains_key(&key) {
            // A duplicate FIN is control-only. Recheck the current route, ACL,
            // source, return handle and live peer before resending the saved ACK.
            if packet.tcp_flags == Some(TCP_FIN | TCP_ACK)
                && self.valid_outbound_source(state, key.local_ip)
                && route.site_id == wire.site_id
                && route
                    .providers
                    .iter()
                    .any(|p| p.provider == sender && p.offer_id == wire.offer_id)
                && let Some(grant) = self.recovery_grant(state, sender, wire.offer_id)
                && grant.local == wire.auth_epoch
                && let Some(ack) = state.consumer.recovery.duplicate_fin_ack(&grant, raw, now)
                && let Some(target) =
                    state
                        .policy
                        .subnet_target(key.remote_ip, key.proto, key.remote_port)
                && state.policy.acl.allows_subnet(
                    sender,
                    state.policy.access.local,
                    &route.route_id,
                    target,
                )
                && let Some(peer) = state.policy.index.endpoint(sender)
            {
                let _ = self.enqueue(
                    peer,
                    ack,
                    key,
                    grant.epoch,
                    Some((&state.policy, wire.offer_id, target)),
                    None,
                );
            }
            return false;
        }
        let Some(flow) = state.consumer.bindings.get(&key).filter(|flow| {
            flow.binding.provider == sender
                && match packet.src {
                    IpAddr::V4(ip) => {
                        flow.binding.mode == RouteMode::BareIpv4
                            && flow.binding.prefix.contains_unicast_host(ip)
                    }
                    IpAddr::V6(ip) => {
                        flow.binding.mode == RouteMode::Via6
                            && decode_via6(&state.policy.pool, ip).is_some_and(|(site, addr)| {
                                site == flow.binding.site_id
                                    && flow.binding.prefix.contains_unicast_host(addr)
                            })
                    }
                }
                && (flow.binding.offer_id, flow.binding.site_id) == (wire.offer_id, wire.site_id)
                && flow.conntrack.alive(now)
                && self.grant_for(state, flow, route) == FlowGrant::Usable
        }) else {
            return false;
        };
        let Some(next) = flow.conntrack.observe(packet, raw, true, now) else {
            return false;
        };
        state.consumer.commit(key, next, now, None, None);
        if next.alive(now)
            && state.consumer.recovery.next_deadline().is_some()
            && packet.tcp_flags.is_some_and(|flags| flags & TCP_ACK != 0)
            && let Some(grant) = self.recovery_grant(state, sender, wire.offer_id)
            && let Some(abort) = state.consumer.recovery.take_abort(key, &grant, &next, now)
            && let Ok(reset) = parse_unicast_l3_packet(&abort)
        {
            self.submit_outbound(state, &reset, &abort, None);
            return state.consumer.bindings.contains_key(&key);
        }
        true
    }

    // Established tuples never consult an alternative provider, even during
    // the return-handle confirmation gap.
    fn grant_for(&self, state: &State, flow: &BoundFlow, route: &LogicalSubnetRoute) -> FlowGrant {
        let binding = &flow.binding;
        if flow.retired
            || route.route_id != binding.route_id
            || (flow.topology != state.table.topology_revision()
                && !state.table.binding_is_valid(binding))
        {
            return FlowGrant::Retire;
        }
        let Some(peer) = state.policy.index.endpoint(binding.provider) else {
            return FlowGrant::Retire;
        };
        let peers = self.peers.read().unwrap();
        let Some(session) = peers.get(&peer).filter(|session| {
            session.is_open()
                && self.gate.member_contact_allowed(peer)
                && state.policy.member(binding.provider)
                && session.remote_handle(binding.offer_id).is_some()
        }) else {
            return FlowGrant::Retire;
        };
        if session.ready_offers.contains(&binding.offer_id) {
            FlowGrant::Usable
        } else {
            FlowGrant::Suspended
        }
    }

    fn recovery_grant(
        &self,
        state: &State,
        sender: VerifyingKey,
        offer: Hash,
    ) -> Option<RecoveryGrant> {
        let id = state.policy.index.endpoint(sender)?;
        let peers = self.peers.read().unwrap();
        let session = peers.get(&id)?;
        if !session.is_open()
            || !self.gate.member_contact_allowed(id)
            || !session.ready_offers.contains(&offer)
            || session.valid_until <= Instant::now()
        {
            return None;
        }
        let &(remote, binding) = session.remote_handles.get(&offer)?;
        let local = *session.local_by_offer.get(&offer)?;
        Some(RecoveryGrant {
            peer: sender,
            offer,
            site: binding.site_id,
            stable: session.connection_stable_id,
            epoch: self.policy_epoch.load(Ordering::Acquire),
            local,
            remote,
            remote_epoch: binding.auth_epoch,
        })
    }

    pub(super) fn consumer_grants(&self, state: &State) -> ConsumerGrants {
        let mut grants = ConsumerGrants::default();
        if !self.network_enabled(state) {
            return grants;
        }
        let now = Instant::now();
        for (_, session) in self.peers.read().unwrap().iter().filter(|(peer, session)| {
            session.is_open()
                && now < session.valid_until
                && self.gate.member_contact_allowed(**peer)
                && state.policy.member(session.peer_verifying_key)
        }) {
            grants
                .advertised
                .extend(session.remote_handles.keys().copied());
            grants.ready.extend(session.ready_offers.iter().copied());
        }
        grants
    }

    pub(super) fn ready_offers(&self, state: &State) -> BTreeSet<Hash> {
        self.consumer_grants(state).ready
    }

    pub(super) fn purge_dead_bindings(&self, state: &mut State) {
        let grants = self.consumer_grants(state);
        let now = state.l3_now();
        state.consumer.expire(now);
        state.consumer.retire_where(|tuple, flow| {
            if grants.classify(&state.table, tuple, flow) == FlowGrant::Retire {
                return true;
            }
            flow.topology = state.table.topology_revision();
            false
        });
    }
}

/// Scoped to one authenticated member connection. Even Member covers only
/// VN: control frames and sibling services never carry a VnSendTag.
pub(super) enum RevocationScope {
    Member,
    Bindings(BTreeMap<VnBinding, BindingChange>),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum VnBinding {
    L1,
    Offer(Hash),
}

impl From<Option<Hash>> for VnBinding {
    fn from(offer: Option<Hash>) -> Self {
        offer.map_or(Self::L1, Self::Offer)
    }
}

pub(super) enum BindingChange {
    Withdrawn,
    // Peer rotated its receive handle. Rotating ours in response would
    // cause an endless exchange of new handles.
    SendHandle,
    // The provider no longer confirms our return handle.
    Unconfirmed,
    L1Acl {
        inbound: bool,
        outbound: bool,
        epoch: u64,
    },
    SubnetAcl(SubnetAclKey),
    LocalAddresses(BTreeSet<IpAddr>),
}

impl BindingChange {
    fn fences_ingress(&self) -> bool {
        !matches!(self, Self::SendHandle)
    }

    pub(super) fn denies_l1(
        &self,
        acl: &VnPolicySnapshot,
        peer: VerifyingKey,
        direction: FlowDirection,
        proto: VnProto,
        port: Option<u16>,
    ) -> bool {
        let Self::L1Acl {
            inbound, outbound, ..
        } = self
        else {
            return false;
        };
        let changed = match direction {
            FlowDirection::InboundInitiated => *inbound,
            FlowDirection::OutboundInitiated => *outbound,
        };
        changed && !acl.allows_l1(direction, peer, proto, port)
    }

    pub(super) fn denies_target(&self, acl: &VnPolicySnapshot, target: LanTarget) -> bool {
        match self {
            Self::SubnetAcl((provider, peer, route)) => {
                !acl.allows_subnet(*provider, *peer, route, target)
            }
            Self::LocalAddresses(ips) => ips.contains(&IpAddr::V4(target.0)),
            _ => false,
        }
    }
}

impl RevocationScope {
    pub(super) fn withdrawn(offers: impl IntoIterator<Item = Hash>) -> Self {
        Self::Bindings(
            offers
                .into_iter()
                .map(|id| (VnBinding::Offer(id), BindingChange::Withdrawn))
                .collect(),
        )
    }

    pub(super) fn include(&mut self, binding: VnBinding, change: BindingChange) {
        if let Self::Bindings(bindings) = self {
            // Complete withdrawal takes precedence over a narrower ACL edit.
            bindings.entry(binding).or_insert(change);
        }
    }

    pub(super) fn change(&self, binding: VnBinding) -> Option<&BindingChange> {
        match self {
            Self::Member => Some(&BindingChange::Withdrawn),
            Self::Bindings(bindings) => bindings.get(&binding),
        }
    }

    fn fences_ingress(&self, binding: VnBinding) -> bool {
        self.change(binding)
            .is_some_and(BindingChange::fences_ingress)
    }

    fn recall(&self, session: &mut PeerDatagramSession, state: &mut State) {
        session.cached = None;
        session.connection.clear_vn_activity();
        if matches!(self, Self::Bindings(changes) if changes.is_empty()) {
            return;
        }
        let peer = session.peer_verifying_key;
        // An ACL edit rotates the whole offer's receive handle. Even a
        // surviving tuple must not drain work authorized before that fence.
        if let Self::Bindings(changes) = self
            && changes
                .values()
                .any(|change| matches!(change, BindingChange::SubnetAcl(_)))
        {
            session.scheduler.revoke_where(|tag: &VnSendTag| {
                matches!(
                    self.change(tag.offer_id.into()),
                    Some(BindingChange::SubnetAcl(_))
                ) || self.recalls(peer, &state.policy.acl, tag)
            });
        } else {
            self.revoke(&session.scheduler, peer, &state.policy.acl);
        }
        if matches!(self.change(VnBinding::L1), Some(BindingChange::Withdrawn)) {
            session.remote_l1 = None;
        }
        session.remote_handles.retain(|&id, _| {
            !matches!(
                self.change(VnBinding::Offer(id)),
                Some(BindingChange::Withdrawn)
            )
        });
        if self.fences_ingress(VnBinding::L1) {
            session.local_l1 = None;
        }
        session
            .local_handles
            .retain(|_, grant| !self.fences_ingress(VnBinding::Offer(grant.value.offer_id)));
        session
            .local_by_offer
            .retain(|&id, _| !self.fences_ingress(VnBinding::Offer(id)));
        session
            .reply_ready
            .retain(|&id| self.change(VnBinding::Offer(id)).is_none());
        session.ready_offers.retain(|&id| {
            let keep = !self.fences_ingress(VnBinding::Offer(id));
            if !keep {
                state.table.set_offer_ready(id, false);
            }
            keep
        });
    }

    pub(super) fn apply(self, session: &mut PeerDatagramSession, state: &mut State) {
        if matches!(&self, Self::Bindings(changes) if changes.is_empty()) {
            return;
        }
        self.apply_peer(session, state);
        Self::apply_shared(state, &BTreeMap::from([(session.peer_verifying_key, self)]));
    }

    fn apply_peer(&self, session: &mut PeerDatagramSession, state: &mut State) {
        self.recall(session, state);
        let peer = session.peer_verifying_key;
        let id = session.connection.remote_id();
        if state
            .first_sends
            .get(&id)
            .is_some_and(|packet| self.change(packet.offer.into()).is_some())
        {
            state.first_sends.remove(&id);
        }
        state
            .reassembly
            .purge_bindings(peer, |offer| self.fences_ingress(offer.into()));

        state.exits.revoke(ExitRevocation::Peer {
            peer,
            changes: self,
            acl: &state.policy.acl,
        });
    }

    // Cancel handles and recall queued work per session, then visit the
    // shared tables once even when many members lose authority together.
    fn apply_shared(state: &mut State, changes: &BTreeMap<VerifyingKey, Self>) {
        let mut withdrawn = BTreeSet::new();
        let mut acl_epoch = None;
        for (&peer, scope) in changes {
            match scope.change(VnBinding::L1) {
                Some(BindingChange::Withdrawn) => {
                    withdrawn.insert(peer);
                }
                Some(BindingChange::L1Acl { epoch, .. }) => acl_epoch = Some(*epoch),
                _ => {}
            }
        }
        if !withdrawn.is_empty() {
            state.l1.purge_peers(&withdrawn);
        }
        if let Some(epoch) = acl_epoch {
            state
                .l1
                .enforce_directional_policy(epoch, |dir, peer, proto, port| {
                    changes
                        .get(&peer)
                        .and_then(|scope| scope.change(VnBinding::L1))
                        .is_none_or(|change| {
                            !change.denies_l1(&state.policy.acl, peer, dir, proto, port)
                        })
                });
        }
        if changes.values().all(|scope| matches!(scope, Self::Bindings(items) if items.keys().all(|key| *key == VnBinding::L1))) {
            return;
        }
        let change_for = |peer, offer| {
            changes
                .get(&peer)
                .and_then(|scope| scope.change(VnBinding::Offer(offer)))
        };
        state
            .consumer
            .recovery
            .retain_grants(|_, grant| change_for(grant.peer, grant.offer).is_none());
        state.consumer.retire_where(|tuple, flow| {
            let change = change_for(flow.binding.provider, flow.binding.offer_id);
            match change {
                Some(BindingChange::Withdrawn) => true,
                Some(change @ BindingChange::SubnetAcl(_)) => state
                    .policy
                    .subnet_target(tuple.remote_ip, tuple.proto, tuple.remote_port)
                    .is_none_or(|target| change.denies_target(&state.policy.acl, target)),
                // Losing confirmation alone is a pause, not a withdrawal.
                _ => false,
            }
        });
    }
}
