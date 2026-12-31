//! Shared member acquisition, selection, delivery and simultaneous-dial arbitration.
use std::{collections::VecDeque, sync::atomic::Ordering};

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
    /// A fully released candidate replaced a still-open original.
    OriginalReplaced {
        /// The local stable ID of the retired connection.
        previous: usize,
    },
}

impl Fusion {
    pub(super) fn peer(&self, id: EndpointId) -> Arc<Peer> {
        let mut peers = self.peers.lock().expect("member peers lock");
        if let Some(peer) = peers.get(&id).and_then(Weak::upgrade) {
            return peer;
        }
        peers.retain(|_, peer| peer.strong_count() != 0);
        let peer = Arc::new(Peer::default());
        peers.insert(id, Arc::downgrade(&peer));
        peer
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn existing_peer(&self, id: EndpointId) -> Option<Arc<Peer>> {
        self.peers
            .lock()
            .expect("member peers lock")
            .get(&id)?
            .upgrade()
    }
}

/// One pending delivery per peer, in first-publication order. Only the session
/// owner retains idle connections; a slow acceptor must not keep them alive.
#[derive(Debug, Default)]
pub(super) struct SelectedQueue {
    pending: Mutex<PendingSelections>,
    notify: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct PendingSelections {
    order: VecDeque<EndpointId>,
    latest: HashMap<EndpointId, Weak<Live>>,
}

impl PendingSelections {
    fn live(entry: &Weak<Live>) -> Option<MemberConnection> {
        let live = MemberConnection(entry.upgrade()?);
        live.close_reason().is_none().then_some(live)
    }

    fn push(&mut self, live: &MemberConnection) {
        // This is a cleanup threshold, not a limit on distinct live peers.
        const PRUNE_AT: usize = 128;
        let peer = live.remote_id();
        if !self.latest.contains_key(&peer) {
            if self.latest.len() >= PRUNE_AT {
                self.latest.retain(|_, entry| Self::live(entry).is_some());
                self.order.retain(|id| self.latest.contains_key(id));
            }
            self.order.push_back(peer);
        }
        self.latest.insert(peer, Arc::downgrade(&live.0));
    }

    fn pop(&mut self) -> Option<MemberConnection> {
        while let Some(peer) = self.order.pop_front() {
            if let Some(entry) = self.latest.remove(&peer)
                && let Some(live) = Self::live(&entry)
            {
                return Some(live);
            }
        }
        None
    }
}

impl SelectedQueue {
    fn push(&self, live: &MemberConnection) {
        self.pending.lock().expect("selected queue lock").push(live);
        self.notify.notify_waiters();
    }

