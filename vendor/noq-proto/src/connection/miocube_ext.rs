//! MioCube's connection-local extensions, kept separate from upstream protocol machinery.

use super::*;
use crate::config::{SUB_BASE_PLPMTU_FLOOR, SUB_BASE_PLPMTU_STEPS, step_down_sub_base_mtu};
use core::ops::Bound::{Excluded, Unbounded};

const MAX_LOW_MTU_TUPLES: usize = 32;
pub(super) const LOW_MTU_TUPLE_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy)]
pub(super) struct LowMtuTupleState {
    /// Known sub-1200B UDP payload cap (from local egress hint, EMSGSIZE, verified `<1200B`
    /// path validation, or peer `<1200B` validation packet).
    pub(super) cap: Option<u16>,
    /// Timestamp when this entry was recorded or refreshed; entries older than
    /// [`LOW_MTU_TUPLE_TTL`] expire on lookup.
    pub(super) recorded_at: Instant,
    /// Number of off-path `PATH_RESPONSE` datagrams sent to this 4-tuple.
    pub(super) off_path_responses_sent: u8,
}

impl LowMtuTupleState {
    fn new(now: Instant) -> Self {
        Self {
            cap: None,
            recorded_at: now,
            off_path_responses_sent: 0,
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.recorded_at) >= LOW_MTU_TUPLE_TTL
    }
}

pub(crate) struct MiocubeConnFields {
    pub(super) application_data_permit: Option<Arc<dyn Fn(FourTuple) -> bool + Send + Sync>>,
    pub(super) application_path_ack_required: Option<Arc<dyn Fn(FourTuple) -> bool + Send + Sync>>,
    pub(super) stream_receive_observation: Option<Box<StreamReceiveObservation>>,
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) suppressed_path_acks: Option<(TestAckTarget, Arc<std::sync::atomic::AtomicBool>)>,
    pub(super) transmit_local_socket: Option<crate::LocalSocketId>,
    pub(super) transmit_requires_application_permission: bool,
    pub(super) ipv4_nat_traversal_probes_paused: bool,
    pub(super) ipv6_nat_traversal_probes_paused: bool,
    pub(super) nat_traversal_probe_gate: Option<Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>>,
    pub(super) retained_nat_mappings: FxHashMap<FourTuple, usize>,
    pub(super) nat_traversal_probes_permitted: bool,
    pub(super) low_mtu_tuples: VecDeque<(FourTuple, LowMtuTupleState)>,
    pub(super) last_off_path_response: Option<(PathId, FourTuple, u64)>,
}

impl Default for MiocubeConnFields {
    fn default() -> Self {
        Self {
            application_data_permit: None,
            application_path_ack_required: None,
            stream_receive_observation: None,
            #[cfg(feature = "miocube-test-hooks")]
            suppressed_path_acks: None,
            transmit_local_socket: None,
            transmit_requires_application_permission: false,
            ipv4_nat_traversal_probes_paused: false,
            ipv6_nat_traversal_probes_paused: false,
            nat_traversal_probe_gate: None,
            retained_nat_mappings: FxHashMap::default(),
            nat_traversal_probes_permitted: true,
            low_mtu_tuples: VecDeque::new(),
            last_off_path_response: None,
        }
    }
}

