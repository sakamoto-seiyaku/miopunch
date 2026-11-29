//! Connection-scoped routing adapters. Ordinary peer hints, exact restricted
//! routes and member stream/health publication share only the resulting selection.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum ConnectionRouting {
    Ordinary,
    Control { member: bool },
    Member,
    Data { member: bool },
}

pub(super) struct RoutingDecision {
    pub(super) selected: Option<PathId>,
    current_id: Option<PathId>,
    current: Option<PathId>,
    mode: ConnectionRouting,
    standby_on_direct: bool,
    health_interval: Option<Duration>,
}

impl ConnectionRouting {
    pub(super) fn for_connection(state: &ConnectionState) -> Self {
        match state.purpose {
            ConnectionPurpose::Ordinary if state.member_paths.is_some() => Self::Member,
            ConnectionPurpose::Ordinary => Self::Ordinary,
            ConnectionPurpose::Control => Self::Control {
                member: state.member_paths.is_some(),
            },
            ConnectionPurpose::Data => Self::Data {
                member: state.member_paths.is_some(),
            },
        }
    }

    fn is_member(self) -> bool {
        match self {
            Self::Member => true,
            Self::Control { member } | Self::Data { member } => member,
            Self::Ordinary => false,
        }
    }

    pub(super) fn select(
        self,
        conn_state: &mut ConnectionState,
        conn: &noq::Connection,
        peer_selected: Option<&transports::PathBinding>,
        selector: Option<&Arc<dyn ConnectionPathSelector>>,
        now: Instant,
        health_interval: Option<Duration>,
        reevaluation_interval: Option<Duration>,
    ) -> Option<RoutingDecision> {
        if matches!(self, Self::Ordinary) && selector.is_none() && peer_selected.is_none() {
            return None;
        }
        let current_id = conn_state.path_state.selected_id();
        let health_interval = health_interval.or_else(|| {
            conn_state
                .member_paths
                .as_ref()
                .map(|_| reevaluation_interval.unwrap_or(MEMBER_REEVALUATION_INTERVAL))
        });
        if let Some(interval) = health_interval
            && conn_state.purpose != ConnectionPurpose::Control
        {
            conn_state.update_path_health(&conn, now, interval);
            conn_state.confirm_member_backups(&conn, current_id, now, interval);
        }
        let current = current_id.filter(|id| conn_state.path_is_qualified(*id, &conn));
        let context = PathSelectionContext::for_connection(
            current.and_then(|id| conn_state.paths.get(&id)),
            conn_state,
            health_interval.map(|interval| (now, interval)),
        );
        if let Some(member) = &conn_state.member_paths
            && let Some(health) = &member.policy.direct_health
        {
            let healthy = context.paths().any(|path| {
                    !path.is_suspect()
                        && (path.network_path().is_ip()
                            || matches!(path.network_path(), transports::FourTuple::Custom { remote, .. }
                                if member.policy.acked_custom_transports[0] == Some(remote.id())))
                        && path.stats().is_some_and(|stats| stats.acknowledgment.is_some())
                });
            health.send_if_modified(|previous| {
                let changed = *previous != healthy;
                *previous = healthy;
                changed
            });
        }
        let fused = self.is_member();
        let mut stream_paths = Vec::new();
        let selected_for_conn = if matches!(self, Self::Control { .. })
            && let Some(exact) = conn_state.retained_control_custom.as_ref()
        {
            // Confirmation must traverse the newly qualified exact route,
            // even when the signaling path has a lower measured latency.
            conn_state.paths.iter().find_map(|(id, path)| (matches!(&path.address, transports::FourTuple::Custom { remote, .. } if remote == exact) && conn_state.may_select(path)).then_some(*id))
        } else if let Some(selector) = selector {
            let decision = selector.select(&context);
            let selected = decision.for_connection(conn_state, &conn).or(current);
            stream_paths = decision.stream_paths;
            selected
        } else if matches!(self, Self::Ordinary)
            && let Some(selected) = peer_selected.and_then(|selected| {
                conn_state.paths.iter().find_map(|(id, path)| {
                    (selected == path && conn_state.path_is_qualified(*id, &conn)).then_some(*id)
                })
            })
        {
            // Apply the peer decision without invoking the legacy callback
            // again. A hint never transfers another connection's capability.
            Some(selected)
        } else {
            // Restricted paths, or a peer preference that this connection
            // cannot own, use the same built-in scorer on qualified paths.
            let decision =
                crate::socket::biased_rtt_path_selector::BiasedRttPathSelector::default()
                    .select(&context);
            let selected = decision.for_connection(conn_state, &conn).or(current);
            stream_paths = decision.stream_paths;
            selected
        };

        let selected_binding = selected_for_conn.and_then(|id| conn_state.paths.get(&id));
        let standby_on_direct = conn_state.member_paths.as_ref().is_some_and(|member| {
            !member.policy.business_active()
                && selected_binding.is_some_and(|binding| binding.is_ip())
                && selected_for_conn.is_some_and(|id| {
                    !conn_state.suspect_paths.contains_key(&id)
                        && conn.path_stats(id).is_some_and(|stats| {
                            member.has_current_ack(id, &stats) && context.has_fresh_ack(&stats)
                        })
                })
        });
        if fused {
            let mut seen_bindings = Vec::new();
            let mut business_paths = Vec::new();
            // Prefer the current binding's exact path ID if more than one
            // QUIC path names that same binding.
            if let Some(id) = selected_for_conn
                && stream_paths.contains(&(conn_state.connection_id, id))
            {
                seen_bindings.extend(conn_state.paths.get(&id));
                business_paths.push(id);
            }
            for (owner, id) in stream_paths {
                if owner == conn_state.connection_id
                    && conn_state.path_is_qualified(id, &conn)
                    && let Some(binding) = conn_state.paths.get(&id)
                    && !seen_bindings.contains(&binding)
                {
                    seen_bindings.push(binding);
                    business_paths.push(id);
                }
            }
            conn.set_business_paths(selected_for_conn, &business_paths);
        }

        if let Some(repair) = conn_state
            .member_paths
            .as_ref()
            .and_then(|member| member.policy.repair.as_ref())
        {
            let failed =
                selected_for_conn.is_none_or(|id| conn_state.suspect_paths.contains_key(&id));
            repair.send_if_modified(|current| {
                if *current == failed {
                    return false;
                }
                *current = failed;
                true
            });
        }

        Some(RoutingDecision {
            selected: selected_for_conn,
            current_id,
            current,
            mode: self,
            standby_on_direct,
            health_interval,
        })
    }
}