    pub(super) async fn recv(&self, shutdown: &CancellationToken) -> Option<MemberConnection> {
        loop {
            // Register before checking the queue so a concurrent push cannot be missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if shutdown.is_cancelled() {
                return None;
            }
            if let Some(live) = self.pending.lock().expect("selected queue lock").pop() {
                return Some(live);
            }
            tokio::select! { biased;
                _ = shutdown.cancelled() => return None,
                _ = notified => {}
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Peer {
    state: Mutex<PeerState>,
    changed: watch::Sender<()>,
}

#[derive(Debug, Default)]
pub(super) struct DialOptions {
    pub(super) race_routes: bool,
    #[cfg(not(wasm_browser))]
    pub(super) local_attempt_id: Option<usize>,
}

/// When an outbound dial ends without a usable selection, the other
/// direction may still be in admission or checking the original.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DialFailurePolicy {
    ReturnOnDenial,
    WaitForIncoming,
}

enum AvailableSession {
    Ready(MemberConnection),
    CheckingOriginal,
    StalledWithCandidate,
    Absent,
}

impl AvailableSession {
    fn checking_original(&self) -> bool {
        matches!(self, Self::CheckingOriginal | Self::StalledWithCandidate)
    }

    async fn changed(self, watch: &mut watch::Receiver<()>) {
        if matches!(self, Self::StalledWithCandidate) {
            tokio::select! {
                _ = watch.changed() => {},
                // The original can get an ACK before admission advances.
                _ = time::sleep(Duration::from_millis(20)) => {},
            }
        } else {
            let _ = watch.changed().await;
        }
    }
}

impl Peer {
    #[cfg(not(wasm_browser))]
    pub(super) fn incumbent(&self) -> Option<MemberConnection> {
        self.state.lock().expect("member peer lock").incumbent()
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(super) fn dial_pending(&self) -> bool {
        self.state.lock().expect("member peer lock").dial.is_some()
    }

    pub(super) fn release(&self, live: &MemberConnection) {
        let mut state = self.state.lock().expect("member peer lock");
        if state
            .live
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.0, &live.0))
        {
            state.live = None;
            self.changed.send_modify(|_| {});
        }
    }

    pub(super) async fn acquire(
        self: &Arc<Self>,
        shutdown: &CancellationToken,
        options: DialOptions,
        policy: DialFailurePolicy,
        #[cfg(not(wasm_browser))] observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
        start: impl FnOnce(DialAttempt),
    ) -> io::Result<MemberConnection> {
        let mut changed = self.changed.subscribe();
        let claim = loop {
            let availability = {
                let mut state = self.state.lock().expect("member peer lock");
                match state.availability() {
                    AvailableSession::Ready(connection) => {
                        drop(state);
                        #[cfg(not(wasm_browser))]
                        if let Some(observe) = observe {
                            observe(MemberAcquisition::Reused);
                        }
                        return Ok(connection);
                    }
                    AvailableSession::Absent => break state.claim(self, shutdown, options),
                    pending => pending,
                }
            };
            availability.changed(&mut changed).await;
        };

        // Neither the executor nor application diagnostics run under a peer lock.
        if let Some(attempt) = claim.attempt {
            start(attempt);
        } else {
            // A joiner does not retain its unused candidate stream while waiting.
            drop(start);
        }
        #[cfg(not(wasm_browser))]
        if let Some(observe) = observe {
            observe(claim.acquisition);
        }
        self.await_selected(
            changed,
            Some(claim.waiter),
            policy,
            #[cfg(not(wasm_browser))]
            None,
        )
        .await?
        .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    #[cfg(not(wasm_browser))]
    pub(super) async fn reuse(
        &self,
        policy: DialFailurePolicy,
        observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
    ) -> io::Result<Option<MemberConnection>> {
        let changed = self.changed.subscribe();
        let waiter = self.state.lock().expect("member peer lock").join();
        self.await_selected(changed, waiter, policy, observe).await
    }

    async fn await_selected(
        &self,
        mut changed: watch::Receiver<()>,
        waiter: Option<Waiter>,
        policy: DialFailurePolicy,
        #[cfg(not(wasm_browser))] mut observe: Option<&mut (dyn FnMut(MemberAcquisition) + Send)>,
    ) -> io::Result<Option<MemberConnection>> {
        #[cfg(not(wasm_browser))]
        let mut observed = None;
        loop {
            let availability = {
                let state = self.state.lock().expect("member peer lock");
                let availability = state.availability();
                if let AvailableSession::Ready(connection) = availability {
                    if let Some(waiter) = &waiter {
                        waiter.0.state.lock().expect("member dial lock").satisfied = true;
                    }
                    drop(state);
                    #[cfg(not(wasm_browser))]
                    if observed.is_none()
                        && let Some(observe) = observe
                    {
                        observe(MemberAcquisition::Reused);
                    }
                    return Ok(Some(connection));
                }
                let pending = state.incoming != 0 || availability.checking_original();
                let failure = match &waiter {
                    Some(waiter) => waiter.failure(pending, policy),
                    None if !pending => return Ok(None),
                    None => None,
                };
                #[cfg(not(wasm_browser))]
                let acquisition = state.joined(waiter.as_ref());
                drop(state);
                #[cfg(not(wasm_browser))]
                if let Some(observe) = observe.as_mut()
                    && Some(acquisition) != observed
                {
                    observe(acquisition);
                    observed = Some(acquisition);
                }
                if let Some(error) = failure {
                    return Err(error);
                }
                availability
            };
            availability.changed(&mut changed).await;
        }
    }
}

#[derive(Debug, Default)]
struct PeerState {
    dial: Option<Arc<Dial>>,
    incoming: usize,
    candidates: usize,
    #[cfg(not(wasm_browser))]
    incoming_attempt_id: Option<usize>,
    preferred: Vec<Qualification>,
    selection: Option<usize>,
    live: Option<MemberConnection>,
    replacement_checks: Vec<usize>,
}

struct DialClaim {
    waiter: Waiter,
    attempt: Option<DialAttempt>,
    #[cfg(not(wasm_browser))]
    acquisition: MemberAcquisition,
}

impl PeerState {
    fn claim(
        &mut self,
        peer: &Arc<Peer>,
        shutdown: &CancellationToken,
        options: DialOptions,
    ) -> DialClaim {
        if let Some(waiter) = self.join() {
            return DialClaim {
                #[cfg(not(wasm_browser))]
                acquisition: self.joined(Some(&waiter)),
                waiter,
                attempt: None,
            };
        }
        // Reserve the first waiter even if shutdown races token creation.
        #[cfg(not(wasm_browser))]
        const SUPPLEMENTAL_ROUTE_CAP: usize = 16;
        #[cfg(not(wasm_browser))]
        let (extra_tx, extra_rx) = mpsc::channel(SUPPLEMENTAL_ROUTE_CAP);
        let dial = Arc::new(Dial {
            state: Mutex::new(DialState {
                waiters: 1,
                ..Default::default()
            }),
            cancel: shutdown.child_token(),
            options,
            #[cfg(not(wasm_browser))]
            extra_routes: Mutex::new(Some(extra_tx)),
        });
        self.dial = Some(dial.clone());
        DialClaim {
            #[cfg(not(wasm_browser))]
            acquisition: MemberAcquisition::Started {
                local_attempt_id: dial.options.local_attempt_id,
            },
            waiter: Waiter(dial.clone()),
            attempt: Some(DialAttempt {
                peer: peer.clone(),
                dial,
                #[cfg(not(wasm_browser))]
                extra_routes: Some(extra_rx),
            }),
        }
    }

    #[cfg(not(wasm_browser))]
    fn joined(&self, waiter: Option<&Waiter>) -> MemberAcquisition {
        MemberAcquisition::Joined {
            local_attempt_id: waiter.and_then(|w| w.0.options.local_attempt_id),
            incoming_attempt_id: self.incoming_attempt_id,
        }
    }

    fn join(&self) -> Option<Waiter> {
        let dial = self.dial.as_ref()?;
        let mut state = dial.state.lock().expect("member dial lock");
        if dial.cancel.is_cancelled() {
            return None;
        }
        state.waiters += 1;
        Some(Waiter(dial.clone()))
    }

    fn availability(&self) -> AvailableSession {
        let incumbent = self.incumbent();
        if let Some(original) = incumbent {
            if self.replacement_checks.contains(&original.stable_id()) {
                AvailableSession::CheckingOriginal
            } else if self.candidates != 0 && original.has_stalled_ack() {
                AvailableSession::StalledWithCandidate
            } else {
                AvailableSession::Ready(original)
            }
        } else if self.replacement_checks.is_empty() {
            AvailableSession::Absent
        } else {
            AvailableSession::CheckingOriginal
        }
    }

    fn incumbent(&self) -> Option<MemberConnection> {
        self.live
            .as_ref()
            .filter(|live| live.close_reason().is_none())
            .cloned()
    }

    fn can_select(&self, original: Option<usize>) -> bool {
        self.incumbent()
            .is_none_or(|current| Some(current.stable_id()) == original)
    }

    fn end_replacement_check(&mut self, original: usize) {
        let position = self
            .replacement_checks
            .iter()
            .position(|id| *id == original)
            .expect("an owned replacement check is registered");
        self.replacement_checks.swap_remove(position);
    }

    fn preferred_binding(&self) -> Option<CandidateBinding> {
        self.preferred
            .iter()
            .find(|candidate| candidate.is_current())
            .map(|candidate| candidate.binding)
    }

    fn preferred_at(&self, binding: CandidateBinding) -> Option<&Qualification> {
        self.preferred
            .iter()
            .find(|candidate| candidate.binding == binding && candidate.is_current())
    }
}

#[derive(Debug)]
struct Dial {
    state: Mutex<DialState>,
    cancel: CancellationToken,
    options: DialOptions,
    #[cfg(not(wasm_browser))]
    extra_routes: Mutex<Option<mpsc::Sender<TransportAddr>>>,
}

#[derive(Debug, Default)]
struct DialState {
    waiters: usize,
    satisfied: bool,
    result: Option<Result<(), Arc<io::Error>>>,
}

/// Only the caller that claimed the slot receives this completion handle.
pub(super) struct DialAttempt {
    peer: Arc<Peer>,
    dial: Arc<Dial>,
    #[cfg(not(wasm_browser))]
    extra_routes: Option<mpsc::Receiver<TransportAddr>>,
}

impl DialAttempt {
    pub(super) fn cancel(&self) -> &CancellationToken {
        &self.dial.cancel
    }

    #[cfg(not(wasm_browser))]
    pub(super) fn take_extra_routes(&mut self) -> Option<mpsc::Receiver<TransportAddr>> {
        self.extra_routes.take()
    }

    /// Only the shared outbound attempt waits for a position; joiners and
    /// healthy selections never enter this queue.
    pub(super) async fn run_build(
        &self,
        building: &building::Building,
        target: EndpointId,
        deadline: Instant,
        work: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        tokio::select! { biased;
            _ = self.cancel().cancelled() => Err(io::ErrorKind::Interrupted.into()),
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = async {
                let _position = building.acquire(target).await;
                // The queue may have woken just as the caller left or ran out of time.
                if self.cancel().is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                work.await
            } => result,
        }
    }

    pub(super) fn complete(self, result: io::Result<()>) {
        #[cfg(not(wasm_browser))]
        {
            self.dial
                .extra_routes
                .lock()
                .expect("member extra routes lock")
                .take();
        }
        let mut state = self.peer.state.lock().expect("member peer lock");
        self.dial.state.lock().expect("member dial lock").result = Some(result.map_err(Arc::new));
        // A cancelled attempt can finish after the next caller claimed the slot.
        if state
            .dial
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.dial))
        {
            state.dial = None;
        }
        self.peer.changed.send_modify(|_| {});
    }
}

impl Peer {
    #[cfg(not(wasm_browser))]
    pub(super) fn supplement_routes(
        &self,
        routes: impl IntoIterator<Item = TransportAddr>,
    ) -> bool {
        let state = self.state.lock().expect("member peer lock");
        let Some(dial) = state.dial.as_ref() else {
            return false;
        };
        if dial.cancel.is_cancelled() {
            return false;
        }
        let guard = dial.extra_routes.lock().expect("member extra routes lock");
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        let mut sent = false;
        for route in routes {
            if tx.try_send(route).is_ok() {
                sent = true;
            }
        }
        sent
    }
}

struct Waiter(Arc<Dial>);

impl Waiter {
    fn failure(&self, pending: bool, policy: DialFailurePolicy) -> Option<io::Error> {
        let state = self.0.state.lock().expect("member dial lock");
        match state.result.as_ref()? {
            Err(error)
                if !pending
                    || (policy == DialFailurePolicy::ReturnOnDenial
                        && error.kind() == io::ErrorKind::PermissionDenied) =>
            {
                Some(io::Error::new(error.kind(), error.clone()))
            }
            // Browser keeps waiting for publication until its caller deadline.
            Ok(()) if !pending && policy != DialFailurePolicy::WaitForIncoming => {
                Some(io::ErrorKind::NotConnected.into())
            }
            _ => None,
        }
    }
}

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
    peer: Arc<Peer>,
    incoming: bool,
    #[cfg(not(wasm_browser))]
    pub(in crate::endpoint) incoming_attempt_id: Option<usize>,
    qualified: Option<CandidateBinding>,
    checked_original: Option<usize>,
    shutdown: CancellationToken,
    retention: MemberRetention,
    handoff_timeout: Duration,
    #[cfg(feature = "miocube-test-hooks")]
    qualification_gate: Option<Arc<QualificationGate>>,
}

impl Peer {
    pub(super) fn candidate(
        self: Arc<Self>,
        incoming: bool,
        shutdown: CancellationToken,
        retention: MemberRetention,
        handoff_timeout: Duration,
        #[cfg(feature = "miocube-test-hooks")] qualification_gate: Option<Arc<QualificationGate>>,
    ) -> Candidate {
        let mut state = self.state.lock().expect("member peer lock");
        state.candidates += 1;
        state.incoming += usize::from(incoming);
        #[cfg(not(wasm_browser))]
        let incoming_attempt_id = incoming.then(|| {
            use std::sync::atomic::AtomicUsize;
            static NEXT: AtomicUsize = AtomicUsize::new(1);
            *state
                .incoming_attempt_id
                .get_or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed))
        });
        drop(state);
        self.changed.send_modify(|_| {});
        Candidate {
            peer: self,
            incoming,
            #[cfg(not(wasm_browser))]
            incoming_attempt_id,
            qualified: None,
            checked_original: None,
            shutdown,
            retention,
            handoff_timeout,
            #[cfg(feature = "miocube-test-hooks")]
            qualification_gate,
        }
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        let mut state = self.peer.state.lock().expect("member peer lock");
        state.candidates -= 1;
        if let Some(original) = self.checked_original {
            state.end_replacement_check(original);
        }
        if self.incoming {
            state.incoming -= 1;
            #[cfg(not(wasm_browser))]
            if state.incoming == 0 {
                state.incoming_attempt_id = None;
            }
        }
        if let Some(binding) = self.qualified {
            state
                .preferred
                .retain(|preferred| preferred.binding != binding);
        }
        self.peer.changed.send_modify(|_| {});
    }
}