impl Connection {
    /// Open a tentative path only if one more consecutive path ID and its
    /// remote CID are available for a later, higher-priority path.
    pub fn open_path_ensure_with_spare(
        &mut self,
        network_path: FourTuple,
        initial_status: PathStatus,
        now: Instant,
    ) -> Result<(PathId, bool), PathError> {
        self.open_path_ensure_inner(network_path, initial_status, now, true)
    }
    pub(super) fn open_path_ensure_inner(
        &mut self,
        network_path: FourTuple,
        initial_status: PathStatus,
        now: Instant,
        keep_spare: bool,
    ) -> Result<(PathId, bool), PathError> {
        let existing_open_path = self.paths.iter().find(|(id, path)| {
            network_path.is_probably_same_path(&path.data.network_path)
                && !self.abandoned_paths.contains(id)
        });
        match existing_open_path {
            Some((path_id, _state)) => Ok((*path_id, true)),
            None => Ok((
                self.open_path_inner(network_path, initial_status, now, keep_spare)?,
                false,
            )),
        }
    }
    pub(super) fn open_path_inner(
        &mut self,
        network_path: FourTuple,
        initial_status: PathStatus,
        now: Instant,
        keep_spare: bool,
    ) -> Result<PathId, PathError> {
        let Some(max_path_id) = self.max_path_id() else {
            return Err(PathError::MultipathNotNegotiated);
        };
        if self.side().is_server() {
            return Err(PathError::ServerSideNotAllowed);
        }

        let max_abandoned = self.abandoned_paths.max();
        let max_used = self.paths.keys().last().copied();
        let path_id = max_abandoned
            .max(max_used)
            .unwrap_or(PathId::ZERO)
            .saturating_add(1u8);

        let last_required = if keep_spare { path_id.next() } else { path_id };
        if last_required > max_path_id || (keep_spare && last_required == path_id) {
            trace!(
                ?last_required,
                ?max_path_id,
                ?network_path,
                "path ID limit reached"
            );
            self.spaces[SpaceId::Data].pending.paths_blocked = Some(self.remote_max_path_id);
            return Err(PathError::MaxPathIdReached);
        }
        if let Some(missing) = [path_id, last_required]
            .into_iter()
            .find(|id| !self.remote_cids.contains_key(id))
        {
            trace!(?missing, ?network_path, "remote path CID unavailable");
            self.spaces[SpaceId::Data]
                .pending
                .path_cids_blocked
                .insert(missing, VarInt(0));
            return Err(PathError::RemoteCidsExhausted);
        }

        let path = self.create_path(path_id, network_path, now, None);
        path.status.local_update_initial(initial_status);

        Ok(path_id)
    }
    /// Return a packet together with the actual local socket selected for it.
    ///
    /// Drivers using [`FourTuple::with_local_socket`] must use this method and
    /// keep the binding when buffering a pending send. In particular, a
    /// previous-path challenge or an off-path response need not use the current
    /// socket of its `PathId`.
    pub fn poll_transmit_with_socket(
        &mut self,
        now: Instant,
        max_datagrams: NonZeroUsize,
        buf: &mut Vec<u8>,
    ) -> Option<crate::SocketTransmit> {
        self.poll_transmit_with_socket_options(now, max_datagrams, buf, &mut |_| {
            Some(max_datagrams)
        })
    }
    /// Build a transmit on eligible bindings, using each binding's batch limit.
    /// Returning `None` from `path_options` leaves the path's frames queued and
    /// allows other bindings to advance. Off-path probes use their actual binding.
    pub fn poll_transmit_with_socket_options(
        &mut self,
        now: Instant,
        max_datagrams: NonZeroUsize,
        buf: &mut Vec<u8>,
        path_options: &mut dyn FnMut(FourTuple) -> Option<NonZeroUsize>,
    ) -> Option<crate::SocketTransmit> {
        self.miocube.transmit_local_socket = None;
        self.miocube.transmit_requires_application_permission = false;
        let transmit = self.poll_transmit_inner(now, max_datagrams, buf, path_options)?;
        Some(crate::SocketTransmit::new(
            transmit,
            self.miocube.transmit_local_socket,
            self.miocube.transmit_requires_application_permission,
        ))
    }
    pub(super) fn poll_transmit_inner(
        &mut self,
        now: Instant,
        max_datagrams: NonZeroUsize,
        buf: &mut Vec<u8>,
        path_options: &mut dyn FnMut(FourTuple) -> Option<NonZeroUsize>,
    ) -> Option<Transmit> {
        let max_datagrams = match self.config.enable_segmentation_offload {
            false => NonZeroUsize::MIN,
            true => max_datagrams,
        };

        // Each call to poll_transmit can only send datagrams to one destination, because
        // all datagrams in a GSO batch are for the same destination.  Therefore only
        // datagrams for one destination address are produced for each poll_transmit call.

        // Check whether we need to send a close message
        let connection_close_pending = match self.state.as_type() {
            StateType::Drained => {
                for path in self.paths.values_mut() {
                    path.data.app_limited = true;
                }
                return None;
            }
            StateType::Draining | StateType::Closed => {
                // self.connection_close_pending is only reset once the associated packet
                // had been encoded successfully
                if !self.connection_close_pending {
                    for path in self.paths.values_mut() {
                        path.data.app_limited = true;
                    }
                    return None;
                }
                true
            }
            _ => false,
        };

        // Schedule an ACK_FREQUENCY frame if a new one needs to be sent.
        if let Some(config) = &self.config.ack_frequency_config {
            let rtt = self
                .paths
                .values()
                .map(|p| p.data.rtt.get())
                .min()
                .expect("one path exists");
            self.spaces[SpaceId::Data].pending.ack_frequency = self
                .ack_frequency
                .should_send_ack_frequency(rtt, config, &self.peer_params)
                && self.highest_space == SpaceKind::Data
                && self.peer_supports_ack_frequency();
        }

        let availability = self.scheduling_availability();
        // Validated, non-draining data paths return their own PATH_ACKs on the
        // receiving path by default (ADR 0026). Prioritize healthy paths with
        // pending own ACKs when multiple paths exist so busy paths cannot starve
        // another path's return ACKs into fallback.
        if !connection_close_pending && self.paths.len() > 1 {
            let mut next_ack_path = self.spaces[SpaceId::Data]
                .number_spaces
                .first_key_value()
                .map(|(&id, _)| id);
            while let Some(path_id) = next_ack_path {
                next_ack_path = self.spaces[SpaceId::Data]
                    .number_spaces
                    .range((Excluded(path_id), Unbounded))
                    .next()
                    .map(|(&id, _)| id);
                let has_own_ack = self.spaces[SpaceId::Data]
                    .path_space(path_id)
                    .is_some_and(|space| space.pending_acks.can_send());
                if !has_own_ack {
                    continue;
                }
                let Some(path) = self.path_for_own_ack(path_id) else {
                    continue;
                };
                if path.pto_count >= 2 {
                    continue;
                }
                let network_path = path.network_path;
                let Some(path_limit) = path_options(network_path) else {
                    self.arm_ack_fallback_timer(now, path_id);
                    continue;
                };
                let info = self.scheduling_info(path_id, availability);
                if let Some(transmit) = self.poll_transmit_on_path(
                    now,
                    buf,
                    path_id,
                    max_datagrams.min(path_limit),
                    &info,
                    connection_close_pending,
                ) {
                    #[cfg(test)]
                    {
                        self.partial_stats.transmits_tx += 1;
                    }
                    return Some(transmit);
                }
                self.arm_ack_fallback_timer(now, path_id);
            }
        }

        let mut next_path_id = self.paths.first_entry().map(|e| *e.key());
        while let Some(path_id) = next_path_id {
            if !connection_close_pending
                && let Some(transmit) = self.poll_transmit_off_path(now, buf, path_id, path_options)
            {
                #[cfg(test)]
                {
                    self.partial_stats.transmits_tx += 1;
                }
                return Some(transmit);
            }

            let info = self.scheduling_info(path_id, availability);
            if let Some(path_limit) = path_options(self.path_data(path_id).network_path) {
                if let Some(transmit) = self.poll_transmit_on_path(
                    now,
                    buf,
                    path_id,
                    max_datagrams.min(path_limit),
                    &info,
                    connection_close_pending,
                ) {
                    #[cfg(test)]
                    {
                        self.partial_stats.transmits_tx += 1;
                    }
                    return Some(transmit);
                }
            } else {
                self.interrupt_pacing(path_id, now);
            }
            if self.paths.len() > 1 {
                self.arm_ack_fallback_timer(now, path_id);
            }

            // Continue checking other paths, tail-loss probes may need to be sent
            // in all spaces.
            debug_assert!(
                buf.is_empty(),
                "nothing to send on path but buffer not empty"
            );

            next_path_id = self
                .paths
                .range((Excluded(path_id), Unbounded))
                .next()
                .map(|(&id, _)| id);
        }

        // We didn't produce any application data packet
        debug_assert!(
            buf.is_empty(),
            "there was data in the buffer, but it was not sent"
        );

        if self.state.is_established() {
            // Try MTU probing now
            let mut next_path_id = self.paths.first_entry().map(|e| *e.key());
            while let Some(path_id) = next_path_id {
                if path_options(self.path_data(path_id).network_path).is_some()
                    && let Some(transmit) = self.poll_transmit_mtu_probe(now, buf, path_id)
                {
                    #[cfg(test)]
                    {
                        self.partial_stats.transmits_tx += 1;
                    }
                    return Some(transmit);
                }
                next_path_id = self
                    .paths
                    .range((Excluded(path_id), Unbounded))
                    .next()
                    .map(|(&id, _)| id);
            }
        }

        None
    }
    /// Configure qualified, comparable direct paths for newly marked business streams.
    pub fn set_business_paths(&mut self, preferred: Option<PathId>, paths: &[PathId]) {
        let evicted = self.streams.set_business_paths(preferred, paths, None);
        for path in evicted {
            self.requeue_unacknowledged_stream_frames(path);
        }
    }
    /// Publish comparable paths and atomically split an existing business on a newly qualified path.
    #[doc(hidden)]
    pub fn set_member_business_paths(
        &mut self,
        preferred: Option<PathId>,
        paths: &[PathId],
        split_origin: Option<PathId>,
        new_split: Option<(PathId, PathId)>,
    ) {
        let evicted = self
            .streams
            .set_business_paths(preferred, paths, split_origin);
        for path in evicted {
            self.requeue_unacknowledged_stream_frames(path);
        }
        if let Some((original, spare)) = new_split {
            self.streams.split_existing_business(original, spare);
        }
    }
    /// Return assigned and draining business senders to the selected relay.
    #[doc(hidden)]
    pub fn return_business_to_preferred_path(&mut self) {
        self.streams.return_business_to_preferred_path();
    }
    /// Whether an ordinary business lease or its draining sender still uses this path.
    pub fn business_on_path(&self, path: PathId) -> bool {
        self.streams.has_business_on_path(path)
    }
    fn path_for_own_ack(&self, path_id: PathId) -> Option<&PathData> {
        self.path(path_id).filter(|path| {
            path.validated
                && !path.draining
                && !self.abandoned_paths.contains(&path_id)
                && self.remote_cids.contains_key(&path_id)
        })
    }
    fn ack_fallback_deadline(&self, path_id: PathId) -> Option<Instant> {
        let pending = &self.spaces[SpaceId::Data].path_space(path_id)?.pending_acks;
        let due = pending.ack_due_since()?;
        let stall_timeout = self
            .pto(SpaceKind::Data, path_id)
            .max(2 * self.ack_frequency.max_ack_delay);
        Some(due + stall_timeout)
    }
    fn cross_path_ack_fallback_allowed(
        &self,
        now: Instant,
        sending: PathId,
        acknowledged: PathId,
    ) -> bool {
        let Some(path) = self.path_for_own_ack(acknowledged) else {
            return true;
        };
        // An open path may still send its own ACK. Only a healthy sender may take over.
        self.path_data(sending).pto_count < 2
            && (path.pto_count >= 2
                || self
                    .ack_fallback_deadline(acknowledged)
                    .is_some_and(|deadline| now >= deadline))
    }
    pub(super) fn allows_ack_for_path(
        &self,
        now: Instant,
        space_id: SpaceId,
        sending: PathId,
        acknowledged: PathId,
        scheduling_info: &PathSchedulingInfo,
    ) -> bool {
        if space_id != SpaceId::Data || sending == acknowledged {
            return true;
        }
        scheduling_info.may_fallback_acks
            && self.cross_path_ack_fallback_allowed(now, sending, acknowledged)
    }
    fn arm_ack_fallback_timer(&mut self, now: Instant, path_id: PathId) {
        if !self.spaces[SpaceId::Data]
            .path_space(path_id)
            .is_some_and(|space| space.pending_acks.can_send())
            || !self
                .path_for_own_ack(path_id)
                .is_some_and(|path| path.pto_count < 2)
        {
            return;
        }
        let Some(deadline) = self.ack_fallback_deadline(path_id).filter(|&t| t > now) else {
            return;
        };
        let timer = Timer::PerPath(path_id, PathTimer::AckFallback);
        if self.timers.get(timer) != Some(deadline) {
            self.timers.set(timer, deadline, self.qlog.with_time(now));
        }
    }
    pub(super) fn path_pacing_check(
        &mut self,
        space_id: SpaceId,
        path_id: PathId,
        transmit: &TransmitBuf<'_>,
        now: Instant,
    ) -> PathBlocked {
        let bytes_to_send = transmit.segment_size() as u64;
        if let Some(delay) = self.path_data_mut(path_id).pacing_delay(bytes_to_send, now) {
            let resume_time = now + delay;
            self.timers.set(
                Timer::PerPath(path_id, PathTimer::Pacing),
                resume_time,
                self.qlog.with_time(now),
            );
            // Loss probes and CONNECTION_CLOSE should be subject to pacing, even though
            // they are not congestion controlled.
            trace!(?space_id, %path_id, ?delay, "blocked by pacing");
            return PathBlocked::Pacing;
        }

        PathBlocked::No
    }
    pub(super) fn interrupt_pacing(&mut self, path_id: PathId, now: Instant) {
        self.path_data_mut(path_id).pacing.interrupt();
        self.timers.stop(
            Timer::PerPath(path_id, PathTimer::Pacing),
            self.qlog.with_time(now),
        );
    }
    pub(super) fn is_sub_base_plpmtu_eligible(&self, network_path: FourTuple) -> bool {
        if !self.config.allow_sub_base_plpmtu
            || network_path.remote.ip().to_canonical().is_ipv6()
        {
            return false;
        }
        !matches!(
            self.config
                .egress_udp_payload_cap
                .as_ref()
                .map(|resolver| resolver(network_path)),
            Some(crate::config::EgressMtuHint::NotApplicable)
        )
    }

