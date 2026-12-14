//! Installed browser authorization, session qualification and commit publication.
use super::*;
use crate::service_policy::LocalGuestStatus;
use crate::state_observation::{StateChanges, StateCursor};
use miocube_core::membership_view::{MembershipFacts, MembershipView, ViewScope};
#[cfg(feature = "miocube-test-hooks")]
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

struct RelayCheckAttempt {
    stable_id: usize,
    original: iroh::endpoint::WeakControlConnection,
    sequence: u64,
    checks: Vec<serde_json::Value>,
}

#[derive(Default)]
struct GateState {
    rtc_capability: Option<crate::rtc_capability::RtcCapability>,
    saved: Option<Arc<SavedNode>>,
    proofs: Vec<BootstrapProof>,
    connections: Vec<iroh::endpoint::WeakConnectionHandle>,
    service_streams: Vec<member_services::ServiceScope>,
    control_sessions: std::collections::BTreeMap<usize, BrowserControlSession>,
    qualification_revision: Arc<std::sync::atomic::AtomicU64>,
    qualification_updates: Option<n0_watcher::Watchable<u64>>,
    changes: StateChanges,
    installed_raw: Option<Arc<str>>,
    other_state_bytes: usize,
    version_is_snapshot: bool,
    request_handshake: Option<serde_json::Value>,
    receipt_delivery: Option<serde_json::Value>,
    migration_failure: Option<String>,
    request_deadline: Option<n0_future::time::Instant>,
    pairing_receiver: bool,
    pairing_peer: Option<iroh_base::EndpointId>,
    lease: Option<u32>,
    migration_owner: Option<std::sync::Weak<Mutex<GateState>>>,
    #[cfg(feature = "rtc-probe")]
    rtc: Option<crate::rtc_transport::RtcTransport>,
    member_reports: std::collections::BTreeMap<usize, serde_json::Value>,
    member_data: Option<crate::member_data::BrowserMemberDataTransport>,
    member_relay: Option<crate::shared_member_relay::MemberRelay>,
    relay_permissions: RelayPermissions,
    member_data_sources: std::collections::BTreeMap<usize, MemberDataQualificationSource>,
    // Temporary bounded causal-observation trace; no identities or wire values.
    relay_checks: Vec<RelayCheckAttempt>,
    relay_check_sequence: u64,
    #[cfg(feature = "rtc-probe")]
    rtc_qualifications: std::collections::BTreeMap<usize, RtcQualificationSource>,
    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    rtc_cleanup_observers: usize,
    #[cfg(feature = "miocube-test-hooks")]
    held_member_dials: BTreeMap<iroh::EndpointId, (tokio_util::sync::CancellationToken, u32)>,
}

pub(super) struct MembershipRead {
    pub(super) saved: Arc<SavedNode>,
    pub(super) guest: Option<LocalGuestStatus>,
    cursor: u64,
}

#[derive(Clone)]
struct BrowserControlSession {
    connection: iroh::endpoint::WeakControlConnection,
    peer: iroh_base::EndpointId,
    alpn: Vec<u8>,
    client: bool,
}
impl BrowserControlSession {
    fn permitted(&self, saved: &SavedNode) -> bool {
        if !self.connection.is_open() {
            return false;
        }
        BrowserGate::control_permitted(saved, self.peer, &self.alpn, self.client)
    }
}

/// The effective permission of one proved original M. Saved record changes
/// still advance the source diagnostic revision, but cannot revoke another
/// still-permitted M's path. Retirement is terminal for every issued token.
#[cfg(feature = "rtc-probe")]
struct RtcQualificationSource {
    original: iroh::endpoint::WeakControlConnection,
    revision: Arc<std::sync::atomic::AtomicU64>,
    updates: n0_watcher::Watchable<u64>,
    retired: bool,
}
#[cfg(feature = "rtc-probe")]
impl RtcQualificationSource {
    fn retire(&mut self) {
        if self.retired {
            return;
        }
        self.retired = true;
        let previous = self
            .revision
            .fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |revision| revision.checked_add(1),
            )
            .expect("browser M permission revision exhausted");
        let _ = self.updates.set(previous + 1);
    }
}
#[cfg(feature = "rtc-probe")]
impl Drop for RtcQualificationSource {
    fn drop(&mut self) {
        self.retire();
    }
}
#[derive(Clone)]
pub(super) struct BrowserGate(
    Arc<Mutex<GateState>>,
    crate::session_maintenance::SessionMaintenance,
    Arc<tokio::sync::Mutex<()>>,
);
impl Default for BrowserGate {
    fn default() -> Self {
        Self(
            Arc::new(Mutex::new(GateState::default())),
            crate::session_maintenance::SessionMaintenance::default(),
            Default::default(),
        )
    }
}
impl std::fmt::Debug for BrowserGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserGate")
    }
}
impl BrowserGate {
    fn publish_inventory(
        changes: &StateChanges,
        saved: &SavedNode,
        changed: bool,
        phase: Option<GuestPhase>,
    ) {
        let now = crate::service_policy::now();
        let expiry = saved
            .service_access()
            .ok()
            .and_then(|access| access.ledger.next_guest_expiry(now));
        changes.publish_inventory(changed, phase, expiry);
    }

    pub(super) fn read_membership(&self) -> Result<MembershipRead, JsValue> {
        let state = self.0.lock().unwrap();
        let saved = state.saved.clone().ok_or_else(rejected)?;
        // A read can cross the deadline before the next refresh tick.
        let guest = saved.local_guest_status()?;
        Self::publish_inventory(
            &state.changes,
            &saved,
            false,
            guest.as_ref().map(|g| g.phase),
        );
        Ok(MembershipRead {
            saved,
            guest,
            cursor: state.changes.cursor(),
        })
    }

    pub(super) fn state_snapshot(&self, pairing: bool, running: bool) -> Result<String, JsValue> {
        let MembershipRead {
            saved,
            guest,
            cursor,
        } = self.read_membership()?;
        let auth = saved.management_view()?;
        let members = auth.as_ref().map(|auth| auth.nodes()).unwrap_or_default();
        let local = saved.identity();
        let pending_admissions = saved
            .admission
            .approvals
            .iter()
            .filter(|a| a.authorization.is_none() && !a.rejected)
            .map(|a| (a.applicant, a.request));
        let view = MembershipView::project(
            MembershipFacts {
                cursor,
                local,
                members: &members,
                pending_admissions,
                admission_display_names: &saved.device_naming.names,
                stage: saved.stage_facts(auth.as_deref(), guest.map(|status| status.phase)),
            },
            if saved.host_transition(pairing).is_some() {
                ViewScope::Members
            } else {
                ViewScope::Host
            },
        );
        let mut status = saved.public_status(pairing, running, view.stage);
        status["records"] = serde_json::json!(saved.records.len());
        status["members"] = serde_json::json!(view.members.iter().map(|member| with_display_name(
            serde_json::json!({"node":member.id.to_string(),"role":if member.administrator {"admin"} else {"member"}}),
            member.display_name.as_deref(),
        )).collect::<Vec<_>>());
        let requests = view.pending_admissions.iter().map(|request| with_display_name(
            serde_json::json!({"applicant":request.applicant.to_string(),"request_id":request.id()}),
            request.display_name.as_deref(),
        )).collect::<Vec<_>>();
        Ok(
            serde_json::json!({"cursor":view.cursor.to_string(),"status":status,
            "pending_admissions":requests,"admission_history":saved.admission_history(),
            "admission_rotation":saved.rotation_progress()?.map(|progress| progress.public_json()),
            "network_migration":saved.migration_progress()?,
            "device_operations":auth.as_ref().map(|auth| saved.operation_state(auth))})
            .to_string(),
        )
    }

    pub(super) fn maintenance(&self) -> crate::session_maintenance::SessionMaintenance {
        self.1.clone()
    }

    /// The active-control responder uses the saved browser maintenance policy
    /// as its whole incoming operation budget. This is read before polling
    /// `Accepting`, so the same absolute deadline reaches the TLS hooks,
    /// qualification checks, and the restricted C protocol.
    fn active_control_timeout(&self) -> Duration {
        let state = self.0.lock().unwrap();
        state
            .saved
            .as_ref()
            .and_then(|saved| saved.resources.as_ref())
            .map(|resources| resources.maintenance.contact_timeout_ms)
            .map(Duration::from_millis)
            .unwrap_or_else(|| {
                Duration::from_millis(BrowserMaintenancePolicy::default().contact_timeout_ms)
            })
    }

    fn member_connection_for_binding(
        &self,
        peer: iroh_base::EndpointId,
        binding: &[u8; 32],
    ) -> Option<Connection> {
        if let Some(connection) = self.maintenance().for_binding(peer, binding) {
            return Some(connection);
        }
        let state = self.0.lock().unwrap();
        let saved = state.saved.as_ref()?;
        let invitation = saved.invitation().ok()?;
        let scope = AdmissionScope::new(*invitation.anchor.root.as_bytes(), saved.generation);
        state
            .connections
            .iter()
            .filter_map(|weak| weak.upgrade())
            .find(|connection| {
                connection.remote_id() == peer
                    && connection.close_reason().is_none()
                    && crate::connection_recovery_core::binding(connection)
                        .is_ok_and(|actual| &actual == binding)
                    && Self::permits(saved, peer, BUSINESS_ALPN)
                    && state
                        .proofs
                        .iter()
                        .any(|proof| proof.applies_to(connection, &scope))
            })
    }
}

fn relay_probe_debug_details(
    connection: &ControlHandle,
    exact_path: Option<&str>,
    elapsed_ms: u128,
    stage_remaining_ms: Option<u128>,
    started_utc_ms: Option<u128>,
) -> serde_json::Value {
    let mut details = serde_json::json!({"elapsedMs":elapsed_ms});
    details["stageRemainingMs"] = serde_json::json!(stage_remaining_ms);
    details["startedUtcMs"] = serde_json::json!(started_utc_ms);
    details["callerRemainingMs"] =
        serde_json::json!(connection.caller_deadline().map(|deadline| {
            deadline
                .saturating_duration_since(n0_future::time::Instant::now())
                .as_millis()
        }));
    if let Some(exact_path) = exact_path {
        let paths = connection.paths();
        let path = paths
            .iter()
            .find(|path| path.id().to_string() == exact_path);
        details["exactProbePathPresent"] = serde_json::json!(path.is_some());
        if let Some(path) = path {
            let stats = path.stats();
            details["probePathSelected"] = serde_json::json!(path.is_selected());
            details["probePathRttMicros"] = serde_json::json!(stats.rtt.as_micros());
            details["probePingTx"] = serde_json::json!(stats.frame_tx.ping);
            details["probePingRx"] = serde_json::json!(stats.frame_rx.ping);
            details["probeAckTx"] = serde_json::json!(stats.frame_tx.acks);
            details["probeAckRx"] = serde_json::json!(stats.frame_rx.acks);
            details["probePathAckTx"] = serde_json::json!(stats.frame_tx.path_acks);
            details["probePathAckRx"] = serde_json::json!(stats.frame_rx.path_acks);
            details["probeDatagramsTx"] = serde_json::json!(stats.udp_tx.datagrams);
            details["probeDatagramsRx"] = serde_json::json!(stats.udp_rx.datagrams);
            details["probeBytesTx"] = serde_json::json!(stats.udp_tx.bytes);
            details["probeBytesRx"] = serde_json::json!(stats.udp_rx.bytes);
            details["probeLostPackets"] = serde_json::json!(stats.lost_packets);
        }
    }
    details
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    details
}