pub(super) const BINDING_SIZE: usize = 16;
pub(super) type CandidateBinding = [u8; BINDING_SIZE];
pub(super) const STAGE: ControlMessageFormat = ControlMessageFormat::LengthPrefixed16 {
    maximum: BINDING_SIZE + 1,
};
pub(super) const QUALIFIED: &[u8] = b"\x01";
pub(super) const UNAVAILABLE: &[u8] = b"\x00";
pub(super) const COMMIT: &[u8] = b"\x02";
pub(super) const SUPERSEDED: &[u8] = b"\x03";
const REPLACE: &[u8] = b"\x04";
const REPLACE_READY: &[u8] = b"\x05";
const REPLACE_COMMITTED: &[u8] = b"\x06";
const READY_WITH_ORIGINAL: u8 = 1;
const REVERSE_READY_WITH_ORIGINAL_SIZE: usize = BINDING_SIZE + 1;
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

#[cfg(feature = "miocube-test-hooks")]
#[derive(Debug)]
pub(super) struct QualificationGate {
    pub(super) both: tokio::sync::Barrier,
    pub(super) reverse_ready: tokio::sync::Notify,
    pub(super) stale: Option<StaleReadiness>,
}

#[cfg(feature = "miocube-test-hooks")]
impl Default for QualificationGate {
    fn default() -> Self {
        Self {
            both: tokio::sync::Barrier::new(2),
            reverse_ready: tokio::sync::Notify::new(),
            stale: None,
        }
    }
}