    /// Queries the local egress UDP payload cap for any real IP path (IPv4 and IPv6)
    /// whenever the configured resolver returns [`crate::config::EgressMtuHint::Known`].
    pub(super) fn query_local_egress_cap_all(&self, network_path: FourTuple) -> Option<u16> {
        match self
            .config
            .egress_udp_payload_cap
            .as_ref()
            .map(|resolver| resolver(network_path))
        {
            Some(crate::config::EgressMtuHint::Known(cap)) => Some(cap),
            _ => None,
        }
    }

    pub(super) fn query_local_egress_cap(&self, network_path: FourTuple) -> Option<u16> {
        if !self.is_sub_base_plpmtu_eligible(network_path) {
            return None;
        }
        match self.query_local_egress_cap_all(network_path) {
            Some(cap) if cap < MIN_INITIAL_SIZE => Some(cap.max(SUB_BASE_PLPMTU_FLOOR)),
            _ => None,
        }
    }

    /// Synchronizes a live path's dynamic `local_egress_cap` (IPv4 + IPv6) without enabling
    /// sub-base PLPMTU for IPv6 or `PathId::ZERO`.
    pub(super) fn sync_path_local_egress_cap(&mut self, path_id: PathId) {
        let Some(network_path) = self.path(path_id).map(|p| p.network_path) else {
            return;
        };
        if is_miortc_network_path(network_path) {
            return;
        }
        let local_cap = self.query_local_egress_cap_all(network_path);
        let sub_base_eligible = path_id != PathId::ZERO
            && self.state.is_established()
            && self.is_sub_base_plpmtu_eligible(network_path);
        let mut mtu_changed = false;
        if let Some(path) = self.path_mut(path_id) {
            if sub_base_eligible
                && let Some(cap) = local_cap
                && cap < MIN_INITIAL_SIZE
                && path
                    .mtud
                    .set_initial_cap(cap, SUB_BASE_PLPMTU_FLOOR, false)
            {
                let new_mtu = path.mtud.current_mtu();
                path.congestion.on_mtu_update(new_mtu);
                mtu_changed = true;
            }
            if path.mtud.set_local_egress_cap(local_cap) {
                let new_mtu = path.mtud.current_mtu();
                path.congestion.on_mtu_update(new_mtu);
                mtu_changed = true;
            }
        }
        if mtu_changed {
            self.reconcile_datagram_budget();
        }
    }

    pub(super) fn low_mtu_tuple_entry(
        &mut self,
        network_path: FourTuple,
        now: Instant,
    ) -> &mut LowMtuTupleState {
        let key = Self::canonical_nat_mapping(network_path);
        if let Some(pos) = self
            .miocube
            .low_mtu_tuples
            .iter()
            .position(|(tuple, _)| *tuple == key)
        {
            if let Some((tuple, mut state)) = self.miocube.low_mtu_tuples.remove(pos) {
                if state.is_expired(now) {
                    state = LowMtuTupleState::new(now);
                }
                self.miocube.low_mtu_tuples.push_back((tuple, state));
            }
        } else {
            if self.miocube.low_mtu_tuples.len() >= MAX_LOW_MTU_TUPLES {
                self.miocube.low_mtu_tuples.pop_front();
            }
            self.miocube
                .low_mtu_tuples
                .push_back((key, LowMtuTupleState::new(now)));
        }
        &mut self
            .miocube
            .low_mtu_tuples
            .back_mut()
            .expect("entry just pushed")
            .1
    }

