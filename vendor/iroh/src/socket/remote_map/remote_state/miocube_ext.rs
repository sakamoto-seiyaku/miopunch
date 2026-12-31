//! MioCube-specific remote-state messages and admission handlers.

use super::*;
use netwatch::interfaces::is_excluded_virtual_ip;
#[cfg(not(wasm_browser))]
use netwatch::interfaces::virtual_network_exclusion_epoch;

pub(super) fn sampling_window(interval: Duration, business: bool) -> Duration {
    // Keep the active deadline. Standby may skip one tick only while
    // authenticated return evidence is still inside the selector's horizon.
    if business {
        interval
    } else {
        (interval + interval / 2).min(crate::socket::HEARTBEAT_INTERVAL)
    }
}

#[test]
fn standby_sampling_stays_inside_health_and_keepalive_deadlines() {
    let tick = Duration::from_secs(1);
    assert_eq!(sampling_window(tick, true), tick);
    assert_eq!(sampling_window(tick, false), Duration::from_millis(1500));
    assert_eq!(
        sampling_window(5 * tick, false),
        crate::socket::HEARTBEAT_INTERVAL
    );
    // An idle path whose previous ping skipped one tick at `sampling_window - eps`
    // and is re-evaluated one `interval` later must still stay inside `fresh_ack_window`.
    for interval in [tick, 5 * tick] {
        let worst_idle_age = sampling_window(interval, false) + interval;
        assert!(
            fresh_ack_window(interval, Duration::from_millis(100)) > worst_idle_age,
            "fresh_ack_window must strictly cover standby sampling phase for {interval:?}"
        );
    }
}

fn excluded_remote_path(path: &transports::PathBinding) -> bool {
    matches!(&path.address, transports::FourTuple::Ip { remote, local }
        if is_excluded_virtual_ip(remote.ip()) || local.is_some_and(is_excluded_virtual_ip))
}

fn physical_candidates(mut candidates: BTreeSet<SocketAddr>) -> BTreeSet<SocketAddr> {
    candidates.retain(|addr| !is_excluded_virtual_ip(addr.ip()));
    candidates
}