#[cfg(feature = "miocube-test-hooks")]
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
        #[cfg(feature = "miocube-test-hooks")]
        let qualification_gate = self.qualification_gate.clone();
        #[cfg(feature = "miocube-test-hooks")]
        let stale = qualification_gate
            .as_ref()
            .and_then(|gate| gate.stale.as_ref().map(|stale| (gate, stale)));
        #[cfg(feature = "miocube-test-hooks")]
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
        #[cfg(feature = "miocube-test-hooks")]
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
        let original = self
            .peer
            .state
            .lock()
            .expect("member peer lock")
            .incumbent();
        let original_id = original.as_ref().map(MemberConnection::stable_id);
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
            let mut ready = alternate
                .as_ref()
                .map_or_else(Vec::new, |binding| binding.to_vec());
            if original.is_some() {
                ready.push(READY_WITH_ORIGINAL);
            }
            exchange.send_message(STAGE, &ready).await?;
            event(MemberFusionEvent::ReadySent);
            #[cfg(feature = "miocube-test-hooks")]
            if let Some((gate, _)) = stale
                && !preferred
            {
                gate.reverse_ready.notify_one();
            }
            return self
                .finish_larger(
                    control, policy, permit, &exchange, &event, preferred, original,
                )
                .await;
        }

        let exchange = control.accept_control_exchange().await?;
        let mut ready = exchange.recv_message(STAGE).await?;
        let peer_has_original = match ready.len() {
            0 | BINDING_SIZE => false,
            1 | REVERSE_READY_WITH_ORIGINAL_SIZE if ready.pop() == Some(READY_WITH_ORIGINAL) => {
                true
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let alternate = match ready.as_slice() {
            [] => None,
            binding if self.incoming => {
                Some(CandidateBinding::try_from(binding).map_err(|_| io::ErrorKind::InvalidData)?)
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        event(MemberFusionEvent::ReadyReceived);

        #[cfg(feature = "miocube-test-hooks")]
        if self.incoming
            && let Some(gate) = &self.qualification_gate
        {
            gate.reverse_ready.notify_one();
        }
        // An ordinary duplicate cannot replace a carrier held on both ends.
        // If only one owner holds it, that owner must find no return path on
        // the original before either end can commit this qualified candidate.
        if original.is_some() && peer_has_original {
            return reject_candidate(&exchange, &event).await;
        }
        let mut proof = if let Some(original) = &original {
            let Some(proof) = self.probe_original(original).await else {
                return reject_candidate(&exchange, &event).await;
            };
            Some(proof)
        } else {
            None
        };
        let selection = if self.incoming {
            self.choose_reverse(control, &exchange, &event, alternate, original_id)
                .await?
        } else {
            self.reserve(control.stable_id(), original_id).await
        };
        if let Some(selection) = selection {
            if original.is_some() || peer_has_original {
                exchange.send_message(STAGE, REPLACE).await?;
                match exchange.recv_message(STAGE).await?.as_slice() {
                    REPLACE_READY => {}
                    SUPERSEDED => {
                        event(MemberFusionEvent::Superseded);
                        return Err(superseded());
                    }
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
            }
            check_candidate(control, policy, permit).await?;
            if let Some(proof) = &mut proof
                && proof.confirm_unresponsive().await == OriginalReachability::Responsive
            {
                self.clear_original_check();
                return reject_candidate(&exchange, &event).await;
            }
            exchange.send_message(STAGE, COMMIT).await?;
            event(MemberFusionEvent::Committed);
            if peer_has_original {
                match exchange.recv_message(STAGE).await?.as_slice() {
                    REPLACE_COMMITTED => {}
                    SUPERSEDED => {
                        event(MemberFusionEvent::Superseded);
                        return Err(superseded());
                    }
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
            }
            exchange.finish_send().await?;
            #[cfg(feature = "miocube-test-hooks")]
            if self.incoming {
                self.signal_reverse_response();
            }
            return Ok(selection);
        }
        reject_candidate(&exchange, &event).await
    }

    pub(super) async fn finish_larger(
        &mut self,
        control: &ControlConnection,
        policy: &dyn DynEndpointAdmission,
        permit: &DataPathPermit,
        exchange: &ControlExchange,
        event: &(impl Fn(MemberFusionEvent) + Sync),
        preferred: bool,
        original: Option<MemberConnection>,
    ) -> io::Result<Selection> {
        let id = control.stable_id();
        let original_id = original.as_ref().map(MemberConnection::stable_id);
        let mut message = exchange.recv_message(STAGE).await?;
        let mut reserved = None;
        if !preferred && let Ok(binding) = CandidateBinding::try_from(message.as_slice()) {
            // The answer and reservation share the same lock as preferred
            // qualification. A later candidate cannot make a negative answer stale.
            reserved = self
                .when_selectable(original_id, |state| {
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
        let replaces = message.as_slice() == REPLACE;
        let mut proof = None;
        if replaces {
            if let Some(original) = &original {
                proof = self.probe_original(original).await;
                if proof.is_none() {
                    return reject_candidate(exchange, event).await;
                }
            }
            if reserved.is_none() {
                reserved = self.reserve(id, original_id).await;
            }
            if reserved.is_none() {
                return reject_candidate(exchange, event).await;
            }
            check_candidate(control, policy, permit).await?;
            exchange.send_message(STAGE, REPLACE_READY).await?;
            message = exchange.recv_message(STAGE).await?;
        }
        match message.as_slice() {
            COMMIT if original.is_none() || replaces => {
                if let Some(proof) = &mut proof {
                    check_candidate(control, policy, permit).await?;
                    if proof.confirm_unresponsive().await == OriginalReachability::Responsive {
                        self.clear_original_check();
                        return reject_candidate(exchange, event).await;
                    }
                    // The holder has the final veto. The chooser must not
                    // publish while that veto is still in flight.
                    exchange.send_message(STAGE, REPLACE_COMMITTED).await?;
                }
                exchange.finish_send().await?;
                event(MemberFusionEvent::CommitReceived);
                if let Some(reserved) = reserved {
                    Ok(reserved)
                } else {
                    self.reserve(id, None).await.ok_or_else(superseded)
                }
            }
            COMMIT | SUPERSEDED => {
                event(MemberFusionEvent::Superseded);
                Err(superseded())
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    async fn probe_original(&mut self, original: &MemberConnection) -> Option<OriginalProbe> {
        let id = original.stable_id();
        {
            let mut state = self.peer.state.lock().expect("member peer lock");
            state.replacement_checks.push(id);
            self.checked_original = Some(id);
            self.peer.changed.send_modify(|_| {});
        }
        // Existing streams keep their carrier. New callers wait for this
        // admitted candidate or for the original to prove it is still usable.
        let mut probe = OriginalProbe::new(original.clone());
        if probe.confirm_unresponsive().await == OriginalReachability::Responsive {
            self.clear_original_check();
            None
        } else {
            Some(probe)
        }
    }

    fn clear_original_check(&mut self) {
        let id = self
            .checked_original
            .take()
            .expect("replacement probe registered");
        let mut state = self.peer.state.lock().expect("member peer lock");
        state.end_replacement_check(id);
        self.peer.changed.send_modify(|_| {});
    }

    pub(super) async fn choose_reverse(
        &self,
        control: &ControlConnection,
        exchange: &ControlExchange,
        event: &(impl Fn(MemberFusionEvent) + Sync),
        advertised: Option<CandidateBinding>,
        original: Option<usize>,
    ) -> io::Result<Option<Selection>> {
        let id = control.stable_id();
        // The local qualifier and the fallback's choice share the same decision
        // point. Without a qualified local alternate, READY leads straight to COMMIT.
        let choice = self
            .when_selectable(original, |state| {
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
                #[cfg(feature = "miocube-test-hooks")]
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
        self.wait_for_preferred_candidate(binding, original).await;
        Ok(self.reserve(id, original).await)
    }

    #[cfg(feature = "miocube-test-hooks")]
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

    pub(super) async fn wait_for_preferred_candidate(
        &self,
        binding: CandidateBinding,
        original: Option<usize>,
    ) {
        // The surrounding admission bounds the reverse candidate's wait. It
        // can resume if the exact preferred qualification ceases to be current.
        let mut changed = self.peer.changed.subscribe();
        loop {
            let deadline = {
                let state = self.peer.state.lock().expect("member peer lock");
                let peer_choice = state.preferred_at(binding);
                let Some(candidate) = peer_choice else { return };
                if !state.can_select(original) {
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
    async fn when_selectable<T>(
        &self,
        original: Option<usize>,
        choose: impl FnOnce(&mut PeerState) -> T,
    ) -> Option<T> {
        let mut changed = self.peer.changed.subscribe();
        loop {
            {
                let mut state = self.peer.state.lock().expect("member peer lock");
                if !state.can_select(original) {
                    return None;
                }
                if state.selection.is_none() {
                    return Some(choose(&mut state));
                }
            }
            let _ = changed.changed().await;
        }
    }

    pub(super) async fn reserve(&self, id: usize, original: Option<usize>) -> Option<Selection> {
        self.when_selectable(original, |state| self.reserve_in(state, id))
            .await
    }

    fn reserve_in(&self, state: &mut PeerState, id: usize) -> Selection {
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

async fn reject_candidate(
    exchange: &ControlExchange,
    event: &(impl Fn(MemberFusionEvent) + Sync),
) -> io::Result<Selection> {
    exchange.send_message(STAGE, SUPERSEDED).await?;
    event(MemberFusionEvent::Superseded);
    let _ = exchange.finish_send_confirmed().await;
    Err(superseded())
}

async fn check_candidate(
    control: &ControlConnection,
    policy: &dyn DynEndpointAdmission,
    permit: &DataPathPermit,
) -> io::Result<()> {
    permit.check(control).await?;
    if !policy.is_current(control) {
        return Err(if control.close_reason().is_some() {
            io::ErrorKind::ConnectionAborted
        } else {
            io::ErrorKind::PermissionDenied
        }
        .into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginalReachability {
    Responsive,
    Unresponsive,
}

struct OriginalProbe {
    original: MemberConnection,
    probes: Vec<(PathId, noq::PathProbe)>,
    valid_after: Instant,
}

impl OriginalProbe {
    fn new(original: MemberConnection) -> Self {
        Self {
            original,
            probes: Vec::new(),
            valid_after: Instant::now(),
        }
    }

    async fn confirm_unresponsive(&mut self) -> OriginalReachability {
        // The enclosing admission attempt owns the absolute deadline. An
        // invalidated watermark or new binding needs a fresh, real probe.
        let mut changes = self.original.0.connection.paths_stream();
        loop {
            if self.original.close_reason().is_some() {
                return OriginalReachability::Unresponsive;
            }
            let paths = self.original.0.connection.paths();
            self.probes
                .retain(|(id, probe)| paths.get(*id).is_some() && probe.is_acknowledged().is_ok());
            for path in paths.iter() {
                if !self.probes.iter().any(|(id, _)| *id == path.id())
                    && let Ok(probe) = path.start_fresh_probe()
                {
                    self.valid_after = self
                        .valid_after
                        .max(Instant::now() + ack_wait(path.stats()));
                    self.probes.push((path.id(), probe));
                }
            }
            let mut every_path_checked = self.probes.len() == paths.iter().len();
            for (_, probe) in &self.probes {
                match probe.is_acknowledged() {
                    Ok(true) => return OriginalReachability::Responsive,
                    Ok(false) => {}
                    Err(_) => every_path_checked = false,
                }
            }
            if every_path_checked && Instant::now() >= self.valid_after {
                return OriginalReachability::Unresponsive;
            }
            let mut proofs = self
                .probes
                .iter()
                .map(|(_, probe)| probe.wait_acknowledged())
                .collect::<futures_util::stream::FuturesUnordered<_>>();
            tokio::select! {
                _ = proofs.next(), if !proofs.is_empty() => {},
                event = changes.next() => {
                    if event.is_none() {
                        return OriginalReachability::Unresponsive;
                    }
                }
                _ = time::sleep_until(self.valid_after), if every_path_checked => {},
                // A failed probe start has no waiter to signal a retry.
                _ = time::sleep(Duration::from_millis(10)), if !every_path_checked => {},
            }
        }
    }
}

fn ack_wait(stats: noq::PathStats) -> Duration {
    Duration::from_secs(1).max(2 * stats.probe_timeout)
}

impl MemberConnection {
    fn has_stalled_ack(&self) -> bool {
        self.0.connection.paths().iter().any(|path| {
            if !path.is_selected() {
                return false;
            }
            let stats = path.stats();
            stats
                .ack_pending_since
                .is_some_and(|pending| pending.elapsed() >= ack_wait(stats))
        })
    }

    /// Whether this carrier was superseded by bilateral member selection.
    pub fn was_superseded(&self) -> bool {
        self.0.superseded.load(Ordering::Acquire)
            || matches!(self.close_reason(), Some(ConnectionError::ApplicationClosed(closed))
                if closed.error_code == 0u32.into() && closed.reason.as_ref() == SUPERSEDED_REASON)
    }

    fn retire_superseded(&self) -> Option<usize> {
        if self.close_reason().is_some() {
            return None;
        }
        self.0.superseded.store(true, Ordering::Release);
        self.0.connection.close(0u32.into(), SUPERSEDED_REASON);
        Some(self.stable_id())
    }
}

pub(super) fn superseded() -> io::Error {
    io::ErrorKind::AlreadyExists.into()
}

#[cfg(not(wasm_browser))]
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
    id: usize,
    pub(super) retention: MemberRetention,
    pub(super) handoff_timeout: Duration,
    pub(super) shutdown: CancellationToken,
}

impl Selection {
    pub(super) fn install(
        &self,
        live: &MemberConnection,
        selected: Option<&SelectedQueue>,
    ) -> Option<usize> {
        let previous = {
            let mut state = self.peer.state.lock().expect("member peer lock");
            let previous = state.live.replace(live.clone());
            if live.side().is_server()
                && let Some(dial) = &state.dial
                && dial.options.race_routes
            {
                // Stop losing outbound route lanes after inbound selection.
                dial.cancel.cancel();
            }
            previous
        };
        // Only the new selection is visible before closing the original.
        let replaced = previous.and_then(|original| original.retire_superseded());
        live.0.activity.offer_standby();
        // Publish before dropping the reservation: an older notification must
        // never overwrite a replacement installed by the next selector.
        if let Some(selected) = selected {
            selected.push(live);
        }
        replaced
    }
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

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        pin::Pin,
        sync::atomic::AtomicBool,
        task::{Context, Poll, Wake, Waker},
    };

    use super::DialFailurePolicy::{ReturnOnDenial, WaitForIncoming};
    use super::*;

    struct Scheduled(AtomicBool);

    impl Wake for Scheduled {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(all(not(wasm_browser), with_crypto_provider))]
    mod shared_accept {
        use std::net::Ipv4Addr;

        use super::*;
        use crate::endpoint::{EndpointAdmission, MEMBER_BUILD_LIMIT, PortmapperConfig, presets};

        const ALPN: &[u8] = b"test/member-delivery";
        const IDLE: Duration = Duration::from_secs(60);

        #[derive(Debug)]
        struct Loopback;

        impl EndpointAdmission for Loopback {
            fn is_current(&self, _: &ControlConnection) -> bool {
                false // No other protocol is admitted.
            }
        }

        impl MemberFusionAdmission for Loopback {
            async fn authorize(&self, _: &ControlConnection) -> io::Result<ControlConfirmation> {
                Ok(ControlConfirmation::new(async { Ok(()) }))
            }

            fn is_current(&self, control: &ControlConnection) -> bool {
                control.alpn() == ALPN
            }

            fn permits_data_path(&self, remote: &TransportAddr) -> bool {
                matches!(remote, TransportAddr::Ip(addr) if addr.ip().is_loopback())
            }
        }

        fn builder() -> Builder {
            Endpoint::builder(presets::Minimal)
                .portmapper_config(PortmapperConfig::Disabled)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        }

        struct Pair {
            peer: MemberFusionEndpoint,
            local: MemberConnection,
            remote: MemberConnection,
        }

        async fn connect_peer(members: &MemberFusionEndpoint) -> Pair {
            let peer = builder()
                .member_fusion(ALPN, Loopback)
                .bind(IDLE)
                .await
                .unwrap();
            let (local, remote) = tokio::join!(members.connect(peer.addr()), peer.accept());
            Pair {
                peer,
                local: local.unwrap(),
                remote: remote.unwrap().unwrap(),
            }
        }

        #[tokio::test]
        async fn a_healthy_session_bypasses_a_full_member_build_queue() {
            let members = builder()
                .member_fusion(ALPN, Loopback)
                .bind(IDLE)
                .await
                .unwrap();
            let pair = connect_peer(&members).await;
            let held = time::timeout(Duration::from_secs(1), async {
                let mut held = Vec::new();
                for i in 0..MEMBER_BUILD_LIMIT {
                    let id = crate::SecretKey::from_bytes(&[i as u8; 32]).public();
                    held.push(members.inner.fusion.building.acquire(id).await);
                }
                held
            })
            .await
            .expect("the original dial did not release its build position");
            let reused = time::timeout(Duration::from_secs(1), members.connect(pair.peer.addr()))
                .await
                .expect("reuse waited for a build position")
                .unwrap();
            assert_eq!(reused.stable_id(), pair.local.stable_id());
            drop(held);
            members.close().await;
            pair.peer.close().await;
        }

        #[tokio::test]
        async fn standby_data_lease_and_fresh_proof() {
            let members = builder()
                .member_fusion(ALPN, Loopback)
                .bind_with_retention(MemberRetention::Standby(1))
                .await
                .unwrap();
            let pair = connect_peer(&members).await;
            let mut original = OriginalProbe::new(pair.local.clone());
            assert!(matches!(
                time::timeout(IDLE, original.confirm_unresponsive())
                    .await
                    .unwrap(),
                OriginalReachability::Responsive
            ));
            assert_eq!(members.standby_occupancy(), 1);
            pair.local.record_vn_activity();
            pair.local.record_vn_activity();
            assert_eq!(members.standby_occupancy(), 0);
            pair.local.clear_vn_activity();
            pair.local.0.activity.offer_standby();
            assert_eq!(members.standby_occupancy(), 1);
            // A protected data peer doesn't consume the sole idle slot.
            pair.local.record_vn_activity();
            let second = connect_peer(&members).await;
            assert_eq!(members.standby_occupancy(), 1);
            assert!(pair.local.close_reason().is_none());
            pair.local.record_vn_activity();
            let (outbound, inbound) =
                tokio::join!(pair.local.open_maintenance_bi(), pair.remote.accept_bi());
            drop((outbound.unwrap(), inbound.unwrap()));
            assert!(pair.local.close_reason().is_none());
            time::timeout(Duration::from_secs(10), pair.local.closed())
                .await
                .unwrap();
            assert!(second.local.close_reason().is_none());
            assert_eq!(members.standby_occupancy(), 1);
            second.peer.close().await;
            members.close().await;
            pair.peer.close().await;
        }

        #[tokio::test]
        async fn delayed_accept_delivers_each_latest_live_session_once_and_wakes_on_close() {
            time::timeout(IDLE, delayed_accept())
                .await
                .expect("member delivery stalled");
        }

        async fn delayed_accept() {
            let (endpoint, members) = builder()
                .restricted(Loopback)
                .bind_with_member_fusion(ALPN, Loopback, IDLE)
                .await
                .unwrap();
            let queue = members.inner.fusion.selected.as_ref().unwrap();
            let scheduled = Arc::new(Scheduled(AtomicBool::new(false)));
            let waker = Waker::from(scheduled.clone());
            let mut cx = Context::from_waker(&waker);
            let mut first = std::pin::pin!(members.accept());
            assert!(first.as_mut().poll(&mut cx).is_pending());

            // Leave a closed notification for pruning, then park the consumer
            // across a burst larger than the former browser channel.
            let stale = connect_peer(&members).await;
            stale.local.connection().close(0u32.into(), b"expired");
            let mut peers = futures_util::stream::iter(0..129)
                .map(|_| connect_peer(&members))
                .buffer_unordered(MEMBER_BUILD_LIMIT)
                .collect::<Vec<_>>()
                .await;
            assert!(scheduled.0.swap(false, Ordering::Relaxed));
            let order = queue.pending.lock().unwrap().order.clone();
            assert_eq!(order.len(), 129);
            assert!(!order.contains(&stale.peer.id()));

            // Redial twice in the opposite direction. Drive restricted admission
            // to completion without consuming the shared member notification.
            let pair = &mut peers[0];
            for _ in 0..2 {
                pair.local.connection().close(0u32.into(), b"redial");
                pair.remote.closed().await;
                let (remote, incoming) = tokio::join!(pair.peer.connect(endpoint.addr()), async {
                    endpoint.accept().await.unwrap().await
                });
                pair.remote = remote.unwrap();
                let current = members.selected_connection(pair.peer.id()).unwrap();
                assert_eq!(current.stable_id(), incoming.unwrap().stable_id());
                assert!(!Arc::ptr_eq(&pair.local.0, &current.0));
                pair.local = current;
            }
            assert_eq!(queue.pending.lock().unwrap().order, order);
            let closed = peers.pop().unwrap();
            closed.local.connection().close(0u32.into(), b"closed");

            let mut expected: HashMap<_, _> =
                peers.iter().map(|p| (p.peer.id(), &p.local)).collect();
            assert_eq!(expected.len(), 128);
            for i in 0..expected.len() {
                let next = if i == 0 {
                    first.as_mut().await
                } else {
                    members.accept().await
                };
                let live = next.unwrap().unwrap();
                let latest = expected
                    .remove(&live.remote_id())
                    .expect("duplicate or closed peer");
                assert!(Arc::ptr_eq(&live.0, &latest.0));
                assert!(live.close_reason().is_none());
            }
            assert!(expected.is_empty());

            // Check the actual wake, not just readiness after a manual repoll.
            let mut idle = std::pin::pin!(members.accept());
            scheduled.0.store(false, Ordering::Relaxed);
            assert!(idle.as_mut().poll(&mut cx).is_pending());
            let mut close = std::pin::pin!(members.close());
            let closing = futures_util::poll!(close.as_mut());
            assert!(scheduled.0.load(Ordering::Relaxed));
            assert!(matches!(idle.as_mut().poll(&mut cx), Poll::Ready(None)));
            if closing.is_pending() {
                close.await;
            }
        }
    }

    struct Caller<'a> {
        acquire: Pin<Box<dyn Future<Output = io::Result<MemberConnection>> + 'a>>,
        scheduled: Arc<Scheduled>,
    }

    impl Caller<'_> {
        fn poll(&mut self) -> Poll<io::Result<MemberConnection>> {
            // A manual repoll must not hide a missing completion or candidate wakeup.
            assert!(self.scheduled.0.swap(false, Ordering::Relaxed), "not woken");
            let waker = Waker::from(self.scheduled.clone());
            self.acquire.as_mut().poll(&mut Context::from_waker(&waker))
        }

        fn failure(mut self) -> io::ErrorKind {
            match self.poll() {
                Poll::Ready(Err(error)) => error.kind(),
                other => panic!("expected failed acquisition, got {other:?}"),
            }
        }
    }

    // Hold the executor's completion handle so each interleaving is deterministic.
    #[derive(Default)]
    struct Dials {
        peer: Arc<Peer>,
        shutdown: CancellationToken,
        started: Cell<Option<DialAttempt>>,
    }

    impl Dials {
        fn acquire(&self, policy: DialFailurePolicy) -> Caller<'_> {
            let acquire = self.peer.acquire(
                &self.shutdown,
                DialOptions::default(),
                policy,
                #[cfg(not(wasm_browser))]
                None,
                move |attempt| assert!(self.started.replace(Some(attempt)).is_none()),
            );
            let mut caller = Caller {
                acquire: Box::pin(acquire),
                scheduled: Arc::new(Scheduled(AtomicBool::new(true))),
            };
            assert!(caller.poll().is_pending());
            caller
        }

        fn incoming(&self) -> Candidate {
            self.peer.clone().candidate(
                true,
                self.shutdown.clone(),
                MemberRetention::Standby(1),
                Duration::from_secs(1),
                #[cfg(feature = "miocube-test-hooks")]
                None,
            )
        }
    }

    #[test]
    fn concurrent_callers_share_the_first_dial_until_the_last_waiter_leaves() {
        let dials = Dials::default();
        let first = dials.acquire(ReturnOnDenial);
        let second = dials.acquire(ReturnOnDenial);
        let attempt = dials.started.take().expect("one first dial");

        drop(first);
        assert!(!attempt.cancel().is_cancelled());
        attempt.complete(Err(io::ErrorKind::ConnectionRefused.into()));
        assert_eq!(second.failure(), io::ErrorKind::ConnectionRefused);

        let retry = dials.acquire(ReturnOnDenial);
        let retry_attempt = dials.started.take().expect("completion freed the slot");
        drop(retry);
        assert!(retry_attempt.cancel().is_cancelled());
    }

    #[cfg(not(wasm_browser))]
    #[tokio::test(start_paused = true)]
    async fn queued_build_that_expires_or_loses_its_waiter_never_dials() {
        use crate::{SecretKey, endpoint::MEMBER_BUILD_LIMIT};

        let id = |i| SecretKey::from_bytes(&[i as u8; 32]).public();
        let building = building::Building::default();
        let mut held: Vec<_> = (0..MEMBER_BUILD_LIMIT)
            .map(|i| building.try_acquire(id(i)).unwrap())
            .collect();
        let expired = Dials::default();
        let _caller = expired.acquire(WaitForIncoming);
        let attempt = expired.started.take().unwrap();
        let until = Instant::now() + Duration::from_millis(50);
        let dial = async { panic!("expired attempt started") };
        let mut expires =
            std::pin::pin!(attempt.run_build(&building, id(MEMBER_BUILD_LIMIT), until, dial));
        assert!(futures_util::poll!(expires.as_mut()).is_pending());

        let abandoned = Dials::default();
        let caller = abandoned.acquire(WaitForIncoming);
        let attempt = abandoned.started.take().unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        let dial = async { panic!("cancelled attempt started") };
        let mut cancels =
            std::pin::pin!(attempt.run_build(&building, id(MEMBER_BUILD_LIMIT + 1), until, dial));
        assert!(futures_util::poll!(cancels.as_mut()).is_pending());

        time::advance(Duration::from_millis(50)).await;
        drop(caller);
        drop(held.pop().unwrap());
        assert_eq!(expires.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            cancels.await.unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(building.try_acquire(id(MEMBER_BUILD_LIMIT + 2)).is_some());
    }

    #[test]
    fn last_cancellation_releases_the_slot_before_late_completion() {
        let dials = Dials::default();
        let first = dials.acquire(WaitForIncoming);
        let old = dials.started.take().unwrap();
        drop(first);
        assert!(old.cancel().is_cancelled());

        let next = dials.acquire(WaitForIncoming);
        let current = dials.started.take().expect("new dial");
        old.complete(Err(io::ErrorKind::Interrupted.into()));
        let joined = dials.acquire(WaitForIncoming);
        assert!(
            dials.started.take().is_none(),
            "late completion cleared the new slot"
        );
        current.complete(Err(io::ErrorKind::TimedOut.into()));
        assert_eq!(next.failure(), io::ErrorKind::TimedOut);
        assert_eq!(joined.failure(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn denial_while_incoming_is_pending_follows_each_callers_policy() {
        let dials = Dials::default();
        let native = dials.acquire(ReturnOnDenial);
        let mut browser = dials.acquire(WaitForIncoming);
        let first = dials.incoming();
        let second = dials.incoming();
        let attempt = dials.started.take().unwrap();
        attempt.complete(Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(native.failure(), io::ErrorKind::PermissionDenied);
        assert!(browser.poll().is_pending());
        drop(first);
        assert!(browser.poll().is_pending());
        drop(second);
        assert_eq!(browser.failure(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn completed_dial_without_a_live_selection_preserves_the_callers_wait_policy() {
        let dials = Dials::default();
        let native = dials.acquire(ReturnOnDenial);
        let mut browser = dials.acquire(WaitForIncoming);
        dials.started.take().unwrap().complete(Ok(()));
        assert_eq!(native.failure(), io::ErrorKind::NotConnected);
        assert!(browser.poll().is_pending());
    }

    #[test]
    fn shutdown_during_incoming_and_before_the_next_acquisition() {
        let dials = Dials::default();
        let incoming = dials.incoming();
        let mut first = dials.acquire(ReturnOnDenial);
        let attempt = dials.started.take().unwrap();
        dials.shutdown.cancel();
        assert!(attempt.cancel().is_cancelled());
        attempt.complete(Err(io::ErrorKind::Interrupted.into()));
        assert!(first.poll().is_pending(), "only denial returns early");
        drop(incoming);
        assert_eq!(first.failure(), io::ErrorKind::Interrupted);

        let next = dials.acquire(WaitForIncoming);
        let cancelled = dials.started.take().expect("pre-cancelled dial");
        assert!(cancelled.cancel().is_cancelled());
        cancelled.complete(Err(io::ErrorKind::Interrupted.into()));
        assert_eq!(next.failure(), io::ErrorKind::Interrupted);
    }
}