    pub(super) fn record_low_mtu_cap(&mut self, network_path: FourTuple, cap: u16, now: Instant) {
        if !self.is_sub_base_plpmtu_eligible(network_path) || cap >= MIN_INITIAL_SIZE {
            return;
        }
        let clamped = cap.max(SUB_BASE_PLPMTU_FLOOR);
        let state = self.low_mtu_tuple_entry(network_path, now);
        state.cap = Some(state.cap.map_or(clamped, |prev| prev.min(clamped)));
        state.recorded_at = now;
    }

    pub(super) fn low_mtu_cap_for_tuple(
        &mut self,
        network_path: FourTuple,
        now: Instant,
    ) -> Option<u16> {
        let key = Self::canonical_nat_mapping(network_path);
        let pos = self
            .miocube
            .low_mtu_tuples
            .iter()
            .position(|(tuple, _)| *tuple == key)?;
        if self.miocube.low_mtu_tuples[pos].1.is_expired(now) {
            self.miocube.low_mtu_tuples.remove(pos);
            return None;
        }
        self.miocube.low_mtu_tuples[pos].1.cap
    }

    pub(super) fn clear_low_mtu_tuple(&mut self, network_path: FourTuple) {
        let key = Self::canonical_nat_mapping(network_path);
        self.miocube
            .low_mtu_tuples
            .retain(|(tuple, _)| *tuple != key);
    }

    pub(super) fn clear_all_low_mtu_tuples(&mut self) {
        self.miocube.low_mtu_tuples.clear();
    }

    /// Select the padding target for an off-path `PATH_RESPONSE` to `network_path`.
    ///
    /// IPv6 paths always stay at `MIN_INITIAL_SIZE` (1200B). On eligible IPv4 paths, uses any
    /// hard evidence (`Known(cap) < 1200`, synchronous `EMSGSIZE`, or peer `< 1200B`
    /// validation packet) immediately; without hard evidence, keeps the first four responses
    /// (`prev_sent < 4`) at `1200B` and tries RFC 8899 step-down sizes from the 5th response
    /// onward without recording into `low_mtu_tuples.cap` until confirmed by a subsequent
    /// authenticated peer packet.
    pub(super) fn next_off_path_response_pad_size(
        &mut self,
        network_path: FourTuple,
        now: Instant,
    ) -> u16 {
        if !self.config.allow_sub_base_plpmtu
            || !self.state.is_established()
            || !self.is_sub_base_plpmtu_eligible(network_path)
        {
            return MIN_INITIAL_SIZE;
        }
        let local_cap = self.query_local_egress_cap(network_path);
        if let Some(cap) = local_cap {
            self.record_low_mtu_cap(network_path, cap, now);
        }
        let state = self.low_mtu_tuple_entry(network_path, now);
        let prev_sent = state.off_path_responses_sent;
        state.off_path_responses_sent = prev_sent.saturating_add(1);
        if let Some(cap) = state.cap {
            return cap.max(SUB_BASE_PLPMTU_FLOOR).min(MIN_INITIAL_SIZE);
        }
        if prev_sent < 4 {
            MIN_INITIAL_SIZE
        } else {
            let idx = usize::from(prev_sent - 4).min(SUB_BASE_PLPMTU_STEPS.len() - 1);
            SUB_BASE_PLPMTU_STEPS[idx]
        }
    }

    /// Validation padding target for on-path `PATH_CHALLENGE` / `PATH_RESPONSE` /
    /// `ReturnConfirmation` on `path_id`. Never reduces `Initial`, pre-established, or IPv6
    /// paths below `MIN_INITIAL_SIZE`.
    pub(super) fn effective_validation_pad_size(&self, path_id: PathId) -> u16 {
        if !self.config.allow_sub_base_plpmtu
            || !self.state.is_established()
            || path_id == PathId::ZERO
        {
            return MIN_INITIAL_SIZE;
        }
        let Some(path) = self.path(path_id) else {
            return MIN_INITIAL_SIZE;
        };
        if path.network_path.remote.ip().to_canonical().is_ipv6() {
            return MIN_INITIAL_SIZE;
        }
        path.current_mtu()
            .min(MIN_INITIAL_SIZE)
            .max(SUB_BASE_PLPMTU_FLOOR)
    }

    /// Synchronous feedback from the UDP driver when a datagram send returned
    /// `EMSGSIZE` / `WSAEMSGSIZE` with `DF=1`.
    ///
    /// Tightens active DPLPMTUD probe upper bounds when `failed_len > current_mtu`, or steps
    /// down authenticated 1-RTT non-zero paths / off-path `PATH_RESPONSE` padding so the next
    /// `poll_transmit` immediately re-emits at a smaller payload size (0ms recovery).
    pub fn on_transmit_msg_too_big(
        &mut self,
        now: Instant,
        network_path: FourTuple,
        failed_len: u16,
    ) {
        if failed_len == 0 {
            return;
        }
        let allow_sub_base = self.config.allow_sub_base_plpmtu
            && self.state.is_established()
            && self.is_sub_base_plpmtu_eligible(network_path);
        let canonical = Self::canonical_nat_mapping(network_path);

        if allow_sub_base
            && let Some((resp_path_id, resp_tuple, token)) = self.miocube.last_off_path_response
            && Self::canonical_nat_mapping(resp_tuple) == canonical
        {
            self.miocube.last_off_path_response = None;
            let new_cap = step_down_sub_base_mtu(failed_len);
            self.record_low_mtu_cap(resp_tuple, new_cap, now);
            if failed_len > SUB_BASE_PLPMTU_FLOOR
                && self.paths.contains_key(&resp_path_id)
                && !self.abandoned_paths.contains(&resp_path_id)
            {
                self.spaces[SpaceKind::Data]
                    .for_path(resp_path_id)
                    .pending_path_responses
                    .push(now, 0, token, resp_tuple);
            }
            debug!(
                %resp_path_id,
                ?resp_tuple,
                failed_len,
                new_cap,
                "EMSGSIZE on off-path PATH_RESPONSE; re-queued at reduced MTU"
            );
        }

        let mut updated_any = false;
        let mut lowered_cap: Option<u16> = None;
        let mut retracted_probe_paths = Vec::new();
        for (&path_id, path_state) in &mut self.paths {
            if self.abandoned_paths.contains(&path_id) {
                continue;
            }
            if Self::canonical_nat_mapping(path_state.data.network_path) != canonical {
                continue;
            }
            // Read the in-flight MTU probe PN before `mtud.on_msg_too_big(...)` clears it so
            // a synchronous local `EMSGSIZE` on a pure MTU probe can be retracted cleanly
            // without touching normal STREAM/retransmit packets or rewinding `next_packet_number`.
            let probe_pn = path_state.data.mtud.in_flight_mtu_probe();
            if let Some(pn) = probe_pn
                && let Some(space) = self.spaces[SpaceId::Data].path_space_mut(path_id)
                && space
                    .sent_packets
                    .get(pn)
                    .is_some_and(|pkt| pkt.is_mtud_probe && pkt.size == failed_len)
                && let Some(pkt) = space.take(pn)
            {
                path_state.remove_in_flight(&pkt);
                let stats = self.path_stats.get_mut(path_id);
                stats.sent_packets = stats.sent_packets.saturating_sub(1);
                stats.sent_bytes = stats.sent_bytes.saturating_sub(u64::from(pkt.size));
                stats.sent_plpmtud_probes = stats.sent_plpmtud_probes.saturating_sub(1);
                if pkt.ack_eliciting && pkt.size != 0 {
                    path_state
                        .data
                        .congestion
                        .on_packet_discarded(pn, pkt.size);
                }
                retracted_probe_paths.push(path_id);
                debug!(
                    %path_id,
                    pn,
                    failed_len,
                    "retracted EMSGSIZE pure MTU probe before loss detection"
                );
            }
            let floor = (allow_sub_base && path_id != PathId::ZERO).then_some(SUB_BASE_PLPMTU_FLOOR);
            if let Some(new_mtu) = path_state.data.mtud.on_msg_too_big(now, failed_len, floor) {
                path_state.data.congestion.on_mtu_update(new_mtu);
                if !path_state.data.validated {
                    path_state.data.pending_challenge = true;
                }
                updated_any = true;
                lowered_cap = Some(lowered_cap.map_or(new_mtu, |c| c.min(new_mtu)));
                debug!(
                    %path_id,
                    ?network_path,
                    failed_len,
                    new_mtu,
                    validated = path_state.data.validated,
                    "EMSGSIZE reduced path PLPMTU"
                );
            }
        }
        for path_id in retracted_probe_paths {
            self.set_loss_detection_timer(now, path_id);
        }
        if let Some(cap) = lowered_cap {
            self.record_low_mtu_cap(network_path, cap, now);
        }
        if updated_any {
            self.reconcile_datagram_budget();
        }
    }

