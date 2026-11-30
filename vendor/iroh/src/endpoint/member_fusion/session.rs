//! Shared member selection and simultaneous-dial arbitration.
use super::*;

/// Admission-stage messages on one TLS-authenticated candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberFusionEvent {
    /// The larger-ID peer sent readiness on its locally qualified candidate.
    ReadySent,
    /// The smaller-ID peer received readiness on its locally qualified candidate.
    ReadyReceived,
    /// The chooser requested the other endpoint's current qualification of a candidate.
    QualificationRequested,
    /// Both endpoints' qualification of the requested candidate was confirmed.
    QualificationConfirmed,
    /// The requested candidate was unavailable and the reverse candidate was reserved.
    QualificationUnavailable,
    /// The smaller-ID peer committed this connection for the pair.
    Committed,
    /// The larger-ID peer received the committed connection.
    CommitReceived,
    /// The candidate was superseded by the selected connection.
    Superseded,
}

#[derive(Debug, Default)]
pub(super) struct Peer {
    pub(super) state: Mutex<PeerState>,
    pub(super) changed: watch::Sender<()>,
}

#[derive(Debug, Default)]
pub(super) struct PeerState {
    pub(super) dial: Option<Arc<Dial>>,
    pub(super) incoming: usize,
    #[cfg(not(wasm_browser))]
    pub(super) incoming_attempt_id: Option<usize>,
    pub(super) preferred: Vec<Qualification>,
    pub(super) selection: Option<usize>,
    pub(super) live: Option<MemberConnection>,
}

impl PeerState {
    pub(super) fn connection(&self) -> Option<MemberConnection> {
        self.live
            .as_ref()
            .filter(|live| live.close_reason().is_none())
            .cloned()
    }

    pub(super) fn preferred_binding(&self) -> Option<CandidateBinding> {
        self.preferred
            .iter()
            .find(|candidate| candidate.is_current())
            .map(|candidate| candidate.binding)
    }

    pub(super) fn preferred_at(&self, binding: CandidateBinding) -> Option<&Qualification> {
        self.preferred
            .iter()
            .find(|candidate| candidate.binding == binding && candidate.is_current())
    }
}

#[derive(Debug)]
pub(super) struct Dial {
    pub(super) state: Mutex<DialState>,
    pub(super) cancel: CancellationToken,
    pub(super) race_routes: bool,
    #[cfg(not(wasm_browser))]
    pub(super) local_attempt_id: Option<usize>,
}

#[derive(Debug, Default)]
pub(super) struct DialState {
    pub(super) waiters: usize,
    pub(super) satisfied: bool,
    pub(super) result: Option<Result<(), Arc<io::Error>>>,
}

impl Dial {
    pub(super) fn new(cancel: CancellationToken, race_routes: bool) -> Self {
        Self {
            state: Mutex::default(),
            cancel,
            race_routes,
            #[cfg(not(wasm_browser))]
            local_attempt_id: None,
        }
    }

    pub(super) fn join(self: &Arc<Self>) -> Option<Waiter> {
        let mut state = self.state.lock().expect("member dial lock");
        if self.cancel.is_cancelled() {
            return None;
        }
        state.waiters += 1;
        Some(Waiter(self.clone()))
    }

    pub(super) fn satisfy(&self) {
        self.state.lock().expect("member dial lock").satisfied = true;
    }
}

pub(super) struct Waiter(pub(super) Arc<Dial>);

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().expect("member dial lock");
        state.waiters -= 1;
        if state.waiters == 0 && !state.satisfied && state.result.is_none() {
            self.0.cancel.cancel();
        }
    }
}

pub(in crate::endpoint) struct Candidate {
    pub(super) peer: Arc<Peer>,
    pub(super) incoming: bool,
    #[cfg(not(wasm_browser))]
    pub(in crate::endpoint) incoming_attempt_id: Option<usize>,
    pub(super) qualified: Option<CandidateBinding>,
    pub(super) shutdown: CancellationToken,
    pub(super) retention: MemberRetention,
    pub(super) handoff_timeout: Duration,
    #[cfg(feature = "miopunch-test-hooks")]
    pub(super) qualification_gate: Option<Arc<QualificationGate>>,
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if self.incoming || self.qualified.is_some() {
            let mut state = self.peer.state.lock().expect("member peer lock");
            if self.incoming {
                state.incoming -= 1;
                #[cfg(not(wasm_browser))]
                if state.incoming == 0 {
                    state.incoming_attempt_id = None;
                }
            }
            state
                .preferred
                .retain(|preferred| Some(preferred.binding) != self.qualified);
            self.peer.changed.send_modify(|_| {});
        }
    }
}