impl RoutingDecision {
    pub(super) fn is_selected(
        &self,
        state: &ConnectionState,
        id: PathId,
        binding: &transports::PathBinding,
    ) -> bool {
        if self.mode.is_member() {
            self.selected == Some(id)
        } else {
            self.selected.and_then(|id| state.paths.get(&id)) == Some(binding)
        }
    }

    pub(super) fn handoff(&self, state: &ConnectionState) -> Option<PathId> {
        state
            .pending_stream_handoff
            .or(self.current_id.filter(|id| {
                if self.mode.is_member() {
                    Some(*id) != self.selected
                        && (self.current.is_none() || state.suspect_paths.contains_key(id))
                } else {
                    state.suspect_paths.contains_key(id)
                        && self.current.is_some()
                        && state.paths.get(id) != self.selected.and_then(|id| state.paths.get(&id))
                }
            }))
    }

    pub(super) fn keep_path(
        &self,
        state: &ConnectionState,
        conn: &noq::Connection,
        id: PathId,
        binding: &transports::PathBinding,
        stats: &PathStats,
        now: Instant,
    ) -> bool {
        state.member_paths.as_ref().is_some_and(|member| {
            conn.business_on_path(id)
                || member
                    .new_path_probes
                    .get(&id)
                    .is_some_and(|(deadline, _)| now < *deadline)
                || (!self.standby_on_direct
                    && self.selected.and_then(|id| state.paths.get(&id)) != Some(binding)
                    && !state.suspect_paths.contains_key(&id)
                    && self
                        .health_interval
                        .is_some_and(|interval| has_fresh_ack(stats, now, interval)))
        })
    }

    pub(super) fn finish(
        self,
        state: &mut ConnectionState,
        conn: &noq::Connection,
        conn_id: ConnId,
        activated: bool,
        handoff: Option<PathId>,
        now: Instant,
    ) {
        let selected_for_conn = self.selected;
        if activated {
            state.pending_stream_handoff = None;
            if let Some(id) = handoff.filter(|id| Some(*id) != selected_for_conn)
                && let Some(path) = conn.path(id)
            {
                // PTO probes the old carrier. Once a replacement is Available,
                // let ordinary scheduling send the old path's outstanding data.
                path.requeue_unacknowledged_stream_frames();
                if let Some(suspect) = state.suspect_paths.get_mut(&id) {
                    suspect.retained_for_recovery = true;
                }
            }
            for (&id, suspect) in &mut state.suspect_paths {
                if Some(id) != selected_for_conn
                    && conn.business_on_path(id)
                    && let Some(path) = conn.path(id)
                {
                    // A split stream can lose its backup without a
                    // connection-level selection change.
                    path.requeue_unacknowledged_stream_frames();
                    suspect.retained_for_recovery = true;
                }
            }
        } else if self.mode.is_member() {
            // Selection can become empty while the replacement is being
            // qualified. Preserve the old carrier across that gap.
            state.pending_stream_handoff = handoff;
        }

        if let Some(member) = &mut state.member_paths {
            member.new_path_probes.retain(|id, (deadline, probe)| {
                now < *deadline
                    && !(activated && selected_for_conn == Some(*id))
                    && probe.is_acknowledged().is_ok()
            });
        }

        // Record the new selected path in the path watcher.
        if self.mode.is_member() || selected_for_conn.is_some() {
            if self.mode.is_member()
                && self.current_id != selected_for_conn
                && std::env::var_os("MIOPUNCH_TRACE_PEER_IPV6").is_some()
            {
                eprintln!(
                    "PEER_IPV6 member-selected stable_id={} before={:?} after={selected_for_conn:?} binding={:?}",
                    conn_id.0,
                    self.current_id,
                    self.selected.and_then(|id| state.paths.get(&id)),
                );
            }
            state.path_state.record_selected(selected_for_conn);
        }
    }
}