    /// Mirrors a peer's implicit `< 1200B` sub-base PLPMTU signal (padded `PATH_CHALLENGE` or
    /// `PATH_RESPONSE` in `[SUB_BASE_PLPMTU_FLOOR, MIN_INITIAL_SIZE)`) only on paths eligible for
    /// sub-base PLPMTU adaptation (`EgressMtuHint` != `NotApplicable`).
    pub(super) fn mirror_peer_sub_base_plpmtu(
        &mut self,
        now: Instant,
        path_id: PathId,
        network_path: FourTuple,
        packet_wire_len: u16,
        record_only: bool,
    ) {
        if !self.config.allow_sub_base_plpmtu
            || !self.state.is_established()
            || !self.is_sub_base_plpmtu_eligible(network_path)
            || !(SUB_BASE_PLPMTU_FLOOR..MIN_INITIAL_SIZE).contains(&packet_wire_len)
        {
            return;
        }
        self.record_low_mtu_cap(network_path, packet_wire_len, now);
        if record_only || path_id == PathId::ZERO {
            return;
        }
        let mut mirrored = false;
        if let Some(path) = self.path_mut(path_id)
            && network_path.remote == path.network_path.remote
        {
            if path.mtud.on_low_mtu_fallback(
                now,
                packet_wire_len,
                SUB_BASE_PLPMTU_FLOOR,
                None,
            ) {
                let new_mtu = path.mtud.current_mtu();
                path.mtud.confirm_sub_base_cap(new_mtu);
                path.congestion.on_mtu_update(new_mtu);
                mirrored = true;
                debug!(
                    %path_id,
                    ?network_path,
                    packet_wire_len,
                    new_mtu,
                    "mirrored peer sub-base PLPMTU"
                );
            } else if path.mtud.current_mtu() < MIN_INITIAL_SIZE {
                let cur = path.mtud.current_mtu();
                path.mtud.confirm_sub_base_cap(cur);
            }
        }
        if mirrored {
            self.reconcile_datagram_budget();
        }
    }