pub(super) const BINDING_SIZE: usize = 16;
pub(super) type CandidateBinding = [u8; BINDING_SIZE];
pub(super) const STAGE: ControlMessageFormat = ControlMessageFormat::LengthPrefixed16 {
    maximum: BINDING_SIZE,
};
pub(super) const QUALIFIED: &[u8] = b"\x01";
pub(super) const UNAVAILABLE: &[u8] = b"\x00";
pub(super) const COMMIT: &[u8] = b"\x02";
pub(super) const SUPERSEDED: &[u8] = b"\x03";
pub(in crate::endpoint) const SUPERSEDED_REASON: &[u8] = b"member connection superseded";
pub(in crate::endpoint) const MEMBER_ADMISSION_DENIED: &[u8] = b"member fusion admission denied";

#[derive(Debug)]
pub(super) struct Qualification {
    pub(super) binding: CandidateBinding,
    pub(super) connection: WeakControlConnection,
    pub(super) deadline: Instant,
    pub(super) cancellation: Option<CancellationToken>,
}

pub(super) enum ReverseChoice {
    Reserve(Selection),
    Prefer(CandidateBinding),
    Confirm(CandidateBinding, Selection),
}

impl Qualification {
    pub(super) fn is_current(&self) -> bool {
        Instant::now() < self.deadline
            && self.connection.is_open()
            && self
                .cancellation
                .as_ref()
                .is_none_or(|token| !token.is_cancelled())
    }
}

#[cfg(feature = "miopunch-test-hooks")]
#[derive(Debug)]
pub(super) struct QualificationGate {
    pub(super) both: tokio::sync::Barrier,
    pub(super) reverse_ready: tokio::sync::Notify,
    pub(super) stale: Option<StaleReadiness>,
}

#[cfg(feature = "miopunch-test-hooks")]
impl Default for QualificationGate {
    fn default() -> Self {
        Self {
            both: tokio::sync::Barrier::new(2),
            reverse_ready: tokio::sync::Notify::new(),
            stale: None,
        }
    }
}

#[cfg(feature = "miopunch-test-hooks")]
#[derive(Debug, Default)]
pub(super) struct StaleReadiness {
    pub(super) preferred_qualified: Arc<tokio::sync::Notify>,
    pub(super) release_ready: Arc<tokio::sync::Notify>,
    pub(super) reverse_response: Arc<tokio::sync::Notify>,
}