impl BrowserGate {
    // Periodic permission rechecks reuse the committed storage version. A
    // runtime refresh does not write or re-encode the node's growing history.
    pub(super) fn refresh(&self) {
        let current = {
            let gate = self.0.lock().unwrap();
            gate.saved
                .clone()
                .zip(gate.installed_raw.clone())
                .map(|(saved, version)| {
                    (
                        saved,
                        version,
                        gate.other_state_bytes,
                        gate.version_is_snapshot,
                    )
                })
        };
        if let Some((saved, version, bytes, snapshot)) = current {
            self.install_version(&saved, version, bytes, snapshot);
        }
    }

    fn install(&self, saved: &SavedNode) {
        let encoded = serde_json::to_string(saved).expect("serializable browser snapshot");
        self.install_encoded(saved, encoded.into());
    }

    fn install_encoded(&self, saved: &SavedNode, encoded: Arc<str>) {
        let other_state_bytes = saved.other_state_bytes(encoded.len());
        self.install_version(saved, encoded, other_state_bytes, true);
    }

    fn install_version(
        &self,
        saved: &SavedNode,
        encoded: Arc<str>,
        other_state_bytes: usize,
        version_is_snapshot: bool,
    ) {
        let mut gate = self.0.lock().unwrap();
        gate.other_state_bytes = other_state_bytes;
        gate.version_is_snapshot = version_is_snapshot;
        let network_changed = gate.saved.as_ref().is_some_and(|previous| {
            previous.invitation().ok().map(|value| value.anchor)
                != saved.invitation().ok().map(|value| value.anchor)
        });
        let changed = gate.installed_raw.as_deref() != Some(&encoded);
        if changed {
            // The installed resource policy, not RelayMap or learned
            // candidates, owns permission at the relay actor's send boundary.
            let mut origins: BTreeSet<_> =
                Self::permitted_relay_origins(saved).into_iter().collect();
            if let Some(inactive) = saved.migration_relay_node() {
                origins.extend(Self::permitted_relay_origins(inactive));
            }
            *gate.relay_permissions.write().unwrap() = origins;
            gate.qualification_revision
                .fetch_update(
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                    |revision| revision.checked_add(1),
                )
                .expect("browser path revision exhausted");
            let revision = gate
                .qualification_revision
                .load(std::sync::atomic::Ordering::Acquire);
            if let Some(updates) = &gate.qualification_updates {
                let _ = updates.set(revision);
            } else {
                gate.qualification_updates = Some(n0_watcher::Watchable::new(revision));
            }
        }
        gate.installed_raw = Some(encoded);
        let credential_changed = network_changed
            || gate.saved.as_ref().is_some_and(|previous| {
                previous.generation != saved.generation || previous.secret != saved.secret
            });
        let relay_enabled = |node: &SavedNode| {
            node.resources
                .as_ref()
                .is_some_and(Configuration::allows_member_data_relay)
        };
        if let Some(relay) = &gate.member_relay
            && (network_changed
                || gate
                    .saved
                    .as_ref()
                    .is_some_and(|old| relay_enabled(old) != relay_enabled(saved)))
        {
            relay.set_enabled(relay_enabled(saved));
        }
        #[cfg(feature = "rtc-probe")]
        {
            let mut qualifications = std::mem::take(&mut gate.rtc_qualifications);
            qualifications.retain(|stable, source| {
                let allowed = !credential_changed
                    && source.original.is_open()
                    && gate.control_sessions.get(stable).is_some_and(|session| {
                        session.permitted(saved)
                            && Self::proved_id_current(
                                &gate,
                                saved,
                                *stable,
                                session.peer,
                                &session.alpn,
                            )
                    });
                if !allowed {
                    source.retire();
                    source
                        .original
                        .close(0u32.into(), b"member path permission revoked");
                    return false;
                }
                true
            });
            gate.rtc_qualifications = qualifications;
        }
        let mut data_sources = std::mem::take(&mut gate.member_data_sources);
        data_sources.retain(|_, source| {
            let allowed = source.original.upgrade().is_some_and(|original| {
                !credential_changed
                    && Self::proved_member_current(&gate, saved, &original)
                    && Self::member_data_allowed(saved, original.remote_id())
            });
            if !allowed {
                source.retire();
            }
            allowed
        });
        gate.member_data_sources = data_sources;
        gate.connections.retain(|weak| {
            let Some(connection) = weak.upgrade() else {
                return false;
            };
            if connection.close_reason().is_some() {
                return false;
            }
            if network_changed
                || !Self::permits(saved, connection.remote_id(), connection.alpn())
                || (credential_changed && credential_bound_control(connection.alpn()))
            {
                connection.close(0u32.into(), b"membership revoked");
                return false;
            }
            true
        });
        gate.service_streams
            .retain(|scope| scope.refresh(saved, network_changed));
        let mut sessions = std::mem::take(&mut gate.control_sessions);
        sessions.retain(|stable, session| {
            let allowed = !network_changed
                && session.permitted(saved)
                && (session.alpn != ADMISSION_ROTATION_ALPN
                    || Self::proved_id_current(&gate, saved, *stable, session.peer, &session.alpn))
                && !(credential_changed && credential_bound_control(&session.alpn));
            if !allowed {
                session.connection.close(0u32.into(), b"membership revoked");
            }
            allowed
        });
        gate.control_sessions = sessions;
        if changed {
            let mut installed = saved.clone();
            if gate.saved.is_some() {
                installed.revision = Arc::new(());
            }
            gate.saved = Some(Arc::new(installed));
        }
        Self::publish_inventory(&gate.changes, saved, changed, saved.guest_phase());
    }
    fn control_permitted(
        saved: &SavedNode,
        peer: iroh_base::EndpointId,
        alpn: &[u8],
        client: bool,
    ) -> bool {
        if matches!(alpn, ADMISSION_ROTATION_ALPN | ROTATION_DELIVERY_ALPN) {
            return saved.rotation_contact(peer, alpn, client);
        }
        if alpn == REMOVAL_ALPN {
            return Self::removal_contact_allowed(saved, peer, client);
        }
        if matches!(alpn, crate::service_policy::GUEST_ALPN | DEPARTURE_ALPN) && !client {
            return saved.active_stage() == Some(MembershipStage::Ready);
        }
        if is_request_alpn(alpn) && !client {
            return saved.active_stage() == Some(MembershipStage::Ready)
                && saved.management_view().ok().flatten().is_some_and(|auth| {
                    auth.nodes().contains(&(saved.identity(), Access::manage()))
                });
        }
        Self::permits(saved, peer, alpn)
    }

    fn removal_contact_allowed(
        saved: &SavedNode,
        peer: iroh_base::EndpointId,
        client: bool,
    ) -> bool {
        saved.active_stage() == Some(MembershipStage::Ready)
            && saved.management_view().ok().flatten().is_some_and(|auth| {
                VerifyingKey::from_bytes(peer.as_bytes()).is_ok_and(|peer| {
                    if client {
                        !auth.known_removed(peer)
                    } else {
                        auth.known_removed(peer)
                    }
                })
            })
    }