    pub(super) fn can_answer_without_probe_budget(&self, binding: FourTuple) -> bool {
        self.miocube.nat_traversal_probe_gate.is_none()
            || self
                .miocube
                .retained_nat_mappings
                .contains_key(&Self::canonical_nat_mapping(binding))
            || self.find_validated_path_on_network_path(binding).is_some()
    }
    #[cfg(test)]
    pub(crate) fn path_congestion_tracked_packets_len(&self, path_id: PathId) -> Option<usize> {
        self.paths
            .get(&path_id)
            .map(|path| path.data.congestion.tracked_packets_len())
    }
    #[cfg(test)]
    pub(crate) fn path_congestion_inflight_bytes(&self, path_id: PathId) -> Option<u64> {
        self.paths
            .get(&path_id)
            .map(|path| path.data.congestion.tracked_inflight_bytes())
    }
    /// Queue one authenticated on-path confirmation on an established binding.
    #[doc(hidden)]
    pub fn start_path_confirmation(
        &mut self,
        path: PathId,
        binding: FourTuple,
        now: Instant,
        deadline: Instant,
    ) -> Result<(), ClosedPath> {
        if !self.state.is_established() || self.abandoned_paths.contains(&path) {
            return Err(ClosedPath { _private: () });
        }
        let Some(data) = self
            .path_mut(path)
            .filter(|data| data.validated && data.network_path == binding)
        else {
            return Err(ClosedPath { _private: () });
        };
        if !data
            .return_confirmation
            .is_some_and(|confirmation| confirmation.is_pending(now))
        {
            data.return_confirmation = Some(paths::ReturnConfirmation::Queued { deadline });
        }
        Ok(())
    }
    /// Time of the last matched on-path response on this live binding.
    #[doc(hidden)]
    pub fn path_confirmation(&self, path: PathId) -> Option<(FourTuple, Instant)> {
        if self.abandoned_paths.contains(&path) {
            return None;
        }
        let data = self.path(path)?;
        if let Some(paths::ReturnConfirmation::Confirmed { received_at }) = data.return_confirmation
        {
            Some((data.network_path, received_at))
        } else {
            None
        }
    }
    /// Latest authenticated return on the current binding, from a PATH_RESPONSE
    /// or from an ACK sent and received on this path.
    #[doc(hidden)]
    pub fn path_return_evidence(&self, path: PathId) -> Option<(FourTuple, Instant)> {
        if self.abandoned_paths.contains(&path) {
            return None;
        }
        let data = self.path(path)?;
        let ack = data.same_path_acked.map(|(_, received_at)| received_at);
        let received_at = self.path_confirmation(path).map(|(_, at)| at).max(ack)?;
        Some((data.network_path, received_at))
    }
    /// Return outstanding stream frames to the scheduler after moving application traffic
    /// off a suspect path. Packets still count as in flight until ACK or loss. Move the
    /// stream metadata so a late ACK cannot account for the same bytes a second time.
    pub fn requeue_unacknowledged_stream_frames(&mut self, path: PathId) {
        self.streams.release_business_path(path);
        if let Some(space) = self.spaces[SpaceId::Data].path_space_mut(path) {
            for packet in space.sent_packets.values_mut() {
                for frame in mem::take(&mut packet.stream_frames) {
                    self.streams.retransmit(frame);
                }
            }
        }
    }
    /// Compose a dynamic ordinary-frame gate without prohibiting path probes.
    /// Callbacks must not acquire this connection's runtime lock.
    pub fn restrict_application_data_paths(
        &mut self,
        permit: impl Fn(FourTuple) -> bool + Send + Sync + 'static,
    ) {
        let next = Arc::new(permit);
        self.miocube.application_data_permit =
            Some(match self.miocube.application_data_permit.take() {
                Some(previous) => Arc::new(move |path| previous(path) && next(path)),
                None => next,
            });
    }
    pub(super) fn application_data_allowed(&self, path: FourTuple) -> bool {
        self.miocube
            .application_data_permit
            .as_ref()
            .is_none_or(|permit| permit(path))
            && self
                .miocube
                .application_path_ack_required
                .as_ref()
                .is_none_or(|requires_ack| {
                    !requires_ack(path)
                        || self.paths.iter().any(|(id, candidate)| {
                            !self.abandoned_paths.contains(id)
                                && candidate.data.network_path == path
                                && candidate.data.acknowledgment.is_some()
                        })
                })
    }
    /// Require an authenticated data-space ACK on each selected physical
    /// binding before it may carry ordinary frames. A binding change resets
    /// this evidence. The predicate must not re-enter the connection.
    pub fn require_application_path_ack(
        &mut self,
        requires_ack: impl Fn(FourTuple) -> bool + Send + Sync + 'static,
    ) {
        self.miocube.application_path_ack_required = Some(Arc::new(requires_ack));
    }
    /// Recheck application permission immediately before sending a transmit from this connection.
    ///
    /// Drivers must retain the [`crate::SocketTransmit`] while waiting for I/O capacity and
    /// call this again before each send attempt: a dynamic predicate can change after encoding.
    /// Validation-only packets remain permitted on live connection-scoped carriers,
    /// including when coalesced into a GSO batch. Retired scoped bindings cannot send
    /// queued packets. A batch containing ordinary frames requires application permission.
    /// The callback must not acquire this connection's runtime lock.
    pub fn application_data_transmit_permitted(&self, transmit: &crate::SocketTransmit) -> bool {
        let network_path = transmit.network_path();
        // A connection-scoped carrier must not be recreated by a validation
        // packet encoded before its candidate was retired. New paths on this
        // or another connection still own their own live binding.
        if self
            .miocube
            .application_path_ack_required
            .as_ref()
            .is_some_and(|required| required(network_path))
            && !self.paths.iter().any(|(id, path)| {
                !self.abandoned_paths.contains(id) && path.data.network_path == network_path
            })
        {
            return false;
        }
        !transmit.requires_application_permission || self.application_data_allowed(network_path)
    }
    /// Queue a data-space PING and capture the first not-yet-sent packet number.
    /// Callers must keep this watermark bound to this exact connection and path.
    /// Validated, open data paths return their own PATH_ACKs on the receiving
    /// path by default (ADR 0026); frame permissions do not change.
    pub fn start_path_probe(&mut self, path: PathId) -> Result<u64, ClosedPath> {
        self.queue_path_probe(path)
    }
    pub(super) fn queue_path_probe(&mut self, path: PathId) -> Result<u64, ClosedPath> {
        if !self.state.is_established()
            || !self.paths.contains_key(&path)
            || self.abandoned_paths.contains(&path)
        {
            return Err(ClosedPath { _private: () });
        }
        let space = self.spaces[SpaceId::Data]
            .number_spaces
            .get_mut(&path)
            .ok_or(ClosedPath { _private: () })?;
        let watermark = space.next_packet_number;
        space.pending_ping = true;
        Ok(watermark)
    }
    /// Start a probe bound to this path's current physical binding generation.
    pub fn start_bound_path_probe(&mut self, path: PathId) -> Result<(u64, u64), ClosedPath> {
        let watermark = self.start_path_probe(path)?;
        Ok((watermark, self.path_data(path).generation()))
    }
    /// Start a fresh packet watermark on this physical path. When `return_path` is
    /// true, `fresh_path_probe_acknowledged` additionally requires that an ACK arrived
    /// over that exact physical binding.
    pub fn start_fresh_path_probe(
        &mut self,
        path: PathId,
        return_path: bool,
    ) -> Result<FreshPathProbe, ClosedPath> {
        let watermark = self.queue_path_probe(path)?;
        let data = self.path_data(path);
        Ok(FreshPathProbe {
            path,
            watermark,
            generation: data.generation(),
            epoch: data.local_binding_epoch,
            require_same_path_ack: return_path,
        })
    }
    /// Start a fresh packet watermark on this physical path that accepts either a
    /// same-path ACK or a cross-path fallback ACK to confirm delivery.
    pub fn start_scoped_path_probe(&mut self, path: PathId) -> Result<FreshPathProbe, ClosedPath> {
        self.start_fresh_path_probe(path, false)
    }
    /// Check the probe on its original connection. When the probe requires a return
    /// path, the ACK must also have arrived over that same physical binding.
    pub fn fresh_path_probe_acknowledged(
        &self,
        probe: &FreshPathProbe,
    ) -> Result<bool, ClosedPath> {
        let acked =
            self.bound_path_probe_acknowledged(probe.path, probe.watermark, probe.generation)?;
        let data = self.path_data(probe.path);
        if data.local_binding_epoch != probe.epoch {
            return Err(ClosedPath { _private: () });
        }
        Ok(acked
            && (!probe.require_same_path_ack
                || data
                    .same_path_acked
                    .is_some_and(|(pn, _)| pn >= probe.watermark)))
    }
    /// Check a probe without letting a migrated `PathId` reuse the old proof.
    pub fn bound_path_probe_acknowledged(
        &self,
        path: PathId,
        watermark: u64,
        generation: u64,
    ) -> Result<bool, ClosedPath> {
        let data = self.paths.get(&path).ok_or(ClosedPath { _private: () })?;
        if data.data.generation() != generation {
            return Err(ClosedPath { _private: () });
        }
        self.path_probe_acknowledged(path, watermark)
    }
    /// Whether this path has acknowledged a packet sent after the probe began.
    /// Existing authenticated ACK processing validates packet numbers per path.
    pub fn path_probe_acknowledged(
        &self,
        path: PathId,
        watermark: u64,
    ) -> Result<bool, ClosedPath> {
        if !self.state.is_established()
            || !self.paths.contains_key(&path)
            || self.abandoned_paths.contains(&path)
        {
            return Err(ClosedPath { _private: () });
        }
        let space = self.spaces[SpaceId::Data]
            .number_spaces
            .get(&path)
            .ok_or(ClosedPath { _private: () })?;
        Ok(space
            .largest_acked_packet_pn
            .is_some_and(|pn| pn >= watermark))
    }
    /// Reserve one additional bidirectional stream for shared-session control.
    /// Nonzero configured and subsequent bidi limits count application streams;
    /// zero still disables new incoming streams. Control credit is returned
    /// without the ordinary MAX_STREAMS batching delay.
    #[doc(hidden)]
    pub fn enable_bi_control_reserve(&mut self) {
        self.streams.enable_bi_control_reserve();
        self.streams
            .queue_max_stream_id(&mut self.spaces[SpaceId::Data].pending);
    }
    /// Configured capacity of the transport's outgoing byte buffer.
    pub fn send_window(&self) -> u64 {
        self.streams.send_window()
    }
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_path_acks(
        &mut self,
        id: PathId,
        suppressed: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.miocube.suppressed_path_acks = Some((TestAckTarget::Id(id), suppressed));
    }
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_suppress_remote_acks(
        &mut self,
        remote: SocketAddr,
        suppressed: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.miocube.suppressed_path_acks = Some((TestAckTarget::Remote(remote), suppressed));
    }
    pub(super) fn loss_delay(&self, space: SpaceId, path: PathId) -> Duration {
        let path_data = self.path_data(path);
        let time_threshold = self.spaces[space]
            .path_space(path)
            .map_or(self.config.time_threshold, |s| s.time_threshold);
        path_data
            .rtt
            .conservative()
            .mul_f32(time_threshold)
            .max(TIMER_GRANULARITY)
    }
    /// Observe new, ordered reads of one currently drained stream on an exact physical path.
    pub fn observe_stream_receive_path(&mut self, stream: StreamId, path: PathId) -> bool {
        if self.miocube.stream_receive_observation.is_some() {
            return false;
        }
        let Ok(binding) = self.network_path(path) else {
            return false;
        };
        let Some(start) = self.recv_stream(stream).drained_ordered_offset() else {
            return false;
        };
        self.miocube.stream_receive_observation = Some(Box::new(StreamReceiveObservation {
            stream,
            path,
            binding,
            start,
            consumed: start,
            other_path_at: u64::MAX,
        }));
        true
    }
    /// Record the application reads that occur while a receive-path observation is armed.
    pub fn observe_stream_read(&mut self, stream: StreamId, bytes: u64, ordered: bool) {
        if let Some(observation) = &mut self.miocube.stream_receive_observation
            && observation.stream == stream
        {
            if ordered {
                observation.consumed += bytes;
            } else {
                observation.other_path_at = observation.start;
            }
        }
    }
    /// Finish the scoped observation and confirm that new bytes were consumed only on its path.
    pub fn finish_stream_receive_observation(&mut self) -> bool {
        self.miocube
            .stream_receive_observation
            .take()
            .is_some_and(|observation| {
                observation.consumed > observation.start
                    && observation.consumed <= observation.other_path_at
                    && self
                        .network_path(observation.path)
                        .is_ok_and(|path| path == observation.binding)
            })
    }
    /// Queue a raw close frame to exercise duplicate and invalid peer input.
    #[cfg(test)]
    pub(crate) fn queue_path_abandon(&mut self, path_id: PathId) {
        self.spaces[SpaceId::Data]
            .pending
            .path_abandon
            .insert(path_id, TransportErrorCode::NO_ERROR);
    }
    #[cfg(test)]
    pub(crate) fn data_packet_threshold(&self, path: PathId) -> u32 {
        self.spaces[SpaceId::Data]
            .path_space(path)
            .expect("missing data path space")
            .packet_threshold
    }
    #[cfg(test)]
    pub(crate) fn data_lost_packets_len(&self, path: PathId) -> usize {
        self.spaces[SpaceId::Data]
            .path_space(path)
            .expect("missing data path space")
            .lost_packets
            .iter()
            .count()
    }
    #[cfg(test)]
    pub(crate) fn record_test_lost_for_spurious_cap(
        &mut self,
        path: PathId,
        lost_pn: u64,
        largest_acked: u64,
    ) -> bool {
        let pn_space = self.spaces[SpaceId::Data].for_path(path);
        pn_space.largest_acked_packet_pn = Some(largest_acked);
        let time_sent = pn_space.largest_acked_packet_send_time;
        pn_space
            .lost_packets
            .insert(lost_pn, LostPacket { time_sent });
        pn_space.loss_episode_min_pn = Some(lost_pn);
        let mut ranges = ArrayRangeSet::new();
        ranges.insert_one(lost_pn);
        let ack = frame::Ack {
            largest: lost_pn,
            delay: 0,
            ranges,
            ecn: None,
        };
        self.detect_spurious_loss(time_sent, &ack, SpaceId::Data, path)
    }
    #[cfg(test)]
    pub(crate) fn set_ack_frequency_test_delay(&mut self, delay: Duration) {
        Arc::make_mut(&mut self.config)
            .ack_frequency_config
            .as_mut()
            .unwrap()
            .max_ack_delay(Some(delay));
    }
    #[cfg(test)]
    pub(crate) fn set_path_pto_count_for_test(&mut self, path_id: PathId, pto_count: u32) {
        self.path_data_mut(path_id).pto_count = pto_count;
    }
    /// Constrain a single 1-RTT transmit to exactly the size of its pending ACK.
    #[cfg(test)]
    pub(crate) fn transmit_with_only_ack_space(
        &mut self,
        now: Instant,
        buf: &mut Vec<u8>,
    ) -> Transmit {
        let path = PathId::ZERO;
        assert!(!self.is_multipath_negotiated());
        let pns = self.spaces[SpaceId::Data].for_path(path);
        pns.pending_acks.set_immediate_ack_required();
        assert!(pns.pending_acks.can_send());
        let delay = pns.pending_acks.ack_delay(now).as_micros() as u64
            >> TransportParameters::default()
                .ack_delay_exponent
                .into_inner();
        use crate::coding::Encodable as _;
        let mut ack = Vec::new();
        frame::Ack::encoder(
            delay,
            pns.pending_acks.ranges(),
            self.receiving_ecn.then_some(&pns.ecn_counters),
        )
        .encode(&mut ack);
        let pn = pns.peek_tx_number();
        let packet_size = u16::try_from(self.predict_1rtt_overhead(pn, path) + ack.len()).unwrap();

        let mtud = mem::replace(
            &mut self.path_data_mut(path).mtud,
            mtud::MtuDiscovery::disabled(packet_size, packet_size),
        );
        let transmit = self.poll_transmit(now, NonZeroUsize::MIN, buf).unwrap();
        self.path_data_mut(path).mtud = mtud;
        assert_eq!(transmit.size, usize::from(packet_size));
        transmit
    }
    /// Negotiated capacity for local QNT candidate advertisements.
    pub fn local_nat_traversal_address_limit(&self) -> Result<usize, n0_nat_traversal::Error> {
        self.n0_nat_traversal.local_address_limit()
    }
    /// Require an explicit probe or new round for future peer announcements.
    pub fn defer_probes_for_new_nat_addresses(&mut self) {
        self.n0_nat_traversal.defer_probes_for_new_addresses();
    }
    /// Probe a known peer address without exchanging candidate advertisements.
    pub fn probe_known_nat_traversal_address(
        &mut self,
        address: SocketAddr,
    ) -> Result<(), n0_nat_traversal::Error> {
        if self.state.is_closed() {
            return Err(n0_nat_traversal::Error::Closed);
        }
        let ipv6 = self.is_ipv6();
        let result = self.n0_nat_traversal.probe_known_address(address, ipv6);
        if address.ip().to_canonical().is_ipv6()
            && std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some()
        {
            eprintln!(
                "PEER_IPV6 qnt-known-probe side={:?} target={address} supports_ipv6={ipv6} ipv4_paused={} result={result:?}",
                self.side.side(),
                self.miocube.ipv4_nat_traversal_probes_paused,
            );
        }
        result
    }
    /// Pause off-path IPv4 NAT traversal probe transmission, retaining queued probes.
    /// IPv6 probing and QUIC path validation continue.
    pub fn set_ipv4_nat_traversal_probes_paused(&mut self, paused: bool) {
        self.miocube.ipv4_nat_traversal_probes_paused = paused;
    }
    /// Pause ordinary probes only in the requested address family.
    pub fn set_nat_traversal_probes_paused(&mut self, ipv6: bool, paused: bool) {
        if !ipv6 {
            self.set_ipv4_nat_traversal_probes_paused(paused);
            return;
        }
        self.miocube.ipv6_nat_traversal_probes_paused = paused;
    }
    /// Whether the requested family is paused by its enhanced round.
    pub fn nat_traversal_probes_paused(&self, ipv6: bool) -> bool {
        if ipv6 {
            self.miocube.ipv6_nat_traversal_probes_paused
        } else {
            self.miocube.ipv4_nat_traversal_probes_paused
        }
    }
    /// Whether the family has queued or scheduled ordinary probe work.
    pub fn nat_traversal_probes_pending_for_family(&self, ipv6: bool) -> bool {
        self.n0_nat_traversal.has_family_probes(ipv6)
    }
    /// Whether off-path IPv4 NAT traversal probe transmission is paused.
    pub fn ipv4_nat_traversal_probes_paused(&self) -> bool {
        self.miocube.ipv4_nat_traversal_probes_paused
    }
    pub(super) fn canonical_nat_mapping(binding: FourTuple) -> FourTuple {
        let remote = match binding.remote() {
            SocketAddr::V6(addr) if addr.ip().to_ipv4_mapped().is_some() => {
                SocketAddr::new(std::net::IpAddr::V6(*addr.ip()).to_canonical(), addr.port())
            }
            remote => remote,
        };
        FourTuple::new(remote, binding.local_ip().map(|ip| ip.to_canonical()))
            .with_local_socket(binding.local_socket_id())
    }
    /// Keep QUIC validation responses on an independently retained bidirectional binding.
    pub fn retain_nat_mapping(&mut self, binding: FourTuple) {
        *self
            .miocube
            .retained_nat_mappings
            .entry(Self::canonical_nat_mapping(binding))
            .or_default() += 1;
    }
    /// Release one retention of this exact binding after validation or cancellation.
    pub fn release_nat_mapping(&mut self, binding: FourTuple) {
        let binding = Self::canonical_nat_mapping(binding);
        if let Some(count) = self.miocube.retained_nat_mappings.get_mut(&binding) {
            *count -= 1;
            if *count == 0 {
                self.miocube.retained_nat_mappings.remove(&binding);
            }
        }
    }
    /// Permit ordinary IPv4 mapping work on the member's current interface.
    pub fn set_nat_traversal_probe_gate(
        &mut self,
        gate: Option<Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>>,
    ) {
        self.miocube.nat_traversal_probe_gate = gate;
    }
    /// Whether this IPv4 short-probe round is still in progress.
    pub fn ipv4_nat_traversal_probes_pending(&self) -> bool {
        self.n0_nat_traversal.has_ipv4_probes()
    }
    /// Gate active off-path probing while retaining incoming responses and data.
    pub fn set_nat_traversal_probes_permitted(&mut self, permitted: bool) {
        self.miocube.nat_traversal_probes_permitted = permitted;
    }
    /// Retire active off-path probes after member work completes or is cancelled.
    /// Late probe responses cannot reopen work from the retired round.
    pub fn stop_nat_traversal_probes(&mut self) {
        self.n0_nat_traversal.stop_probes();
    }
    /// Whether this round still has off-path probes queued or scheduled.
    pub fn nat_traversal_probes_pending(&self) -> bool {
        self.n0_nat_traversal.has_probes()
    }
    /// Whether an authenticated off-path challenge is waiting for its
    /// responder's existing traversal budget. Stale packets cannot hold it.
    #[doc(hidden)]
    pub fn member_response_pending(
        &self,
        now: Instant,
        max_age: Duration,
        permits: impl Fn(SocketAddr) -> bool,
    ) -> bool {
        self.paths.iter().any(|(id, path)| {
            !self.abandoned_paths.contains(id)
                && self.spaces[SpaceKind::Data]
                    .path_space(*id)
                    .is_some_and(|space| {
                        space.pending_path_responses.has_fresh_off_path(
                            path.data.network_path,
                            now,
                            max_age,
                            |candidate| {
                                let remote = candidate.remote.ip().to_canonical();
                                !self.can_answer_without_probe_budget(candidate)
                                    && permits(SocketAddr::new(remote, candidate.remote.port()))
                            },
                        )
                    })
        })
    }
    /// Exchange traversal candidates while skipping ineligible or already
    /// verified remote probes on this connection.
    pub fn initiate_nat_traversal_round_filtered(
        &mut self,
        now: Instant,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        self.initiate_nat_traversal_round_scoped(now, None, should_probe)
    }
    /// Start a round for one address family, retaining the other family's probes.
    pub fn initiate_nat_traversal_round_for_family(
        &mut self,
        now: Instant,
        ipv6: bool,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        self.initiate_nat_traversal_round_scoped(now, Some(ipv6), should_probe)
    }
    pub(super) fn initiate_nat_traversal_round_scoped(
        &mut self,
        now: Instant,
        family: Option<bool>,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        if self.state.is_closed() {
            return Err(n0_nat_traversal::Error::Closed);
        }

        let ipv6 = self.is_ipv6();
        let client_state = self.n0_nat_traversal.client_side_mut()?;
        let (mut reach_out_frames, probed_addrs) = match family {
            Some(family) => client_state.initiate_round(ipv6, Some(family), should_probe)?,
            None => client_state.initiate_nat_traversal_round(ipv6, should_probe)?,
        };
        if let Some(delay) = self.n0_nat_traversal.retry_delay(self.config.initial_rtt) {
            self.timers.set(
                Timer::Conn(ConnTimer::NatTraversalProbeRetry),
                now + delay,
                self.qlog.with_time(now),
            );
        }

        self.spaces[SpaceId::Data]
            .pending
            .reach_out
            .append(&mut reach_out_frames);

        Ok(probed_addrs)
    }
}