impl Candidate {
    // Substitute READY/COMMIT for the ordinary bilateral stage exchange. The
    // larger authenticated ID opens the stream regardless of QUIC dial role.
    // Only the smaller ID can commit, so two crossed dials cannot each win.
    pub(in crate::endpoint) async fn select(
        &mut self,
        control: &ControlConnection,
        policy: &dyn DynEndpointAdmission,
        permit: &DataPathPermit,
    ) -> io::Result<Selection> {
        let local_is_larger = control.id().as_bytes() > control.remote_id().as_bytes();
        let preferred = self.incoming == local_is_larger;
        #[cfg(feature = "miopunch-test-hooks")]
        let qualification_gate = self.qualification_gate.clone();
        #[cfg(feature = "miopunch-test-hooks")]
        let stale = qualification_gate
            .as_ref()
            .and_then(|gate| gate.stale.as_ref().map(|stale| (gate, stale)));
        #[cfg(feature = "miopunch-test-hooks")]
        if let Some((gate, _)) = stale
            && local_is_larger
            && preferred
        {
            gate.reverse_ready.notified().await;
        }
        // The admission path calls select only after authorization and data-path
        // qualification. Before this point a dial cannot participate in selection.
        if preferred {
            self.qualify_preferred(control)?;
        }
        #[cfg(feature = "miopunch-test-hooks")]
        if let Some(gate) = &self.qualification_gate {
            if let Some(stale) = &gate.stale {
                if preferred {
                    stale.preferred_qualified.notify_one();
                }
                if preferred == local_is_larger {
                    stale.release_ready.notified().await;
                }
            } else {
                gate.both.wait().await;
                if !local_is_larger && preferred {
                    gate.reverse_ready.notified().await;
                }
            }
        }

        let event = |event| policy.fusion_event(control, event);
        if local_is_larger {
            let exchange = control.open_control_exchange().await?;
            // A reverse READY may name the exact other connection that is
            // already qualified here. This is evidence carried by the existing
            // stage message, even if its own READY is still in transit.
            let alternate = if preferred {
                None
            } else {
                self.preferred_binding()
            };
            let ready = alternate
                .as_ref()
                .map_or(&[][..], |binding| binding.as_slice());
            exchange.send_message(STAGE, ready).await?;
            event(MemberFusionEvent::ReadySent);
            #[cfg(feature = "miopunch-test-hooks")]
            if let Some((gate, _)) = stale
                && !preferred
            {
                gate.reverse_ready.notify_one();
            }
            return self
                .finish_larger(control.stable_id(), &exchange, &event, preferred)
                .await;
        }

        let exchange = control.accept_control_exchange().await?;
        let ready = exchange.recv_message(STAGE).await?;
        let alternate = match ready.as_slice() {
            [] => None,
            binding if self.incoming => {
                Some(CandidateBinding::try_from(binding).map_err(|_| io::ErrorKind::InvalidData)?)
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        event(MemberFusionEvent::ReadyReceived);

        #[cfg(feature = "miopunch-test-hooks")]
        if self.incoming
            && let Some(gate) = &self.qualification_gate
        {
            gate.reverse_ready.notify_one();
        }
        let selection = if self.incoming {
            self.choose_reverse(control, &exchange, &event, alternate)
                .await?
        } else {
            self.reserve(control.stable_id()).await
        };
        if let Some(selection) = selection {
            permit.check(control).await?;
            if !policy.is_current(control) {
                return Err(if control.close_reason().is_some() {
                    io::ErrorKind::ConnectionAborted
                } else {
                    io::ErrorKind::PermissionDenied
                }
                .into());
            }
            exchange.send_message(STAGE, COMMIT).await?;
            exchange.finish_send().await?;
            event(MemberFusionEvent::Committed);
            #[cfg(feature = "miopunch-test-hooks")]
            if self.incoming {
                self.signal_reverse_response();
            }
            return Ok(selection);
        }
        exchange.send_message(STAGE, SUPERSEDED).await?;
        event(MemberFusionEvent::Superseded);
        let _ = exchange.finish_send_confirmed().await;
        Err(superseded())
    }

    pub(super) async fn finish_larger(
        &self,
        id: usize,
        exchange: &ControlExchange,
        event: &(impl Fn(MemberFusionEvent) + Sync),
        preferred: bool,
    ) -> io::Result<Selection> {
        let mut message = exchange.recv_message(STAGE).await?;
        let mut reserved = None;
        if !preferred && let Ok(binding) = CandidateBinding::try_from(message.as_slice()) {
            // The answer and reservation share the same lock as preferred
            // qualification. A later candidate cannot make a negative answer stale.
            reserved = self
                .when_unselected(|state| {
                    state
                        .preferred_at(binding)
                        .is_none()
                        .then(|| self.reserve_in(state, id))
                })
                .await
                .ok_or_else(superseded)?;
            let (reply, observed) = if reserved.is_some() {
                (UNAVAILABLE, MemberFusionEvent::QualificationUnavailable)
            } else {
                (QUALIFIED, MemberFusionEvent::QualificationConfirmed)
            };
            exchange.send_message(STAGE, reply).await?;
            event(observed);
            message = exchange.recv_message(STAGE).await?;
        }
        match message.as_slice() {
            COMMIT => {
                exchange.finish_send().await?;
                event(MemberFusionEvent::CommitReceived);
                if let Some(reserved) = reserved {
                    Ok(reserved)
                } else {
                    self.reserve(id).await.ok_or_else(superseded)
                }
            }
            SUPERSEDED => {
                event(MemberFusionEvent::Superseded);
                Err(superseded())
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub(super) async fn choose_reverse(
        &self,
        control: &ControlConnection,
        exchange: &ControlExchange,
        event: &(impl Fn(MemberFusionEvent) + Sync),
        advertised: Option<CandidateBinding>,
    ) -> io::Result<Option<Selection>> {
        let id = control.stable_id();
        // The local qualifier and the fallback's choice share the same decision
        // point. Without a qualified local alternate, READY leads straight to COMMIT.
        let choice = self
            .when_unselected(|state| {
                if let Some(binding) =
                    advertised.filter(|binding| state.preferred_at(*binding).is_some())
                {
                    ReverseChoice::Prefer(binding)
                } else if let Some(binding) = state.preferred_binding() {
                    ReverseChoice::Confirm(binding, self.reserve_in(state, id))
                } else {
                    ReverseChoice::Reserve(self.reserve_in(state, id))
                }
            })
            .await;
        let binding = match choice {
            None => return Ok(None),
            Some(ReverseChoice::Reserve(selection)) => return Ok(Some(selection)),
            Some(ReverseChoice::Prefer(binding)) => binding,
            Some(ReverseChoice::Confirm(binding, reserved)) => {
                exchange.send_message(STAGE, &binding).await?;
                event(MemberFusionEvent::QualificationRequested);
                #[cfg(feature = "miopunch-test-hooks")]
                self.signal_reverse_response();
                match exchange.recv_message(STAGE).await?.as_slice() {
                    QUALIFIED => {
                        event(MemberFusionEvent::QualificationConfirmed);
                        drop(reserved);
                    }
                    UNAVAILABLE => {
                        event(MemberFusionEvent::QualificationUnavailable);
                        return Ok(Some(reserved));
                    }
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
                binding
            }
        };
        self.wait_for_preferred_candidate(binding).await;
        Ok(self.reserve(id).await)
    }

    #[cfg(feature = "miopunch-test-hooks")]
    pub(super) fn signal_reverse_response(&self) {
        if let Some(stale) = self
            .qualification_gate
            .as_ref()
            .and_then(|gate| gate.stale.as_ref())
        {
            stale.reverse_response.notify_one();
        }
    }

    pub(super) fn qualify_preferred(&mut self, control: &ControlConnection) -> io::Result<()> {
        let mut binding = [0; BINDING_SIZE];
        control
            .export_keying_material(&mut binding, b"EXPORTER-iroh-member-fusion-qualified", b"")
            .map_err(|_| io::Error::other("could not bind the qualified candidate to TLS"))?;
        let qualification = Qualification {
            binding,
            connection: control.weak_handle(),
            deadline: control
                .caller_deadline()
                .expect("fusion uses bounded admission"),
            cancellation: control.attempt_cancellation(),
        };
        self.peer
            .state
            .lock()
            .expect("member peer lock")
            .preferred
            .push(qualification);
        self.qualified = Some(binding);
        Ok(())
    }

    pub(super) fn preferred_binding(&self) -> Option<CandidateBinding> {
        self.peer
            .state
            .lock()
            .expect("member peer lock")
            .preferred_binding()
    }

    pub(super) async fn wait_for_preferred_candidate(&self, binding: CandidateBinding) {
        // The surrounding admission bounds the reverse candidate's wait. It
        // can resume if the exact preferred qualification ceases to be current.
        let mut changed = self.peer.changed.subscribe();
        loop {
            let deadline = {
                let state = self.peer.state.lock().expect("member peer lock");
                let peer_choice = state.preferred_at(binding);
                let Some(candidate) = peer_choice else { return };
                if state.connection().is_some() {
                    return;
                }
                candidate.deadline
            };
            if time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                changed.changed(),
            )
            .await
            .is_err()
            {
                return;
            }
        }
    }

    // Wait for an in-flight selection to publish or abandon its reservation.
    // The surrounding admission future bounds this by the original deadline.
    pub(super) async fn when_unselected<T>(
        &self,
        choose: impl FnOnce(&mut PeerState) -> T,
    ) -> Option<T> {
        let mut changed = self.peer.changed.subscribe();
        loop {
            {
                let mut state = self.peer.state.lock().expect("member peer lock");
                if state.connection().is_some() {
                    return None;
                }
                if state.selection.is_none() {
                    return Some(choose(&mut state));
                }
            }
            let _ = changed.changed().await;
        }
    }

    pub(super) async fn reserve(&self, id: usize) -> Option<Selection> {
        self.when_unselected(|state| self.reserve_in(state, id))
            .await
    }

    pub(super) fn reserve_in(&self, state: &mut PeerState, id: usize) -> Selection {
        state.selection = Some(id);
        Selection {
            peer: self.peer.clone(),
            id,
            retention: self.retention,
            handoff_timeout: self.handoff_timeout,
            shutdown: self.shutdown.clone(),
        }
    }
}

pub(super) fn superseded() -> io::Error {
    io::ErrorKind::AlreadyExists.into()
}

pub(super) fn was_superseded(error: &ConnectingError) -> bool {
    match error {
        ConnectingError::AdmissionFailed { reason, .. } => {
            reason.kind() == io::ErrorKind::AlreadyExists
        }
        ConnectingError::ConnectionError {
            source: ConnectionError::ApplicationClosed(closed),
            ..
        } => closed.reason.as_ref() == SUPERSEDED_REASON,
        _ => false,
    }
}

pub(in crate::endpoint) struct Selection {
    pub(super) peer: Arc<Peer>,
    pub(super) id: usize,
    pub(super) retention: MemberRetention,
    pub(super) handoff_timeout: Duration,
    pub(super) shutdown: CancellationToken,
}

impl Drop for Selection {
    fn drop(&mut self) {
        let mut state = self.peer.state.lock().expect("member peer lock");
        if state.selection == Some(self.id) {
            state.selection = None;
            self.peer.changed.send_modify(|_| {});
        }
    }
}