    pub(super) fn permits(saved: &SavedNode, target: iroh_base::EndpointId, alpn: &[u8]) -> bool {
        if matches!(alpn, ADMISSION_ROTATION_ALPN | ROTATION_DELIVERY_ALPN) {
            return saved.rotation_contact(target, alpn, true);
        }
        let Ok(invitation) = saved.invitation() else {
            return false;
        };
        if saved.replacement_source.is_some() {
            return false;
        }
        if saved.replacement_pending()
            && !matches!(
                alpn,
                crate::service_policy::POLICY_ALPN
                    | crate::service_policy::GUEST_ALPN
                    | crate::device_operation::DEVICE_RESULT_ALPN
            )
        {
            return false;
        }
        if alpn == crate::device_operation::DEVICE_RESULT_ALPN {
            return true;
        }
        if alpn == DEPARTURE_ALPN {
            return saved.active_stage() == Some(MembershipStage::Removed)
                && saved.management_view().ok().flatten().is_some_and(|auth| {
                    auth.nodes()
                        .iter()
                        .any(|(id, _)| id.as_bytes() == target.as_bytes())
                });
        }
        if alpn == REMOVAL_ALPN {
            return Self::removal_contact_allowed(saved, target, true);
        }
        if alpn == device_recovery::RECOVERY_ALPN {
            return saved.recovery.as_ref().is_some_and(|r| r.contact == target)
                || saved.active_stage() == Some(MembershipStage::Ready)
                    && saved.management_view().ok().flatten().is_some_and(|a| {
                        !a.known_removed(VerifyingKey::from_bytes(target.as_bytes()).unwrap())
                            && a.nodes().iter().any(|(id, _)| *id == saved.identity())
                    });
        }
        if alpn == ADMISSION_RECEIPT_ALPN {
            return saved.secret.is_some();
        }
        if is_request_alpn(alpn) {
            return target == invitation.contact;
        }
        if alpn == crate::service_policy::GUEST_ALPN {
            if let Some(guest) = &saved.guest {
                if target != guest.issuer.id && target != guest.provider.id {
                    return false;
                }
                // An ended session can still redeliver its own signed exit,
                // never a fabricated exit inferred from expiry or revocation.
                return match saved.guest_phase() {
                    Some(GuestPhase::Ended) => saved
                        .service_access()
                        .is_ok_and(|access| access.local_guest_exit(guest.id()).is_some()),
                    Some(GuestPhase::Expired) => false,
                    _ => true,
                };
            }
            return saved.active_stage() == Some(MembershipStage::Ready)
                && saved.management_view().ok().flatten().is_some_and(|auth| {
                    auth.nodes()
                        .iter()
                        .any(|(id, _)| id.as_bytes() == target.as_bytes())
                });
        }
        if alpn == crate::file_transfer::FILE_ALPN {
            return saved.service_access().ok().is_some_and(|access| {
                VerifyingKey::from_bytes(target.as_bytes())
                    .ok()
                    .is_some_and(|peer| access.can_receive(peer) || access.can_send(peer))
            });
        }
        if alpn == crate::clipboard::CLIPBOARD_ALPN {
            return saved.active_stage().is_some_and(MembershipStage::is_ready)
                && saved.service_access().ok().is_some_and(|access| {
                    VerifyingKey::from_bytes(target.as_bytes())
                        .ok()
                        .is_some_and(|peer| crate::clipboard::permitted(&access, peer))
                });
        }
        if let Some(protocol) = crate::forwarding::Protocol::from_alpn(alpn) {
            return saved.active_stage().is_some_and(MembershipStage::is_ready)
                && saved.service_access().ok().is_some_and(|access| {
                    VerifyingKey::from_bytes(target.as_bytes())
                        .ok()
                        .is_some_and(|peer| {
                            crate::forwarding::peer_permitted(&access, peer, protocol)
                        })
                });
        }
        if alpn == crate::web::WEB_ALPN {
            return saved.active_stage().is_some_and(MembershipStage::is_ready)
                && saved.service_access().ok().is_some_and(|access| {
                    VerifyingKey::from_bytes(target.as_bytes())
                        .ok()
                        .is_some_and(|peer| crate::web::peer_permitted(&access, peer))
                });
        }
        if alpn == crate::terminal::TERMINAL_ALPN {
            return saved.active_stage().is_some_and(MembershipStage::is_ready)
                && saved.service_access().ok().is_some_and(|access| {
                    VerifyingKey::from_bytes(target.as_bytes())
                        .ok()
                        .is_some_and(|peer| crate::terminal::peer_permitted(&access, peer))
                });
        }
        let stage = saved.active_stage();
        if (alpn != member_services::FUSED_MEMBER_ALPN
            && alpn != BUSINESS_ALPN
            && alpn != crate::member_service::MEMBER_MESSAGE
            && alpn != crate::service_policy::POLICY_ALPN
            && alpn != crate::device_operation::DEVICE_ALPN
            && alpn != crate::credential_custody::CUSTODY_ALPN
            && alpn != REPLICA_ALPN
            && alpn != crate::connection_recovery_core::CONNECTION_RECOVERY_ALPN
            && alpn != crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN)
            || stage != Some(MembershipStage::Ready)
                && !(alpn == crate::service_policy::POLICY_ALPN
                    && stage == Some(MembershipStage::RestoringAuthorization))
        {
            return false;
        }
        saved.management_view().ok().flatten().is_some_and(|auth| {
            auth.nodes()
                .iter()
                .any(|(id, _)| id.as_bytes() == target.as_bytes())
                && auth.nodes().iter().any(|(id, _)| *id == saved.identity())
        })
    }
    // A checks its existing invitation/store scope without minting a member proof.
    async fn restricted_snapshot(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<Box<SavedNode>, JsValue> {
        let saved = self.installed().await?;
        let auth = saved.management_view()?;
        let permitted = if connection.side().is_client() {
            Self::permits(&saved, connection.remote_id(), connection.alpn())
        } else {
            saved.active_stage() == Some(MembershipStage::Ready)
                && auth.is_some_and(|auth| {
                    auth.nodes().contains(&(saved.identity(), Access::manage()))
                })
        };
        if !is_request_alpn(connection.alpn()) || connection.close_reason().is_some() || !permitted
        {
            return Err(rejected());
        }
        Ok(saved)
    }

    pub(super) async fn qualified_snapshot(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<Box<SavedNode>, JsValue> {
        let saved = self.installed().await?;
        let scope = AdmissionScope::new(
            *saved.invitation()?.anchor.root.as_bytes(),
            saved.generation,
        );
        if connection.close_reason().is_some()
            || !Self::permits(&saved, connection.remote_id(), connection.alpn())
            || !Self::proved_member_current(&self.0.lock().unwrap(), &saved, connection)
        {
            return Err(rejected());
        }
        Ok(saved)
    }

    fn permitted_relay_origins(saved: &SavedNode) -> Vec<String> {
        let Some(resources) = saved.resources.as_ref() else {
            return Vec::new();
        };
        resources
            .allowed_relays()
            .unwrap_or_default()
            .iter()
            .filter_map(|url| origin(url.as_str()).ok())
            .collect()
    }

    #[cfg(feature = "rtc-probe")]
    pub(super) fn remember_bootstrap(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
        report: serde_json::Value,
    ) {
        let mut gate = self.0.lock().unwrap();
        // Closed diagnostics must not grow with a long-running page's retries.
        if gate.member_reports.len() >= 32 {
            let live: std::collections::BTreeSet<_> = gate
                .connections
                .iter()
                .filter_map(|weak| weak.upgrade())
                .filter(|connection| connection.close_reason().is_none())
                .map(|connection| connection.stable_id())
                .collect();
            gate.member_reports
                .retain(|stable, _| live.contains(stable));
        }
        gate.member_reports.insert(connection.stable_id(), report);
    }

    #[cfg(feature = "rtc-probe")]
    pub(super) fn remember_rtc_cleanup(&self, stable: usize, sample: serde_json::Value) {
        let mut state = self.0.lock().unwrap();
        if state.member_reports.len() >= 32 && !state.member_reports.contains_key(&stable) {
            let live: std::collections::BTreeSet<_> = state
                .connections
                .iter()
                .filter_map(|original| original.upgrade())
                .filter(|original| original.close_reason().is_none())
                .map(|original| original.stable_id())
                .collect();
            state
                .member_reports
                .retain(|stable, _| live.contains(stable));
        }
        if state.member_reports.len() >= 32 && !state.member_reports.contains_key(&stable) {
            return;
        }
        let report = state
            .member_reports
            .entry(stable)
            .or_insert_with(|| serde_json::json!({}));
        let samples = report
            .as_object_mut()
            .unwrap()
            .entry("rtcCleanup")
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .unwrap();
        if samples.len() < 2 {
            samples.push(sample);
        }
    }

    fn remember_relay_check(
        &self,
        connection: &ControlHandle,
        phase: &str,
        mut details: serde_json::Value,
    ) {
        use crate::connection_coordinator::{AttemptRole, MemberPathAdapter};
        use n0_watcher::Watcher;
        let caps = self.capabilities(AttemptRole::initial(connection));
        let paths = connection.paths();
        let selected = paths.iter().find(|path| path.is_selected());
        let selected_kind = match selected.as_ref().map(|path| path.remote_addr()) {
            Some(iroh::TransportAddr::Relay(_)) => "relay",
            Some(iroh::TransportAddr::Ip(_)) => "ip",
            Some(_) => "other",
            None => "none",
        };
        let home = connection.home_relay_status().get();
        let mut gate = self.0.lock().unwrap();
        let allowed = gate
            .saved
            .as_ref()
            .map(|saved| Self::permitted_relay_origins(saved));
        let gate_snapshot_valid = gate
            .saved
            .as_ref()
            .is_some_and(|saved| Self::proved_member_current(&gate, saved, connection));
        details["tag"] = serde_json::json!("DEBUG-mio76-relay");
        details["phase"] = serde_json::json!(phase);
        details["sideClient"] = serde_json::json!(connection.side().is_client());
        details["memberOpen"] = serde_json::json!(connection.close_reason().is_none());
        details["cachedGateValid"] = serde_json::json!(gate_snapshot_valid);
        details["configuredPermittedCount"] = serde_json::json!(allowed.as_ref().map(Vec::len));
        details["localPublishedCount"] = serde_json::json!(connection.addr().relay_urls().count());
        details["localConnectedCount"] =
            serde_json::json!(home.iter().filter(|status| status.is_connected()).count());
        details["localRelayErrorCount"] = serde_json::json!(
            home.iter()
                .filter(|status| status.last_error().is_some())
                .count()
        );
        details["relayPathCount"] =
            serde_json::json!(paths.iter().filter(|path| path.is_relay()).count());
        details["permittedRelayPathCount"] = serde_json::json!(allowed.as_ref().map(|allowed| paths.iter().filter(|path| matches!(path.remote_addr(), iroh::TransportAddr::Relay(url) if origin(url.as_str()).is_ok_and(|origin| allowed.contains(&origin)))).count()));
        details["selectedRouteKind"] = serde_json::json!(selected_kind);
        details["localSupportedMask"] = serde_json::json!(caps.supported);
        details["localPermittedMask"] = serde_json::json!(caps.permitted);
        details["rtcRole"] = serde_json::json!(caps.rtc_role as u8);
        let index = if let Some(index) = gate
            .relay_checks
            .iter()
            .position(|attempt| attempt.stable_id == connection.stable_id())
        {
            index
        } else {
            if gate.relay_checks.len() == 4 {
                gate.relay_checks.remove(0);
            }
            gate.relay_check_sequence = gate.relay_check_sequence.saturating_add(1);
            let sequence = gate.relay_check_sequence;
            gate.relay_checks.push(RelayCheckAttempt {
                stable_id: connection.stable_id(),
                original: connection.revocation_handle(),
                sequence,
                checks: Vec::new(),
            });
            gate.relay_checks.len() - 1
        };
        let attempt = &mut gate.relay_checks[index];
        details["attemptSequence"] = serde_json::json!(attempt.sequence);
        details["originalOpen"] = serde_json::json!(attempt.original.is_open());
        // Unobserved stages/optional observations remain absent, never fake 0.
        details
            .as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        if attempt.checks.len() == 16 {
            attempt.checks.remove(0);
        }
        attempt.checks.push(details);
    }

    async fn prepare_relay(
        &self,
        connection: &ControlHandle,
        log: crate::connection_coordinator::connection_diagnostic::AttemptLog,
    ) -> std::io::Result<(
        iroh::endpoint::PathId,
        iroh::TransportAddr,
        serde_json::Value,
    )> {
        use crate::member_path_protocol::{RelayValidation, pack_relay_offer};
        let mut local_candidate_count: Option<usize> = None;
        let mut remote_candidate_count: Option<usize> = None;
        let mut mutually_allowed_count: Option<usize> = None;
        let mut storage_gate_checked = false;
        let work = async {
        let check = || async {
            self.qualified_snapshot(connection).await.map_err(|cause| {
                std::io::Error::other(
                    cause
                        .as_string()
                        .unwrap_or_else(|| "browser relay qualification failed".into()),
                )
            })
        };
        let saved = check().await?;
        storage_gate_checked = true;
        let allowed = Self::permitted_relay_origins(&saved);
        let permits =
            |url: &RelayUrl| origin(url.as_str()).is_ok_and(|value| allowed.contains(&value));
        let local = pack_relay_offer(connection.addr().relay_urls().filter(|url| permits(url)))?;
        local_candidate_count = Some(local.len());
        self.remember_relay_check(connection, "begin", serde_json::json!({"localCandidateCount":local_candidate_count,"storageGateCheckPassed":storage_gate_checked}));
        let exchange = RelayValidation::begin(connection, local).await?;
        remote_candidate_count = Some(exchange.candidates.len());
        mutually_allowed_count = Some(exchange.candidates.iter().filter(|url| permits(url)).count());
        self.remember_relay_check(connection, "exchange", serde_json::json!({"localCandidateCount":local_candidate_count,"remoteCandidateCount":remote_candidate_count,"mutuallyAllowedCount":mutually_allowed_count,"storageGateCheckPassed":storage_gate_checked}));
        let stream_id = exchange.stream_id.clone();
        let mut opening = None;
        let mut fresh = None;
        // Keep the fresh proof until both peers finish their validation.
        let validation = async {
            let remote = exchange.select_relay(permits)?;
            let started = n0_future::time::Instant::now();
            let wall_time=js_sys::Date::now();
            let started_utc_ms=(wall_time.is_finite()&&wall_time>=0.0).then_some(wall_time as u128);
            let samples=[1u64,2,4,6];
            let mut sampled=0;
            loop {
                storage_gate_checked = false;
                let current = check().await?;
                storage_gate_checked = true;
                if !origin(remote.as_str()).is_ok_and(|url| Self::permitted_relay_origins(&current).contains(&url)) {
                    return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "browser relay permission changed"));
                }
                if connection.side().is_client() {
                    if fresh.is_none() && opening.is_none() {
                        opening = Some(log.phase("path-open", serde_json::json!({"routeKind":"relay"})));
                    }
                    match connection.open_control_relay_path(remote.clone()).await {
                        Ok(()) => {},
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {},
                        Err(error) => return Err(error),
                    }
                }
                if let Some(path) = connection.paths().iter().find(|path| matches!(path.remote_addr(), iroh::TransportAddr::Relay(url) if url == &remote)) {
                    if fresh.is_none() {
                        if let Some(phase) = opening.take() {
                            phase.finish_with("succeeded", serde_json::json!({"pathId":path.id().to_string()}));
                        }
                        let probe = path.start_scoped_probe()?;
                        let mut details=relay_probe_debug_details(connection,Some(&path.id().to_string()),started.elapsed().as_millis(),None,started_utc_ms);
                        details["freshProbeIssued"]=serde_json::json!(true);details["probeWatermark"]=serde_json::json!(probe.watermark());details["storageGateCheckPassed"]=serde_json::json!(storage_gate_checked);
                        self.remember_relay_check(connection, "probe-start", details);
                        fresh = Some((path.id(), probe, started.elapsed().as_millis()));
                    }
                    let (path_id, probe, probe_started) = fresh.as_ref().unwrap();
                    if path.id() != *path_id { return Err(std::io::Error::other("relay probe path changed")); }
                    if probe.is_acknowledged().map_err(std::io::Error::other)? {
                        let mut details=relay_probe_debug_details(connection,Some(&path_id.to_string()),started.elapsed().as_millis(),None,started_utc_ms);
                        details["freshAck"]=serde_json::json!(true);details["probeWatermark"]=serde_json::json!(probe.watermark());details["storageGateCheckPassed"]=serde_json::json!(storage_gate_checked);
                        self.remember_relay_check(connection, "probe-ack", details);
                        let report = serde_json::json!({"pathId":path_id.to_string(),"freshProbeStartedMs":probe_started,"freshAckMs":started.elapsed().as_millis(),"probeWatermark":probe.watermark(),"freshAck":true});
                        return Ok((*path_id, path.remote_addr().clone(), report));
                    }
                }
                if samples.get(sampled).is_some_and(|seconds| started.elapsed()>=Duration::from_secs(*seconds)) {
                    let probe_path = fresh.as_ref().map(|(path_id, _, _)| path_id.to_string());
                    let mut details=relay_probe_debug_details(connection,probe_path.as_deref(),started.elapsed().as_millis(),None,started_utc_ms);
                    details["storageGateCheckPassed"]=serde_json::json!(storage_gate_checked);
                    if let Some((_,probe,_))=fresh.as_ref() {details["probeWatermark"]=serde_json::json!(probe.watermark());details["freshAck"]=serde_json::json!(probe.is_acknowledged().ok());}
                    self.remember_relay_check(connection, "probe-progress", details);sampled+=1;
                }
                n0_future::time::sleep(Duration::from_millis(40)).await;
            }
        }.await;
        if let Some(phase) = opening {
            phase.finish("failed");
        }
        self.remember_relay_check(connection, "validation-end", serde_json::json!({"validationOk":validation.is_ok(),"errorKind":validation.as_ref().err().map(|error|format!("{:?}",error.kind())),"storageGateCheckPassed":storage_gate_checked}));
        let validated = validation.as_ref().ok().cloned();
        let continuity = exchange.finish(connection, validation.map(|_| ())).await?;
        storage_gate_checked = false;
        let current = check().await?;
        storage_gate_checked = true;
        if Self::permitted_relay_origins(&current) != allowed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "browser relay resources changed before release",
            ));
        }
        let (path_id, route, observation) = validated.ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
        Ok((
            path_id, route,
            serde_json::json!({"kind":"relay","capabilitiesVersion":1,"privateStreamId":stream_id,
            "memberStableId":connection.stable_id(),"stableUnchanged":continuity.stable_unchanged,"bindingUnchanged":continuity.binding_unchanged,"validatedRelay":observation,
            "relayFramesAfterConfirmation":connection.paths().iter().filter(|path|path.is_relay()).map(|path|serde_json::json!({"pathId":path.id().to_string(),"selected":path.is_selected(),"streamSent":path.stats().frame_tx.stream,"streamReceived":path.stats().frame_rx.stream})).collect::<Vec<_>>()}),
        ))
        }.await;
        self.remember_relay_check(connection, "finish", serde_json::json!({"localCandidateCount":local_candidate_count,"remoteCandidateCount":remote_candidate_count,"mutuallyAllowedCount":mutually_allowed_count,"storageGateCheckPassed":storage_gate_checked,"finishOk":work.is_ok(),"errorKind":work.as_ref().err().map(|error|format!("{:?}",error.kind()))}));
        work
    }

    fn permits_relay_path(
        gate: &GateState,
        saved: &SavedNode,
        address: &iroh::TransportAddr,
    ) -> bool {
        match address {
            iroh::TransportAddr::Relay(url) => origin(url.as_str())
                .is_ok_and(|value| Self::permitted_relay_origins(saved).contains(&value)),
            iroh::TransportAddr::Custom(address) => {
                gate.member_relay
                    .as_ref()
                    .is_some_and(|relay| relay.permits_address(address))
                    || gate
                        .member_data
                        .as_ref()
                        .is_some_and(|transport| transport.permits_address(address))
            }
            _ => false,
        }
    }

    pub(super) fn permits_repair_survival(
        &self,
        original: &Connection,
        address: &iroh::TransportAddr,
    ) -> bool {
        let gate = self.0.lock().unwrap();
        let Some(saved) = gate.saved.as_ref() else {
            return false;
        };
        if !Self::proved_member_current(&gate, saved, original) {
            return false;
        }
        #[cfg(feature = "rtc-probe")]
        if let iroh::TransportAddr::Custom(address) = address
            && address.id() == crate::rtc_transport::TRANSPORT_ID
        {
            use iroh::endpoint::transports::{CustomPathQualification, CustomSender};
            return gate.rtc.as_ref().is_some_and(|transport| {
                transport.path_qualification(address, original.stable_id())
                    == CustomPathQualification::QualifiedOwned
            });
        }
        Self::permits_relay_path(&gate, saved, address)
    }

    fn proved_member_current(
        gate: &GateState,
        saved: &SavedNode,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> bool {
        connection.close_reason().is_none()
            && Self::proved_id_current(
                gate,
                saved,
                connection.stable_id(),
                connection.remote_id(),
                connection.alpn(),
            )
    }
    fn proved_id_current(
        gate: &GateState,
        saved: &SavedNode,
        stable: usize,
        peer: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> bool {
        if saved.guest_pair(peer, alpn) {
            return Self::permits(saved, peer, alpn)
                && gate
                    .control_sessions
                    .get(&stable)
                    .is_some_and(|s| s.peer == peer && s.alpn == alpn && s.connection.is_open());
        }
        if alpn == ADMISSION_ROTATION_ALPN {
            return saved.rotation_contact(peer, alpn, false)
                && gate.proofs.iter().any(|proof| {
                    saved
                        .rotation_credential(proof.scope().secret_generation())
                        .is_some_and(|(scope, secret)| {
                            proof.applies_to_id(stable, &scope)
                                && proof.credential_fingerprint() == &secret.fingerprint(&scope)
                        })
                });
        }
        let (Ok(invitation), Some(secret)) = (saved.invitation(), saved.secret) else {
            return false;
        };
        let scope = AdmissionScope::new(*invitation.anchor.root.as_bytes(), saved.generation);
        let fingerprint = AdmissionSecret::from_saved(secret).fingerprint(&scope);
        Self::permits(saved, peer, alpn)
            && gate.proofs.iter().any(|proof| {
                proof.applies_to_id(stable, &scope)
                    && proof.credential_fingerprint() == &fingerprint
            })
    }

    #[cfg(feature = "rtc-probe")]
    pub(super) fn rtc_qualification(
        &self,
        connection: &(impl AuthenticatedControl + ?Sized),
    ) -> Result<
        (
            Arc<std::sync::atomic::AtomicU64>,
            u64,
            n0_watcher::Direct<u64>,
        ),
        JsValue,
    > {
        let mut gate = self.0.lock().unwrap();
        let saved = gate.saved.as_ref().ok_or_else(rejected)?;
        if !Self::proved_member_current(&gate, saved, connection) {
            return Err(rejected());
        }
        gate.rtc_qualifications
            .retain(|_, source| source.original.is_open());
        let stable = connection.stable_id();
        if !gate.rtc_qualifications.contains_key(&stable) {
            // At most one source per admitted connection. Independent control
            // sessions are already bounded at admission.
            let current = gate
                .qualification_revision
                .load(std::sync::atomic::Ordering::Acquire);
            gate.rtc_qualifications.insert(
                stable,
                RtcQualificationSource {
                    original: connection.revocation_handle(),
                    revision: Arc::new(std::sync::atomic::AtomicU64::new(current)),
                    updates: n0_watcher::Watchable::new(current),
                    retired: false,
                },
            );
        }
        let source = &gate.rtc_qualifications[&stable];
        let revision = source.revision.clone();
        let observed = revision.load(std::sync::atomic::Ordering::Acquire);
        Ok((revision, observed, source.updates.watch()))
    }
}
impl crate::connection_coordinator::MemberPathAdapter<ControlHandle> for BrowserGate {
    fn capabilities(
        &self,
        role: crate::connection_coordinator::AttemptRole,
    ) -> crate::connection_coordinator::RuntimeCapabilities {
        use crate::connection_coordinator::{Platform, RELAY, RTC, RtcRole, RuntimeCapabilities};
        let state = self.0.lock().unwrap();
        let relay = state
            .saved
            .as_ref()
            .is_some_and(|saved| !Self::permitted_relay_origins(saved).is_empty())
            || state
                .member_data
                .as_ref()
                .is_some_and(|transport| transport.permitted());
        // Both role adapters share this runtime capability and resource permission.
        let supported = state
            .rtc_capability
            .as_ref()
            .is_some_and(|capability| capability.supported == Some(true));
        let allowed = {
            #[cfg(feature = "rtc-probe")]
            {
                supported
                    && state
                        .rtc_capability
                        .as_ref()
                        .is_some_and(|capability| capability.effective)
                    && state.rtc.as_ref().is_some_and(|rtc| rtc.resource_allowed())
            }
            #[cfg(not(feature = "rtc-probe"))]
            {
                false
            }
        };
        RuntimeCapabilities {
            runtime: Platform::Browser,
            supported: RELAY | if supported { RTC } else { 0 },
            permitted: if relay { RELAY } else { 0 } | if allowed { RTC } else { 0 },
            rtc_role: RtcRole::for_attempt(role, supported),
        }
    }
    fn existing_relay(&self, connection: &ControlHandle) -> Option<iroh::TransportAddr> {
        let gate = self.0.lock().unwrap();
        let saved = gate.saved.as_ref()?;
        connection
            .paths()
            .iter()
            .filter(|path| Self::permits_relay_path(&gate, saved, path.remote_addr()))
            .max_by_key(|path| path.is_selected())
            .map(|path| path.remote_addr().clone())
    }
    fn committed(&self, connection: &ControlHandle, report: serde_json::Value) {
        let mut state = self.0.lock().unwrap();
        if state.member_reports.len() >= 32 {
            let live: Vec<_> = state
                .connections
                .iter()
                .filter_map(|weak| weak.upgrade())
                .map(|connection| connection.stable_id())
                .collect();
            state
                .member_reports
                .retain(|stable, _| live.contains(stable));
        }
        if is_request_alpn(connection.alpn()) {
            if tracks_request_diagnostics(connection.alpn())
                && let Some(handshake) = state.request_handshake.as_mut()
            {
                handshake["coordinator"] = report;
            }
            return;
        }
        let entry = state
            .member_reports
            .entry(connection.stable_id())
            .or_insert_with(|| serde_json::json!({}));
        if entry["finalized"] == true && entry["finalReleaseFreshAck"] == true {
            // Deferred RTC preparation remains provisional until this common
            // bilateral Ready and its post-finalizer authority checks commit.
            entry["switched"] = serde_json::json!(true);
        }
        entry["coordinator"] = report;
    }
    fn authorization_revision(
        &self,
        connection: &ControlHandle,
        purpose: crate::connection_coordinator::SessionPurpose,
    ) -> std::io::Result<u64> {
        if connection.close_reason().is_some() {
            return Err(ControlFailure::DataPathUnavailable.into_io());
        }
        if purpose == crate::connection_coordinator::SessionPurpose::AdmissionRequest {
            return Ok(self
                .0
                .lock()
                .unwrap()
                .qualification_revision
                .load(std::sync::atomic::Ordering::Acquire));
        }
        #[cfg(feature = "rtc-probe")]
        {
            self.rtc_qualification(connection)
                .map(|(_, revision, _)| revision)
                .map_err(|_| ControlFailure::IdentityOrAdmissionRejected.into_io())
        }
        #[cfg(not(feature = "rtc-probe"))]
        {
            let _ = connection;
            Ok(self
                .0
                .lock()
                .unwrap()
                .qualification_revision
                .load(std::sync::atomic::Ordering::Acquire))
        }
    }
    fn check<'a>(
        &'a self,
        connection: &'a ControlHandle,
        purpose: crate::connection_coordinator::SessionPurpose,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send + 'a {
        send_wrapper::SendWrapper::new(async move {
            if connection.close_reason().is_some() {
                return Err(ControlFailure::DataPathUnavailable.into_io());
            }
            let snapshot =
                if purpose == crate::connection_coordinator::SessionPurpose::AdmissionRequest {
                    self.restricted_snapshot(connection).await
                } else {
                    self.qualified_snapshot(connection).await
                };
            snapshot.map(|_| ()).map_err(|_| {
                // The control connection can close while the saved membership is being read.
                if connection.close_reason().is_some() {
                    ControlFailure::DataPathUnavailable.into_io()
                } else {
                    ControlFailure::IdentityOrAdmissionRejected.into_io()
                }
            })
        })
    }
    fn prepare<'a>(
        &'a self,
        endpoint: Option<&'a Endpoint>,
        connection: &'a ControlHandle,
        attempt: crate::connection_coordinator::ProtectedAttempt,
        plan: crate::connection_coordinator::PathPlan,
    ) -> impl std::future::Future<
        Output = std::io::Result<crate::connection_coordinator::PreparedPath>,
    > + Send
    + 'a {
        send_wrapper::SendWrapper::new(async move {
            let _ = endpoint;
            use crate::connection_coordinator::{PathPlan, PreparedPath};
            match plan {
                #[cfg(feature = "rtc-probe")]
                PathPlan::Rtc => {
                    let saved = self
                        .qualified_snapshot(connection)
                        .await
                        .map_err(|_| ControlFailure::IdentityOrAdmissionRejected.into_io())?;
                    let transport = self
                        .0
                        .lock()
                        .unwrap()
                        .rtc
                        .clone()
                        .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
                    let (mut report, prepared) = rtc_member::bootstrap_control_unified(
                        connection, self, &saved, &transport, attempt,
                    )
                    .await
                    .map_err(ControlFailure::into_io)?;
                    report["capabilitiesVersion"] = serde_json::json!(1);
                    self.remember_bootstrap(connection, report);
                    Ok(prepared)
                }
                PathPlan::ExistingRelay => {
                    let route = self
                        .existing_relay(connection)
                        .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
                    let gate = self.clone();
                    let current_route = route.clone();
                    Ok(PreparedPath::candidate(connection, route, move || {
                        let state = gate.0.lock().unwrap();
                        let saved = state
                            .saved
                            .as_ref()
                            .ok_or_else(|| ControlFailure::IdentityOrAdmissionRejected.into_io())?;
                        if BrowserGate::permits_relay_path(&state, saved, &current_route) {
                            Ok(())
                        } else {
                            Err(ControlFailure::DataPathUnavailable.into_io())
                        }
                    }))
                }
                PathPlan::Relay => {
                    let (path_id, route, _report) =
                        self.prepare_relay(connection, attempt.log).await?;
                    #[cfg(feature = "rtc-probe")]
                    self.remember_bootstrap(connection, _report);
                    Ok(PreparedPath::candidate(connection, route, || Ok(()))
                        .with_exact_path_id(path_id.to_string()))
                }
                _ => {
                    let _ = attempt;
                    Err(ControlFailure::DataPathUnavailable.into_io())
                }
            }
        })
    }

    fn prepare_active<'a>(
        &'a self,
        endpoint: Option<&'a Endpoint>,
        original: &'a ControlHandle,
        control: &'a ControlHandle,
        attempt: crate::connection_coordinator::ProtectedAttempt,
        plan: crate::connection_coordinator::PathPlan,
    ) -> impl std::future::Future<
        Output = std::io::Result<crate::connection_coordinator::PreparedPath>,
    > + Send
    + 'a {
        let _ = endpoint;
        send_wrapper::SendWrapper::new(async move {
            match plan {
                #[cfg(feature = "rtc-probe")]
                crate::connection_coordinator::PathPlan::Rtc => {
                    let saved = self
                        .qualified_snapshot(original)
                        .await
                        .map_err(|_| ControlFailure::IdentityOrAdmissionRejected.into_io())?;
                    let transport = self
                        .0
                        .lock()
                        .unwrap()
                        .rtc
                        .clone()
                        .ok_or_else(|| ControlFailure::DataPathUnavailable.into_io())?;
                    rtc_member::bootstrap_control_active(
                        original, control, self, &saved, &transport, attempt,
                    )
                    .await
                    .map_err(ControlFailure::into_io)
                }
                _ => Err(ControlFailure::DataPathUnavailable.into_io()),
            }
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct BrowserBeforeConnect(pub(super) BrowserGate);
impl EndpointHooks for BrowserBeforeConnect {
    async fn before_connect(&self, target: &EndpointAddr, alpn: &[u8]) -> BeforeConnectOutcome {
        let permitted = self.permits(target, alpn);
        #[cfg(feature = "miocube-test-hooks")]
        if permitted && alpn == member_services::FUSED_MEMBER_ALPN {
            let hold = {
                let mut state = self.0.0.lock().unwrap();
                state
                    .held_member_dials
                    .get_mut(&target.id)
                    .map(|(hold, count)| {
                        *count += 1;
                        hold.clone()
                    })
            };
            if let Some(hold) = hold {
                hold.cancelled().await;
                return BeforeConnectOutcome::Reject;
            }
        }
        if permitted {
            BeforeConnectOutcome::Accept
        } else {
            BeforeConnectOutcome::Reject
        }
    }

    async fn before_connect_with_context(
        &self,
        target: &EndpointAddr,
        alpn: &[u8],
        context: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> BeforeConnectOutcome {
        if let Some(context) =
            context.and_then(|value| value.downcast_ref::<migration::WireScope>())
        {
            if !context.matches(target.id, alpn) {
                return BeforeConnectOutcome::Reject;
            }
            return BrowserBeforeConnect(context.gate.clone())
                .before_connect(target, alpn)
                .await;
        }
        self.before_connect(target, alpn).await
    }
}

impl BrowserBeforeConnect {
    fn permits(&self, target: &EndpointAddr, alpn: &[u8]) -> bool {
        let state = self.0.0.lock().unwrap();
        let pairing = alpn == crate::invitation_pairing::PAIRING_ALPN
            && state.pairing_peer == Some(target.id);
        pairing
            || state
                .saved
                .as_ref()
                .is_some_and(|saved| BrowserGate::permits(saved, target.id, alpn))
    }
}

#[cfg(feature = "miocube-test-hooks")]
#[wasm_bindgen]
impl BrowserNetwork {
    /// Test-only: stop selected fused dials when the endpoint sees the actual
    /// connect call, after shared construction capacity has been acquired.
    pub fn hold_member_dials(&self, peers: String) -> Result<(), JsValue> {
        let peers: Vec<String> = serde_json::from_str(&peers).map_err(error)?;
        let mut state = self.gate.0.lock().unwrap();
        if peers.len() > iroh::endpoint::MEMBER_BUILD_LIMIT + 1
            || !state.held_member_dials.is_empty()
        {
            return Err(rejected());
        }
        state.held_member_dials = peers
            .into_iter()
            .map(|peer| Ok((peer.parse().map_err(error)?, (Default::default(), 0))))
            .collect::<Result<_, JsValue>>()?;
        Ok(())
    }

    /// Release a held hook by refusing just that attempted connect.
    pub fn reject_held_member_dial(&self, peer: String) -> Result<(), JsValue> {
        let peer: iroh::EndpointId = peer.parse().map_err(error)?;
        let state = self.gate.0.lock().unwrap();
        let (hold, _) = state.held_member_dials.get(&peer).ok_or_else(rejected)?;
        hold.cancel();
        Ok(())
    }

    pub fn member_dial_entries(&self) -> Result<String, JsValue> {
        let state = self.gate.0.lock().unwrap();
        let entries: BTreeMap<_, _> = state
            .held_member_dials
            .iter()
            .map(|(peer, (_, count))| (peer.to_string(), count))
            .collect();
        serde_json::to_string(&entries).map_err(error)
    }
}
impl BrowserGate {
    async fn authenticate(
        &self,
        connection: &ControlHandle,
    ) -> std::io::Result<n0_future::time::Instant> {
        let saved = self.0.lock().unwrap().saved.clone();

        let Some(saved) = saved.filter(|saved| {
            Self::control_permitted(
                saved,
                connection.remote_id(),
                connection.alpn(),
                connection.side().is_client(),
            )
        }) else {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        };
        let handshake_started = n0_future::time::Instant::now();
        if tracks_request_diagnostics(connection.alpn()) {
            self.0.lock().unwrap().request_handshake = Some(serde_json::json!({
                "local_id": hex::encode(saved.identity().as_bytes()),
                "remote_id": connection.remote_id().to_string(),
                "alpn": String::from_utf8_lossy(connection.alpn()),
                "stable_id": connection.stable_id(),
                "expected_contact_verified": connection.side().is_client(),
                "tls_authenticated": true,
                "stage": "unified-request-confirmation",
                "business_handle": false,
                "stats": format!("{:?}", connection.stats()),
            }));
        }
        // No 0-RTT API is exposed. Members retain mutual proof and stage
        // agreement; requests wait for the shared restricted nonce confirmation.
        let proof = if requires_member_proof(connection.alpn())
            && !(saved.guest_pair(connection.remote_id(), connection.alpn()))
        {
            let generation = if connection.alpn() == ADMISSION_ROTATION_ALPN {
                crate::admission_rotation_wire::negotiate_generation(connection, saved.generation)
                    .await
                    .map_err(|_| ControlFailure::IdentityOrAdmissionRejected.into_io())?
            } else {
                saved.generation
            };
            let Some((scope, secret)) = saved.rotation_credential(generation) else {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            };
            let result = if connection.side().is_client() {
                crate::admission_proof::prove_client(connection, &scope, &secret).await
            } else {
                crate::admission_proof::prove_server(connection, &scope, &secret).await
            };
            match result {
                Ok(proof) => Some(proof),
                Err(_) => {
                    return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
                }
            }
        } else {
            None
        };
        let request_deadline = self
            .0
            .lock()
            .unwrap()
            .request_deadline
            .filter(|_| tracks_request_diagnostics(connection.alpn()));
        let agreement_budget = crate::connection_budget::remaining(
            match (connection.caller_deadline(), request_deadline) {
                (Some(caller), Some(request)) => Some(caller.min(request)),
                (caller, request) => caller.or(request),
            },
        );
        let agreed = is_request_alpn(connection.alpn())
            || connection.alpn() == member_services::FUSED_MEMBER_ALPN
            || n0_future::time::timeout(agreement_budget, async {
                let exchange = if connection.side().is_client() {
                    connection.open_control_exchange().await.ok()?
                } else {
                    connection.accept_control_exchange().await.ok()?
                };
                let format = ControlMessageFormat::Fixed { length: 1 };
                exchange.send_message(format, &[1]).await.ok()?;
                exchange.finish_send().await.ok()?;
                let response = exchange.recv_message(format).await.ok()?;
                (response == [1]).then_some(())
            })
            .await
            .ok()
            .flatten()
            .is_some();

        if tracks_request_diagnostics(connection.alpn()) {
            let mut state = self.0.lock().unwrap();
            if let Some(report) = state.request_handshake.as_mut() {
                report["agreement_elapsed_ms"] = serde_json::json!(0);
                report["agreement_mode"] = serde_json::json!("unified-session/1");
                report["legacy_agreement_executed"] = serde_json::json!(false);
                report["stage"] = serde_json::json!("unified-request-confirmation");
                report["stats"] = serde_json::json!(format!("{:?}", connection.stats()));
            }
        }
        if !agreed {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        let mut gate = self.0.lock().unwrap();
        if !gate.saved.as_ref().is_some_and(|current| {
            Self::control_permitted(
                current,
                connection.remote_id(),
                connection.alpn(),
                connection.side().is_client(),
            ) && proof.as_ref().is_none_or(|proof| {
                (connection.alpn() == ADMISSION_ROTATION_ALPN
                    || current.generation == saved.generation)
                    && current
                        .rotation_credential(proof.scope().secret_generation())
                        .is_some_and(|(scope, secret)| {
                            proof.applies_to(connection, &scope)
                                && proof.credential_fingerprint() == &secret.fingerprint(&scope)
                        })
            })
        }) {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        gate.proofs.retain(BootstrapProof::is_live);
        gate.control_sessions
            .retain(|_, session| session.connection.is_open());
        // Independent control sessions must reserve a slot before publishing
        // their proof. Fused standby retention is enforced after handoff.
        if gate.control_sessions.contains_key(&connection.stable_id())
            || !crate::standby_schedule::has_gate_slot(
                gate.control_sessions
                    .values()
                    .map(|session| session.alpn.as_slice()),
                connection.alpn(),
            )
        {
            return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
        }
        gate.proofs.extend(proof);
        gate.control_sessions.insert(
            connection.stable_id(),
            BrowserControlSession {
                connection: connection.revocation_handle(),
                peer: connection.remote_id(),
                alpn: connection.alpn().to_vec(),
                client: connection.side().is_client(),
            },
        );
        // A weak close future does not pin the transport or the gate.
        // Re-check liveness: a replacement may already occupy this key.
        let closed = connection.revocation_handle().closed();
        let stable = connection.stable_id();
        let owner = Arc::downgrade(&self.0);
        wasm_bindgen_futures::spawn_local(async move {
            closed.await;
            if let Some(owner) = owner.upgrade() {
                let mut gate = owner.lock().unwrap();
                if gate
                    .control_sessions
                    .get(&stable)
                    .is_some_and(|s| !s.connection.is_open())
                {
                    gate.control_sessions.remove(&stable);
                }
                gate.connections.retain(|weak| weak.is_open());
                gate.service_streams
                    .retain(member_services::ServiceScope::is_live);
                gate.proofs.retain(BootstrapProof::is_live);
            }
        });
        Ok(handshake_started)
    }
}
impl BrowserGate {
    async fn admit_in_scope(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> std::io::Result<iroh::endpoint::AdmissionOutcome> {
        send_wrapper::SendWrapper::new(async {
            if connection.alpn() == crate::invitation_pairing::PAIRING_ALPN {
                if !self.pairing_permitted(connection) {
                    return Err(std::io::Error::other("invitation pairing rejected"));
                }
                return iroh::endpoint::EndpointAdmission::admit(
                    &crate::invitation_pairing::PairingGate,
                    connection,
                )
                .await;
            }
            use crate::connection_coordinator::SessionPurpose;
            let handle = connection.control_handle();
            let started = self.authenticate(&handle).await?;
            let purpose = SessionPurpose::from_alpn(connection.alpn());
            if purpose.is_none() || purpose == Some(SessionPurpose::ActiveImprovement) {
                let gate = self.clone();
                return Ok(
                    iroh::endpoint::AdmissionOutcome::ControlOnlyWithConfirmation(
                        iroh::endpoint::ControlConfirmation::with_control(move |control| {
                            Box::pin(async move {
                                if iroh::endpoint::EndpointAdmission::is_current(&gate, control) {
                                    Ok(())
                                } else {
                                    Err(ControlFailure::IdentityOrAdmissionRejected.into_io())
                                }
                            })
                        }),
                    ),
                );
            }
            let prepared =
                crate::connection_coordinator::prepare_control_session(None, &handle, self).await?;
            let gate = self.clone();
            prepared
                .into_outcome(
                    connection,
                    || {
                        let mut ids = Vec::new();
                        let state = self.0.lock().unwrap();
                        if state
                            .member_data
                            .as_ref()
                            .is_some_and(|data| data.permitted())
                        {
                            ids.push(crate::member_data::DATA_TRANSPORT_ID);
                        }
                        #[cfg(feature = "rtc-probe")]
                        if state.rtc.as_ref().is_some_and(|rtc| rtc.resource_allowed()) {
                            ids.push(crate::rtc_transport::TRANSPORT_ID);
                        }
                        ids
                    },
                    |prepared| {
                        iroh::endpoint::ControlConfirmation::with_control(move |control| {
                            Box::pin(send_wrapper::SendWrapper::new(async move {
                                let result =
                                    prepared.confirm(&control.control_handle(), &gate).await;
                                if tracks_request_diagnostics(control.alpn()) {
                                    if let Some(report) =
                                        gate.0.lock().unwrap().request_handshake.as_mut()
                                    {
                                        report["confirmation_elapsed_ms"] =
                                            serde_json::json!(started.elapsed().as_millis());
                                        report["stage"] = serde_json::json!(if result.is_ok() {
                                            "restricted-A"
                                        } else {
                                            "unified-request-confirmation-failed"
                                        });
                                        report["stats"] =
                                            serde_json::json!(format!("{:?}", control.stats()));
                                    }
                                }
                                result
                            }))
                        })
                    },
                )
                .await
        })
        .await
    }
}

impl iroh::endpoint::EndpointAdmission for BrowserGate {
    async fn admit(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> std::io::Result<iroh::endpoint::AdmissionOutcome> {
        let gate = if let Some(scope) = connection.application_context::<migration::WireScope>() {
            if !connection.side().is_client()
                || !scope.matches(connection.remote_id(), connection.alpn())
            {
                return Err(ControlFailure::IdentityOrAdmissionRejected.into_io());
            }
            &scope.gate
        } else {
            self
        };
        gate.admit_in_scope(connection).await
    }

    fn is_current(&self, connection: &iroh::endpoint::ControlConnection) -> bool {
        if connection.alpn() == crate::invitation_pairing::PAIRING_ALPN {
            return self.pairing_permitted(connection);
        }
        let gate = connection
            .application_context::<migration::WireScope>()
            .map_or(self, |scope| &scope.gate);
        let state = gate.0.lock().unwrap();
        let Some(saved) = state.saved.as_ref() else {
            return false;
        };
        state
            .control_sessions
            .get(&connection.stable_id())
            .is_some_and(|session| {
                session.peer == connection.remote_id()
                    && session.alpn == connection.alpn()
                    && session.permitted(saved)
                    && (!requires_member_proof(connection.alpn())
                        || Self::proved_member_current(&state, saved, connection))
            })
    }
    fn business_released(&self, connection: &Connection) {
        if connection
            .application_context::<migration::WireScope>()
            .is_some()
        {
            // The caller owns the only provisional data connection.
            return;
        }
        let mut state = self.0.lock().unwrap();
        state.connections.retain(|weak| weak.is_open());
        state.connections.push(connection.weak_handle());
        drop(state);
        if matches!(
            connection.alpn(),
            BUSINESS_ALPN | member_services::FUSED_MEMBER_ALPN
        ) {
            self.maintenance().register(connection);
        }
    }
}

#[path = "node_state.rs"]
mod node_state;

impl iroh::endpoint::MemberFusionAdmission for BrowserGate {
    async fn authorize(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> io::Result<iroh::endpoint::ControlConfirmation> {
        send_wrapper::SendWrapper::new(self.authenticate(&connection.control_handle())).await?;
        let gate = self.clone();
        Ok(iroh::endpoint::ControlConfirmation::with_control(
            move |control| {
                Box::pin(async move {
                    if iroh::endpoint::EndpointAdmission::is_current(&gate, control) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                })
            },
        ))
    }
    async fn prepare_member_data(
        &self,
        connection: &iroh::endpoint::ControlConnection,
        allowed: &[u64],
    ) -> io::Result<Option<iroh::endpoint::AdmissionOutcome>> {
        send_wrapper::SendWrapper::new(async {
            crate::member_service::browser_bootstrap(connection, true).await?;
            let prepared = crate::connection_coordinator::prepare_control_session(
                None,
                &connection.control_handle(),
                self,
            )
            .await?;
            let gate = self.clone();
            prepared
                .into_outcome(
                    connection,
                    || allowed.to_vec(),
                    |prepared| {
                        iroh::endpoint::ControlConfirmation::with_control(move |control| {
                            Box::pin(send_wrapper::SendWrapper::new(async move {
                                prepared.confirm(&control.control_handle(), &gate).await
                            }))
                        })
                    },
                )
                .await
                .map(Some)
        })
        .await
    }
    fn is_current(&self, connection: &iroh::endpoint::ControlConnection) -> bool {
        iroh::endpoint::EndpointAdmission::is_current(self, connection)
    }
    fn custom_data_transports(&self) -> Vec<u64> {
        let state = self.0.lock().unwrap();
        let mut transports = Vec::new();
        if state.member_relay.is_some()
            || state
                .member_data
                .as_ref()
                .is_some_and(|data| data.permitted())
        {
            transports.push(crate::member_data::DATA_TRANSPORT_ID);
        }
        #[cfg(feature = "rtc-probe")]
        if state.rtc.as_ref().is_some_and(|rtc| rtc.resource_allowed()) {
            transports.push(crate::rtc_transport::TRANSPORT_ID);
        }
        transports
    }
    fn business_released(&self, connection: &Connection) {
        iroh::endpoint::EndpointAdmission::business_released(self, connection);
    }
}

impl BrowserGate {
    fn member_data_allowed(saved: &SavedNode, via: iroh::EndpointId) -> bool {
        saved
            .resources
            .as_ref()
            .filter(|resources| resources.allows_member_data_relay())
            .and_then(|resources| resources.member_data.as_ref())
            .is_some_and(|entry| {
                entry.forward_data
                    && !entry.disabled
                    && entry.via.parse::<iroh::EndpointId>().ok() == Some(via)
            })
    }
    pub(super) fn retire_member_data(&self) {
        let mut gate = self.0.lock().unwrap();
        for source in gate.member_data_sources.values_mut() {
            source.retire();
        }
    }
    pub(super) fn on_member_data_retired(&self) {
        for original in self.maintenance().live() {
            crate::connection_coordinator::settle_path_withdrawal(
                &original,
                |address| self.permits_repair_survival(&original, address),
                "browser_sdk_path_policy",
                "member_data_retired",
            );
        }
    }
    pub(super) async fn member_data_permission(
        &self,
        original: &Connection,
    ) -> Result<crate::member_data::MemberDataPermission, JsValue> {
        // Async store validation precedes token minting; no JS bool is an
        // admission or resource grant. The callback below is lock-free.
        self.qualified_snapshot(original).await?;
        let mut gate = self.0.lock().unwrap();
        let saved = gate.saved.as_ref().ok_or_else(rejected)?;
        if original.alpn() != BUSINESS_ALPN
            || !Self::proved_member_current(&gate, saved, original)
            || !Self::member_data_allowed(saved, original.remote_id())
            || original.has_open_custom_path(crate::member_data::DATA_TRANSPORT_ID)
        {
            return Err(error(
                "MID1 requires proved outer M and saved explicit ForwardData permission",
            ));
        }
        gate.member_data_sources
            .retain(|_, source| source.original.is_open());
        if gate.member_data_sources.len() >= 16 {
            return Err(error("too many owned member data leases"));
        }
        if gate.member_data_sources.contains_key(&original.stable_id()) {
            return Err(error("outer member already owns a MID1 generation"));
        }
        let source = MemberDataQualificationSource {
            original: original.weak_handle(),
            permitted: Arc::new(AtomicBool::new(true)),
            updates: n0_watcher::Watchable::new(0),
        };
        let permitted = source.permitted.clone();
        let permission = crate::member_data::MemberDataPermission::qualified(
            original,
            source.updates.watch(),
            move || permitted.load(Ordering::Acquire),
        )
        .map_err(error)?;
        gate.member_data_sources
            .insert(original.stable_id(), source);
        Ok(permission)
    }
}

struct MemberDataQualificationSource {
    original: iroh::endpoint::WeakConnectionHandle,
    permitted: Arc<AtomicBool>,
    updates: n0_watcher::Watchable<u64>,
}
impl MemberDataQualificationSource {
    fn retire(&mut self) {
        if self.permitted.swap(false, Ordering::AcqRel) {
            let _ = self.updates.set(1);
        }
    }
}
impl Drop for MemberDataQualificationSource {
    fn drop(&mut self) {
        self.retire();
    }
}

impl BrowserGate {
    pub(super) fn with_runtime(
        saved: &SavedNode,
        encoded: Arc<str>,
        lease: u32,
        capability: crate::rtc_capability::RtcCapability,
        member_data: Option<crate::member_data::BrowserMemberDataTransport>,
        member_relay: crate::shared_member_relay::MemberRelay,
        pairing: bool,
    ) -> Self {
        let gate = Self::default();
        {
            let mut state = gate.0.lock().unwrap();
            state.lease = Some(lease);
            state.rtc_capability = Some(capability);
            state.member_data = member_data;
            state.member_relay = Some(member_relay);
            state.pairing_receiver = pairing;
        }
        if encoded.starts_with("{\"miocube_replica_history\":1,") {
            let (_, bytes) = saved.metadata().expect("validated browser metadata");
            gate.install_version(saved, encoded, bytes, false);
        } else {
            gate.install_encoded(saved, encoded);
        }
        gate
    }

    pub(super) fn relay_permissions(&self) -> RelayPermissions {
        self.0.lock().unwrap().relay_permissions.clone()
    }

    pub(super) fn live_fused_members(&self) -> std::collections::BTreeSet<iroh::EndpointId> {
        self.0
            .lock()
            .unwrap()
            .connections
            .iter()
            .filter_map(|weak| weak.upgrade())
            .filter(|connection| {
                connection.alpn() == member_services::FUSED_MEMBER_ALPN
                    && connection.close_reason().is_none()
            })
            .map(|connection| connection.remote_id())
            .collect()
    }

    pub(super) fn same_node(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn subscribe(&self) -> tokio::sync::watch::Receiver<StateCursor> {
        self.0.lock().unwrap().changes.subscribe()
    }

    pub(super) async fn wait_for_change(
        &self,
        after: u64,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let mut updates = self.subscribe();
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            changed = updates.wait_for(|cursor| cursor.revision != after) => changed.is_ok(),
        }
    }

    pub(super) fn start_request(&self, deadline: n0_future::time::Instant) {
        self.0.lock().unwrap().request_deadline = Some(deadline);
    }

    pub(super) fn select_pairing_peer(&self, peer: iroh_base::EndpointId) {
        self.0.lock().unwrap().pairing_peer = Some(peer);
    }

    pub(super) fn finish_pairing(&self) {
        let mut state = self.0.lock().unwrap();
        state.pairing_peer = None;
        state.pairing_receiver = false;
    }

    #[cfg(feature = "rtc-probe")]
    pub(super) fn attach_rtc(&self, rtc: crate::rtc_transport::RtcTransport) {
        self.0.lock().unwrap().rtc = Some(rtc);
    }

    pub(super) fn record_receipt(&self, receipt: serde_json::Value) {
        self.0.lock().unwrap().receipt_delivery = Some(receipt);
    }

    pub(super) fn record_migration_failure(&self, failure: Option<String>) {
        self.0.lock().unwrap().migration_failure = failure;
    }

    pub(super) fn track_service(
        &self,
        scope: member_services::ServiceScope,
    ) -> Result<(), JsValue> {
        let mut state = self.0.lock().unwrap();
        if !scope.refresh(state.saved.as_ref().ok_or_else(rejected)?, false) {
            return Err(rejected());
        }
        state
            .service_streams
            .retain(member_services::ServiceScope::is_live);
        state.service_streams.push(scope);
        Ok(())
    }

    /// A migration uses the same storage writer while keeping its provisional
    /// membership and control sessions separate from the active network.
    pub(super) fn migration_scope(&self, saved: &SavedNode, lease: u32) -> Self {
        let gate = Self(Default::default(), Default::default(), self.2.clone());
        {
            let active = self.0.lock().unwrap();
            let mut state = gate.0.lock().unwrap();
            state.lease = Some(lease);
            state.migration_owner = Some(Arc::downgrade(&self.0));
            state.rtc_capability = active.rtc_capability.clone();
            state.member_data = active.member_data.clone();
            #[cfg(feature = "rtc-probe")]
            {
                state.rtc = active.rtc.clone();
            }
        }
        gate.install(saved);
        gate
    }

    pub(super) fn check_rotation_session(
        &self,
        saved: &SavedNode,
        connection: &ControlOwner,
    ) -> Result<(), JsValue> {
        let state = self.0.lock().unwrap();
        let stable = connection.stable_id();
        let session = state.control_sessions.get(&stable).is_some_and(|session| {
            session.alpn == connection.alpn()
                && session.peer == connection.remote_id()
                && session.permitted(saved)
        });
        let proof = connection.alpn() != ADMISSION_ROTATION_ALPN
            || Self::proved_id_current(
                &state,
                saved,
                stable,
                connection.remote_id(),
                connection.alpn(),
            );
        if session && proof {
            Ok(())
        } else {
            Err(rejected())
        }
    }

    pub(super) fn diagnostics(&self) -> serde_json::Value {
        let state = self.0.lock().unwrap();
        serde_json::json!({
            "rtcCapability":state.rtc_capability,
            "relayChecks":state.relay_checks.iter().flat_map(|attempt| attempt.checks.iter()).collect::<Vec<_>>(),
            "gate":state.request_handshake,"admissionReceipt":state.receipt_delivery,
            "migrationFailure":state.migration_failure,"memberBootstraps":state.member_reports,

        })
    }

    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    pub(super) fn rtc_status(&self) -> serde_json::Value {
        let state = self.0.lock().unwrap();
        serde_json::json!({
            "cleanupObservers":state.rtc_cleanup_observers,
            "memberBootstraps":state.member_reports,
            "sourceRevision":state.qualification_revision.load(Ordering::Acquire),
            "secretGeneration":state.saved.as_ref().map(|saved|saved.generation),
        })
    }

    pub(super) fn session_status(&self, connection: &Connection) -> serde_json::Value {
        let state = self.0.lock().unwrap();
        let authorized = state.saved.as_ref().is_some_and(|saved| {
            let Ok(invitation) = saved.invitation() else {
                return false;
            };
            let scope = AdmissionScope::new(*invitation.anchor.root.as_bytes(), saved.generation);
            Self::permits(saved, connection.remote_id(), connection.alpn())
                && state
                    .proofs
                    .iter()
                    .any(|proof| proof.applies_to(connection, &scope))
        });
        let mut status = serde_json::json!({
            "memberAuthorized":authorized,
            "currentPermission": Self::replica_allowed_at(&state, connection),
            "secretGeneration":state.saved.as_ref().map(|saved|saved.generation),
            "sourceRevision":state.qualification_revision.load(Ordering::Acquire),
            "bootstrap":state.member_reports.get(&connection.stable_id()),
        });
        #[cfg(feature = "rtc-probe")]
        {
            status["permissionRevision"] = serde_json::json!(
                state
                    .rtc_qualifications
                    .get(&connection.stable_id())
                    .map(|source| source.revision.load(Ordering::Acquire))
            );
        }
        status
    }

    fn replica_allowed_at(state: &GateState, connection: &Connection) -> bool {
        connection.alpn() == REPLICA_ALPN
            && state
                .saved
                .as_ref()
                .is_some_and(|saved| Self::proved_member_current(state, saved, connection))
    }

    pub(super) fn replica_allowed(&self, connection: &Connection) -> bool {
        Self::replica_allowed_at(&self.0.lock().unwrap(), connection)
    }

    #[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
    pub(super) fn observe_rtc_cleanup(&self) -> CleanupObserver {
        self.0.lock().unwrap().rtc_cleanup_observers += 1;
        CleanupObserver(self.clone())
    }

    #[cfg(feature = "rtc-probe")]
    pub(super) fn record_rtc_prepare(
        &self,
        original: &ControlHandle,
        control: &ControlHandle,
        stage: &str,
        completed: bool,
        offerer: bool,
    ) {
        let stable = original.stable_id();
        let mut state = self.0.lock().unwrap();
        if state.member_reports.len() >= 32 && !state.member_reports.contains_key(&stable) {
            return;
        }
        let report = state
            .member_reports
            .entry(stable)
            .or_insert_with(|| serde_json::json!({}));
        report["activeRtcPrepareProgress"] = serde_json::json!({
            "version":1,"stage":stage,"completed":completed,
            "role":if offerer { "offerer" } else { "answerer" },
            "originalOpen":original.close_reason().is_none(),
            "controlOpen":control.close_reason().is_none(),
            "controlPeerMatchesOriginal":control.remote_id()==original.remote_id(),
        });
    }
}

#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
pub(super) struct CleanupObserver(BrowserGate);
#[cfg(all(feature = "rtc-probe", any(test, feature = "miocube-test-hooks")))]
impl Drop for CleanupObserver {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().rtc_cleanup_observers -= 1;
    }
}

impl BrowserGate {
    /// Shared committed node. Storage writers clone a candidate separately;
    /// permission readers never copy pending originals or revalidate journals.
    pub(super) fn service_snapshot(&self) -> Result<Arc<SavedNode>, JsValue> {
        self.0.lock().unwrap().saved.clone().ok_or_else(rejected)
    }
}

impl BrowserGate {
    fn pairing_permitted(&self, connection: &iroh::endpoint::ControlConnection) -> bool {
        let state = self.0.lock().unwrap();
        if connection.side().is_client() {
            state.pairing_peer == Some(connection.remote_id())
        } else {
            state.pairing_receiver
        }
    }
}

impl BrowserGate {
    pub(super) fn clear_pairing_peer(&self) {
        self.0.lock().unwrap().pairing_peer = None;
    }
}

impl BrowserGate {
    pub(super) fn install_active_responder(
        &self,
        endpoint: &RestrictedEndpoint,
        incoming: &std::rc::Rc<incoming::IncomingDispatcher>,
    ) {
        let gate = self;
        {
            let active_endpoint = endpoint.clone();
            let active_gate = gate.clone();
            let budget_gate = gate.clone();
            incoming.install_active(
                crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN,
                1,
                move || budget_gate.active_control_timeout(),
                move |accepting, responder_deadline| {
                    let endpoint = active_endpoint.clone();
                    let gate = active_gate.clone();
                    async move {
                        if responder_deadline <= n0_future::time::Instant::now() {
                            return;
                        }
                        let accepting = accepting.with_caller_deadline(responder_deadline);
                        let Ok(Ok(control)) = n0_future::time::timeout(
                            responder_deadline
                                .saturating_duration_since(n0_future::time::Instant::now()),
                            accepting.into_control(),
                        )
                        .await
                        else {
                            return;
                        };
                        let control = Arc::new(control).retain_control();
                        let _control = RequestConnection(Some(control.clone()));
                        let lookup_gate = gate.clone();
                        let maintenance = gate.maintenance();
                        let result = n0_future::time::timeout(
                            responder_deadline
                                .saturating_duration_since(n0_future::time::Instant::now()),
                            async {
                                if gate.qualified_snapshot(&control).await.is_err() {
                                    return Err(
                                        ControlFailure::IdentityOrAdmissionRejected.into_io()
                                    );
                                }
                                crate::connection_coordinator::serve_active_session(
                                    &endpoint,
                                    &control.path_handle(&endpoint),
                                    &gate,
                                    &maintenance,
                                    responder_deadline,
                                    move |peer, binding| {
                                        lookup_gate.member_connection_for_binding(peer, binding)
                                    },
                                )
                                .await
                            },
                        )
                        .await
                        .map_err(|_| std::io::Error::other("active improvement deadline exceeded"))
                        .and_then(|result| result);
                        if let Err(error) = result
                            && control.close_reason().is_none()
                        {
                            crate::connection_coordinator::close_active_failure(&control, &error);
                        }
                    }
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn restored_admin_snapshot_requires_a_receipt_and_current_membership() {
        use crate::{
            management_action::ManagementAction,
            management_auth::ManagementRecord,
            node_backup::{ReplacementPackage, ReplacementReceipt, RestoredNode},
        };

        let key = SigningKey::generate();
        let mut saved = SavedNode::fresh(*key.as_bytes());
        saved.create().unwrap();
        saved.recovery_exported = true;
        saved.recovery_saved = true;
        let applicant = SigningKey::generate().verifying_key();
        saved.admission.approvals.push(admission::Approval {
            applicant,
            request: [7; 16],
            authorization: None,
            complete: false,
            code: None,
            rejected: false,
            delivery_phase: Some(0),
        });
        let auth = saved.verify().unwrap().unwrap();
        let package = ReplacementPackage::new(saved.identity(), auth.anchor());
        saved.restored = Some(RestoredNode::new(package.clone()));
        let gate = BrowserGate::default();
        let check = |node: &SavedNode, stage: &str| {
            node.verify().unwrap();
            assert_eq!(node.stage(), stage);
            gate.install(node);
            let wire = gate.state_snapshot(false, true).unwrap();
            let snapshot: serde_json::Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(snapshot["status"]["stage"], stage);
            assert_eq!(snapshot["status"]["recovery_saved"], true);
            assert_eq!(snapshot["admission_history"], saved.admission_history());
            let rows = snapshot["pending_admissions"].as_array().unwrap();
            if stage == "Complete" {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["applicant"], applicant.to_string());
                assert_eq!(rows[0]["request_id"], hex::encode([7; 16]));
            } else {
                assert!(rows.is_empty());
            }
        };
        check(&saved, "RestoringAuthorization");
        let mut qualified = saved.clone();
        let state = qualified.restored.as_mut().unwrap();
        state.receipt =
            Some(ReplacementReceipt::sign(package, state.destination, auth.tips(), &key).unwrap());
        check(&qualified, "Complete");

        let root = SigningKey::from_bytes(&saved.creator_seed.unwrap());
        let removal = ManagementRecord::author(
            &auth,
            &root,
            ManagementAction::RemoveMember(saved.identity()),
            None,
        )
        .unwrap();
        let removed = saved.merge_records(vec![removal.into_parts()]).unwrap();
        check(&removed, "Removed");
    }

    #[test]
    fn close_cancels_pending_observation_even_if_a_tick_is_ready() {
        let gate = BrowserGate::default();
        let stop = CancellationToken::new();
        let after = gate.0.lock().unwrap().changes.cursor();
        let mut wait = std::pin::pin!(gate.wait_for_change(after, &stop));
        assert_eq!(wait.as_mut().now_or_never(), None);
        stop.cancel();
        gate.0.lock().unwrap().changes.publish();
        assert_eq!(wait.now_or_never(), Some(false));
    }
}