#[derive(derive_more::Debug)]
pub(crate) enum MioCubeMessage {
    /// Enable candidate exchange after a full admission decision.
    AuthorizeCandidates {
        conn_id: usize,
        allowed_data_custom_ids: Vec<u64>,
        member: Option<MemberPathPolicy>,
        relay_resource_policy: crate::endpoint::RelayResourcePolicy,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Start the same member UDP owner before business handoff.
    #[cfg(not(wasm_browser))]
    PrepareMemberUdp {
        conn_id: usize,
        policy: MemberPathPolicy,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// A permitted UDP, relay or custom data carrier on an admitted connection.
    OpenAdmittedDataPath {
        conn_id: usize,
        remote: TransportAddr,
        own_candidate: bool,
        tx: oneshot::Sender<Result<Option<crate::endpoint::DataCandidatePath>, &'static str>>,
    },
    /// Retain an already established, freshly qualified connection-owned carrier.
    RetainAdmittedDataPath {
        conn_id: usize,
        remote: iroh_base::CustomAddr,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Seal a fresh, owned data path while withholding the normal handle.
    RetainControlDataPath {
        conn_id: usize,
        remote: iroh_base::CustomAddr,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Read the current exact connection-owned seal without changing admission.
    HasRetainedControlDataPath {
        conn_id: usize,
        remote: iroh_base::CustomAddr,
        tx: oneshot::Sender<bool>,
    },
    #[cfg(feature = "miocube-test-hooks")]
    TestRetirementFilterWork {
        conn_id: usize,
        tx: oneshot::Sender<Result<[u64; 3], &'static str>>,
    },
    #[cfg(feature = "miocube-test-hooks")]
    TestLimitTransportPaths {
        conn_id: usize,
        allowed: Vec<TransportAddr>,
        released: Option<Arc<std::sync::atomic::AtomicBool>>,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Opens a known UDP path on an already authenticated connection.
    OpenDataPath {
        conn_id: usize,
        remote: SocketAddr,
        #[cfg(not(wasm_browser))]
        local: Option<transports::LocalSocketBinding>,
        keep_spare: bool,
        tx: oneshot::Sender<Result<Option<crate::endpoint::UdpCandidatePath>, &'static str>>,
    },
    #[cfg(not(wasm_browser))]
    RetainUdpSocket {
        conn_id: usize,
        socket: Arc<transports::PoolSocket>,
        live: Arc<std::sync::Mutex<bool>>,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Permit a same-socket UDP NAT probe while this connection is restricted.
    AuthorizeUdpProbe {
        conn_id: usize,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    #[cfg(feature = "miocube-test-hooks")]
    TestForcePathIdRetry {
        conn_id: usize,
        pressure: Option<(
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicUsize>,
        )>,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Attempts to open an additional control route on a restricted connection.
    OpenControlPath {
        conn_id: usize,
        remote: TransportAddr,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    RetireControlPath {
        conn_id: usize,
        remote: iroh_base::CustomAddr,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    #[cfg(feature = "miocube-test-hooks")]
    TestReopenControlPath {
        conn_id: usize,
        remote: iroh_base::CustomAddr,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
    /// Removes control-only paths after a data path has been established.
    CommitDataPath {
        conn_id: usize,
        tx: oneshot::Sender<Result<(), &'static str>>,
    },
}

impl RemoteStateActor {
    pub(super) fn handle_miocube_message(&mut self, message: MioCubeMessage) {
        match message {
            MioCubeMessage::AuthorizeCandidates {
                conn_id,
                allowed_data_custom_ids,
                member,
                relay_resource_policy,
                tx,
            } => {
                let result = self.authorize_candidates(
                    ConnId(conn_id),
                    allowed_data_custom_ids,
                    member,
                    relay_resource_policy,
                );
                let _ = tx.send(result);
            }
            #[cfg(not(wasm_browser))]
            MioCubeMessage::PrepareMemberUdp {
                conn_id,
                policy,
                tx,
            } => {
                let result = self.prepare_member_udp(ConnId(conn_id), policy);
                let _ = tx.send(result);
            }
            MioCubeMessage::OpenAdmittedDataPath {
                conn_id,
                remote,
                own_candidate,
                tx,
            } => {
                if own_candidate && tx.is_closed() {
                    return;
                }
                #[cfg(feature = "miocube-test-hooks")]
                if self.test_defer_path_identifiers(ConnId(conn_id)) {
                    let _ = tx.send(Err(PATH_IDENTIFIERS_UNAVAILABLE));
                    return;
                }
                let result = if let Some(state) = self.connections.get_mut(&ConnId(conn_id)) {
                    let fused_bootstrap = state.purpose == ConnectionPurpose::Control
                        && state.member_paths.as_ref().is_some_and(|paths| matches!(&remote, TransportAddr::Custom(address)
                            if paths.policy.requires_path_ack(&transports::Addr::Custom(address.clone()))
                                && paths.policy.permits(transports::Addr::Custom(address.clone()))));
                    if state.purpose != ConnectionPurpose::Ordinary && !fused_bootstrap {
                        Err(
                            "data carrier opening requires an admitted or pending member connection",
                        )
                    } else if let Some(conn) = state.handle.upgrade() {
                        #[cfg(not(wasm_browser))]
                        let ip_remote = match &remote {
                            TransportAddr::Ip(address) => Some(*address),
                            _ => None,
                        };
                        let address = match remote {
                            TransportAddr::Ip(address) => transports::Addr::Ip(address),
                            TransportAddr::Relay(url) => {
                                transports::Addr::Relay(url, self.state.endpoint_id)
                            }
                            TransportAddr::Custom(address) => transports::Addr::Custom(address),
                            _ => {
                                let _ = tx.send(Err("unsupported data carrier"));
                                return;
                            }
                        };
                        let path = transports::PathBinding::from_remote(address);
                        let res = self.state.open_path_inner(
                            ConnId(conn_id),
                            state,
                            &conn,
                            &path,
                            true,
                            own_candidate,
                        );
                        #[cfg(not(wasm_browser))]
                        if res.is_ok()
                            && let Some(ip_remote) = ip_remote
                            && conn.side().is_client()
                        {
                            let interfaces = self.state.interfaces_snapshot();
                            self.state.maybe_open_physical_bypass_path(
                                ConnId(conn_id),
                                state,
                                &conn,
                                ip_remote,
                                interfaces.as_ref(),
                            );
                        }
                        res
                    } else {
                        Err("connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                let _ = tx.send(result);
            }
            MioCubeMessage::RetainAdmittedDataPath {
                conn_id,
                remote,
                tx,
            } => {
                let result = if let Some(state) = self.connections.get(&ConnId(conn_id)) {
                    let address = transports::PathBinding::from_remote(transports::Addr::Custom(
                        remote.clone(),
                    ));
                    if state.purpose != ConnectionPurpose::Ordinary || !state.may_select(&address) {
                        Err("data retention requires current connection-owned qualification")
                    } else if let Some(conn) = state
                        .handle
                        .upgrade()
                        .filter(|conn| conn.close_reason().is_none())
                    {
                        state.paths.iter()
                            .filter(|(_, path)| matches!(
                                &path.address,
                                transports::FourTuple::Custom { remote: actual, .. } if actual == &remote
                            ))
                            .filter_map(|(id, _)| conn.path(*id))
                            .find(|path| path.ping().is_ok() && path.status().is_ok())
                            .map(|_| ())
                            .ok_or("qualified data path not established on original connection")
                    } else {
                        Err("original connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                if result.is_ok() {
                    self.select_path();
                }
                let _ = tx.send(result);
            }
            MioCubeMessage::RetainControlDataPath {
                conn_id,
                remote,
                tx,
            } => {
                let result = if let Some(state) = self.connections.get_mut(&ConnId(conn_id)) {
                    if state.purpose != ConnectionPurpose::Control
                        || state.retained_control_custom.is_some()
                    {
                        Err("data route retention requires an unsealed restricted connection")
                    } else if state.retired_custom.contains(&remote)
                        || !state
                            .mapped_addrs
                            .qualifies_connection_owned_custom(&remote, conn_id)
                    {
                        Err("control retention requires current connection-owned qualification")
                    } else if let Some(conn) = state
                        .handle
                        .upgrade()
                        .filter(|conn| conn.close_reason().is_none())
                    {
                        if state.paths.iter().any(|(id, path)| matches!(&path.address, transports::FourTuple::Custom { remote: actual, .. } if actual == &remote) && conn.path(*id).is_some()) {
                            state.retained_control_custom = Some(remote);
                            Ok(())
                        } else { Err("qualified control data route not established on original connection") }
                    } else {
                        Err("original connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                if result.is_ok() {
                    self.select_path();
                }
                let _ = tx.send(result);
            }
            MioCubeMessage::HasRetainedControlDataPath {
                conn_id,
                remote,
                tx,
            } => {
                let current = self
                    .connections
                    .get(&ConnId(conn_id))
                    .is_some_and(|state| state.retained_control_data_is_current(&remote));
                let _ = tx.send(current);
            }
            #[cfg(feature = "miocube-test-hooks")]
            MioCubeMessage::TestRetirementFilterWork { conn_id, tx } => {
                let result = self
                    .connections
                    .get(&ConnId(conn_id))
                    .map(|state| {
                        use std::sync::atomic::Ordering;
                        let checks = state
                            .retirement_work
                            .retirement_checks
                            .load(Ordering::SeqCst);
                        let packets = state.retirement_work.packet_checks.load(Ordering::SeqCst);
                        [packets, checks, state.retired_custom.len() as u64]
                    })
                    .ok_or("connection not registered");
                let _ = tx.send(result);
            }
            #[cfg(feature = "miocube-test-hooks")]
            MioCubeMessage::TestLimitTransportPaths {
                conn_id,
                allowed,
                released,
                tx,
            } => {
                let result = if allowed.len() > 8 {
                    Err("fixture path mask exceeds bound")
                } else if let Some(conn) = self
                    .connections
                    .get(&ConnId(conn_id))
                    .and_then(|state| state.handle.upgrade())
                {
                    let mapped = self.state.mapped_addrs.clone();
                    conn.restrict_paths(move |address| {
                        mapped.to_transport_addr(address).is_some_and(|path| {
                            let path: TransportAddr = path.into();
                            let wildcard_custom = matches!(
                                &path,
                                TransportAddr::Custom(actual)
                                    if allowed.iter().any(|entry| matches!(
                                        entry,
                                        TransportAddr::Custom(pattern)
                                            if pattern.id() == actual.id() && pattern.data().is_empty()
                                    ))
                            );
                            allowed.contains(&path)
                                || wildcard_custom
                                || released.as_ref().is_some_and(|flag| {
                                    flag.load(std::sync::atomic::Ordering::Acquire)
                                })
                        })
                    });
                    Ok(())
                } else {
                    Err("original connection closed")
                };
                let _ = tx.send(result);
            }
            MioCubeMessage::OpenDataPath {
                conn_id,
                remote,
                #[cfg(not(wasm_browser))]
                local,
                keep_spare,
                tx,
            } => {
                if tx.is_closed() {
                    return;
                }
                #[cfg(feature = "miocube-test-hooks")]
                let defer_identifiers = self.test_defer_path_identifiers(ConnId(conn_id));
                #[cfg(not(wasm_browser))]
                trace!(conn_id, ?local, %remote, "opening requested data path");
                let result = if let Some(state) = self.connections.get_mut(&ConnId(conn_id)) {
                    if let Some(conn) = state.handle.upgrade() {
                        if conn.side().is_client() {
                            #[cfg(feature = "miocube-test-hooks")]
                            if defer_identifiers {
                                let _ = tx.send(Err(PATH_IDENTIFIERS_UNAVAILABLE));
                                return;
                            }
                            #[cfg(not(wasm_browser))]
                            if let Some(binding) = local.filter(|binding| !binding.id.is_primary())
                                && !state.udp_sockets.iter().any(|socket| {
                                    socket.id == binding.id
                                        && socket.is_live()
                                        && socket.binding() == binding
                                })
                            {
                                let _ = tx.send(Err(
                                    "UDP binding does not belong to original connection",
                                ));
                                return;
                            }
                            let path = transports::PathBinding::new(
                                transports::FourTuple::Ip {
                                    remote,
                                    #[cfg(not(wasm_browser))]
                                    local: local.map(|binding| binding.local_addr.ip()),
                                    #[cfg(wasm_browser)]
                                    local: None,
                                },
                                {
                                    #[cfg(not(wasm_browser))]
                                    {
                                        local.and_then(|binding| binding.id.to_noq())
                                    }
                                    #[cfg(wasm_browser)]
                                    {
                                        None
                                    }
                                },
                            );
                            let res = self.state.open_path_inner(
                                ConnId(conn_id),
                                state,
                                &conn,
                                &path,
                                true,
                                keep_spare,
                            );
                            #[cfg(not(wasm_browser))]
                            if res.is_ok() && local.is_none() {
                                let interfaces = self.state.interfaces_snapshot();
                                self.state.maybe_open_physical_bypass_path(
                                    ConnId(conn_id),
                                    state,
                                    &conn,
                                    remote,
                                    interfaces.as_ref(),
                                );
                            }
                            res
                        } else {
                            Err("only the dialing side can open a data path")
                        }
                    } else {
                        Err("connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                trace!(conn_id, result = ?result.as_ref().map(|path| path.as_ref().map(|path| path.id())), "data path open result");
                let _ = tx.send(result);
            }
            #[cfg(not(wasm_browser))]
            MioCubeMessage::RetainUdpSocket {
                conn_id,
                socket,
                live,
                tx,
            } => {
                let valid_round = live.lock().expect("traversal lease");
                let result = match self.connections.get_mut(&ConnId(conn_id)) {
                    Some(state)
                        if *valid_round
                            && state.permits_udp_traversal()
                            && socket.connection_id == conn_id
                            && socket.remote == self.state.endpoint_id
                            && socket.is_live() =>
                    {
                        state.udp_sockets.retain(|socket| socket.is_live());
                        state.udp_sockets.push(ConnectionSocket {
                            socket,
                            physical_bypass: false,
                        });
                        Ok(())
                    }
                    _ => Err("winner binding requires its live authorized original connection"),
                };
                let _ = tx.send(result);
            }
            MioCubeMessage::AuthorizeUdpProbe { conn_id, tx } => {
                let result = match self.connections.get(&ConnId(conn_id)) {
                    Some(state) if state.permits_udp_traversal() => Ok(()),
                    _ => {
                        Err("UDP probe requires a live restricted or qualified original connection")
                    }
                };
                let _ = tx.send(result);
            }
            #[cfg(feature = "miocube-test-hooks")]
            MioCubeMessage::TestForcePathIdRetry {
                conn_id,
                pressure,
                tx,
            } => {
                let result = match self.connections.get(&ConnId(conn_id)) {
                    Some(state) if state.permits_udp_traversal() => {
                        if state
                            .handle
                            .upgrade()
                            .is_some_and(|conn| conn.side().is_client())
                        {
                            self.force_path_id_retry = Some(PathIdRetry {
                                connection: ConnId(conn_id),
                                pressure,
                            });
                            Ok(())
                        } else {
                            Err("test retry requires a live dialing connection")
                        }
                    }
                    _ => Err("test retry requires a restricted or qualified original connection"),
                };
                let _ = tx.send(result);
            }
            MioCubeMessage::OpenControlPath {
                conn_id,
                remote,
                tx,
            } => {
                let result = if let Some(state) = self.connections.get(&ConnId(conn_id)) {
                    if state.purpose != ConnectionPurpose::Control {
                        Err("control path requires a restricted control connection")
                    } else if let Some(conn) = state.handle.upgrade() {
                        if conn.side().is_client() {
                            let remote = match remote {
                                TransportAddr::Custom(address) => transports::Addr::Custom(address),
                                TransportAddr::Relay(url) => {
                                    transports::Addr::Relay(url, self.state.endpoint_id)
                                }
                                _ => {
                                    let _ = tx.send(Err("unsupported control carrier"));
                                    return;
                                }
                            };
                            let path = transports::PathBinding::from_remote(remote);
                            self.state
                                .open_path_on_conn(ConnId(conn_id), state, &conn, &path, true)
                        } else {
                            Err("only the dialing side can open a control path")
                        }
                    } else {
                        Err("connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                let _ = tx.send(result);
            }
            #[cfg(feature = "miocube-test-hooks")]
            MioCubeMessage::TestReopenControlPath {
                conn_id,
                remote,
                tx,
            } => {
                let result = if let Some(state) = self.connections.get(&ConnId(conn_id)) {
                    if state.purpose != ConnectionPurpose::Control {
                        Err("test peer must still be in control phase")
                    } else if let Some(conn) = state.handle.upgrade() {
                        for (id, addr) in &state.paths {
                            if addr.is_custom() {
                                if let Some(path) = conn.path(*id) {
                                    let _ = path.close();
                                }
                            }
                        }
                        let tuple =
                            transports::PathBinding::from_remote(transports::Addr::Custom(remote));
                        let mapped = self.state.mapped_addrs.to_mapped_tuple(&tuple);
                        let attempt = conn.open_path_ensure(mapped, PathStatus::Available);
                        if attempt.path_id().is_some() {
                            Ok(())
                        } else {
                            Err("test path did not open")
                        }
                    } else {
                        Err("connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                let _ = tx.send(result);
            }
            MioCubeMessage::CommitDataPath { conn_id, tx } => {
                let result = self.commit_data_path(ConnId(conn_id));
                let _ = tx.send(result);
            }
            MioCubeMessage::RetireControlPath {
                conn_id,
                remote,
                tx,
            } => {
                let result = if let Some(state) = self.connections.get_mut(&ConnId(conn_id)) {
                    if state.purpose != ConnectionPurpose::Control {
                        Err("candidate retirement requires restricted original connection")
                    } else if let Some(conn) = state.handle.upgrade() {
                        state.retired_custom.insert(remote.clone());
                        // Take Noq's driver lock after publishing the shared
                        // restriction, before acknowledging candidate retirement.
                        for (id, tuple) in conn.network_paths() {
                            if matches!(self.state.mapped_addrs.to_transport_addr(tuple.remote()),Some(transports::Addr::Custom(custom)) if custom==remote)
                                && let Some(path) = conn.path(id)
                            {
                                let _ = path.close();
                            }
                        }
                        Ok(())
                    } else {
                        Err("connection closed")
                    }
                } else {
                    Err("connection not registered")
                };
                let _ = tx.send(result);
            }
        }
    }
}

impl RemoteStateActor {
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn test_defer_path_identifiers(&mut self, connection: ConnId) -> bool {
        let Some(retry) = self
            .force_path_id_retry
            .as_ref()
            .filter(|retry| retry.connection == connection)
        else {
            return false;
        };
        if let Some((held, attempts)) = &retry.pressure {
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            held.load(std::sync::atomic::Ordering::Acquire)
        } else {
            self.force_path_id_retry = None;
            true
        }
    }

    /// Atomically forbids custom packet I/O on this connection before any
    /// application handle is allowed to send business traffic. The noq gate
    /// also covers packets queued by QUIC and remote path-open races.
    pub(super) fn commit_data_path(&mut self, conn_id: ConnId) -> Result<(), &'static str> {
        let state = self
            .connections
            .get_mut(&conn_id)
            .ok_or("connection not registered")?;
        let conn = state.handle.upgrade().ok_or("connection closed")?;
        if conn.close_reason().is_some() {
            return Err("connection closed");
        }
        if state.purpose == ConnectionPurpose::Data {
            return Ok(());
        }
        if state.purpose != ConnectionPurpose::Control {
            return Err("only a restricted control connection can become data-only");
        }
        let Some((data_path_id, _)) = state
            .paths
            .iter()
            .find(|(id, addr)| addr.is_ip() && conn.path(**id).is_some())
        else {
            return Err("no established UDP data path");
        };
        let data_path_id = *data_path_id;
        let mapped = self.state.mapped_addrs.clone();
        conn.restrict_paths(move |addr| {
            matches!(
                mapped.to_transport_addr(addr),
                Some(transports::Addr::Ip(_))
            )
        });
        state.purpose = ConnectionPurpose::Data;
        if let Some(path) = conn.path(data_path_id) {
            let _ = path.set_status(PathStatus::Available);
        }
        for (id, addr) in &state.paths {
            if addr.is_custom() || addr.is_relay() {
                if let Some(path) = conn.path(*id) {
                    match path.close() {
                        Ok(()) | Err(noq_proto::ClosePathError::ClosedPath) => {
                            // The peer may have committed first and abandoned
                            // this exact control path. Local closure is then
                            // already complete; preserve the validated IP path.
                        }
                        Err(_) => {
                            conn.close(0u32.into(), b"control path close failed");
                            return Err("could not close control path; connection closed");
                        }
                    }
                }
            }
        }
        let local_candidates = physical_candidates(self.state.local_candidates());
        let interfaces = self.state.interfaces_snapshot();
        update_qnt_candidates(&conn, &local_candidates, interfaces.as_ref(), None);
        self.select_path();
        Ok(())
    }

    /// Use the member QNT owner during restricted admission, holding the
    /// original contact open for protected control while UDP is verified.
    #[cfg(not(wasm_browser))]
    pub(super) fn prepare_member_udp(
        &mut self,
        conn_id: ConnId,
        policy: MemberPathPolicy,
    ) -> Result<(), &'static str> {
        let state = self
            .connections
            .get_mut(&conn_id)
            .ok_or("connection not registered")?;
        let conn = state.handle.upgrade().ok_or("connection closed")?;
        let initial = conn
            .path(PathId::ZERO)
            .and_then(|path| path.network_path().ok())
            .ok_or("contact path lost")?;
        let bootstrap = initial.remote();
        let mapped = self.state.mapped_addrs.clone();
        let packet_policy = policy.clone();
        let restricted_contact = Arc::new(AtomicBool::new(true));
        let before_release = restricted_contact.clone();
        conn.restrict_paths(move |address| {
            !before_release.load(Ordering::Acquire)
                || address == bootstrap
                || mapped.to_transport_addr(address).is_some_and(|address| {
                    (matches!(address, transports::Addr::Ip(_))
                        || packet_policy.requires_path_ack(&address))
                        && packet_policy.permits(address)
                })
        });
        let mut paths = MemberPaths::new(policy);
        paths.gate_physical_probes(&conn, self.state.endpoint_id);
        if let Some(events) = paths.subscribe_building(conn_id) {
            conn.set_nat_traversal_probes_permitted(false);
            self.member_activity.push(events);
        }
        paths.restricted_contact = Some(restricted_contact);
        state.member_paths = Some(paths);
        self.update_member_udp(conn_id, false);
        Ok(())
    }

    /// Release ordinary carriers only after the full admission decision.
    pub(super) fn authorize_candidates(
        &mut self,
        conn_id: ConnId,
        allowed_data_custom_ids: Vec<u64>,
        member: Option<MemberPathPolicy>,
        relay_resource_policy: crate::endpoint::RelayResourcePolicy,
    ) -> Result<(), &'static str> {
        let state = self
            .connections
            .get_mut(&conn_id)
            .ok_or("connection not registered")?;
        if !matches!(
            state.purpose,
            ConnectionPurpose::Control | ConnectionPurpose::Data
        ) {
            return Err("connection is not restricted");
        }
        let conn = state.handle.upgrade().ok_or("connection closed")?;
        if conn.close_reason().is_some() {
            return Err("connection closed");
        }
        // The actor processes this after the hook future completes. Recheck
        // live transport qualification here, never trust its earlier snapshot.
        let exact = state.retained_control_custom.clone();
        if let Some(address) = exact.as_ref()
            && !state.retained_control_data_is_current(address)
        {
            return Err("retained data route lost current qualification before release");
        }
        state.relay_resource_policy = Some(relay_resource_policy.clone());
        let allowed: BTreeSet<_> = allowed_data_custom_ids.into_iter().collect();
        let mapped = self.state.mapped_addrs.clone();
        let packet_allowed = allowed.clone();
        let retired = state.retired_custom.clone();
        let packet_relay_policy = relay_resource_policy;
        conn.restrict_paths(move |addr| match mapped.to_transport_addr(addr) {
            Some(transports::Addr::Custom(custom)) => {
                packet_allowed.contains(&custom.id())
                    || (retired.allows_exact_grant()
                        && exact.as_ref() == Some(&custom)
                        && mapped.qualifies_connection_owned_custom(&custom, conn_id.0))
            }
            Some(transports::Addr::Relay(url, _)) => {
                packet_relay_policy.allows(&url, crate::endpoint::RelayResourceUse::DataRelay)
            }
            Some(_) => true,
            None => false,
        });
        let mut replaced_remotes = Vec::new();
        if let Some(policy) = member {
            // Sync tracked bindings with Noq's live 4-tuples (wildcard source-IP
            // resolution or NAT rebind on the same local socket) before policy checks.
            replaced_remotes = Self::refresh_live_path_bindings(
                &self.state.mapped_addrs,
                state,
                &conn,
                false,
                false,
            );
            // The admitted member planner decides which newly advertised
            // addresses to probe, even if a bootstrap round is still retrying.
            conn.defer_probes_for_new_nat_addresses();
            let packet_policy = policy.clone();
            let mapped = self.state.mapped_addrs.clone();
            conn.restrict_paths(move |addr| {
                mapped
                    .to_transport_addr(addr)
                    .is_some_and(|address| packet_policy.permits(address))
            });
            if policy.acked_custom_transports.any_some() || policy.ack_native_relay {
                let mapped = self.state.mapped_addrs.clone();
                let packet_policy = policy.clone();
                conn.require_application_path_ack(move |path| {
                    mapped
                        .to_transport_addr(path.remote())
                        .is_some_and(|address| packet_policy.requires_path_ack(&address))
                });
            }
            for activity in [
                policy.activity.clone(),
                policy.business_activity.clone(),
                policy.concurrent_business.clone(),
            ]
            .into_iter()
            .flatten()
            {
                let events = n0_future::stream::unfold(activity, move |mut activity| async move {
                    activity.changed().await.ok()?;
                    Some((conn_id, activity))
                });
                self.member_activity.push(Box::pin(events));
            }
            #[cfg(not(wasm_browser))]
            if let Some(work) = &policy.enhanced {
                let mut rx = work.unpaused.subscribe();
                let events = n0_future::stream::unfold(rx, move |mut rx| async move {
                    rx.changed().await.ok()?;
                    Some((conn_id, rx))
                });
                self.member_activity.push(Box::pin(events));
            }
            if let Some(paths) = &mut state.member_paths {
                paths.policy = policy;
                paths.refresh_idle(Instant::now());
                #[cfg(not(wasm_browser))]
                if let Some(contact) = paths.restricted_contact.take() {
                    contact.store(false, Ordering::Release);
                }
            } else {
                state.member_paths = Some(MemberPaths::new(policy));
            }
            #[cfg(not(wasm_browser))]
            if let Some(paths) = &state.member_paths {
                paths.gate_physical_probes(&conn, self.state.endpoint_id);
            }
            #[cfg(not(wasm_browser))]
            if let Some(events) = state
                .member_paths
                .as_mut()
                .and_then(|paths| paths.subscribe_building(conn_id))
            {
                conn.set_nat_traversal_probes_permitted(false);
                self.member_activity.push(events);
            }
        }
        state.allowed_data_custom_ids = allowed;
        state.custom_data_policy = true;
        for (id, path_addr) in &state.paths {
            if state.forbids(path_addr)
                && let Some(path) = conn.path(*id)
            {
                match path.close() {
                    Ok(()) | Err(noq_proto::ClosePathError::ClosedPath) => {}
                    Err(_) => {
                        conn.close(0u32.into(), b"signaling path close failed");
                        return Err("could not close signaling path");
                    }
                }
            } else if state.is_member_relay_custom_path(path_addr)
                && let Some(path) = conn.path(*id)
                && let Err(e) = path.set_max_idle_timeout(Some(RELAY_PATH_MAX_IDLE_TIMEOUT))
            {
                debug!(?e, "failed to set member-relay path idle timeout");
            }
        }
        state.purpose = ConnectionPurpose::Ordinary;
        if state.member_paths.is_none() {
            let local_candidates = physical_candidates(self.state.local_candidates());
            let interfaces = self.state.interfaces_snapshot();
            update_qnt_candidates(&conn, &local_candidates, interfaces.as_ref(), None);
            self.trigger_holepunching();
        }
        for old_remote in replaced_remotes {
            self.mark_remote_path_unused(&old_remote);
        }
        self.select_path();
        self.update_member_udp(conn_id, false);
        Ok(())
    }

    pub(super) fn update_active_member_udp(&mut self) {
        let active: Vec<_> = self
            .connections
            .iter()
            .filter(|(_, state)| {
                state.member_paths.as_ref().is_some_and(|member| {
                    member.policy.active() || member.policy.checks_enhanced_udp()
                })
            })
            .map(|(id, _)| *id)
            .collect();
        for id in active {
            self.update_member_udp(id, false);
        }
    }

    /// Retained standby and business both activate QNT on the original. A
    /// server advertisement also asks the client's existing role to participate.
    pub(super) fn update_member_udp(&mut self, id: ConnId, peer_advertised: bool) {
        #[cfg(not(wasm_browser))]
        let sibling_validated_ips: BTreeSet<SocketAddr> = self
            .connections
            .iter()
            .filter(|(other_id, _)| **other_id != id)
            .flat_map(|(_, other_state)| {
                let conn = other_state
                    .handle
                    .upgrade()
                    .filter(|conn| conn.close_reason().is_none());
                other_state
                    .paths
                    .iter()
                    .filter_map(move |(path_id, binding)| {
                        let conn = conn.as_ref()?;
                        let transports::FourTuple::Ip { remote, .. } = binding.address else {
                            return None;
                        };
                        conn.path(*path_id)
                            .and_then(|path| path.is_validated().ok())
                            .filter(|validated| *validated)
                            .map(|_| remote)
                    })
            })
            .collect();
        let Some(state) = self.connections.get_mut(&id) else {
            return;
        };
        let Some(member) = &state.member_paths else {
            return;
        };
        let trace_ipv6 = std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some();
        let activity = member.policy.active();
        let active = activity || peer_advertised;
        let enhanced = member.policy.checks_enhanced_udp();
        if trace_ipv6 {
            eprintln!(
                "PEER_IPV6 member-update stable_id={} purpose={:?} activity={activity} peer_advertised={peer_advertised} enhanced={enhanced}",
                id.0, state.purpose,
            );
        }
        let Some(conn) = state
            .handle
            .upgrade()
            .filter(|conn| conn.close_reason().is_none())
        else {
            if !active && !enhanced {
                #[cfg(not(wasm_browser))]
                if let Some(member) = &mut state.member_paths {
                    member.building = None;
                    member
                        .physical
                        .lock()
                        .expect("ordinary physical leases")
                        .clear();
                }
            }
            return;
        };
        let now = Instant::now();
        let interfaces = self.state.interfaces_snapshot();
        let local_reflexive_ips = self.state.local_reflexive_ips();
        let direct = state.direct_path_health(
            &conn,
            member,
            interfaces.as_ref(),
            Some(&local_reflexive_ips),
        );
        let physical_egress_preferred = self.state.physical_egress_preferred();
        #[cfg(not(wasm_browser))]
        let physical_bypass_verified: BTreeSet<SocketAddr> = state
            .paths
            .iter()
            .filter_map(|(path_id, binding)| {
                if state.suspect_paths.contains_key(path_id) || conn.path(*path_id).is_none() {
                    return None;
                }
                let transports::FourTuple::Ip { local, remote } = &binding.address else {
                    return None;
                };
                let pinned = state.pinned_interface_index_for_binding(binding).is_some();
                let source_routed = local.is_some_and(|src| {
                    interfaces.as_ref().is_some_and(|ifs| {
                        ifs.source_routed_physical_bypass_works_for_direct(*remote, src)
                    })
                });
                (pinned || source_routed).then_some(*remote)
            })
            .collect();
        let member = state
            .member_paths
            .as_mut()
            .expect("checked member connection");
        member
            .udp_probes
            .set_physical_egress_preferred(physical_egress_preferred);
        #[cfg(not(wasm_browser))]
        member
            .udp_probes
            .set_physical_bypass_verified(physical_bypass_verified.clone());
        let ready_direct = direct.ready.len();
        let verified = &direct.verified;
        let raw_physical_candidates = physical_candidates(self.state.local_candidates());
        let raw_has_local_v4 = raw_physical_candidates.iter().any(|addr| addr.is_ipv4());
        let mut all_candidates = raw_physical_candidates;
        let advertised_remote = conn
            .get_remote_nat_traversal_addresses()
            .map(|mut addresses| {
                addresses.retain(|addr| !is_excluded_virtual_ip(addr.ip()));
                addresses
            });
        let announced = conn.get_local_nat_traversal_addresses().unwrap_or_default();
        let ipv4_paused = conn.ipv4_nat_traversal_probes_paused();
        let ipv6_paused = conn.nat_traversal_probes_paused(true);
        let explicit: BTreeSet<_> = self
            .state
            .paths
            .addrs()
            .filter_map(|addr| match addr {
                transports::Addr::Ip(remote)
                    if !netwatch::interfaces::is_excluded_virtual_ip(remote.ip())
                        && member.policy.permits(addr.clone())
                        && !verified.contains(remote) =>
                {
                    Some(*remote)
                }
                _ => None,
            })
            .collect();
        let known: BTreeSet<_> = explicit
            .iter()
            .copied()
            .chain(
                advertised_remote
                    .as_ref()
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|remote| {
                        member.policy.permits(transports::Addr::Ip(*remote))
                            && !verified.contains(remote)
                    }),
            )
            .collect();
        #[cfg(not(wasm_browser))]
        let bypass_seed_targets: Vec<(SocketAddr, bool)> =
            if physical_egress_preferred && !direct.good_private_lan_udp {
                let mut seen = BTreeSet::new();
                known
                    .iter()
                    .chain(verified.iter())
                    .chain(sibling_validated_ips.iter())
                    .copied()
                    .filter(|remote| seen.insert(*remote))
                    .filter_map(|remote| {
                        if is_excluded_virtual_ip(remote.ip())
                            || physical_bypass_verified.contains(&remote)
                            || !member.policy.permits(transports::Addr::Ip(remote))
                            || (!conn.side().is_server()
                                && !member
                                    .udp_probes
                                    .has_physical_bypass_attempts_remaining(&remote))
                        {
                            return None;
                        }
                        let ifs = interfaces.as_ref()?;
                        let (_, _, phys_src_ip) =
                            ifs.physical_bypass_for_tunnel_routed_direct(remote)?;
                        let source_routed =
                            ifs.source_routed_physical_bypass_works_for_direct(remote, phys_src_ip);
                        Some((remote, source_routed))
                    })
                    .collect()
            } else {
                Vec::new()
            };
        #[cfg(not(wasm_browser))]
        {
            // Release unused physical-bypass PoolSockets once PrivateLan UDP is healthy
            // or when StrictSystemTunnel disables physical bypass.
            if (!physical_egress_preferred || direct.good_private_lan_udp)
                && state.udp_sockets.iter().any(|s| s.physical_bypass)
            {
                let live_bindings: BTreeSet<transports::LocalSocketId> = conn
                    .network_paths()
                    .iter()
                    .filter_map(|(_, path)| {
                        path.local_socket_id()
                            .map(transports::LocalSocketId::from_noq)
                    })
                    .collect();
                state
                    .udp_sockets
                    .retain(|s| !s.physical_bypass || live_bindings.contains(&s.id));
            }
            for &(remote, source_routed) in &bypass_seed_targets {
                if !source_routed {
                    let _ = self.state.ensure_physical_bypass_socket(
                        id,
                        state,
                        &conn,
                        remote,
                        interfaces.as_ref(),
                    );
                }
            }
            let bypass_locals = state.live_physical_bypass_addrs();
            all_candidates.extend(bypass_locals);
        }
        #[cfg(not(wasm_browser))]
        let physical_bypass_locals = state.live_physical_bypass_addrs();
        let member = state
            .member_paths
            .as_mut()
            .expect("checked member connection");
        let refresh_families = member.udp_probes.refresh_needed(
            verified,
            &all_candidates,
            advertised_remote.as_deref().ok(),
            interfaces.as_ref(),
            direct.best_healthy_udp_scope,
        );
        let peer_ip = known
            .iter()
            .chain(verified.iter())
            .map(SocketAddr::ip)
            .find(|ip| member_udp::private_lan_target(*ip, interfaces.as_ref()))
            .or_else(|| {
                known
                    .iter()
                    .chain(verified.iter())
                    .next()
                    .map(SocketAddr::ip)
            });
        let public_upgrade_budget_remaining = member.udp_probes.public_upgrade_budget_remaining();
        let pre_update = ProbeConditions {
            direct: &direct,
            interfaces: interfaces.as_ref(),
            peer_ip,
            #[cfg(not(wasm_browser))]
            physical_bypass_locals: &physical_bypass_locals,
            refresh: refresh_families,
            adding_direct: false,
            paused: [ipv4_paused, ipv6_paused],
            public_upgrade_budget_remaining,
            now,
        };
        let private_lan_input = PrivateLanRoundInput {
            is_server: conn.side().is_server(),
            local_all: &all_candidates,
            announced: &announced,
            known_unverified: &known,
            advertised_remote: advertised_remote.as_deref().ok(),
            policy: &member.policy,
        };
        let pending_private_lan = member
            .udp_probes
            .pending_private_lan_families(&private_lan_input, &pre_update);
        let pending_overlay_followup = member
            .udp_probes
            .pending_overlay_followup_families(&private_lan_input, &pre_update);
        let qnt_pending_public_upgrade = member
            .udp_probes
            .pending_public_upgrade_families(&private_lan_input, &pre_update);
        let is_usable_enhanced_v6 = |addr: &SocketAddr| match addr.ip() {
            IpAddr::V4(_) => false,
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || member_udp::scope_with_state(None, IpAddr::V6(v6), interfaces.as_ref())
                        == Some(netwatch::AddressScope::Public)
            }
        };
        let has_local_family = [
            raw_has_local_v4
                || all_candidates.iter().any(|addr| addr.is_ipv4())
                || known.iter().any(|addr| addr.is_ipv4()),
            all_candidates.iter().any(is_usable_enhanced_v6)
                || known
                    .iter()
                    .any(|addr| addr.ip().is_loopback() && addr.is_ipv6())
                || advertised_remote
                    .as_ref()
                    .is_ok_and(|addrs| addrs.iter().any(|a| a.ip().is_loopback() && a.is_ipv6())),
        ];
        let overlay_enhanced_upgrade = if member.policy.checks_enhanced_udp() {
            member.udp_probes.initial_overlay_public_enhanced(
                has_local_family,
                direct.needs_public_upgrade(),
                now,
            )
        } else {
            [false; 2]
        };
        let pending_public_upgrade = std::array::from_fn(|family| {
            qnt_pending_public_upgrade[family] || overlay_enhanced_upgrade[family]
        });
        #[cfg(not(wasm_browser))]
        let server_replying_scope_upgrade = conn.side().is_server()
            && ready_direct != 0
            && (direct.only_hairpin_public || direct.needs_public_upgrade())
            && conn.member_response_pending(HOLEPUNCH_ATTEMPTS_INTERVAL, |remote| {
                member.policy.permits(transports::Addr::Ip(remote))
            });
        #[cfg(wasm_browser)]
        let server_replying_scope_upgrade = false;
        let concurrent = member.policy.has_concurrent_business();
        let gates = ScopeUpgradeGates::compute(
            ready_direct,
            conn.side().is_server(),
            member.policy.business_active(),
            concurrent,
            &direct,
            refresh_families,
            pending_private_lan,
            pending_overlay_followup,
            pending_public_upgrade,
            has_local_family,
            server_replying_scope_upgrade,
        );
        if !active && !enhanced && !gates.protect_scope_upgrade
        {
            #[cfg(not(wasm_browser))]
            {
                if member.policy.building.is_some() {
                    conn.stop_nat_traversal_probes();
                }
                conn.set_nat_traversal_probes_permitted(member.policy.building.is_none());
                member.building = None;
                member
                    .physical
                    .lock()
                    .expect("ordinary physical leases")
                    .clear();
            }
            return;
        }
        if concurrent == Some(false) || ready_direct >= 2 {
            member.udp_probes.clear_additional_direct();
        }
        let balancing = gates.balancing;
        let adding_direct = gates.adding_direct;
        #[cfg(not(wasm_browser))]
        member.update_probe_permit(
            &conn,
            &state.paths,
            &self.state,
            verified,
            now,
            gates.healthy_return,
            gates.may_answer_balance_probe,
        );
        #[cfg(not(wasm_browser))]
        let mut bypass_targets: Vec<SocketAddr> = Vec::new();
        #[cfg(not(wasm_browser))]
        if physical_egress_preferred
            && conn.side().is_client()
            && !direct.good_private_lan_udp
            && member.policy.building.is_none()
        {
            // If a PrivateLan or Public direct remote is tunnel-hijacked (either already
            // verified via an unpinned VPN/Overlay route, learned via a sibling connection,
            // or suppressed on PRIMARY), retry physical-bypass probing up to the bounded cap.
            for remote in verified
                .iter()
                .chain(known.iter())
                .chain(sibling_validated_ips.iter())
                .copied()
            {
                if !is_excluded_virtual_ip(remote.ip())
                    && !physical_bypass_verified.contains(&remote)
                    && member.policy.permits(transports::Addr::Ip(remote))
                    && member.udp_probes.can_attempt_physical_bypass(&remote, now)
                    && !bypass_targets.contains(&remote)
                    && interfaces
                        .as_ref()
                        .and_then(|ifs| ifs.physical_bypass_for_tunnel_routed_direct(remote))
                        .is_some()
                {
                    bypass_targets.push(remote);
                }
            }
        }
        if gates.healthy_settle {
            member.policy.needs_enhanced_udp([false; 2]);
            if !adding_direct {
                #[cfg(not(wasm_browser))]
                if member.policy.building.is_none() {
                    for remote in bypass_targets {
                        if self.state.maybe_open_physical_bypass_path(
                            id,
                            state,
                            &conn,
                            remote,
                            interfaces.as_ref(),
                        ) {
                            if let Some(member) = state.member_paths.as_mut() {
                                member.udp_probes.record_physical_bypass_attempt(remote, now);
                            }
                        }
                    }
                }
                // Existing probes retain their position until their bounded ACK/response
                // work settles. A healthy return must not acquire a new position merely
                // to drop it and wake this actor again.
                return;
            }
        }
        let needs_enhanced = gates.needs_enhanced;
        if !active && !gates.protect_scope_upgrade {
            if trace_ipv6 {
                eprintln!(
                    "PEER_IPV6 member-qnt-skipped stable_id={} reason=inactive",
                    id.0
                );
            }
            member.policy.needs_enhanced_udp(needs_enhanced);
            return;
        }
        let update = ProbeConditions {
            direct: &direct,
            interfaces: interfaces.as_ref(),
            peer_ip,
            #[cfg(not(wasm_browser))]
            physical_bypass_locals: &physical_bypass_locals,
            refresh: refresh_families,
            adding_direct,
            paused: [ipv4_paused, ipv6_paused],
            public_upgrade_budget_remaining,
            now,
        };
        let limit = conn.local_nat_traversal_address_limit().unwrap_or(0);
        let local_candidates = member
            .udp_probes
            .local_window(&all_candidates, limit, &update);
        let has_outbound_only_remote = known.iter().any(|addr| {
            if addr.is_ipv6() {
                member_udp::has_viable_ipv6_probe_egress(*addr, interfaces.as_ref())
            } else {
                raw_has_local_v4
            }
        }) || advertised_remote.as_ref().is_ok_and(|addrs| {
            addrs.iter().any(|addr| {
                member.policy.permits(transports::Addr::Ip(*addr))
                    && if addr.is_ipv6() {
                        member_udp::has_viable_ipv6_probe_egress(*addr, interfaces.as_ref())
                    } else {
                        raw_has_local_v4
                    }
            })
        });
        if local_candidates.is_empty() && !has_outbound_only_remote {
            if trace_ipv6 {
                eprintln!(
                    "PEER_IPV6 member-qnt-skipped stable_id={} reason=no-local-candidates",
                    id.0
                );
            }
            update_qnt_candidates(&conn, &local_candidates, interfaces.as_ref(), peer_ip);
            member.policy.needs_enhanced_udp(needs_enhanced);
            return;
        }
        if balancing && conn.side().is_server() {
            // Advertisements let the QUIC client own the extra probe in
            // both business directions. Server probes could open a
            // different binding through the client's reciprocal challenge.
            let advertise = local_candidates
                .into_iter()
                .filter(|addr| update.can_advertise(addr))
                .collect();
            update_qnt_candidates(&conn, &advertise, interfaces.as_ref(), peer_ip);
            return;
        }
        let trace_udp = trace_ipv6 || std::env::var_os("MIOCUBE_TRACE_PEER_UDP").is_some();
        if trace_udp {
            let local_ipv6: Vec<_> = local_candidates
                .iter()
                .filter(|addr| addr.is_ipv6())
                .collect();
            let known_ipv6: Vec<_> = known.iter().filter(|addr| addr.is_ipv6()).collect();
            let peer_ipv6: Vec<_> = advertised_remote
                .iter()
                .flatten()
                .filter(|addr| addr.is_ipv6())
                .collect();
            if trace_ipv6 {
                eprintln!(
                    "PEER_IPV6 member-candidates stable_id={} side={:?} ipv4_paused={ipv4_paused} local={local_ipv6:?} known={known_ipv6:?} peer_announced={peer_ipv6:?} verified={verified:?}",
                    id.0,
                    conn.side(),
                );
            }
            let local_ipv4: Vec<_> = local_candidates
                .iter()
                .filter(|addr| addr.is_ipv4())
                .collect();
            let known_ipv4: Vec<_> = known.iter().filter(|addr| addr.is_ipv4()).collect();
            let peer_ipv4: Vec<_> = advertised_remote
                .iter()
                .flatten()
                .filter(|addr| addr.is_ipv4())
                .collect();
            eprintln!(
                "PEER_UDP member-candidates stable_id={} side={:?} ipv4_paused={ipv4_paused} healthy_tcp={} tcp_scope={:?} local={local_ipv4:?} known={known_ipv4:?} peer_announced={peer_ipv4:?} verified={verified:?}",
                id.0,
                conn.side(),
                direct.healthy_tcp,
                direct.best_tcp_scope,
            );
        }
        for remote in member
            .udp_probes
            .known_targets(&known, &explicit, balancing, &update)
        {
            if !netwatch::interfaces::is_excluded_virtual_ip(remote.ip())
                && member.allow_probes(&conn, self.state.endpoint_id)
                && conn.probe_known_nat_traversal_address(remote).is_ok()
            {
                if trace_ipv6 && remote.is_ipv6() {
                    eprintln!(
                        "PEER_IPV6 member-known-probe stable_id={} address={remote} at={now:?}",
                        id.0,
                    );
                } else if trace_udp && remote.is_ipv4() {
                    eprintln!(
                        "PEER_UDP member-known-probe stable_id={} address={remote} at={now:?}",
                        id.0,
                    );
                }
                member.udp_probes.probe_started(remote, now, balancing);
                member
                    .response_deadlines
                    .insert(remote, now + HOLEPUNCH_ATTEMPTS_INTERVAL);
                #[cfg(not(wasm_browser))]
                if conn.side().is_client()
                    && member_udp::private_lan_target(remote.ip(), interfaces.as_ref())
                    && !bypass_targets.contains(&remote)
                    && member.udp_probes.has_physical_bypass_attempts_remaining(&remote)
                {
                    bypass_targets.push(remote);
                }
            }
        }
        if balancing {
            #[cfg(not(wasm_browser))]
            if member.policy.building.is_none() {
                for remote in bypass_targets {
                    if self.state.maybe_open_physical_bypass_path(
                        id,
                        state,
                        &conn,
                        remote,
                        interfaces.as_ref(),
                    ) {
                        if let Some(member) = state.member_paths.as_mut() {
                            member.udp_probes.record_physical_bypass_attempt(remote, now);
                        }
                    }
                }
            }
            return;
        }
        let mut fallback = member.udp_probes.enhanced_fallback(needs_enhanced, now);
        for family in 0..2 {
            fallback[family] |= overlay_enhanced_upgrade[family];
        }
        if conn.side().is_server() {
            // At first activation prefer local probes. Only advertise when a
            // local path could not be verified or none can be attempted here.
            // IPv6 advertisements use their own verification state.
            if let Ok(announced) = conn.get_local_nat_traversal_addresses() {
                let advertise =
                    member
                        .udp_probes
                        .server_advertisements(local_candidates, &announced, &update);
                update_qnt_candidates(&conn, &advertise, interfaces.as_ref(), peer_ip);
            }
            member.policy.needs_enhanced_udp(fallback);
            return;
        }
        let Ok(remote) = advertised_remote else {
            member.policy.needs_enhanced_udp(fallback);
            #[cfg(not(wasm_browser))]
            if member.policy.building.is_none() {
                for target in bypass_targets {
                    if self.state.maybe_open_physical_bypass_path(
                        id,
                        state,
                        &conn,
                        target,
                        interfaces.as_ref(),
                    ) {
                        if let Some(member) = state.member_paths.as_mut() {
                            member.udp_probes.record_physical_bypass_attempt(target, now);
                        }
                    }
                }
            }
            return;
        };
        let advertise = local_candidates
            .iter()
            .copied()
            .filter(|address| update.can_advertise(address) || announced.contains(address))
            .collect();
        update_qnt_candidates(&conn, &advertise, interfaces.as_ref(), peer_ip);
        let mut started = [false; 2];
        for ipv6 in [false, true] {
            let Some(attempt) = member.udp_probes.next_exchange(
                ipv6,
                &local_candidates,
                &remote,
                &known,
                &member.policy,
                &update,
            ) else {
                continue;
            };
            if !member.allow_probes(&conn, self.state.endpoint_id) {
                continue;
            }
            let exchange = conn.initiate_nat_traversal_round_for_family(ipv6, |addr| {
                addr.is_ipv6() == ipv6
                    && !netwatch::interfaces::is_excluded_virtual_ip(addr.ip())
                    && update.can_probe(&addr)
                    && attempt.remote_candidates.contains(&addr)
                    && !verified.contains(&addr)
            });
            if trace_ipv6 && ipv6 {
                eprintln!(
                    "PEER_IPV6 member-qnt-exchange stable_id={} result={exchange:?} at={now:?}",
                    id.0
                );
            } else if trace_udp && !ipv6 {
                eprintln!(
                    "PEER_UDP member-qnt-exchange stable_id={} result={exchange:?} at={now:?}",
                    id.0
                );
            }
            if let Ok(probed) = &exchange {
                if !probed.is_empty() {
                    started[usize::from(ipv6)] = true;
                    self.state.metrics.holepunch_attempts.inc();
                }
                #[cfg(not(wasm_browser))]
                if physical_egress_preferred {
                    for target in attempt.remote_candidates.iter().copied() {
                        let target_scope =
                            member_udp::scope_with_state(None, target.ip(), interfaces.as_ref());
                        let is_direct_target = matches!(
                            target_scope,
                            Some(
                                netwatch::AddressScope::PrivateLan
                                    | netwatch::AddressScope::Public
                            )
                        );
                        if is_direct_target
                            && !physical_bypass_verified.contains(&target)
                            && (!verified.contains(&target)
                                || interfaces.as_ref().is_some_and(|ifs| {
                                    ifs.physical_bypass_for_tunnel_routed_direct(target).is_some()
                                }))
                            && !bypass_targets.contains(&target)
                            && member
                                .udp_probes
                                .has_physical_bypass_attempts_remaining(&target)
                        {
                            bypass_targets.push(target);
                        }
                    }
                }
                let has_private_lan_target = attempt.remote_candidates.iter().any(|target| {
                    member_udp::private_lan_target(target.ip(), interfaces.as_ref())
                        && (!verified.contains(target) || {
                            #[cfg(not(wasm_browser))]
                            {
                                physical_egress_preferred
                                    && !physical_bypass_verified.contains(target)
                                    && interfaces.as_ref().is_some_and(|ifs| {
                                        ifs.physical_bypass_for_tunnel_routed_private(*target)
                                            .is_some()
                                    })
                            }
                            #[cfg(wasm_browser)]
                            {
                                false
                            }
                        })
                });
                let has_public_target = attempt.remote_candidates.iter().any(|target| {
                    member_udp::scope_with_state(None, target.ip(), interfaces.as_ref())
                        == Some(netwatch::AddressScope::Public)
                        && !verified.contains(target)
                });
                let count_private_lan_upgrade = direct.only_hairpin_public
                    || (!direct.good_private_lan_udp
                        && (direct.good_udp
                            || direct.healthy_tcp
                            || direct.only_overlay_healthy_udp())
                        && has_private_lan_target);
                let count_public_upgrade = direct.needs_public_upgrade() && has_public_target;
                member.udp_probes.exchange_started(
                    ipv6,
                    attempt,
                    count_private_lan_upgrade,
                    count_public_upgrade,
                );
                trace!(
                    stable_id = id.0,
                    ipv6, "member QNT candidate exchange on original connection"
                );
            }
        }
        member
            .policy
            .needs_enhanced_udp(std::array::from_fn(|family| {
                overlay_enhanced_upgrade[family] || (!started[family] && fallback[family])
            }));
        #[cfg(not(wasm_browser))]
        if member.policy.building.is_none() {
            // Also drive bounded physical-bypass retries for any tunnel-hijacked private
            // target in `known`, `verified`, or sibling connections (e.g. when the unpinned
            // path was verified as Overlay over Tailscale, closed as scope_mismatched, or
            // absent from an older server's QNT announcements).
            for (remote, _) in bypass_seed_targets {
                if conn.side().is_client()
                    && !update.paused[usize::from(remote.is_ipv6())]
                    && !bypass_targets.contains(&remote)
                    && member.udp_probes.can_attempt_physical_bypass(&remote, now)
                {
                    bypass_targets.push(remote);
                }
            }
            for target in bypass_targets {
                if self.state.maybe_open_physical_bypass_path(
                    id,
                    state,
                    &conn,
                    target,
                    interfaces.as_ref(),
                ) {
                    if let Some(member) = state.member_paths.as_mut() {
                        member.udp_probes.record_physical_bypass_attempt(target, now);
                    }
                }
            }
        }
    }

    pub(super) fn refresh_member_idle(&mut self, conn_id: ConnId, now: Instant) {
        if let Some(member) = self
            .connections
            .get_mut(&conn_id)
            .and_then(|state| state.member_paths.as_mut())
        {
            member.refresh_idle(now);
        }
    }

    pub(super) fn next_member_standby_deadline(&self, now: Instant) -> Option<Instant> {
        self.connections
            .values()
            .filter_map(|state| {
                let member = state.member_paths.as_ref()?;
                let conn = state.handle.upgrade()?;
                if !conn.side().is_client() {
                    return None;
                }
                if !state
                    .paths
                    .values()
                    .any(|binding| member.policy.is_direct_custom(binding))
                {
                    return None;
                }
                member.next_standby_recycle_deadline(now)
            })
            .min()
    }

    pub(super) fn notify_abandoned_custom_if_unused(&self, remote: &transports::Addr) {
        if let transports::Addr::Custom(addr) = remote
            && !self
                .connections
                .values()
                .any(|state| state.paths.values().any(|tuple| tuple.remote() == *remote))
        {
            self.state.mapped_addrs.notify_custom_path_abandoned(addr);
        }
    }

    /// Refresh only live, qualified paths in existing connections. QUIC retains
    /// its own path/connection timeouts and reports final failure to callers.
    pub(super) fn reevaluate_paths(&mut self) {
        let now = Instant::now();
        let window = self
            .state
            .reevaluation_interval
            .unwrap_or(MEMBER_REEVALUATION_INTERVAL);
        for state in self.connections.values().filter(|state| {
            state.purpose != ConnectionPurpose::Control
                && (self.state.reevaluation_interval.is_some() || state.member_paths.is_some())
        }) {
            if let Some(conn) = state
                .handle
                .upgrade()
                .filter(|conn| conn.close_reason().is_none())
            {
                for (id, address) in &state.paths {
                    if state.may_select(address)
                        && let Some(path) = conn.path(*id)
                    {
                        if let Some(member) = &state.member_paths
                            && !state.suspect_paths.contains_key(id)
                        {
                            let stats = path.stats();
                            let sample = sampling_window(window, member.policy.business_active());
                            if stats.pto_count == 0
                                && member.has_current_ack(*id, &stats)
                                && stats.acknowledgment.is_some_and(|ack| {
                                    now.saturating_duration_since(ack.sent_at.into()) < sample
                                })
                                && state
                                    .recent_binding_evidence(
                                        address,
                                        path.return_evidence(),
                                        now,
                                        sample,
                                    )
                                    .is_some()
                            {
                                continue;
                            }
                        }
                        let _ = path.ping();
                    }
                }
            }
        }
        self.select_path();
    }

    /// A locally withdrawn data carrier cannot remain a scored candidate or
    /// be reopened by the peer. Preserve the admission allowlist and retire
    /// only this Connection's exact addresses. Raw and restricted consumers
    /// retain their existing lifecycle; the transport still owns its shutdown.
    pub(super) fn retire_unavailable_custom_paths(&mut self) {
        let Some(senders) = &self.state.mapped_addrs.custom_route_senders else {
            return;
        };
        for state in self.connections.values_mut().filter(|state| {
            state.custom_data_policy && state.purpose == ConnectionPurpose::Ordinary
        }) {
            let mut changed = false;
            for path in state.paths.values() {
                if let transports::FourTuple::Custom { remote, .. } = &path.address
                    && !senders
                        .iter()
                        .any(|sender| sender.is_valid_send_addr(remote))
                {
                    changed |= state.retired_custom.insert(remote.clone());
                }
            }
            if !changed {
                continue;
            }
            // Preserve the first ordinary-retirement gate's existing allowed-id
            // restriction, including withdrawal of the exact control grant.
            state.retired_custom.restrict_to_allowed_ids();
            // close_reason takes Noq's driver lock after the policy update;
            // an earlier send poll finishes before this retirement completes.
            let Some(conn) = state
                .handle
                .upgrade()
                .filter(|conn| conn.close_reason().is_none())
            else {
                continue;
            };
            for (id, address) in &state.paths {
                if state.forbids(address)
                    && let Some(path) = conn.path(*id)
                {
                    let _ = path.close();
                }
            }
        }
    }

    /// Synchronizes tracked path bindings with Noq's live 4-tuples on the same local socket
    /// (covering wildcard source-IP completion and validated NAT rebinding / migration on the
    /// same `PathId`). Returns any replaced remote addresses so the caller can release unused
    /// custom paths via `mark_remote_path_unused`.
    /// When `close_forbidden` is true, any path whose updated binding is now forbidden by policy
    /// is closed immediately.
    pub(super) fn refresh_live_path_bindings(
        mapped_addrs: &MappedAddrs,
        state: &mut ConnectionState,
        conn: &noq::Connection,
        close_forbidden: bool,
        allow_socket_change: bool,
    ) -> Vec<transports::Addr> {
        let mut updated = Vec::new();
        let mut replaced_remotes = Vec::new();
        for (id, binding) in &mut state.paths {
            let Some(path) = conn.path(*id) else { continue };
            let Some(actual) = path
                .network_path()
                .ok()
                .and_then(|live| mapped_addrs.to_transport_tuple(&live))
            else {
                continue;
            };
            if (allow_socket_change || actual.local_socket == binding.local_socket)
                && actual != *binding
            {
                let old_remote = binding.remote();
                let new_remote = actual.remote();
                let remote_changed = old_remote != new_remote;
                if remote_changed && !path.is_validated().unwrap_or(false) {
                    continue;
                }
                *binding = actual.clone();
                state
                    .path_state
                    .record_opened(path.weak_handle(), actual.clone());
                if remote_changed {
                    if let transports::Addr::Custom(new_addr) = &new_remote {
                        mapped_addrs.notify_custom_path_associated(new_addr);
                    }
                    if !replaced_remotes.contains(&old_remote) {
                        replaced_remotes.push(old_remote);
                    }
                }
                if close_forbidden {
                    updated.push((*id, actual));
                }
            }
        }
        for (id, binding) in updated {
            if state.forbids(&binding)
                && let Some(path) = conn.path(id)
            {
                let _ = path.close();
            }
        }
        replaced_remotes
    }
}

impl State {
    pub(super) fn interfaces_snapshot(&self) -> Option<netwatch::interfaces::State> {
        Some(self.interface_state.clone().get())
    }

    pub(super) fn local_reflexive_ips(&self) -> BTreeSet<IpAddr> {
        self.local_direct_addrs
            .peek()
            .iter()
            .filter(|d| {
                matches!(
                    d.typ,
                    crate::socket::DirectAddrType::Qad
                        | crate::socket::DirectAddrType::Portmapped
                        | crate::socket::DirectAddrType::Qad4LocalPort
                )
            })
            .map(|d| d.addr.ip().to_canonical())
            .collect()
    }

    pub(super) fn physical_egress_preferred(&self) -> bool {
        self.physical_egress_preferred.load(Ordering::Acquire)
    }

    /// Ensures a connection-owned interface-pinned physical-bypass `PoolSocket`
    /// exists for the physical NIC that bypasses a tunnel-hijacked `PrivateLan`
    /// or `Public` direct target (for both QUIC client and server roles so its
    /// local port can be advertised in QNT `ADD_ADDRESS` / `REACH_OUT` and
    /// punched by the peer).
    ///
    /// Strictly capped to at most 2 physical-bypass `PoolSocket`s per connection
    /// (at most 1 IPv4 + 1 IPv6). Always binds an ephemeral port (`0`) on the
    /// physical NIC IP so a fixed main listen port never hits `AddrInUse`.
    #[cfg(not(wasm_browser))]
    pub(super) fn ensure_physical_bypass_socket(
        &mut self,
        conn_id: ConnId,
        conn_state: &mut ConnectionState,
        conn: &noq::Connection,
        remote: SocketAddr,
        interfaces: Option<&netwatch::interfaces::State>,
    ) -> Option<(Arc<transports::PoolSocket>, u32, IpAddr)> {
        if !self.physical_egress_preferred()
            || conn.close_reason().is_some()
            || is_excluded_virtual_ip(remote.ip())
        {
            return None;
        }
        let (if_idx, if_name, phys_src_ip) =
            interfaces.and_then(|ifs| ifs.physical_bypass_for_tunnel_routed_direct(remote))?;
        let phys_src_ip = phys_src_ip.to_canonical();
        if phys_src_ip.is_unspecified()
            || is_excluded_virtual_ip(phys_src_ip)
            || phys_src_ip.is_ipv6() != remote.is_ipv6()
        {
            return None;
        }
        conn_state.udp_sockets.retain(|socket| socket.is_live());
        if let Some(socket) = conn_state.udp_sockets.iter().find_map(|entry| {
            (entry.pinned_interface_index() == Some(if_idx)
                && entry.is_pinned()
                && entry.binding().local_addr.ip().to_canonical() == phys_src_ip)
                .then(|| entry.socket.clone())
        }) {
            return Some((socket, if_idx, phys_src_ip));
        }
        let bypass_count = conn_state
            .udp_sockets
            .iter()
            .filter(|s| s.physical_bypass && s.is_live())
            .count();
        let same_family_bypass = conn_state.udp_sockets.iter().any(|s| {
            s.physical_bypass
                && s.is_live()
                && s.binding().local_addr.is_ipv6() == remote.is_ipv6()
        });
        if bypass_count >= 2 || same_family_bypass {
            return None;
        }
        let socket = match self.mapped_addrs.udp_socket_pool.bind_on_interface(
            Some(phys_src_ip),
            Some((if_idx, Some(if_name))),
            self.endpoint_id,
            conn_state.connection_id,
            self.metrics.clone(),
        ) {
            Ok(socket) => socket,
            Err(err) => {
                debug!(
                    %conn_id,
                    %remote,
                    if_idx,
                    %phys_src_ip,
                    ?err,
                    "failed to bind physical-bypass UDP pool socket"
                );
                return None;
            }
        };
        if socket.pinned_interface_index() != Some(if_idx) {
            socket.close();
            return None;
        }
        if let Err(err) = socket.pin(socket.binding().local_addr) {
            debug!(
                %conn_id,
                %remote,
                ?err,
                "failed to pin physical-bypass UDP pool socket"
            );
            socket.close();
            return None;
        }
        socket.retain();
        conn_state.udp_sockets.push(ConnectionSocket {
            socket: socket.clone(),
            physical_bypass: true,
        });
        Some((socket, if_idx, phys_src_ip))
    }

    /// When the OS routing table hijacks a `PrivateLan` or `Public` direct target
    /// into a `Tunnel` (e.g. Tailscale / full-tunnel VPN) while an active physical
    /// NIC is present and `physical_egress_preferred` is `true`, open a secondary
    /// connection-owned interface-pinned `PoolSocket` (or source-routed primary
    /// socket) path directly out the physical NIC alongside the normal OS-routed probe.
    ///
    /// Strictly capped to at most 2 physical-bypass `PoolSocket`s per connection (1 IPv4 + 1 IPv6).
    #[cfg(not(wasm_browser))]
    pub(super) fn maybe_open_physical_bypass_path(
        &mut self,
        conn_id: ConnId,
        conn_state: &mut ConnectionState,
        conn: &noq::Connection,
        remote: SocketAddr,
        interfaces: Option<&netwatch::interfaces::State>,
    ) -> bool {
        if !self.physical_egress_preferred()
            || !conn.side().is_client()
            || conn.close_reason().is_some()
            || is_excluded_virtual_ip(remote.ip())
        {
            return false;
        }
        let Some(ifs) = interfaces else {
            return false;
        };
        let Some((if_idx, _if_name, phys_src_ip)) =
            ifs.physical_bypass_for_tunnel_routed_direct(remote)
        else {
            return false;
        };
        let phys_src_ip = phys_src_ip.to_canonical();
        if phys_src_ip.is_unspecified()
            || is_excluded_virtual_ip(phys_src_ip)
            || phys_src_ip.is_ipv6() != remote.is_ipv6()
        {
            return false;
        }
        // Prefer primary source-routed physical bypass when the OS routes
        // `(remote, Some(phys_src_ip))` directly out a non-tunnel physical NIC
        // (e.g. Windows `GetBestRoute2` with `IP_PKTINFO` bypassing a Tailscale
        // subnet route): this reuses the advertised primary UDP port so any
        // stateful router pinhole punched by the peer (including older servers)
        // matches without allocating an unpunched ephemeral port.
        let (phys_binding, local_socket_id) =
            if ifs.source_routed_physical_bypass_works_for_direct(remote, phys_src_ip) {
                (
                    transports::PathBinding::new(
                        transports::FourTuple::Ip {
                            remote,
                            local: Some(phys_src_ip),
                        },
                        None,
                    ),
                    0u64,
                )
            } else {
                let Some((socket, _, _)) = self.ensure_physical_bypass_socket(
                    conn_id,
                    conn_state,
                    conn,
                    remote,
                    interfaces,
                ) else {
                    return false;
                };
                (
                    transports::PathBinding::new(
                        transports::FourTuple::Ip {
                            remote,
                            local: Some(phys_src_ip),
                        },
                        socket.id.to_noq(),
                    ),
                    socket.id.get(),
                )
            };
        if conn_state
            .paths
            .iter()
            .any(|(id, addr)| addr == &phys_binding && conn.path(*id).is_some())
            || conn.network_paths().iter().any(|(_, live)| {
                self.mapped_addrs.to_transport_tuple(live).as_ref() == Some(&phys_binding)
            })
        {
            return false;
        }
        // Peer-wide `pending_open_paths` skips `member_paths` IP entries and
        // `requires_path_ack` paths, and rejects `Control` unless explicit.
        let explicit_request = conn_state.purpose == ConnectionPurpose::Control
            || conn_state.member_paths.is_some()
            || conn_state.requires_path_ack(&phys_binding);
        let result = self.open_path_inner(
            conn_id,
            conn_state,
            conn,
            &phys_binding,
            explicit_request,
            false,
        );
        let opened_or_queued = match &result {
            Ok(Some(_)) => true,
            Ok(None) => {
                conn.network_paths().iter().any(|(_, live)| {
                    self.mapped_addrs.to_transport_tuple(live).as_ref() == Some(&phys_binding)
                }) || self.pending_open_paths.contains(&phys_binding)
            }
            Err(_) => false,
        };
        if opened_or_queued {
            tracing::info!(
                %conn_id,
                %remote,
                if_idx,
                %phys_src_ip,
                local_socket_id,
                "opened physical-bypass dual-egress UDP path"
            );
            true
        } else {
            tracing::info!(
                %conn_id,
                %remote,
                if_idx,
                %phys_src_ip,
                local_socket_id,
                result = ?result.as_ref().map(|path| path.as_ref().map(|path| path.id())),
                "failed to open physical-bypass dual-egress UDP path"
            );
            false
        }
    }

    pub(super) fn may_bootstrap_on(&self, path: &transports::PathBinding) -> bool {
        !excluded_remote_path(path)
            && !path.is_connection_bound_udp()
            && match &path.address {
                transports::FourTuple::Custom { remote, .. } => {
                    self.mapped_addrs.permits_custom_bootstrap(remote)
                }
                _ => true,
            }
    }

    /// Rebuild eligibility after actor updates, so a pending first flight can
    /// use newly learned paths and cannot retain a withdrawn custom carrier.
    pub(super) fn bootstrap_paths(&self) -> Vec<(transports::PathBinding, bool)> {
        let selected = self
            .selected_path
            .as_ref()
            .filter(|path| self.may_bootstrap_on(path));
        let mut candidates: Vec<_> = selected
            .into_iter()
            .cloned()
            .map(|path| (path, true))
            .collect();
        for addr in self.paths.addrs() {
            if matches!(addr, transports::Addr::Ip(remote) if netwatch::interfaces::is_excluded_virtual_ip(remote.ip()))
            {
                continue;
            }
            if selected.is_some_and(|selected| &selected.remote() == addr) {
                continue;
            }
            if let transports::Addr::Custom(custom) = addr
                && !self.mapped_addrs.permits_custom_bootstrap(custom)
            {
                continue;
            }
            if let transports::Addr::Ip(sockaddr) = addr
                && self
                    .local_direct_addrs
                    .peek()
                    .iter()
                    .any(|local| local.addr == *sockaddr)
            {
                continue;
            }
            candidates.push((transports::PathBinding::from_remote(addr.clone()), false));
        }
        candidates
    }

    pub(super) fn open_path_inner(
        &mut self,
        conn_id: ConnId,
        conn_state: &ConnectionState,
        conn: &noq::Connection,
        open_4tuple: &transports::PathBinding,
        explicit_request: bool,
        keep_spare: bool,
    ) -> Result<Option<crate::endpoint::UdpCandidatePath>, &'static str> {
        if conn.close_reason().is_some() {
            return Err("connection closed");
        }
        if excluded_remote_path(open_4tuple) {
            return Err("excluded virtual destination");
        }
        if !conn_state.owns_udp_binding(open_4tuple) {
            return Err("UDP binding does not belong to original connection");
        }
        if conn_state.purpose == ConnectionPurpose::Control
            && !open_4tuple.is_custom()
            && !explicit_request
        {
            return Ok(None);
        }
        if conn_state.purpose == ConnectionPurpose::Data
            && (open_4tuple.is_custom() || open_4tuple.is_relay())
        {
            return Err("control path forbidden on data connection");
        }
        if conn_state.forbids(open_4tuple) {
            return Err("signaling-only path forbidden on admitted connection");
        }
        // Only the client opens paths; the server receives them via
        // QUIC frames and reacts to PathOpened events.
        if conn.side().is_server() {
            return if explicit_request {
                Err("only the dialing side can open a path")
            } else {
                Ok(None)
            };
        }
        // Already open on this connection; nothing to do.
        if conn_state
            .paths
            .iter()
            .any(|(id, addr)| addr == open_4tuple && conn.path(*id).is_some())
        {
            return Ok(None);
        }

        let mapped_4tuple = self.mapped_addrs.to_mapped_tuple(open_4tuple);
        let path_status = if conn_state.requires_path_ack(open_4tuple)
            || (conn_state.member_paths.is_some() && explicit_request)
        {
            PathStatus::Backup
        } else {
            self.path_status_for_addr(open_4tuple)
        };

        let (fut, owned) = if keep_spare {
            conn.open_path_ensure_with_spare(mapped_4tuple, path_status)
        } else {
            let fut = match open_4tuple.local_socket {
                Some(socket) => conn
                    .open_path_ensure_on_socket(socket, mapped_4tuple, path_status)
                    .map_err(|_| "local UDP socket unavailable")?,
                None => conn.open_path_ensure(mapped_4tuple, path_status),
            };
            (fut, false)
        };
        match fut.path_id() {
            Some(path_id) => {
                #[cfg(not(wasm_browser))]
                if let Some(id) = open_4tuple
                    .local_socket
                    .map(transports::LocalSocketId::from_noq)
                    && let Some(socket) =
                        conn_state.udp_sockets.iter().find(|socket| socket.id == id)
                {
                    socket.mark_path_used();
                }
                trace!(%conn_id, %path_id, ?open_4tuple, ?path_status, "opening new path");
                Ok(if owned {
                    conn.path(path_id).map(|path| {
                        let lease = Arc::new(());
                        let mut leases = conn_state
                            .candidate_leases
                            .lock()
                            .expect("candidate leases");
                        leases.retain(|_, lease| lease.strong_count() > 0);
                        leases.insert(path_id, Arc::downgrade(&lease));
                        crate::endpoint::DataCandidatePath {
                            path: Some(path),
                            _lease: lease,
                        }
                    })
                } else {
                    None
                })
            }
            None => {
                let ret = now_or_never(fut);
                match ret {
                    Some(Err(error @ PathError::RemoteCidsExhausted))
                    | Some(Err(error @ PathError::MaxPathIdReached)) => {
                        if explicit_request {
                            trace!(%conn_id, ?open_4tuple, ?error, "data path identifiers unavailable");
                            // A peer-wide retry queue has no connection/attempt binding.
                            // The caller must retry this explicit request instead.
                            return Err(PATH_IDENTIFIERS_UNAVAILABLE);
                        }
                        self.scheduled_open_path =
                            Some(Instant::now() + PATH_IDENTIFIERS_RETRY_INTERVAL);
                        // Bound the retry queue to distinct pending 4-tuples.
                        if !self.pending_open_paths.contains(open_4tuple) {
                            self.pending_open_paths.push_back(open_4tuple.clone());
                        }
                        trace!(?open_4tuple, ?ret, "scheduling open_path");
                        Ok(None)
                    }
                    Some(Ok(_)) => Ok(None),
                    _ => {
                        warn!(?ret, "Opening path failed");
                        Err("opening path failed")
                    }
                }
            }
        }
    }
}

impl ConnectionState {
    #[cfg(not(wasm_browser))]
    pub(super) fn live_physical_bypass_addrs(&self) -> BTreeSet<SocketAddr> {
        self.udp_sockets
            .iter()
            .filter(|socket| socket.physical_bypass && socket.is_live() && socket.is_pinned())
            .map(|socket| socket.binding().local_addr)
            .filter(|addr| {
                addr.port() != 0
                    && !addr.ip().is_unspecified()
                    && !is_excluded_virtual_ip(addr.ip())
            })
            .collect()
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn pinned_interface_index_for_noq_socket(
        &self,
        sock_id: noq::LocalSocketId,
    ) -> Option<u32> {
        let local_id = transports::LocalSocketId::from_noq(sock_id);
        self.udp_sockets
            .iter()
            .find(|socket| socket.id == local_id)
            .and_then(|socket| socket.pinned_interface_index())
            .or_else(|| transports::PoolSocket::pinned_interface_for_noq_socket(sock_id))
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn pinned_interface_index_for_binding(
        &self,
        binding: &transports::PathBinding,
    ) -> Option<u32> {
        binding
            .local_socket
            .and_then(|sock_id| self.pinned_interface_index_for_noq_socket(sock_id))
    }

    pub(super) fn direct_path_health(
        &self,
        conn: &noq::Connection,
        member: &MemberPaths,
        interfaces: Option<&netwatch::interfaces::State>,
        local_reflexive_ips: Option<&BTreeSet<IpAddr>>,
    ) -> DirectPaths {
        let mut good_direct = false;
        let mut good_private_lan_udp = false;
        let mut has_hairpin_public = false;
        let mut has_non_hairpin_udp = false;
        let mut healthy_direct = Vec::new();
        let mut primary_scope = None;
        let mut selected_primary_scope = None;
        let mut best_healthy_udp: Option<(netwatch::AddressScope, u8)> = None;
        let mut verified = BTreeSet::new();
        let mut healthy_tcp = false;
        let mut best_tcp_scope: Option<netwatch::AddressScope> = None;
        for (path_id, binding) in &self.paths {
            let udp = match &binding.address {
                transports::FourTuple::Ip { local, remote } => Some((*local, *remote)),
                transports::FourTuple::Custom { .. } if member.policy.is_direct_custom(binding) => {
                    None
                }
                _ => continue,
            };
            if !self.path_is_qualified(*path_id, conn) {
                continue;
            }
            let Some(stats) = conn.path_stats(*path_id) else {
                continue;
            };
            if !member.has_current_ack(*path_id, &stats) {
                continue;
            }
            let healthy = !self.suspect_paths.contains_key(path_id);
            if let Some((local, remote)) = udp {
                verified.insert(remote);
                let is_good = healthy && stats.rtt <= GOOD_ENOUGH_LATENCY;
                good_direct |= is_good;
                #[cfg(not(wasm_browser))]
                let pinned_ifindex = self.pinned_interface_index_for_binding(binding);
                #[cfg(wasm_browser)]
                let pinned_ifindex: Option<u32> = None;
                let scope = member_udp::scope_with_routed_state(
                    local,
                    pinned_ifindex,
                    remote.ip(),
                    interfaces,
                );
                if scope == Some(netwatch::AddressScope::PrivateLan) {
                    good_private_lan_udp |= is_good;
                }
                if healthy {
                    let is_hairpin_public = scope == Some(netwatch::AddressScope::Public)
                        && local_reflexive_ips
                            .is_some_and(|ips| ips.contains(&remote.ip().to_canonical()));
                    if is_hairpin_public {
                        has_hairpin_public = true;
                    } else {
                        has_non_hairpin_udp = true;
                    }
                    if let Some(scope) = scope {
                        let rank = member_udp::effective_udp_tier_rank(scope, is_hairpin_public);
                        if best_healthy_udp.is_none_or(|(_, best_rank)| rank < best_rank) {
                            best_healthy_udp = Some((scope, rank));
                        }
                    }
                    if self.path_state.selected_id() == Some(*path_id) {
                        selected_primary_scope = scope;
                    } else if primary_scope.is_none() {
                        primary_scope = scope;
                    }
                }
            } else {
                healthy_tcp |= healthy;
                if healthy
                    && let transports::FourTuple::Custom { remote, local } = &binding.address
                    && let Some(decoder) = &member.policy.custom_socket_addr
                    && let Some(remote_sa) = decoder(remote)
                {
                    let local_ip = local.as_ref().and_then(|l| decoder(l)).map(|sa| sa.ip());
                    if let Some(scope) = member_udp::scope_with_routed_state(
                        local_ip,
                        None,
                        remote_sa.ip(),
                        interfaces,
                    ) {
                        best_tcp_scope = Some(match best_tcp_scope {
                            Some(prev)
                                if member_udp::scope_tier_rank(prev)
                                    <= member_udp::scope_tier_rank(scope) =>
                            {
                                prev
                            }
                            _ => scope,
                        });
                    }
                }
            }
            if healthy {
                match healthy_direct
                    .iter_mut()
                    .find(|(_, other)| *other == binding)
                {
                    Some((id, _)) if self.path_state.selected_id() == Some(*path_id) => {
                        *id = *path_id
                    }
                    None => healthy_direct.push((*path_id, binding)),
                    _ => {}
                }
            }
        }
        DirectPaths {
            ready: healthy_direct.into_iter().map(|(id, _)| id).collect(),
            primary_scope: selected_primary_scope.or(primary_scope),
            best_healthy_udp_scope: best_healthy_udp.map(|(scope, _)| scope),
            verified,
            good_udp: good_direct,
            good_private_lan_udp,
            only_hairpin_public: has_hairpin_public && !has_non_hairpin_udp,
            healthy_tcp,
            best_tcp_scope,
        }
    }

    pub(super) fn is_member_relay_custom_path(&self, binding: &transports::PathBinding) -> bool {
        self.member_paths
            .as_ref()
            .is_some_and(|member| member.policy.is_member_relay_custom(binding))
    }

    pub(super) fn is_member_direct_path(&self, binding: &transports::PathBinding) -> bool {
        self.member_paths
            .as_ref()
            .is_some_and(|member| member.policy.is_member_direct_path(binding))
    }

    pub(super) fn is_member_managed_path(&self, binding: &transports::PathBinding) -> bool {
        self.member_paths
            .as_ref()
            .is_some_and(|member| member.policy.is_member_managed_path(binding))
    }

    pub(super) fn should_use_relay_idle_timeout(&self, binding: &transports::PathBinding) -> bool {
        binding.is_relay() || self.is_member_relay_custom_path(binding)
    }

    pub(super) fn binding_matches(
        &self,
        binding: &transports::PathBinding,
        live: noq::FourTuple,
    ) -> bool {
        self.mapped_addrs.to_transport_tuple(&live).as_ref() == Some(binding)
    }

    pub(super) fn recent_binding_evidence(
        &self,
        binding: &transports::PathBinding,
        evidence: Option<(noq::FourTuple, impl Into<Instant>)>,
        now: Instant,
        window: Duration,
    ) -> Option<Instant> {
        let (live, received) = evidence?;
        let received = received.into();
        (self.binding_matches(binding, live) && now.saturating_duration_since(received) <= window)
            .then_some(received)
    }

    pub(super) fn confirm_member_backups(
        &self,
        conn: &noq::Connection,
        selected: Option<PathId>,
        now: Instant,
        interval: Duration,
    ) {
        let Some(selected) = selected else { return };
        if self.member_paths.is_none()
            || self.purpose != ConnectionPurpose::Ordinary
            || (!self.suspect_paths.contains_key(&selected)
                && conn
                    .path_stats(selected)
                    .is_none_or(|stats| stats.pto_count == 0))
        {
            return;
        }
        for (id, binding) in &self.paths {
            if *id != selected
                && self.is_member_managed_path(binding)
                && self.path_is_qualified(*id, conn)
                && let Some(path) = conn.path(*id)
                && let Ok(live) = path.network_path()
                && self.binding_matches(binding, live)
            {
                let budget = 2 * interval.max(path.stats().probe_timeout);
                let tcp_suspect = binding.is_custom() && self.suspect_paths.contains_key(id);
                if tcp_suspect
                    || self
                        .recent_binding_evidence(binding, path.return_evidence(), now, budget)
                        .is_none()
                {
                    let _ = path.start_confirmation(live, budget);
                }
            }
        }
    }

    pub(super) fn update_path_health(
        &mut self,
        conn: &noq::Connection,
        now: Instant,
        interval: Duration,
    ) {
        // Continuous sends can keep moving the actual PTO's deadline. Age the
        // absence of ACK progress independently while packets are in flight.
        let paths: Vec<_> = self
            .paths
            .iter()
            .filter_map(|(id, binding)| {
                if self.may_select(binding)
                    && let Some(path) = conn.path(*id)
                {
                    let stats = path.stats();
                    let confirmation_received = path
                        .confirmation()
                        .filter(|(live, _)| self.binding_matches(binding, *live))
                        .map(|(_, received)| Instant::from(received));
                    let eval = evaluate_member_path_health(
                        self.is_member_managed_path(binding),
                        self.is_member_direct_path(binding),
                        confirmation_received,
                        stats.ack_pending_since.map(Instant::from),
                        stats
                            .acknowledgment
                            .map(|ack| Instant::from(ack.received_at)),
                        stats.probe_timeout,
                        now,
                        interval,
                    );
                    Some((*id, stats, eval))
                } else {
                    None
                }
            })
            .collect();
        for (id, stats, eval) in &paths {
            apply_path_health_transition(
                &mut self.suspect_paths,
                *id,
                *eval,
                stats.acknowledgment.map(|ack| Instant::from(ack.sent_at)),
                stats.pto_count,
                now,
            );
        }

        if self.member_paths.is_some()
            || paths.iter().any(|(id, stats, eval)| {
                !self.suspect_paths.contains_key(id)
                    && !eval.stalled
                    && has_fresh_ack(stats, now, interval)
            })
        {
            for (id, _, eval) in paths {
                if !eval.progress && eval.stalled {
                    self.suspect_paths
                        .entry(id)
                        .or_insert_with(|| SuspectPath::new(now));
                }
            }
        }
    }

    /// Initial preparation uses restricted control. Active maintenance may use
    /// the exact original after its admission data policy has been installed;
    /// an unrestricted ordinary connection has no such authority.
    pub(super) fn permits_udp_traversal(&self) -> bool {
        (self.purpose == ConnectionPurpose::Control
            || (self.purpose == ConnectionPurpose::Ordinary && self.custom_data_policy))
            && self
                .handle
                .upgrade()
                .is_some_and(|connection| connection.close_reason().is_none())
    }

    pub(super) fn retained_control_data_is_current(&self, address: &iroh_base::CustomAddr) -> bool {
        self.retained_control_custom.as_ref() == Some(address)
            && !self.retired_custom.contains(address)
            && self.mapped_addrs.qualifies_connection_owned_custom(address, self.connection_id)
            && self.handle.upgrade().is_some_and(|conn| {
                conn.close_reason().is_none()
                    && self.paths.iter().any(|(id, path)| {
                        matches!(&path.address, transports::FourTuple::Custom { remote, .. } if remote == address)
                            && conn.path(*id).is_some()
                    })
            })
    }

    /// Physical local sockets belong to one exact original Connection.
    /// Global peer preferences must never copy another connection's binding.
    pub(super) fn owns_udp_binding(&self, path: &transports::PathBinding) -> bool {
        #[cfg(not(wasm_browser))]
        if let Some(id) = path.local_socket.map(transports::LocalSocketId::from_noq) {
            return self
                .udp_sockets
                .iter()
                .any(|socket| socket.id == id && socket.is_live() && socket.is_pinned());
        }
        true
    }

    pub(super) fn path_is_qualified(&self, id: PathId, conn: &noq::Connection) -> bool {
        self.paths.get(&id).is_some_and(|path| {
            self.may_select(path)
                && conn.path(id).is_some_and(|live| {
                    !self.is_member_managed_path(path)
                        || live
                            .network_path()
                            .is_ok_and(|live| self.binding_matches(path, live))
                })
                && (!path.is_ip()
                    || self
                        .member_paths
                        .as_ref()
                        .is_none_or(|member| member.ip_ack_survives_change(id, conn)))
                && (!self.requires_path_ack(path)
                    || conn
                        .path_stats(id)
                        .is_some_and(|stats| stats.acknowledgment.is_some()))
        })
    }

    pub(super) fn requires_path_ack(&self, path: &transports::PathBinding) -> bool {
        self.member_paths
            .as_ref()
            .is_some_and(|member| member.policy.requires_path_ack(&path.remote()))
    }

    pub(super) fn may_select(&self, path: &transports::PathBinding) -> bool {
        !excluded_remote_path(path)
            && self.owns_udp_binding(path)
            && !self.policy_forbids(path)
            && match &path.address {
                transports::FourTuple::Custom { remote, .. } => self
                    .mapped_addrs
                    .qualifies_custom_data(remote, self.connection_id),
                _ => true,
            }
            && (self.purpose != ConnectionPurpose::Data || path.is_ip())
    }

    pub(super) fn forbids(&self, path: &transports::PathBinding) -> bool {
        self.policy_forbids(path)
            || matches!(&path.address, transports::FourTuple::Custom { remote, .. }
                if !self.mapped_addrs.permits_custom_connection(remote, self.connection_id))
    }

    // Both opening and selection apply this policy, then project the carrier's
    // live decision once for the requested use (validation or ordinary data).
    fn policy_forbids(&self, path: &transports::PathBinding) -> bool {
        self.member_paths
            .as_ref()
            .is_some_and(|member| !member.policy.permits(path.remote()))
            || (self.member_paths.is_none()
                && matches!(
                    path.remote(),
                    transports::Addr::Relay(url, _)
                        if self.relay_resource_policy.as_ref().is_some_and(|policy| {
                            !policy.allows(&url, crate::endpoint::RelayResourceUse::DataRelay)
                        })
                ))
            || matches!(&path.address, transports::FourTuple::Custom { remote, .. }
                if self.retired_custom.contains(remote)
                    || (self.custom_data_policy
                        && !self.allowed_data_custom_ids.contains(&remote.id())
                        && self.retained_control_custom.as_ref() != Some(remote)))
    }

    /// Records a peer-announced [`PathStatus`] with a monotonic local sequence number.
    pub(super) fn record_remote_status(&mut self, path_id: PathId, status: PathStatus) {
        self.remote_status_seq = self.remote_status_seq.saturating_add(1);
        self.remote_path_status
            .insert(path_id, (status, self.remote_status_seq));
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionContext<'a> {
    pub(super) fn for_connection(
        current: Option<&'a transports::PathBinding>,
        state: &'a ConnectionState,
        health_window: Option<(Instant, Duration)>,
        interfaces: Option<&'a netwatch::interfaces::State>,
        local_reflexive_ips: Option<&'a BTreeSet<IpAddr>>,
    ) -> Self {
        Self {
            current,
            source: PathsSource::Connection(state),
            health_window,
            interfaces,
            local_reflexive_ips,
        }
    }

    /// Classifies an IP address into the unified three-tier [`netwatch::AddressScope`],
    /// accounting for live local tunnel interfaces when available.
    pub fn classify_ip_scope(&self, ip: IpAddr) -> Option<netwatch::AddressScope> {
        match self.interfaces {
            Some(interfaces) => interfaces.classify_remote_ip_scope(ip),
            None => netwatch::interfaces::classify_ip_scope(ip),
        }
    }

    /// Classifies a concrete path into the unified three-tier [`netwatch::AddressScope`],
    /// consulting live OS egress routing and any pinned interface index when available.
    pub fn classify_path_scope(
        &self,
        local_ip: Option<IpAddr>,
        pinned_interface_index: Option<u32>,
        remote_ip: IpAddr,
    ) -> Option<netwatch::AddressScope> {
        member_udp::scope_with_routed_state(
            local_ip,
            pinned_interface_index,
            remote_ip,
            self.interfaces,
        )
    }

    /// Whether the connection being evaluated is the QUIC client (`Some(true)`) or
    /// server (`Some(false)`). Returns `None` for peer-aggregate or synthetic contexts.
    pub fn is_client(&self) -> Option<bool> {
        match &self.source {
            PathsSource::Connection(state) => {
                state.handle.upgrade().map(|conn| conn.side().is_client())
            }
            _ => None,
        }
    }

    /// Whether `ip` matches one of this endpoint's own reflexive public addresses
    /// (QAD / portmapped), indicating a NAT hairpin path to a same-NAT peer.
    pub fn is_local_reflexive_ip(&self, ip: IpAddr) -> bool {
        self.local_reflexive_ips
            .is_some_and(|ips| ips.contains(&ip.to_canonical()))
    }

    /// Exercise the real scorer with deterministic observations, without
    /// constructing a connection or granting permission to a path.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_select_biased_rtt_with_tcp(
        current: Option<&'a transports::FourTuple>,
        paths: Vec<(&'a transports::FourTuple, Option<PathStats>)>,
        tier: impl Fn(&transports::FourTuple) -> Option<u8>,
        tcp_address: impl Fn(&transports::FourTuple) -> Option<SocketAddr>,
    ) -> Option<transports::FourTuple> {
        let paths = paths
            .into_iter()
            .map(|(path, stats)| PathSelectionData::for_test(path, stats))
            .collect();
        let context = Self::for_test(current, paths);
        context
            .select_biased_rtt_with_tcp(tier, tcp_address)
            .selected()
            .map(|path| path.address.clone())
    }

    /// The original connection being evaluated, for connection-scoped callbacks.
    /// Peer callbacks return `None`. The ID is valid only while the connection lives.
    pub fn connection_id(&self) -> Option<usize> {
        match &self.source {
            PathsSource::Connection(state) => Some(state.connection_id),
            _ => None,
        }
    }

    /// Whether this context is evaluating an admitted shared member connection.
    pub fn is_member_fusion(&self) -> bool {
        matches!(&self.source, PathsSource::Connection(state) if state.member_paths.is_some())
    }

    /// Monotonic generation bumped whenever an access-network change affects this member connection.
    pub fn member_network_generation(&self) -> u64 {
        match &self.source {
            PathsSource::Connection(state) => state
                .member_paths
                .as_ref()
                .map_or(0, |member| member.network_change_generation),
            _ => 0,
        }
    }

    /// Select using iroh's biased RTT and hysteresis, with optional application
    /// transport tiers. A lower tier number takes precedence.
    pub fn select_biased_rtt(
        &self,
        tier: impl Fn(&transports::FourTuple) -> Option<u8>,
    ) -> PathSelection {
        super::super::super::biased_rtt_path_selector::BiasedRttPathSelector::default()
            .select_with_tier(self, tier)
    }

    /// Preserve network-family bias for an application's TCP carrier and use
    /// TCP to break exact ties when no current path has a hysteresis claim.
    pub fn select_biased_rtt_with_tcp(
        &self,
        tier: impl Fn(&transports::FourTuple) -> Option<u8>,
        tcp_address: impl Fn(&transports::FourTuple) -> Option<SocketAddr>,
    ) -> PathSelection {
        super::super::super::biased_rtt_path_selector::BiasedRttPathSelector::default()
            .select_with_tcp(self, tier, tcp_address)
    }

    /// Whether this candidate is the current path, including its local socket.
    pub fn is_current(&self, candidate: &PathSelectionData<'_>) -> bool {
        if let PathsSource::Connection(state) = &self.source
            && state.member_paths.is_some()
            && let StatsSource::Live { path_id, .. } = &candidate.source
        {
            return self.current.is_some() && state.path_state.selected_id() == Some(*path_id);
        }
        self.current.is_some_and(|path| {
            path.address == *candidate.network_path && path.local_socket == candidate.local_socket
        }) || {
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            {
                matches!(&self.source, PathsSource::Test { current: Some(current), .. }
                    if *current == candidate.network_path)
            }
            #[cfg(not(any(test, feature = "miocube-test-hooks")))]
            {
                false
            }
        }
    }

    /// Whether this connection recently received an ACK for this binding.
    pub fn has_fresh_ack(&self, stats: &PathStats) -> bool {
        self.health_window
            .is_some_and(|(now, interval)| has_fresh_ack(stats, now, interval))
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionData<'a> {
    pub(crate) fn original_id(&self) -> Option<(usize, PathId)> {
        match &self.source {
            StatsSource::Live { path_id, conn } => Some((conn.stable_id(), *path_id)),
            _ => None,
        }
    }

    /// Stable `(connection_id, path_id)` key for stateful path selectors.
    pub fn member_path_key(&self) -> Option<(usize, u32)> {
        self.original_id()
            .map(|(conn_id, path_id)| (conn_id, path_id.as_u32()))
    }

    /// Physical local socket of this candidate, separate from its real address.
    /// `None` denotes ordinary endpoint I/O, not permission to use another socket.
    #[cfg(not(wasm_browser))]
    pub fn local_socket_id(&self) -> Option<transports::LocalSocketId> {
        self.local_socket.map(transports::LocalSocketId::from_noq)
    }

    /// The binding has unacknowledged traffic and has not proved recovery.
    pub fn is_suspect(&self) -> bool {
        self.suspect
    }

    /// Latest peer-announced [`PathStatus`] and its monotonic sequence number for this path.
    pub fn remote_status(&self) -> Option<(PathStatus, u64)> {
        self.remote_status
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AckedCustomTransports {
    pub(crate) direct_custom: Option<u64>,
    pub(crate) member_relay_custom: Option<u64>,
}

impl AckedCustomTransports {
    pub(crate) const fn new(
        direct_custom: Option<u64>,
        member_relay_custom: Option<u64>,
    ) -> Self {
        Self {
            direct_custom,
            member_relay_custom,
        }
    }

    pub(crate) const fn any_some(self) -> bool {
        self.direct_custom.is_some() || self.member_relay_custom.is_some()
    }

    pub(crate) const fn is_direct(self, id: u64) -> bool {
        matches!(self.direct_custom, Some(direct_id) if direct_id == id)
    }

    pub(crate) const fn is_member_relay(self, id: u64) -> bool {
        matches!(self.member_relay_custom, Some(relay_id) if relay_id == id)
    }

    pub(crate) const fn contains(self, id: u64) -> bool {
        self.is_direct(id) || self.is_member_relay(id)
    }
}

impl From<[Option<u64>; 2]> for AckedCustomTransports {
    fn from([direct_custom, member_relay_custom]: [Option<u64>; 2]) -> Self {
        Self::new(direct_custom, member_relay_custom)
    }
}

#[derive(Clone, derive_more::Debug)]
pub(crate) struct MemberPathPolicy {
    // Bootstrap is active until release. Afterward retained standby or streams
    // grant path work, while business activity can seek additional paths.
    pub(super) activity: Option<watch::Receiver<bool>>,
    pub(super) business_activity: Option<watch::Receiver<bool>>,
    pub(super) concurrent_business: Option<watch::Receiver<bool>>,
    pub(super) acked_custom_transports: AckedCustomTransports,
    pub(super) ack_native_relay: bool,
    pub(super) standby_recycle_grace: Duration,
    pub(super) repair: Option<watch::Sender<bool>>,
    pub(super) direct_health: Option<watch::Sender<bool>>,
    #[cfg(not(wasm_browser))]
    pub(super) building: Option<Arc<crate::endpoint::member_fusion::building::Building>>,
    #[cfg(not(wasm_browser))]
    pub(super) physical_endpoint: std::sync::Weak<crate::socket::EndpointInner>,
    #[cfg(not(wasm_browser))]
    pub(super) enhanced: Option<Arc<MemberUdpPathWork>>,
    #[debug(skip)]
    pub(super) custom_socket_addr:
        Option<Arc<dyn Fn(&iroh_base::CustomAddr) -> Option<SocketAddr> + Send + Sync>>,
    #[debug(skip)]
    pub(super) permit: Arc<dyn Fn(&TransportAddr) -> bool + Send + Sync>,
}

impl MemberPathPolicy {
    #[cfg(not(wasm_browser))]
    pub(crate) fn new(
        activity: Option<watch::Receiver<bool>>,
        permit: impl Fn(&TransportAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            activity,
            business_activity: None,
            concurrent_business: None,
            acked_custom_transports: AckedCustomTransports::default(),
            ack_native_relay: false,
            standby_recycle_grace: Duration::from_secs(30),
            repair: None,
            direct_health: None,
            #[cfg(not(wasm_browser))]
            building: None,
            physical_endpoint: Default::default(),
            enhanced: None,
            custom_socket_addr: None,
            permit: Arc::new(permit),
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_custom_socket_addr(
        mut self,
        decoder: Arc<dyn Fn(&iroh_base::CustomAddr) -> Option<SocketAddr> + Send + Sync>,
    ) -> Self {
        self.custom_socket_addr = Some(decoder);
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_business_activity(
        mut self,
        activity: watch::Receiver<bool>,
        concurrent: watch::Receiver<bool>,
    ) -> Self {
        self.business_activity = Some(activity);
        self.concurrent_business = Some(concurrent);
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_required_path_acks(
        mut self,
        custom: impl Into<AckedCustomTransports>,
        native_relay: bool,
    ) -> Self {
        self.acked_custom_transports = custom.into();
        self.ack_native_relay = native_relay;
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_standby_recycle_grace(mut self, grace: Duration) -> Self {
        self.standby_recycle_grace = grace;
        self
    }

    pub(super) fn is_direct_custom(&self, binding: &transports::PathBinding) -> bool {
        matches!(
            binding.remote(),
            transports::Addr::Custom(remote)
                if self.acked_custom_transports.is_direct(remote.id())
        )
    }

    pub(super) fn is_member_relay_custom(&self, binding: &transports::PathBinding) -> bool {
        matches!(
            binding.remote(),
            transports::Addr::Custom(remote)
                if self.acked_custom_transports.is_member_relay(remote.id())
        )
    }

    pub(super) fn is_member_direct_path(&self, binding: &transports::PathBinding) -> bool {
        binding.is_ip() || self.is_direct_custom(binding)
    }

    pub(super) fn is_member_managed_path(&self, binding: &transports::PathBinding) -> bool {
        binding.is_ip()
            || binding.is_relay()
            || self.is_direct_custom(binding)
            || self.is_member_relay_custom(binding)
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_repair_health(mut self, repair: Option<watch::Sender<bool>>) -> Self {
        self.repair = repair;
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_direct_health(mut self, health: watch::Sender<bool>) -> Self {
        self.direct_health = Some(health);
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_enhanced_udp(mut self, work: Option<Arc<MemberUdpPathWork>>) -> Self {
        self.enhanced = work;
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_building(
        mut self,
        building: Option<Arc<crate::endpoint::member_fusion::building::Building>>,
    ) -> Self {
        self.building = building;
        self
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn with_physical_endpoint(
        mut self,
        endpoint: std::sync::Weak<crate::socket::EndpointInner>,
    ) -> Self {
        self.physical_endpoint = endpoint;
        self
    }

    pub(super) fn checks_enhanced_udp(&self) -> bool {
        #[cfg(not(wasm_browser))]
        return self.enhanced.is_some();
        #[cfg(wasm_browser)]
        false
    }

    pub(super) fn needs_enhanced_udp(&self, needed: [bool; 2]) {
        #[cfg(not(wasm_browser))]
        if let Some(work) = &self.enhanced {
            for (signal, needed) in work.needed.iter().zip(needed) {
                signal.send_if_modified(|current| {
                    let changed = *current != needed;
                    *current = needed;
                    changed
                });
            }
        }
        #[cfg(wasm_browser)]
        let _ = needed;
    }

    pub(super) fn permits(&self, address: transports::Addr) -> bool {
        match &address {
            transports::Addr::Custom(_) if !self.requires_path_ack(&address) => true,
            _ => (self.permit)(&address.into()),
        }
    }

    pub(super) fn requires_path_ack(&self, address: &transports::Addr) -> bool {
        match address {
            transports::Addr::Custom(custom) => self.acked_custom_transports.contains(custom.id()),
            transports::Addr::Relay(..) => self.ack_native_relay,
            _ => false,
        }
    }

    pub(super) fn active(&self) -> bool {
        self.activity
            .as_ref()
            .is_none_or(|activity| *activity.borrow())
    }

    pub(super) fn has_concurrent_business(&self) -> Option<bool> {
        self.concurrent_business
            .as_ref()
            .map(|demand| *demand.borrow())
    }

    pub(super) fn business_active(&self) -> bool {
        self.business_activity
            .as_ref()
            .is_none_or(|activity| *activity.borrow())
    }
}

/// Signals between the member path actor and the enhanced UDP round owner.
#[cfg(not(wasm_browser))]
#[derive(Debug, Default)]
pub(crate) struct MemberUdpPathWork {
    pub(crate) needed: [watch::Sender<bool>; 2],
    pub(crate) running: [std::sync::Mutex<usize>; 2],
    pub(crate) unpaused: watch::Sender<u64>,
}

#[derive(Debug)]
pub(super) struct MemberPaths {
    pub(super) policy: MemberPathPolicy,
    #[cfg(not(wasm_browser))]
    pub(super) building: Option<crate::endpoint::member_fusion::building::BuildPermit>,
    #[cfg(not(wasm_browser))]
    pub(super) physical: Arc<
        std::sync::Mutex<
            std::collections::HashMap<
                crate::socket::binding_scope::BindingScope,
                (
                    crate::endpoint::member_fusion::physical::MemberPunching,
                    crate::socket::ObservationValidity,
                ),
            >,
        >,
    >,
    #[cfg(not(wasm_browser))]
    pub(super) probe_routes: Arc<
        std::sync::Mutex<
            FxHashMap<
                SocketAddr,
                (
                    crate::socket::binding_scope::BindingScope,
                    crate::socket::ObservationValidity,
                    u64,
                ),
            >,
        >,
    >,
    #[cfg(not(wasm_browser))]
    pub(super) building_events: tokio_util::sync::CancellationToken,
    #[cfg(not(wasm_browser))]
    pub(super) building_subscribed: bool,
    #[cfg(not(wasm_browser))]
    pub(super) restricted_contact: Option<Arc<AtomicBool>>,
    pub(super) udp_probes: MemberUdpProbes,
    pub(super) direct_split: DirectSplit,
    pub(super) response_deadlines: FxHashMap<SocketAddr, Instant>,
    pub(super) network_changed_at: FxHashMap<PathId, Instant>,
    pub(super) network_change_generation: u64,
    pub(super) new_path_probes: FxHashMap<PathId, (Instant, noq::PathProbe)>,
    pub(super) business_idle_since: Option<Instant>,
    pub(super) last_primary_switch: Option<Instant>,
    pub(super) direct_primary_stable_since: Option<(PathId, Instant)>,
}

impl MemberPaths {
    pub(super) fn new(policy: MemberPathPolicy) -> Self {
        let business_idle_since = (!policy.business_active()
            && !policy.has_concurrent_business().unwrap_or(false))
        .then(Instant::now);
        Self {
            policy,
            #[cfg(not(wasm_browser))]
            building: None,
            #[cfg(not(wasm_browser))]
            physical: Default::default(),
            #[cfg(not(wasm_browser))]
            probe_routes: Default::default(),
            #[cfg(not(wasm_browser))]
            building_events: Default::default(),
            #[cfg(not(wasm_browser))]
            building_subscribed: false,
            #[cfg(not(wasm_browser))]
            restricted_contact: None,
            udp_probes: MemberUdpProbes::default(),
            direct_split: DirectSplit::default(),
            response_deadlines: FxHashMap::default(),
            network_changed_at: FxHashMap::default(),
            network_change_generation: 0,
            new_path_probes: FxHashMap::default(),
            business_idle_since,
            last_primary_switch: None,
            direct_primary_stable_since: None,
        }
    }

    pub(super) fn refresh_idle(&mut self, now: Instant) {
        if self.policy.business_active() || self.policy.has_concurrent_business().unwrap_or(false) {
            self.business_idle_since = None;
        } else {
            self.business_idle_since.get_or_insert(now);
        }
    }

    pub(super) fn standby_recycle_ready(&self, now: Instant) -> bool {
        self.business_idle_since.is_some_and(|since| {
            now.saturating_duration_since(since) >= self.policy.standby_recycle_grace
        })
    }

    pub(super) fn next_standby_recycle_deadline(&self, now: Instant) -> Option<Instant> {
        let since = self.business_idle_since?;
        let deadline = since + self.policy.standby_recycle_grace;
        (deadline > now).then_some(deadline)
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn subscribe_building(
        &mut self,
        id: ConnId,
    ) -> Option<Pin<Box<dyn Stream<Item = ConnId> + Send + Sync>>> {
        let building = self.policy.building.as_ref()?;
        if self.building_subscribed {
            return None;
        }
        self.building_subscribed = true;
        let events = n0_future::stream::unfold(
            (building.subscribe(), self.building_events.clone()),
            move |(mut changed, cancelled)| async move {
                tokio::select! { biased;
                    _ = cancelled.cancelled() => None,
                    result = changed.changed() => { result.ok()?; Some((id, (changed, cancelled))) },
                }
            },
        );
        Some(Box::pin(events))
    }

    pub(super) fn allow_probes(&mut self, conn: &noq::Connection, peer: EndpointId) -> bool {
        #[cfg(not(wasm_browser))]
        if let Some(building) = &self.policy.building {
            if self.building.is_none() {
                self.building = building.try_acquire(peer);
            }
            self.gate_physical_probes(conn, peer);
            conn.set_nat_traversal_probes_permitted(self.building.is_some());
            return self.building.is_some();
        }
        let _ = (conn, peer);
        true
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn gate_physical_probes(&self, conn: &noq::Connection, peer: EndpointId) {
        let Some(building) = &self.policy.building else {
            return;
        };
        let endpoint = self.policy.physical_endpoint.clone();
        let physical = self.physical.clone();
        let routes = self.probe_routes.clone();
        let building = building.clone();
        conn.set_nat_traversal_probe_gate(Some(Arc::new(move |remote| {
            if netwatch::interfaces::is_excluded_virtual_ip(remote.ip()) {
                return false;
            }
            let Some(endpoint) = endpoint.upgrade() else {
                return false;
            };
            // Noq checks the gate while polling the original connection. Reuse the
            // destination's route only for the current network and exclusion epoch.
            let epoch = virtual_network_exclusion_epoch();
            let cached = routes
                .lock()
                .expect("ordinary probe routes")
                .get(&remote)
                .filter(|(_, validity, cached_epoch)| {
                    *cached_epoch == epoch && validity.is_current()
                })
                .map(|(scope, validity, _)| (scope.clone(), validity.clone()));
            let (scope, validity) = match cached {
                Some(route) => route,
                None => {
                    let Ok(route) = endpoint.udp_punching_scope_for(remote) else {
                        return false;
                    };
                    routes
                        .lock()
                        .expect("ordinary probe routes")
                        .insert(remote, (route.0.clone(), route.1.clone(), epoch));
                    route
                }
            };
            let mut leases = physical.lock().expect("ordinary probe physical leases");
            if leases
                .get(&scope)
                .is_some_and(|(_, validity)| validity.is_current())
            {
                return true;
            }
            leases.remove(&scope);
            if let Some(permit) = building.physical.try_acquire(scope.clone(), peer) {
                leases.insert(scope, (permit, validity));
                true
            } else {
                false
            }
        })));
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn update_probe_permit(
        &mut self,
        conn: &noq::Connection,
        paths: &FxHashMap<PathId, transports::PathBinding>,
        remote: &State,
        verified: &BTreeSet<SocketAddr>,
        now: Instant,
        healthy_return: bool,
        may_answer_balance_probe: bool,
    ) {
        if self.policy.building.is_none() {
            return;
        }

        self.response_deadlines
            .retain(|remote, deadline| now < *deadline && !verified.contains(remote));
        let waiting_for_peer =
            !self.response_deadlines.is_empty() || self.udp_probes.waiting_for_candidates(now);
        for (_, network) in conn.network_paths() {
            if let Some(binding) = remote.mapped_addrs.to_transport_tuple(&network)
                && let transports::Addr::Ip(remote) = binding.remote()
            {
                self.response_deadlines.remove(&remote);
            }
        }
        let validating = self
            .new_path_probes
            .values()
            .any(|(deadline, _)| now < *deadline)
            || conn.network_paths().iter().any(|(path_id, network)| {
                !paths.contains_key(path_id)
                    && conn
                        .path(*path_id)
                        .is_some_and(|path| path.status().is_ok())
                    && remote
                        .mapped_addrs
                        .to_transport_tuple(network)
                        .is_some_and(|binding| binding.is_ip())
            });
        // Snapshot Noq connection probe flags before locking `self.physical` so
        // lock ordering never inverts `gate_physical_probes` (which runs under
        // Noq's connection lock and then acquires `self.physical`).
        let family_active = [false, true].map(|ipv6| {
            !conn.nat_traversal_probes_paused(ipv6)
                && conn.nat_traversal_probes_pending_for_family(ipv6)
        });
        self.physical
            .lock()
            .expect("ordinary physical leases")
            .retain(|scope, _| family_active[usize::from(scope.is_ipv6())]);
        // The QUIC client owns the extra outbound probe. A server with the
        // same demand acquires its own budget only after the authenticated
        // off-path challenge actually arrives.
        let replying = may_answer_balance_probe
            && conn.member_response_pending(HOLEPUNCH_ATTEMPTS_INTERVAL, |remote| {
                self.policy.permits(transports::Addr::Ip(remote))
            });
        let in_flight =
            conn.nat_traversal_probes_pending() || waiting_for_peer || validating || replying;
        if !in_flight && self.building.is_some() {
            conn.stop_nat_traversal_probes();
            conn.set_nat_traversal_probes_permitted(false);
            self.building = None;
            self.physical
                .lock()
                .expect("ordinary physical leases")
                .clear();
        }
        if in_flight && !validating && (!healthy_return || replying || self.building.is_some()) {
            self.allow_probes(conn, remote.endpoint_id);
        }
        conn.set_nat_traversal_probes_permitted(self.building.is_some());
    }

    pub(super) fn evidence_after_network_change(
        &self,
        id: PathId,
        observed: impl FnOnce() -> Option<Instant>,
    ) -> bool {
        self.network_changed_at
            .get(&id)
            .is_none_or(|changed| observed().is_some_and(|observed| observed > *changed))
    }

    // A changed UDP binding must earn a new ACK on the original connection.
    // Until then it cannot remain the current path for a stream handoff.
    pub(super) fn ip_ack_survives_change(&self, id: PathId, conn: &noq::Connection) -> bool {
        self.evidence_after_network_change(id, || {
            conn.path_stats(id)
                .and_then(|stats| stats.acknowledgment)
                .map(|ack| ack.sent_at.into())
        })
    }

    pub(super) fn has_current_ack(&self, id: PathId, stats: &PathStats) -> bool {
        stats
            .acknowledgment
            .is_some_and(|ack| self.evidence_after_network_change(id, || Some(ack.sent_at.into())))
    }
}

#[cfg(not(wasm_browser))]
impl Drop for MemberPaths {
    fn drop(&mut self) {
        self.building_events.cancel();
        self.physical
            .lock()
            .expect("ordinary physical leases")
            .clear();
    }
}

impl RemoteStateActor {
    /// Handles [`RemoteStateMessage::AddConnection`].
    ///
    /// Error returns are fatal and kill the actor.
    pub(super) fn handle_msg_add_connection(
        &mut self,
        conn: noq::Connection,
        restricted: bool,
        tx: oneshot::Sender<PathStateReceiver>,
    ) {
        let (path_state_sender, path_state_receiver) = PathStateSender::new();
        self.state.metrics.num_conns_opened.inc();
        // Remove any conflicting stable_ids from the local state.
        let conn_id = ConnId(conn.stable_id());
        let scoped = self.state.mapped_addrs.clone();
        // Install retirement admission once. The actor only inserts into this
        // shared set, so every buffered send and inbound datagram sees current
        // revocations without retaining a predicate and snapshot per retirement.
        let retired_custom = Arc::new(RetiredCustomPaths::default());
        let retired = retired_custom.clone();
        #[cfg(feature = "miocube-test-hooks")]
        let retirement_work = Arc::new(RetirementFilterWork::default());
        #[cfg(feature = "miocube-test-hooks")]
        let work = retirement_work.clone();
        // Keep both Noq callbacks live: a lease can qualify or retire between
        // packet admission and ordinary-frame scheduling (including retries).
        conn.restrict_paths(move |addr| {
            #[cfg(feature = "miocube-test-hooks")]
            {
                work.packet_checks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                work.retirement_checks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            match scoped.to_transport_addr(addr) {
                Some(transports::Addr::Custom(custom)) => {
                    !retired.contains(&custom)
                        && scoped.permits_custom_connection(&custom, conn_id.0)
                }
                Some(transports::Addr::Ip(remote)) => !is_excluded_virtual_ip(remote.ip()),
                Some(_) => true,
                None => false,
            }
        });
        let data = self.state.mapped_addrs.clone();
        conn.restrict_application_data_paths(move |path| {
            match data.to_transport_addr(path.remote()) {
                Some(transports::Addr::Custom(custom)) => {
                    data.permits_custom_application_data(&custom, conn_id.0)
                }
                Some(transports::Addr::Ip(remote)) => {
                    !is_excluded_virtual_ip(remote.ip())
                        && !path.local_ip().is_some_and(is_excluded_virtual_ip)
                }
                Some(_) => true,
                None => false,
            }
        });
        self.connections.remove(&conn_id);

        #[cfg(not(wasm_browser))]
        {
            let pool = self.state.mapped_addrs.udp_socket_pool.clone();
            let addresses = self.state.mapped_addrs.clone();
            let remote = self.state.endpoint_id;
            conn.restrict_network_paths(move |path| {
                if matches!(addresses.to_transport_addr(path.remote()), Some(transports::Addr::Ip(addr))
                    if is_excluded_virtual_ip(addr.ip()) || path.local_ip().is_some_and(is_excluded_virtual_ip))
                {
                    return false;
                }
                path.local_socket_id()
                    .map(transports::LocalSocketId::from_noq)
                    .is_none_or(|id| {
                        pool.get(id).is_some_and(|socket| {
                            socket.remote == remote
                                && socket.connection_id == conn_id.0
                                && socket.is_pinned()
                        })
                    })
            });
        }

        // Hook up paths, NAT addresses and connection closed event streams.
        self.state
            .path_events
            .push(Box::pin(conn.path_events().map(move |evt| (conn_id, evt))));
        self.state.addr_events.push(Box::pin(
            conn.nat_traversal_updates().map(move |evt| (conn_id, evt)),
        ));
        self.state.connections_close.push(OnClosed::new(&conn));

        // Add local addrs to the connection
        if !restricted {
            let local_addrs = physical_candidates(self.state.local_candidates());
            let interfaces = self.state.interfaces_snapshot();
            update_qnt_candidates(&conn, &local_addrs, interfaces.as_ref(), None);
        }

        // Store the connection
        let conn_state = self
            .connections
            .entry(conn_id)
            .insert_entry(ConnectionState {
                connection_id: conn_id.0,
                observation_generation: conn.observation_generation(),
                mapped_addrs: self.state.mapped_addrs.clone(),
                handle: conn.weak_handle(),
                path_state: path_state_sender,
                paths: Default::default(),
                candidate_leases: Default::default(),
                suspect_paths: Default::default(),
                remote_path_status: Default::default(),
                remote_status_seq: 0,
                pending_stream_handoff: None,
                has_been_direct: false,
                purpose: if restricted {
                    ConnectionPurpose::Control
                } else {
                    ConnectionPurpose::Ordinary
                },
                allowed_data_custom_ids: BTreeSet::new(),
                custom_data_policy: false,
                relay_resource_policy: None,
                member_paths: None,
                retained_control_custom: None,
                retired_custom,
                #[cfg(feature = "miocube-test-hooks")]
                retirement_work,
                #[cfg(not(wasm_browser))]
                udp_sockets: Vec::new(),
            })
            .into_mut();

        // Store PathId(0), plus any multipath PathId > 0 that already finished
        // validation before `conn.path_events()` subscribed above.
        if let Some(path) = conn.path(PathId::ZERO) {
            let path_remote = self
                .state
                .register_and_configure_path(conn_id, conn_state, &path);

            if !restricted
                && let Some(path_remote) = path_remote
                && !path_remote.is_relay()
                && conn.side().is_client()
            {
                // We may have raced this with a relay address.  Try and add any
                // relay addresses we have back.
                let relays = self
                    .state
                    .paths
                    .addrs()
                    .filter(|addr| addr.is_relay())
                    .map(|addr| transports::PathBinding::from_remote(addr.clone()))
                    .collect::<Vec<_>>();
                for open_addr in relays {
                    let _ = self
                        .state
                        .open_path_on_conn(conn_id, conn_state, &conn, &open_addr, false);
                }
            }
        }
        for &(id, _) in &conn.network_paths() {
            if id != PathId::ZERO
                && !conn_state.paths.contains_key(&id)
                && let Some(path) = conn.path(id)
                && path.is_validated().unwrap_or(false)
            {
                Self::register_established_path(&mut self.state, conn_id, conn_state, &path);
            }
        }
        if !restricted {
            self.trigger_holepunching();
        }
        self.select_path();
        tx.send(path_state_receiver).ok();
    }

    /// Applies a coalesced network change to the live connections.
    pub(super) fn handle_msg_network_change(
        &mut self,
        is_major: bool,
        families: [bool; 2],
        #[cfg_attr(wasm_browser, allow(unused_variables))] unaffected_ips: Option<
            Arc<std::collections::HashSet<std::net::IpAddr>>,
        >,
    ) {
        // Ping all the paths so loss-detection starts ASAP.
        for conn in self.connections.values() {
            if let Some(noq_conn) = conn.handle.upgrade() {
                for (path_id, addr) in &conn.paths {
                    if let Some(path) = noq_conn.path(*path_id) {
                        // Ping the current path
                        if let Err(err) = path.ping() {
                            warn!(%err, %path_id, ?addr, "failed to ping path");
                        }
                    }
                }
            }
        }

        if is_major || families.iter().any(|changed| *changed) {
            let now = Instant::now();
            #[cfg(not(wasm_browser))]
            let interfaces = self.state.interfaces_snapshot();
            for state in self.connections.values_mut() {
                #[cfg(not(wasm_browser))]
                Self::evict_stale_physical_bypass_sockets(
                    state,
                    interfaces.as_ref(),
                    &mut self.state.pending_open_paths,
                );
                if let Some(member) = &mut state.member_paths {
                    #[cfg(not(wasm_browser))]
                    let valid_probes: std::collections::HashSet<_> = {
                        member
                            .physical
                            .lock()
                            .expect("ordinary physical leases")
                            .retain(|_, (_, validity)| validity.is_current());
                        let mut routes = member.probe_routes.lock().expect("ordinary probe routes");
                        let epoch = virtual_network_exclusion_epoch();
                        routes.retain(|_, (_, validity, cached_epoch)| {
                            *cached_epoch == epoch && validity.is_current()
                        });
                        routes.keys().copied().collect()
                    };
                    #[cfg(wasm_browser)]
                    let valid_probes = std::collections::HashSet::<SocketAddr>::new();
                    member.udp_probes.network_changed(families, &valid_probes);
                    member.response_deadlines.retain(|address, _| {
                        valid_probes.contains(address) || !families[usize::from(address.is_ipv6())]
                    });
                    let mut affected_paths = HashSet::new();
                    if let Some(conn) = state.handle.upgrade() {
                        for (id, path) in conn.network_paths() {
                            #[cfg(not(wasm_browser))]
                            let affected = crate::socket::network::path_is_affected(
                                &self.state.mapped_addrs,
                                path,
                                unaffected_ips.as_deref(),
                            );
                            #[cfg(wasm_browser)]
                            let affected = !matches!(
                                crate::socket::mapped_addrs::MultipathMappedAddr::from(
                                    path.remote()
                                ),
                                crate::socket::mapped_addrs::MultipathMappedAddr::Relay(_)
                            );
                            if affected {
                                member.network_changed_at.insert(id, now);
                                affected_paths.insert(id);
                            }
                        }
                    }
                    member.network_change_generation =
                        member.network_change_generation.wrapping_add(1);
                    member
                        .new_path_probes
                        .retain(|id, _| !affected_paths.contains(id));
                }
            }
            self.trigger_holepunching();
            self.select_path();
        }
    }

    pub(super) fn handle_connection_close(&mut self, conn_id: ConnId, closed: Closed) {
        event!(
            target: "iroh::_events::conn::closed",
            Level::DEBUG,
            %conn_id,
            remote_id = %self.state.endpoint_id.fmt_short(),
            reason=?closed.reason,
        );

        let mut abandoned_remotes = Vec::new();
        if let Some(conn_state) = self.connections.remove(&conn_id) {
            self.state.metrics.num_conns_closed.inc();
            if let Some(selector) = &self.state.connection_path_selector {
                selector.connection_closed(conn_state.observation_generation);
            }
            for binding in conn_state.paths.values() {
                let remote = binding.remote();
                if !abandoned_remotes.contains(&remote) {
                    abandoned_remotes.push(remote);
                }
            }
            conn_state.path_state.close(closed);
        }
        for remote in &abandoned_remotes {
            let still_referenced = self
                .connections
                .values()
                .any(|state| state.paths.values().any(|tuple| tuple.remote() == *remote));
            if !still_referenced {
                self.state.paths.abandoned_path(remote);
            }
            self.notify_abandoned_custom_if_unused(remote);
        }
        // A per-connection winner can disappear while another M is still open.
        // Recompute peer hints instead of retaining that retired association.
        self.select_path();
    }

    #[instrument(skip(self))]
    pub(super) fn handle_path_event(
        &mut self,
        conn_id: ConnId,
        event: Result<NoqPathEvent, noq::Lagged>,
    ) {
        let Some(conn_state) = self.connections.get_mut(&conn_id) else {
            trace!("event for removed connection");
            return;
        };
        let Some(conn) = conn_state.handle.upgrade() else {
            trace!("event for closed connection");
            return;
        };
        let Ok(event) = event else {
            warn!("missed path events; reconciling live connection paths");
            self.reconcile_path_events(conn_id, &conn);
            return;
        };
        trace!("path event");
        match event {
            NoqPathEvent::Established { id, .. } => {
                if let Some(path) = conn.path(id)
                    && Self::register_established_path(&mut self.state, conn_id, conn_state, &path)
                {
                    let established_private_lan_remote = conn_state.paths.get(&id).and_then(
                        |binding| match &binding.address {
                            transports::FourTuple::Ip { local, remote } => {
                                #[cfg(not(wasm_browser))]
                                let pinned_ifindex =
                                    conn_state.pinned_interface_index_for_binding(binding);
                                #[cfg(wasm_browser)]
                                let pinned_ifindex: Option<u32> = None;
                                let interfaces = self.state.interfaces_snapshot();
                                (member_udp::scope_with_routed_state(
                                    *local,
                                    pinned_ifindex,
                                    remote.ip(),
                                    interfaces.as_ref(),
                                ) == Some(netwatch::AddressScope::PrivateLan))
                                .then_some(*remote)
                            }
                            _ => None,
                        },
                    );
                    self.select_path();
                    self.update_member_udp(conn_id, false);
                    if let Some(remote) = established_private_lan_remote {
                        let siblings: Vec<ConnId> = self
                            .connections
                            .iter()
                            .filter_map(|(&other_id, other_state)| {
                                (other_id != conn_id && other_state.member_paths.is_some())
                                    .then_some(other_id)
                            })
                            .collect();
                        for sibling_id in siblings {
                            if let Some(member) = self
                                .connections
                                .get_mut(&sibling_id)
                                .and_then(|state| state.member_paths.as_mut())
                            {
                                member
                                    .udp_probes
                                    .notify_sibling_private_lan_established(remote);
                            }
                            self.update_member_udp(sibling_id, false);
                        }
                    }
                }
            }
            NoqPathEvent::Abandoned { id, reason, .. } => {
                let Some(network_path) = Self::remove_tracked_path(conn_state, id, &conn) else {
                    debug!(%id, "path not in path_id_map");
                    return;
                };
                self.mark_remote_path_unused(&network_path.remote());

                event!(
                    target: "iroh::_events::path::abandoned",
                    Level::DEBUG,
                    remote = %self.state.endpoint_id.fmt_short(),
                    %conn_id,
                    path_id = %id,
                    %network_path,
                    ?reason
                );

                self.select_path();
                self.update_member_udp(conn_id, false);
            }
            NoqPathEvent::Discarded { id, path_stats, .. } => {
                trace!(%id, ?path_stats, "path discarded");
                #[cfg(not(wasm_browser))]
                Self::release_discarded_sockets(conn_state, &conn.network_paths());
            }
            NoqPathEvent::ReturnConfirmed { .. } => {
                self.select_path();
                self.update_member_udp(conn_id, false);
            }
            NoqPathEvent::Migrated { .. } => {
                let replaced = Self::refresh_live_path_bindings(
                    &self.state.mapped_addrs,
                    conn_state,
                    &conn,
                    true,
                    true,
                );
                for old_remote in replaced {
                    self.mark_remote_path_unused(&old_remote);
                }
                self.select_path();
                self.update_member_udp(conn_id, false);
            }
            NoqPathEvent::RemoteStatus { id, status, .. } => {
                // After a lag the remaining events can predate our live snapshot.
                if conn.path(id).and_then(|path| path.remote_status()) == Some(status) {
                    conn_state.record_remote_status(id, status);
                    if conn_state.member_paths.is_some() {
                        self.select_path();
                    }
                }
            }
            NoqPathEvent::ObservedAddr { .. } => {
                // Nothing to do for these events.
            }
            _ => {
                // We expect to keep noq and iroh in sync in all test setups, but in production it's totally possible
                // that iroh itself is linked against a newer version of noq with additional events we don't yet
                // know how to handle.
                #[cfg(test)]
                panic!("Unhandled path event: {event:?}");
            }
        }
    }

    fn register_established_path(
        state: &mut State,
        conn_id: ConnId,
        conn_state: &mut ConnectionState,
        path: &noq::Path,
    ) -> bool {
        let path_id = path.id();
        if conn_state.paths.contains_key(&path_id) {
            return false;
        }
        let binding = state.register_and_configure_path(conn_id, conn_state, path);
        if std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some()
            && let Some(binding) = &binding
            && matches!(binding.remote(), transports::Addr::Ip(addr) if addr.ip().to_canonical().is_ipv6())
        {
            eprintln!(
                "PEER_IPV6 actor-path-established stable_id={} purpose={:?} path_id={path_id} binding={binding:?}",
                conn_id.0, conn_state.purpose,
            );
        }
        let member_return_path = binding
            .as_ref()
            .is_some_and(|binding| conn_state.is_member_managed_path(binding));
        if let (Some(member), Some(binding)) = (&mut conn_state.member_paths, binding) {
            if member_return_path {
                // Keep the new carrier's qualification ACKs on its own binding.
                // Either side can release when its new path becomes Available.
                if let Ok(probe) = path.start_return_path_probe() {
                    let interval = state
                        .reevaluation_interval
                        .unwrap_or(MEMBER_REEVALUATION_INTERVAL);
                    let budget = new_path_probe_budget(
                        binding.is_ip(),
                        interval,
                        path.stats().probe_timeout,
                    );
                    member
                        .new_path_probes
                        .insert(path_id, (Instant::now() + budget, probe));
                }
            } else {
                let _ = path.ping();
            }
        }
        conn_state.paths.contains_key(&path_id)
    }

    fn remove_tracked_path(
        conn_state: &mut ConnectionState,
        id: PathId,
        conn: &noq::Connection,
    ) -> Option<transports::PathBinding> {
        let binding = conn_state.remove_path(&id, conn)?;
        if let Some(member) = &mut conn_state.member_paths
            && let transports::Addr::Ip(remote) = binding.remote()
        {
            member.response_deadlines.remove(&remote);
        }
        Some(binding)
    }

    fn mark_remote_path_unused(&mut self, remote: &transports::Addr) {
        if !self
            .connections
            .values()
            .any(|state| state.paths.values().any(|tuple| tuple.remote() == *remote))
        {
            self.state.paths.abandoned_path(remote);
            self.notify_abandoned_custom_if_unused(remote);
        }
    }

    fn reconcile_path_events(&mut self, conn_id: ConnId, conn: &noq::Connection) {
        let Some(conn_state) = self.connections.get_mut(&conn_id) else {
            return;
        };
        let network_paths = conn.network_paths();
        let unavailable = conn_state
            .paths
            .keys()
            .copied()
            .filter(|id| conn.path(*id).is_none())
            .collect::<Vec<_>>();
        let mut abandoned = Vec::new();
        for id in unavailable {
            if let Some(binding) = Self::remove_tracked_path(conn_state, id, conn) {
                let remote = binding.remote();
                if !abandoned.contains(&remote) {
                    abandoned.push(remote);
                }
            }
        }
        for &(id, binding) in &network_paths {
            let Some(path) = conn.path(id) else {
                continue;
            };
            if !conn_state.paths.contains_key(&id) {
                // network_paths also includes paths still opening. A fresh
                // confirmation can be queued only for a validated live binding.
                if path
                    .start_confirmation(
                        binding,
                        new_path_probe_budget(
                            self.state
                                .mapped_addrs
                                .to_transport_tuple(&binding)
                                .is_some_and(|binding| binding.is_ip()),
                            self.state
                                .reevaluation_interval
                                .unwrap_or(MEMBER_REEVALUATION_INTERVAL),
                            path.stats().probe_timeout,
                        ),
                    )
                    .is_ok()
                {
                    Self::register_established_path(&mut self.state, conn_id, conn_state, &path);
                }
            } else if let Some(status) = path.remote_status()
                && conn_state.remote_path_status.get(&id).map(|(old, _)| *old) != Some(status)
            {
                conn_state.record_remote_status(id, status);
            }
        }

        #[cfg(not(wasm_browser))]
        Self::release_discarded_sockets(conn_state, &network_paths);
        for remote in abandoned {
            self.mark_remote_path_unused(&remote);
        }
        // ReturnConfirmed can also be one of the missed events.
        self.select_path();
        self.update_member_udp(conn_id, false);
    }

    #[cfg(not(wasm_browser))]
    fn evict_stale_physical_bypass_sockets(
        conn_state: &mut ConnectionState,
        interfaces: Option<&netwatch::interfaces::State>,
        pending_open_paths: &mut VecDeque<transports::PathBinding>,
    ) {
        if !conn_state.udp_sockets.iter().any(|s| s.physical_bypass) {
            return;
        }
        let conn = conn_state.handle.upgrade();
        let network_paths = conn
            .as_ref()
            .map(|conn| conn.network_paths())
            .unwrap_or_default();
        let live_path_sockets: BTreeSet<transports::LocalSocketId> = network_paths
            .iter()
            .filter_map(|(_, path)| {
                path.local_socket_id()
                    .map(transports::LocalSocketId::from_noq)
            })
            .collect();
        let mut evicted_ids = BTreeSet::new();
        for socket in &conn_state.udp_sockets {
            if !socket.physical_bypass {
                continue;
            }
            let has_live_or_pending_path = live_path_sockets.contains(&socket.id)
                || pending_open_paths.iter().any(|binding| {
                    binding
                        .local_socket
                        .map(transports::LocalSocketId::from_noq)
                        == Some(socket.id)
                });
            let interface_ok = physical_bypass_interface_valid(
                socket.pinned_interface_index(),
                socket.binding().local_addr.ip(),
                socket.is_live(),
                interfaces,
            );
            if !interface_ok || !has_live_or_pending_path {
                evicted_ids.insert(socket.id);
            }
        }
        if evicted_ids.is_empty() {
            return;
        }
        if let Some(conn) = conn.as_ref() {
            for (path_id, network_path) in &network_paths {
                if network_path
                    .local_socket_id()
                    .map(transports::LocalSocketId::from_noq)
                    .is_some_and(|sock_id| evicted_ids.contains(&sock_id))
                    && let Some(path) = conn.path(*path_id)
                {
                    let _ = path.close();
                }
            }
        }
        pending_open_paths.retain(|binding| {
            binding
                .local_socket
                .map(transports::LocalSocketId::from_noq)
                .is_none_or(|sock_id| !evicted_ids.contains(&sock_id))
        });
        conn_state
            .udp_sockets
            .retain(|socket| !evicted_ids.contains(&socket.id));
        debug!(
            connection_id = conn_state.connection_id,
            evicted = evicted_ids.len(),
            "evicted stale physical-bypass UDP pool sockets on network change"
        );
    }

    #[cfg(not(wasm_browser))]
    fn release_discarded_sockets(
        conn_state: &mut ConnectionState,
        network_paths: &[(PathId, noq_proto::FourTuple)],
    ) {
        // Draining paths still own their physical binding until discarded.
        // Keep connection-owned physical-bypass PoolSockets alive across timed-out
        // unpunched probes on member connections so their QNT-advertised local port
        // remains open for peer punches and bounded PrivateLan upgrade retries
        // (reclaimed on PrivateLan validation, network change, or connection close).
        let keep_physical_bypass = conn_state.member_paths.is_some();
        let live_bindings = network_paths
            .iter()
            .filter_map(|(_, path)| {
                path.local_socket_id()
                    .map(transports::LocalSocketId::from_noq)
            })
            .collect::<BTreeSet<_>>();
        conn_state.udp_sockets.retain(|socket| {
            !socket.has_used_path()
                || live_bindings.contains(&socket.id)
                || (keep_physical_bypass && socket.physical_bypass && socket.is_live())
        });
    }

    /// Selects the preferred path by invoking the configured [`PathSelector`].
    ///
    /// Legacy selectors run once over the peer aggregate. Explicit connection
    /// selectors run later, once for each live connection's qualified paths.
    #[instrument(skip_all)]
    pub(super) fn select_path(&mut self) {
        let mut replaced_remotes = Vec::new();
        for state in self.connections.values_mut() {
            if let Some(conn) = state
                .handle
                .upgrade()
                .filter(|conn| conn.close_reason().is_none())
            {
                for remote in Self::refresh_live_path_bindings(
                    &self.state.mapped_addrs,
                    state,
                    &conn,
                    true,
                    false,
                ) {
                    if !replaced_remotes.contains(&remote) {
                        replaced_remotes.push(remote);
                    }
                }
            }
        }
        for old_remote in replaced_remotes {
            self.mark_remote_path_unused(&old_remote);
        }
        self.retire_unavailable_custom_paths();
        if self.state.connection_path_selector.is_some() {
            // An explicit connection-scoped selector owns path routing; do not run
            // the legacy peer-aggregate PathSelector alongside it.
            self.state.selected_path = None;
            self.apply_selected_path();
            return;
        }
        let interfaces = self.state.interfaces_snapshot();
        let current_path = self.state.selected_path.as_ref();
        let selected_addr = {
            let ctx =
                PathSelectionContext::new(current_path, &self.connections, interfaces.as_ref());
            self.state.path_selector.select(&ctx).selected().cloned()
        };

        if let Some(addr) = selected_addr
            && self.state.selected_path.as_ref() != Some(&addr)
        {
            let prev_remote = self.state.selected_path.replace(addr.clone());
            event!(
                target: "iroh::_events::path::selected",
                Level::DEBUG,
                remote = %self.state.endpoint_id.fmt_short(),
                network_path = %addr,
                prev_network_path = %prev_remote.map(|p| format!("{p}")).unwrap_or("None".to_string()),
            );
        } else if !self.connections.values().any(|state| {
            state.purpose != ConnectionPurpose::Control
                && state.paths.values().any(|path| {
                    Some(path) == self.state.selected_path.as_ref() && state.may_select(path)
                })
        }) {
            self.state.selected_path = None;
        }

        self.apply_selected_path();
    }

    /// Applies connection-local selection to noq, retaining a qualified peer
    /// candidate only as a hint for ordinary data connections.
    ///
    /// Iterates over all connections and applies the selected path as follows:
    /// - Closes non-selected IP paths (but keeps one IP path open still)
    /// - Sets all non-selected paths to [`PathStatus::Backup`]
    /// - Opens the selected path if it does not exist on the connection
    /// - Sets the selected path to [`PathStatus::Available`]
    pub(super) fn apply_selected_path(&mut self) {
        let now = Instant::now();
        let interfaces = self.state.interfaces_snapshot();
        let local_reflexive_ips = self.state.local_reflexive_ips();
        let health_interval = self
            .state
            .reevaluation_interval
            .filter(|_| self.state.uses_path_health);
        for (conn_id, conn_state) in self.connections.iter_mut() {
            let Some(conn) = conn_state
                .handle
                .upgrade()
                .filter(|conn| conn.close_reason().is_none())
            else {
                continue;
            };
            // Share only a qualified ordinary data candidate. A restricted
            // exchange must keep its own paths while it negotiates admission.
            if conn_state.purpose == ConnectionPurpose::Ordinary
                && conn_state.member_paths.is_none()
                && let Some(selected) = self.state.selected_path.clone()
                && conn_state.may_select(&selected)
                && !conn_state.requires_path_ack(&selected)
            {
                let _ = self
                    .state
                    .open_path_on_conn(*conn_id, conn_state, &conn, &selected, false);
            }
            let Some(routing) = ConnectionRouting::for_connection(conn_state).select(
                conn_state,
                &conn,
                self.state.selected_path.as_ref(),
                self.state.connection_path_selector.as_ref(),
                interfaces.as_ref(),
                Some(&local_reflexive_ips),
                now,
                health_interval,
                self.state.reevaluation_interval,
            ) else {
                continue;
            };
            let selected_for_conn = routing.selected;
            let selected_scope = selected_for_conn
                .and_then(|sel| conn_state.paths.get(&sel))
                .and_then(|binding| match &binding.address {
                    transports::FourTuple::Ip { local, remote } => {
                        #[cfg(not(wasm_browser))]
                        let pinned_ifindex = conn_state.pinned_interface_index_for_binding(binding);
                        #[cfg(wasm_browser)]
                        let pinned_ifindex: Option<u32> = None;
                        member_udp::scope_with_routed_state(
                            *local,
                            pinned_ifindex,
                            remote.ip(),
                            interfaces.as_ref(),
                        )
                    }
                    _ => None,
                });
            let handoff = routing.handoff(conn_state);
            let mut activated = false;
            // Closed paths stay registered until QUIC reports abandonment.
            // Track both total open paths (never violate noq's `LastOpenPath`)
            // and IP paths (a suspect path must not close the last healthy IP).
            let mut remaining_open_paths = 0usize;
            let mut remaining_ip_paths = 0usize;
            let mut healthy_ip_paths = 0usize;
            for (id, binding) in &conn_state.paths {
                if !conn_state.forbids(binding) && conn.path(*id).is_some() {
                    remaining_open_paths += 1;
                    if binding.is_ip() {
                        remaining_ip_paths += 1;
                        if !conn_state.suspect_paths.contains_key(id) {
                            healthy_ip_paths += 1;
                        }
                    }
                }
            }
            for (path_id, path_fourtuple) in conn_state.paths.iter() {
                let Some(path) = conn.path(*path_id) else {
                    continue;
                };
                if (conn_state.purpose == ConnectionPurpose::Data
                    && (path_fourtuple.is_custom() || path_fourtuple.is_relay()))
                    || conn_state.forbids(path_fourtuple)
                {
                    if path.close().is_ok() {
                        remaining_open_paths = remaining_open_paths.saturating_sub(1);
                    }
                    continue;
                }

                // Keep paths with business or validation work. A healthy
                // direct standby or stabilized P0 Direct primary only needs
                // its selected binding plus any active split-stream paths.
                let keep_member_path = routing.keep_path(
                    conn_state,
                    &conn,
                    *path_id,
                    path_fourtuple,
                    &path.stats(),
                    now,
                );
                // Keep a health-demoted original binding until it proves recovery
                // or QUIC retires it.
                //
                // Secondary direct IP paths, idle direct custom (TCP) paths, and
                // redundant relay / member-relay QUIC subflows (after P0 Direct
                // primary stabilization) are closed by the client only, to avoid
                // the client and server racing to abandon the last open path.
                let suspect = conn_state.suspect_paths.get(path_id);
                let healthy = suspect.is_none();
                let close_idle_direct_custom =
                    routing.should_recycle_direct_custom(conn_state, path_fourtuple);
                let close_redundant_relay =
                    routing.should_recycle_redundant_relay(conn_state, *path_id, path_fourtuple);
                let has_candidate_lease = conn_state
                    .candidate_leases
                    .lock()
                    .expect("candidate leases")
                    .get(path_id)
                    .is_some_and(|lease| lease.strong_count() > 0);
                let (should_close, close_secondary_ip) = should_close_redundant_path(
                    conn.side().is_client(),
                    path_fourtuple,
                    remaining_open_paths,
                    remaining_ip_paths,
                    healthy_ip_paths,
                    close_idle_direct_custom,
                    close_redundant_relay,
                    keep_member_path,
                    has_candidate_lease,
                    handoff == Some(*path_id),
                    suspect,
                    selected_for_conn.is_some(),
                    routing.is_selected(conn_state, *path_id, path_fourtuple),
                );
                if should_close {
                    trace!(
                        ?path_fourtuple,
                        %conn_id,
                        %path_id,
                        close_secondary_ip,
                        close_redundant_relay,
                        "closing redundant path"
                    );
                    if std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some()
                        && matches!(path_fourtuple.remote(), transports::Addr::Ip(addr) if addr.ip().to_canonical().is_ipv6())
                    {
                        let stats = path.stats();
                        eprintln!(
                            "PEER_IPV6 actor-path-close stable_id={} path_id={path_id} selected={selected_for_conn:?} rtt={:?} has_ack={}",
                            conn_id.0,
                            stats.rtt,
                            stats.acknowledgment.is_some(),
                        );
                    }
                    match path.close() {
                        Err(noq_proto::ClosePathError::MultipathNotNegotiated) => {
                            error!("multipath not negotiated");
                        }
                        Err(noq_proto::ClosePathError::LastOpenPath) => {
                            error!("could not close last open path");
                        }
                        Ok(()) | Err(noq_proto::ClosePathError::ClosedPath) => {
                            remaining_open_paths = remaining_open_paths.saturating_sub(1);
                            if close_secondary_ip {
                                remaining_ip_paths -= 1;
                                if healthy {
                                    healthy_ip_paths -= 1;
                                }
                                if let transports::FourTuple::Ip { local, remote } =
                                    &path_fourtuple.address
                                {
                                    #[cfg(not(wasm_browser))]
                                    let pinned_ifindex = conn_state
                                        .pinned_interface_index_for_binding(path_fourtuple);
                                    #[cfg(wasm_browser)]
                                    let pinned_ifindex: Option<u32> = None;
                                    if let Some(member) = &mut conn_state.member_paths {
                                        let closed_scope = member_udp::scope_with_routed_state(
                                            *local,
                                            pinned_ifindex,
                                            remote.ip(),
                                            interfaces.as_ref(),
                                        );
                                        let scope_mismatch = secondary_close_is_scope_mismatch(
                                            selected_scope,
                                            closed_scope,
                                        );
                                        member.udp_probes.secondary_closed(
                                            *remote,
                                            scope_mismatch,
                                            now,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                // Set path status once a primary path is selected: the selected path
                // becomes Available and all other paths become Backup.
                if selected_for_conn.is_some() {
                    let status = if routing.is_selected(conn_state, *path_id, path_fourtuple) {
                        PathStatus::Available
                    } else {
                        PathStatus::Backup
                    };
                    if path.set_status(status).is_ok() && status == PathStatus::Available {
                        activated = true;
                    }
                }
            }

            routing.finish(conn_state, &conn, *conn_id, activated, handoff, now);
        }
    }
}

impl State {
    /// Register a path with our state and configure path-specific settings.
    ///
    /// This inserts the path in the [`ConnectionState`] and [`Self::paths`].
    ///
    /// It configures the path with the correct path status (see [`Self::set_path_status`]),
    /// and applies path-type-specific settings:
    /// Relay and member-relay paths get a longer idle timeout to accommodate transparent
    /// reconnection by the relay actor (see [`RELAY_PATH_MAX_IDLE_TIMEOUT`]).
    pub(super) fn register_and_configure_path(
        &mut self,
        conn_id: ConnId,
        conn_state: &mut ConnectionState,
        path: &noq::Path,
    ) -> Option<transports::PathBinding> {
        let network_path = self
            .mapped_addrs
            .to_transport_tuple(&path.network_path().ok()?)?;
        if excluded_remote_path(&network_path) {
            let _ = path.close();
            return None;
        }
        event!(
            target: "iroh::_events::path::open",
            Level::DEBUG,
            remote = %self.endpoint_id.fmt_short(),
            %conn_id,
            path_id=%path.id(),
            %network_path,
        );
        conn_state.add_open_path(network_path.clone(), path.id(), &self.metrics);
        if let transports::Addr::Custom(addr) = network_path.remote() {
            self.mapped_addrs.notify_custom_path_associated(&addr);
        }
        if !conn_state.remote_path_status.contains_key(&path.id())
            && let Some(remote_status) = path.remote_status()
        {
            conn_state.record_remote_status(path.id(), remote_status);
        }
        if conn_state.should_use_relay_idle_timeout(&network_path)
            && let Err(e) = path.set_max_idle_timeout(Some(RELAY_PATH_MAX_IDLE_TIMEOUT))
        {
            debug!(?e, "failed to set relay path idle timeout");
        }

        if conn_state.member_paths.is_none() && self.connection_path_selector.is_none() {
            self.set_path_status(conn_id, path, &network_path);
        }
        // A traversal pool socket is owned by this connection. Its remote
        // destination cannot become a peer-wide bootstrap candidate: a new
        // connection would be rejected by the remote socket's owner filter.
        if !network_path.is_connection_bound_udp() {
            self.paths
                .insert_open_path(network_path.remote(), Source::Connection);
        }
        Some(network_path)
    }

    pub(super) fn open_path_on_conn(
        &mut self,
        conn_id: ConnId,
        conn_state: &ConnectionState,
        conn: &noq::Connection,
        open_4tuple: &transports::PathBinding,
        explicit_request: bool,
    ) -> Result<(), &'static str> {
        self.open_path_inner(
            conn_id,
            conn_state,
            conn,
            open_4tuple,
            explicit_request,
            false,
        )
        .map(|_| ())
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionContext<'a> {
    /// Iterator over candidate paths.
    ///
    /// Connection-local evaluation includes only that connection's qualified
    /// paths. Peer-hint evaluation can include the same address on multiple
    /// ordinary connections; selectors can aggregate these as appropriate.
    pub fn paths(&self) -> Box<dyn Iterator<Item = PathSelectionData<'a>> + '_> {
        match &self.source {
            PathsSource::Live(connections) => Box::new(
                connections
                    .values()
                    .filter(|state| state.purpose != ConnectionPurpose::Control)
                    .filter_map(|state| {
                        state
                            .handle
                            .upgrade()
                            .filter(|conn| conn.close_reason().is_none())
                            .map(|conn| (state, conn))
                    })
                    .flat_map(|(state, conn)| {
                        state
                            .paths
                            .iter()
                            .filter({
                                let conn = conn.clone();
                                move |(id, addr)| {
                                    state.may_select(addr)
                                        && (!state.requires_path_ack(addr)
                                            || conn.path_stats(**id).is_some_and(|stats| {
                                                stats.acknowledgment.is_some()
                                            }))
                                }
                            })
                            .map(move |(path_id, addr)| {
                                PathSelectionData::live(
                                    addr,
                                    *path_id,
                                    conn.clone(),
                                    false,
                                    state.remote_path_status.get(path_id).copied(),
                                )
                            })
                    }),
            ),
            PathsSource::Connection(state) => Box::new(
                state
                    .handle
                    .upgrade()
                    .filter(|conn| conn.close_reason().is_none())
                    .into_iter()
                    .flat_map(move |conn| {
                        state.paths.iter().filter_map(move |(id, addr)| {
                            let suspect = state.suspect_paths.contains_key(id);
                            if let Some(member) = &state.member_paths {
                                let current = state.path_state.selected_id() == Some(*id);
                                let current_suspect =
                                    state.path_state.selected_id().is_none_or(|current| {
                                        state.suspect_paths.contains_key(&current)
                                    });
                                let flags = member_selection_flags(
                                    &member.policy,
                                    addr,
                                    current,
                                    current_suspect,
                                    state.path_state.selected_id().is_some(),
                                    state.purpose == ConnectionPurpose::Ordinary,
                                );
                                let confirmed = (flags.needs_response
                                    || flags.may_use_tcp_confirmation)
                                    && (!flags.may_use_tcp_confirmation || !suspect)
                                    && self.health_window.is_some_and(|(now, interval)| {
                                        conn.path(*id).is_some_and(|path| {
                                            let stats = path.stats();
                                            let window =
                                                fresh_ack_window(interval, stats.probe_timeout);
                                            let proof = if flags.needs_response {
                                                path.return_evidence()
                                            } else {
                                                path.confirmation()
                                            };
                                            state
                                                .recent_binding_evidence(addr, proof, now, window)
                                                .is_some_and(|received| {
                                                    !flags.may_use_tcp_confirmation
                                                        || member.evidence_after_network_change(
                                                            *id,
                                                            || Some(received),
                                                        )
                                                })
                                        })
                                    });
                                let path_stats = conn.path_stats(*id);
                                // An already-selected, non-suspect primary TCP path that holds an
                                // ACK from the current network epoch must not be evicted purely
                                // because it was idle between keepalive pings; real stalls mark
                                // the path `suspect` and fail over immediately.
                                let current_tcp_healthy_idle = current
                                    && !suspect
                                    && state.requires_path_ack(addr)
                                    && path_stats.as_ref().is_some_and(|stats| {
                                        stats.acknowledgment.is_some()
                                            && member.has_current_ack(*id, stats)
                                    });
                                if !member_selection_admitted(
                                    flags,
                                    addr,
                                    current,
                                    current_suspect,
                                    suspect,
                                    state.requires_path_ack(addr),
                                    confirmed,
                                    !addr.is_ip() || member.ip_ack_survives_change(*id, &conn),
                                    current_tcp_healthy_idle,
                                    path_stats
                                        .as_ref()
                                        .is_some_and(|stats| self.has_fresh_ack(stats)),
                                ) {
                                    return None;
                                }
                            }
                            (state.may_select(addr) && conn.path(*id).is_some()).then(|| {
                                PathSelectionData::live(
                                    addr,
                                    *id,
                                    conn.clone(),
                                    suspect,
                                    state.remote_path_status.get(id).copied(),
                                )
                            })
                        })
                    }),
            ),
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            PathsSource::Test { paths, .. } => Box::new(paths.iter().cloned()),
        }
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl PathSelection {
    /// Appends a qualified direct path to the member stream-distribution set.
    pub fn push_stream_path(&mut self, path: &PathSelectionData<'_>) {
        if let Some(id) = path.original_id()
            && !self.stream_paths.contains(&id)
        {
            self.stream_paths.push(id);
        }
    }

    pub(super) fn for_connection(
        &self,
        state: &ConnectionState,
        conn: &noq::Connection,
    ) -> Option<PathId> {
        if state.member_paths.is_none() {
            let selected = self.selected()?;
            return state.paths.iter().find_map(|(id, path)| {
                (path == selected && state.path_is_qualified(*id, conn)).then_some(*id)
            });
        }
        let (owner, id) = self.original?;
        (owner == state.connection_id
            && state.paths.get(&id) == self.selected()
            && state.path_is_qualified(id, conn))
        .then_some(id)
    }
}

/// One monotonic retirement set shared by the actor and its packet predicate.
/// Keep guards inside these methods: no Noq call runs while holding a writer.
#[derive(Debug, Default)]
pub(super) struct RetiredCustomPaths {
    pub(super) addresses: std::sync::RwLock<HashSet<iroh_base::CustomAddr>>,
    pub(super) allowlist_only: std::sync::atomic::AtomicBool,
}

impl RetiredCustomPaths {
    pub(super) fn insert(&self, address: iroh_base::CustomAddr) -> bool {
        self.addresses
            .write()
            .expect("retired custom paths")
            .insert(address)
    }

    pub(super) fn contains(&self, address: &iroh_base::CustomAddr) -> bool {
        self.addresses
            .read()
            .expect("retired custom paths")
            .contains(address)
    }

    pub(super) fn restrict_to_allowed_ids(&self) {
        self.allowlist_only
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn allows_exact_grant(&self) -> bool {
        !self
            .allowlist_only
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(super) fn len(&self) -> usize {
        self.addresses.read().expect("retired custom paths").len()
    }
}

#[cfg(feature = "miocube-test-hooks")]
#[derive(Debug, Default)]
pub(super) struct RetirementFilterWork {
    pub(super) packet_checks: std::sync::atomic::AtomicU64,
    pub(super) retirement_checks: std::sync::atomic::AtomicU64,
}

#[derive(Debug)]
pub(super) struct SuspectPath {
    /// The episode ends once a packet sent later on this path is acknowledged.
    pub(super) detected_at: Instant,
    pub(super) retained_for_recovery: bool,
}

impl SuspectPath {
    pub(super) fn new(detected_at: Instant) -> Self {
        Self {
            detected_at,
            retained_for_recovery: false,
        }
    }
}

#[cfg(not(wasm_browser))]
#[derive(Debug)]
pub(super) struct ConnectionSocket {
    pub(super) socket: Arc<transports::PoolSocket>,
    pub(super) physical_bypass: bool,
}
#[cfg(not(wasm_browser))]
impl std::ops::Deref for ConnectionSocket {
    type Target = transports::PoolSocket;
    fn deref(&self) -> &Self::Target {
        &self.socket
    }
}
#[cfg(not(wasm_browser))]
impl Drop for ConnectionSocket {
    fn drop(&mut self) {
        self.socket.close();
    }
}

#[cfg(not(wasm_browser))]
fn physical_bypass_interface_valid(
    pinned_interface_index: Option<u32>,
    bound_ip: IpAddr,
    is_live: bool,
    interfaces: Option<&netwatch::interfaces::State>,
) -> bool {
    if !is_live {
        return false;
    }
    let Some(if_idx) = pinned_interface_index.filter(|&idx| idx != 0) else {
        return false;
    };
    let Some(interfaces) = interfaces else {
        return false;
    };
    let bound_ip = bound_ip.to_canonical();
    let is_ipv6 = bound_ip.is_ipv6();
    interfaces.interfaces.values().any(|iface| {
        iface.index() == if_idx
            && iface.is_up()
            && !iface.is_tunnel()
            && !netwatch::interfaces::is_excluded_virtual_interface(iface)
            && iface.addrs().any(|net| {
                let addr = net.addr().to_canonical();
                addr.is_ipv6() == is_ipv6
                    && netwatch::interfaces::is_advertisable_ip(addr)
                    && !is_excluded_virtual_ip(addr)
                    && (bound_ip.is_unspecified() || addr == bound_ip)
            })
    })
}

#[cfg(all(test, not(wasm_browser)))]
#[test]
fn physical_bypass_interface_valid_evicts_down_tunnel_or_readdressed_nic() {
    use netwatch::interfaces::{Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State};
    use std::net::Ipv4Addr;

    let wifi_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 5, 165));
    let new_wifi_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 10, 20));
    let state = State::from_interfaces(
        vec![
            Interface::from_spec(InterfaceSpec {
                name: "wifi0".to_string(),
                index: 12,
                is_up: true,
                addrs: vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap())],
                kind: InterfaceKind::Regular,
                is_default_route: true,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "eth0".to_string(),
                index: 13,
                is_up: false,
                addrs: vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(10, 0, 0, 5), 24).unwrap())],
                kind: InterfaceKind::Regular,
                ..Default::default()
            }),
            Interface::from_spec(InterfaceSpec {
                name: "tailscale0".to_string(),
                index: 14,
                is_up: true,
                addrs: vec![IpNet::V4(Ipv4Net::new(Ipv4Addr::new(100, 64, 0, 5), 32).unwrap())],
                kind: InterfaceKind::Tunnel,
                ..Default::default()
            }),
        ],
        Some("wifi0".to_string()),
    );

    assert!(physical_bypass_interface_valid(
        Some(12),
        wifi_ip,
        true,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        Some(12),
        wifi_ip,
        false,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        None,
        wifi_ip,
        true,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        Some(99),
        wifi_ip,
        true,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        Some(12),
        new_wifi_ip,
        true,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        Some(13),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        true,
        Some(&state),
    ));
    assert!(!physical_bypass_interface_valid(
        Some(14),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 5)),
        true,
        Some(&state),
    ));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConnectionPurpose {
    Ordinary,
    /// Only a control ALPN is available; no automatic candidates or data.
    Control,
    /// Custom paths are forbidden by the per-connection packet gate.
    Data,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PathHealthEval {
    progress: bool,
    member_direct: bool,
    stalled: bool,
}

fn evaluate_member_path_health(
    member_managed: bool,
    member_direct: bool,
    confirmation_received: Option<Instant>,
    ack_pending_since: Option<Instant>,
    last_ack_received_at: Option<Instant>,
    probe_timeout: Duration,
    now: Instant,
    interval: Duration,
) -> PathHealthEval {
    let progress = member_managed
        && confirmation_received.is_some_and(|received| {
            now.saturating_duration_since(received) < interval.max(2 * probe_timeout)
                && ack_pending_since.is_none_or(|pending| pending <= received)
        });
    let stall_interval = if member_direct {
        interval.max(MEMBER_DIRECT_ACK_STALL_MIN)
    } else {
        interval
    };
    let stall_window = stall_interval.max(2 * probe_timeout);
    // ADR-0019 / ADR-0026: On an active P0 Direct path, transient RTT spikes or
    // congestion bursts while ACKs are still advancing within `stall_window`
    // MUST NOT count as a send-side stall. Only sustained unacknowledged flight
    // with no fresh ACK progress for >= `stall_window` (>= 1.8s) marks the path
    // stalled so it can downgrade to relay.
    let fresh_ack_advancing = member_direct
        && last_ack_received_at
            .is_some_and(|received| now.saturating_duration_since(received) < stall_window);
    let stalled = !fresh_ack_advancing
        && ack_pending_since
            .is_some_and(|since| now.saturating_duration_since(since) >= stall_window);
    PathHealthEval {
        progress,
        member_direct,
        stalled,
    }
}

fn apply_path_health_transition(
    suspect_paths: &mut FxHashMap<PathId, SuspectPath>,
    id: PathId,
    eval: PathHealthEval,
    ack_sent_at: Option<Instant>,
    pto_count: u32,
    now: Instant,
) {
    if eval.progress {
        suspect_paths.remove(&id);
        return;
    }
    if suspect_paths
        .get(&id)
        .is_some_and(|suspect| ack_sent_at.is_some_and(|sent_at| sent_at > suspect.detected_at))
    {
        suspect_paths.remove(&id);
    }
    // On member direct paths, PTOs can prepare backups while the
    // current sender still has time to make progress.
    if !eval.member_direct && pto_count >= 2 {
        suspect_paths
            .entry(id)
            .or_insert_with(|| SuspectPath::new(now));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemberSelectionFlags {
    needs_response: bool,
    may_use_tcp_confirmation: bool,
}

fn member_selection_flags(
    policy: &MemberPathPolicy,
    addr: &transports::PathBinding,
    current: bool,
    current_suspect: bool,
    has_selected: bool,
    is_ordinary: bool,
) -> MemberSelectionFlags {
    // A fresh same-binding response proves a backup can carry
    // this direction even when its ordinary ACKs use the failed path.
    let needs_response = !current
        && current_suspect
        && has_selected
        && is_ordinary
        && policy.is_member_managed_path(addr);
    // A response remains evidence after a healthy relay takes over while
    // direct TCP backup confirmation is in flight; member-relay must never
    // bypass `has_fresh_ack` via this flag.
    let may_use_tcp_confirmation = policy.is_direct_custom(addr);
    MemberSelectionFlags {
        needs_response,
        may_use_tcp_confirmation,
    }
}

#[allow(clippy::too_many_arguments)]
fn member_selection_admitted(
    flags: MemberSelectionFlags,
    addr: &transports::PathBinding,
    current: bool,
    current_suspect: bool,
    suspect: bool,
    requires_path_ack: bool,
    confirmed: bool,
    ip_ack_survives_change: bool,
    current_tcp_healthy_idle: bool,
    has_fresh_ack: bool,
) -> bool {
    !((flags.needs_response && !confirmed)
        || (suspect && !confirmed)
        || (addr.is_ip() && !ip_ack_survives_change)
        || (!confirmed
            && !current_tcp_healthy_idle
            && (requires_path_ack || (!current && (current_suspect || addr.is_ip())))
            && !has_fresh_ack))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn should_close_direct_path(
    is_client: bool,
    binding: &transports::PathBinding,
    remaining_ip_paths: usize,
    healthy_ip_paths: usize,
    close_idle_direct_custom: bool,
    keep_member_path: bool,
    has_candidate_lease: bool,
    is_handoff: bool,
    suspect: Option<&SuspectPath>,
    has_selected: bool,
    is_selected: bool,
) -> (bool, bool) {
    let healthy = suspect.is_none();
    let close_secondary_ip = binding.is_ip()
        && remaining_ip_paths > 1
        && (!healthy || healthy_ip_paths > 1);
    let should_close = is_client
        && (close_secondary_ip || close_idle_direct_custom)
        && !keep_member_path
        && !has_candidate_lease
        && !is_handoff
        && !suspect.is_some_and(|suspect| suspect.retained_for_recovery)
        && has_selected
        && !is_selected;
    (should_close, close_secondary_ip)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn should_close_redundant_path(
    is_client: bool,
    binding: &transports::PathBinding,
    remaining_open_paths: usize,
    remaining_ip_paths: usize,
    healthy_ip_paths: usize,
    close_idle_direct_custom: bool,
    close_redundant_relay: bool,
    keep_member_path: bool,
    has_candidate_lease: bool,
    is_handoff: bool,
    suspect: Option<&SuspectPath>,
    has_selected: bool,
    is_selected: bool,
) -> (bool, bool) {
    if remaining_open_paths <= 1 {
        return (false, false);
    }
    let (close_direct, close_secondary_ip) = should_close_direct_path(
        is_client,
        binding,
        remaining_ip_paths,
        healthy_ip_paths,
        close_idle_direct_custom,
        keep_member_path,
        has_candidate_lease,
        is_handoff,
        suspect,
        has_selected,
        is_selected,
    );
    if close_direct {
        return (true, close_secondary_ip);
    }
    let close_relay = is_client
        && close_redundant_relay
        && !keep_member_path
        && !has_candidate_lease
        && !is_handoff
        && !suspect.is_some_and(|suspect| suspect.retained_for_recovery)
        && has_selected
        && !is_selected;
    (close_relay, false)
}

#[cfg_attr(wasm_browser, allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScopeUpgradeGates {
    protect_scope_upgrade: bool,
    balancing: bool,
    adding_direct: bool,
    healthy_settle: bool,
    healthy_return: bool,
    may_answer_balance_probe: bool,
    needs_enhanced: [bool; 2],
}

impl ScopeUpgradeGates {
    #[allow(clippy::too_many_arguments)]
    fn compute(
        ready_direct: usize,
        is_server: bool,
        business_active: bool,
        concurrent: Option<bool>,
        direct: &DirectPaths,
        refresh_families: [bool; 2],
        pending_private_lan: [bool; 2],
        pending_overlay_followup: [bool; 2],
        pending_public_upgrade: [bool; 2],
        has_local_family: [bool; 2],
        server_replying_scope_upgrade: bool,
    ) -> Self {
        let refreshing = refresh_families.iter().any(|refreshing| *refreshing);
        let scope_upgrade_pending_families: [bool; 2] = std::array::from_fn(|family| {
            pending_private_lan[family]
                || pending_overlay_followup[family]
                || pending_public_upgrade[family]
        });
        let scope_upgrade_pending = scope_upgrade_pending_families.contains(&true);
        let protect_scope_upgrade = ready_direct != 0
            && (scope_upgrade_pending
                || direct.only_hairpin_public
                || server_replying_scope_upgrade);
        let balancing = ready_direct != 0
            && concurrent.is_some()
            && !refreshing
            && !scope_upgrade_pending
            && !direct.only_hairpin_public;
        let adding_direct = balancing && ready_direct == 1 && concurrent == Some(true);
        let healthy_settle = ready_direct != 0
            && !refreshing
            && !scope_upgrade_pending
            && !direct.only_hairpin_public
            && (!business_active || balancing);
        let healthy_return = healthy_settle && !adding_direct;
        let may_answer_balance_probe = is_server
            && (adding_direct
                || scope_upgrade_pending
                || direct.only_hairpin_public
                || direct.needs_public_upgrade());
        let needs_enhanced = std::array::from_fn(|family| {
            has_local_family[family]
                && (refresh_families[family]
                    || (scope_upgrade_pending_families[family]
                        && (!direct.good_udp
                            || direct.only_hairpin_public
                            || pending_public_upgrade[family]))
                    || (direct.only_hairpin_public
                        || (!direct.healthy_tcp && direct.verified.is_empty())))
        });
        Self {
            protect_scope_upgrade,
            balancing,
            adding_direct,
            healthy_settle,
            healthy_return,
            may_answer_balance_probe,
            needs_enhanced,
        }
    }
}

/// Returns `true` only when a closed secondary IP path is an `Overlay` path or
/// is strictly inferior in scope tier to the selected primary path.
/// Closing an unpromoted strictly superior `Public` / `PrivateLan` secondary
/// while primary is `Overlay` MUST NOT blacklist it into `scope_mismatched`.
fn secondary_close_is_scope_mismatch(
    selected_scope: Option<netwatch::AddressScope>,
    closed_scope: Option<netwatch::AddressScope>,
) -> bool {
    closed_scope == Some(netwatch::AddressScope::Overlay)
        || match (closed_scope, selected_scope) {
            (Some(closed), Some(selected)) => {
                member_udp::scope_tier_rank(closed) > member_udp::scope_tier_rank(selected)
            }
            _ => false,
        }
}

#[cfg(all(test, not(wasm_browser)))]
mod member_relay_policy_tests {
    use super::*;

    const DIRECT_TCP_ID: u64 = 0x6d69_6f74_6370;
    const MEMBER_RELAY_ID: u64 = 0x6d69_6f72_656c;
    const OTHER_CUSTOM_ID: u64 = 0x6f74_6865_7200;

    fn test_policy() -> MemberPathPolicy {
        MemberPathPolicy::new(None, |_| true).with_required_path_acks(
            AckedCustomTransports::new(Some(DIRECT_TCP_ID), Some(MEMBER_RELAY_ID)),
            true,
        )
    }

    fn test_bindings() -> (
        transports::PathBinding,
        transports::PathBinding,
        transports::PathBinding,
        transports::PathBinding,
        transports::PathBinding,
    ) {
        let ip = transports::PathBinding::from_remote(transports::Addr::Ip(
            "8.8.8.8:4433".parse().unwrap(),
        ));
        let native_relay = transports::PathBinding::from(transports::FourTuple::Relay {
            url: "https://relay.example.invalid".parse().unwrap(),
            endpoint_id: iroh_base::SecretKey::from_bytes(&[7; 32]).public(),
        });
        let direct_custom = transports::PathBinding::from_remote(transports::Addr::Custom(
            iroh_base::CustomAddr::from_parts(DIRECT_TCP_ID, &[8, 8, 8, 8, 0x11, 0x51]),
        ));
        let member_relay = transports::PathBinding::from_remote(transports::Addr::Custom(
            iroh_base::CustomAddr::from_parts(MEMBER_RELAY_ID, &[1, 2, 3, 4]),
        ));
        let other_custom = transports::PathBinding::from_remote(transports::Addr::Custom(
            iroh_base::CustomAddr::from_parts(OTHER_CUSTOM_ID, &[9, 9]),
        ));
        (ip, native_relay, direct_custom, member_relay, other_custom)
    }

    #[test]
    fn acked_custom_transports_named_roles_and_four_predicates() {
        let from_array = AckedCustomTransports::from([Some(DIRECT_TCP_ID), Some(MEMBER_RELAY_ID)]);
        let named = AckedCustomTransports::new(Some(DIRECT_TCP_ID), Some(MEMBER_RELAY_ID));
        assert_eq!(from_array, named);
        assert!(named.any_some());
        assert!(!AckedCustomTransports::default().any_some());
        assert!(named.is_direct(DIRECT_TCP_ID));
        assert!(!named.is_direct(MEMBER_RELAY_ID));
        assert!(named.is_member_relay(MEMBER_RELAY_ID));
        assert!(!named.is_member_relay(DIRECT_TCP_ID));
        assert!(named.contains(DIRECT_TCP_ID));
        assert!(named.contains(MEMBER_RELAY_ID));
        assert!(!named.contains(OTHER_CUSTOM_ID));

        let policy = test_policy();
        let (ip, native_relay, direct_custom, member_relay, other_custom) = test_bindings();

        // is_direct_custom: Direct TCP only
        assert!(!policy.is_direct_custom(&ip));
        assert!(!policy.is_direct_custom(&native_relay));
        assert!(policy.is_direct_custom(&direct_custom));
        assert!(!policy.is_direct_custom(&member_relay));
        assert!(!policy.is_direct_custom(&other_custom));

        // is_member_relay_custom: member-relay only (aligns with RELAY_PATH_MAX_IDLE_TIMEOUT)
        assert!(!policy.is_member_relay_custom(&ip));
        assert!(!policy.is_member_relay_custom(&native_relay));
        assert!(!policy.is_member_relay_custom(&direct_custom));
        assert!(policy.is_member_relay_custom(&member_relay));
        assert!(!policy.is_member_relay_custom(&other_custom));

        // is_member_direct_path: IP + Direct TCP only (member-relay stays false)
        assert!(policy.is_member_direct_path(&ip));
        assert!(!policy.is_member_direct_path(&native_relay));
        assert!(policy.is_member_direct_path(&direct_custom));
        assert!(!policy.is_member_direct_path(&member_relay));
        assert!(!policy.is_member_direct_path(&other_custom));

        // is_member_managed_path: IP + native relay + Direct TCP + member-relay
        // (gates start_return_path_probe, confirm_member_backups, path_is_qualified, progress)
        assert!(policy.is_member_managed_path(&ip));
        assert!(policy.is_member_managed_path(&native_relay));
        assert!(policy.is_member_managed_path(&direct_custom));
        assert!(policy.is_member_managed_path(&member_relay));
        assert!(!policy.is_member_managed_path(&other_custom));

        // Idle timeout parity: both native relay and member-relay use RELAY_PATH_MAX_IDLE_TIMEOUT.
        assert!(native_relay.is_relay() || policy.is_member_relay_custom(&native_relay));
        assert!(member_relay.is_relay() || policy.is_member_relay_custom(&member_relay));
        assert!(!(direct_custom.is_relay() || policy.is_member_relay_custom(&direct_custom)));
    }

    #[test]
    fn member_relay_health_fast_fails_on_two_ptos_and_clears_suspect_on_progress() {
        let policy = test_policy();
        let (_ip, _native_relay, direct_custom, member_relay, _other_custom) = test_bindings();
        let now = Instant::now();
        let interval = MEMBER_REEVALUATION_INTERVAL;
        let pto = Duration::from_millis(120);
        let relay_id = PathId::from(3u32);
        let direct_tcp_id = PathId::from(4u32);
        let mut suspect_paths = FxHashMap::default();

        // 1. Without confirmation, 2 PTOs mark member-relay suspect (member_direct = false),
        //    while direct TCP (member_direct = true) is NOT marked suspect by 2 PTOs alone.
        let relay_eval_no_confirm = evaluate_member_path_health(
            policy.is_member_managed_path(&member_relay),
            policy.is_member_direct_path(&member_relay),
            None,
            None,
            None,
            pto,
            now,
            interval,
        );
        assert!(!relay_eval_no_confirm.member_direct);
        assert!(!relay_eval_no_confirm.progress);
        apply_path_health_transition(&mut suspect_paths, relay_id, relay_eval_no_confirm, None, 2, now);
        assert!(
            suspect_paths.contains_key(&relay_id),
            "member-relay must keep 2*PTO fast failover"
        );

        let tcp_eval_no_confirm = evaluate_member_path_health(
            policy.is_member_managed_path(&direct_custom),
            policy.is_member_direct_path(&direct_custom),
            None,
            None,
            None,
            pto,
            now,
            interval,
        );
        assert!(tcp_eval_no_confirm.member_direct);
        apply_path_health_transition(
            &mut suspect_paths,
            direct_tcp_id,
            tcp_eval_no_confirm,
            None,
            2,
            now,
        );
        assert!(!suspect_paths.contains_key(&direct_tcp_id));

        // 2. Fresh confirmation receipt on member-relay sets `progress = true`
        //    (via is_member_managed_path) and clears `suspect`.
        let t1 = now + Duration::from_millis(200);
        let relay_eval_confirmed = evaluate_member_path_health(
            policy.is_member_managed_path(&member_relay),
            policy.is_member_direct_path(&member_relay),
            Some(t1 - Duration::from_millis(50)),
            Some(t1 - Duration::from_millis(80)),
            None,
            pto,
            t1,
            interval,
        );
        assert!(relay_eval_confirmed.progress);
        assert!(!relay_eval_confirmed.member_direct);
        apply_path_health_transition(
            &mut suspect_paths,
            relay_id,
            relay_eval_confirmed,
            None,
            2,
            t1,
        );
        assert!(
            !suspect_paths.contains_key(&relay_id),
            "member-relay confirmation progress must clear suspect"
        );
    }

    #[test]
    fn member_relay_never_bypasses_fresh_ack_via_tcp_confirmation_but_takes_over_when_primary_suspect()
    {
        let policy = test_policy();
        let (_ip, _native_relay, direct_custom, member_relay, _other_custom) = test_bindings();

        // Healthy primary (`current_suspect = false`):
        // - member-relay has `may_use_tcp_confirmation = false` and `needs_response = false`,
        //   so without `has_fresh_ack` it cannot be admitted.
        let relay_flags_steady =
            member_selection_flags(&policy, &member_relay, false, false, true, true);
        assert!(!relay_flags_steady.needs_response);
        assert!(!relay_flags_steady.may_use_tcp_confirmation);
        assert!(
            !member_selection_admitted(
                relay_flags_steady,
                &member_relay,
                false,
                false,
                false,
                policy.requires_path_ack(&member_relay.remote()),
                false, // confirmed is false because both flags are false
                true,
                false,
                false, // no fresh ACK
            ),
            "member-relay must not bypass has_fresh_ack"
        );
        // With fresh ACK it is admitted.
        assert!(member_selection_admitted(
            relay_flags_steady,
            &member_relay,
            false,
            false,
            false,
            policy.requires_path_ack(&member_relay.remote()),
            false,
            true,
            false,
            true,
        ));

        // Direct TCP keeps `may_use_tcp_confirmation = true`.
        let tcp_flags_steady =
            member_selection_flags(&policy, &direct_custom, false, false, true, true);
        assert!(!tcp_flags_steady.needs_response);
        assert!(tcp_flags_steady.may_use_tcp_confirmation);

        // Suspect primary (`current_suspect = true`):
        // member-relay backup sets `needs_response = true` (via is_member_managed_path),
        // requiring fresh return_evidence to take over cleanly over slower native relays.
        let relay_flags_failover =
            member_selection_flags(&policy, &member_relay, false, true, true, true);
        assert!(relay_flags_failover.needs_response);
        assert!(!relay_flags_failover.may_use_tcp_confirmation);
        assert!(!member_selection_admitted(
            relay_flags_failover,
            &member_relay,
            false,
            true,
            false,
            policy.requires_path_ack(&member_relay.remote()),
            false, // unconfirmed backup waits for return_evidence
            true,
            false,
            true,
        ));
        assert!(member_selection_admitted(
            relay_flags_failover,
            &member_relay,
            false,
            true,
            false,
            policy.requires_path_ack(&member_relay.remote()),
            true, // confirmed via return_evidence: takes over immediately
            true,
            false,
            false,
        ));
    }
}

#[cfg(all(test, not(wasm_browser)))]
mod overlay_public_upgrade_gate_tests {
    use super::*;
    use netwatch::AddressScope;

    #[test]
    fn near_overlay_5ms_and_overlay_tcp_enable_needs_enhanced_protect_upgrade_and_server_reply() {
        let peer_overlay: SocketAddr = "172.29.211.72:54000".parse().unwrap();
        let near_overlay_and_tcp = DirectPaths {
            ready: vec![PathId::ZERO],
            primary_scope: Some(AddressScope::Overlay),
            best_healthy_udp_scope: Some(AddressScope::Overlay),
            good_udp: true,
            good_private_lan_udp: false,
            only_hairpin_public: false,
            healthy_tcp: true,
            best_tcp_scope: Some(AddressScope::Overlay),
            verified: BTreeSet::from([peer_overlay]),
        };

        // Client side: near-distance Overlay (RTT <= 10ms -> good_udp == true) + Overlay TCP
        // with pending Public upgrade MUST enable needs_enhanced, protect_scope_upgrade, and
        // prevent healthy_return early exit.
        let client_gates = ScopeUpgradeGates::compute(
            1,
            false,
            false,
            Some(false),
            &near_overlay_and_tcp,
            [false, false],
            [false, false],
            [false, false],
            [true, false],
            [true, false],
            false,
        );
        assert!(client_gates.protect_scope_upgrade);
        assert!(!client_gates.balancing);
        assert!(!client_gates.healthy_settle);
        assert!(!client_gates.healthy_return);
        assert!(!client_gates.may_answer_balance_probe);
        assert_eq!(client_gates.needs_enhanced, [true, false]);

        // Server side while Public upgrade is pending: must protect and permit answering
        // incoming Public off-path PATH_CHALLENGE probes.
        let server_pending_gates = ScopeUpgradeGates::compute(
            1,
            true,
            false,
            Some(false),
            &near_overlay_and_tcp,
            [false, false],
            [false, false],
            [false, false],
            [true, false],
            [true, false],
            false,
        );
        assert!(server_pending_gates.protect_scope_upgrade);
        assert!(!server_pending_gates.healthy_return);
        assert!(server_pending_gates.may_answer_balance_probe);
        assert_eq!(server_pending_gates.needs_enhanced, [true, false]);

        // Server side after advertising local Public (no outbound work pending), when Client's
        // Public off-path PATH_CHALLENGE arrives: still protects and allows answering!
        let server_replying_gates = ScopeUpgradeGates::compute(
            1,
            true,
            false,
            Some(false),
            &near_overlay_and_tcp,
            [false, false],
            [false, false],
            [false, false],
            [false, false],
            [true, false],
            true,
        );
        assert!(server_replying_gates.protect_scope_upgrade);
        assert!(server_replying_gates.may_answer_balance_probe);

        // Once 4-round budget is exhausted (pending_public_upgrade == [false, false]),
        // Client settles calmly on Overlay with healthy_return == true and needs_enhanced == false.
        let client_settled = ScopeUpgradeGates::compute(
            1,
            false,
            false,
            Some(false),
            &near_overlay_and_tcp,
            [false, false],
            [false, false],
            [false, false],
            [false, false],
            [true, false],
            false,
        );
        assert!(!client_settled.protect_scope_upgrade);
        assert!(client_settled.healthy_settle);
        assert!(client_settled.healthy_return);
        assert_eq!(client_settled.needs_enhanced, [false, false]);
    }

    #[test]
    fn close_secondary_ip_never_blacklists_superior_public_or_private_lan_under_overlay() {
        // Gate 8: Primary is Overlay -> closing unpromoted Public or PrivateLan MUST NOT set scope_mismatch.
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::Overlay),
            Some(AddressScope::Public),
        ));
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::Overlay),
            Some(AddressScope::PrivateLan),
        ));
        // Primary is Public -> closing unpromoted PrivateLan MUST NOT set scope_mismatch.
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::Public),
            Some(AddressScope::PrivateLan),
        ));
        // Same-scope non-Overlay secondary close MUST NOT set scope_mismatch.
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::Public),
            Some(AddressScope::Public),
        ));
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::PrivateLan),
            Some(AddressScope::PrivateLan),
        ));

        // Closing strictly inferior secondary or any Overlay secondary MUST set scope_mismatch.
        assert!(secondary_close_is_scope_mismatch(
            Some(AddressScope::PrivateLan),
            Some(AddressScope::Public),
        ));
        assert!(secondary_close_is_scope_mismatch(
            Some(AddressScope::PrivateLan),
            Some(AddressScope::Overlay),
        ));
        assert!(secondary_close_is_scope_mismatch(
            Some(AddressScope::Public),
            Some(AddressScope::Overlay),
        ));
        assert!(secondary_close_is_scope_mismatch(
            Some(AddressScope::Overlay),
            Some(AddressScope::Overlay),
        ));
        assert!(secondary_close_is_scope_mismatch(
            None,
            Some(AddressScope::Overlay),
        ));
        // Unknown selected or closed non-Overlay scope must not falsely blacklist.
        assert!(!secondary_close_is_scope_mismatch(
            None,
            Some(AddressScope::Public),
        ));
        assert!(!secondary_close_is_scope_mismatch(
            Some(AddressScope::PrivateLan),
            None,
        ));
    }

    #[test]
    fn direct_path_holds_during_transient_rtt_spike_with_advancing_acks_and_stalls_after_floor() {
        let now = Instant::now() + Duration::from_secs(10);
        let interval = MEMBER_REEVALUATION_INTERVAL;
        let pto = Duration::from_millis(300);

        // 1. Transient RTT spike: older packet has been in flight for 2.2s,
        //    but fresh ACKs arrived 400ms ago (< 1.8s stall floor) -> NOT stalled.
        let advancing = evaluate_member_path_health(
            true,
            true,
            None,
            Some(now - Duration::from_millis(2_200)),
            Some(now - Duration::from_millis(400)),
            pto,
            now,
            interval,
        );
        assert!(
            !advancing.stalled,
            "direct path with advancing ACKs must not be marked stalled during RTT spike"
        );

        // 2. Unacked flight for 1.2s (< 1.8s MEMBER_DIRECT_ACK_STALL_MIN) with no recent ACK -> NOT stalled yet.
        let sub_floor = evaluate_member_path_health(
            true,
            true,
            None,
            Some(now - Duration::from_millis(1_200)),
            Some(now - Duration::from_millis(1_200)),
            pto,
            now,
            interval,
        );
        assert!(
            !sub_floor.stalled,
            "direct path must tolerate transient bursts below 1.8s stall floor"
        );

        // 3. Sustained send-side stall: no ACK progress for >= 1.8s -> stalled = true.
        let stalled = evaluate_member_path_health(
            true,
            true,
            None,
            Some(now - Duration::from_millis(1_900)),
            Some(now - Duration::from_millis(1_900)),
            pto,
            now,
            interval,
        );
        assert!(
            stalled.stalled,
            "direct path must mark stalled once unacked flight and ACK gap reach >= 1.8s"
        );
    }

    #[test]
    fn redundant_relay_and_member_relay_close_after_direct_stabilization_respecting_invariants() {
        let peer_id = iroh_base::SecretKey::from_bytes(&[7u8; 32]).public();
        let relay_binding = transports::PathBinding::from_remote(transports::Addr::Relay(
            "https://relay.example.com".parse().unwrap(),
            peer_id,
        ));
        let member_relay = transports::PathBinding::from_remote(transports::Addr::Custom(
            iroh_base::CustomAddr::from_parts(2, b"member-relay"),
        ));

        // 1. After P0 Direct stabilizes (`close_redundant_relay = true`), idle non-selected
        //    iroh-relay and member-relay subflows close on the client when >1 paths are open.
        assert_eq!(
            should_close_redundant_path(
                true,
                &relay_binding,
                3,
                1,
                1,
                false,
                true,
                false,
                false,
                false,
                None,
                true,
                false,
            ),
            (true, false)
        );
        assert_eq!(
            should_close_redundant_path(
                true,
                &member_relay,
                2,
                1,
                1,
                false,
                true,
                false,
                false,
                false,
                None,
                true,
                false,
            ),
            (true, false)
        );

        // 2. Never close the last open path (`remaining_open_paths == 1`),
        //    never close on server side, and never close when `keep_member_path` is true
        //    (e.g., active business stream or in-flight handoff / candidate lease).
        assert_eq!(
            should_close_redundant_path(
                true,
                &relay_binding,
                1,
                0,
                0,
                false,
                true,
                false,
                false,
                false,
                None,
                true,
                false,
            ),
            (false, false)
        );
        assert_eq!(
            should_close_redundant_path(
                false,
                &relay_binding,
                3,
                1,
                1,
                false,
                true,
                false,
                false,
                false,
                None,
                true,
                false,
            ),
            (false, false)
        );
        assert_eq!(
            should_close_redundant_path(
                true,
                &relay_binding,
                3,
                1,
                1,
                false,
                true,
                true,
                false,
                false,
                None,
                true,
                false,
            ),
            (false, false)
        );
    }
}
