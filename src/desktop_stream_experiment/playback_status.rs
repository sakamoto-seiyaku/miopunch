use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use crate::path_selection::MemberPathKind;

use super::{
    Codec, DisplayTopology, EncoderBackend, MediaResetReason, StreamIssue, ViewerPhase,
    ViewerStatus,
};

#[derive(Default)]
struct Playback {
    status: ViewerStatus,
    received: VecDeque<(Instant, usize)>,
    presented: VecDeque<Instant>,
}

#[derive(Clone, Default)]
pub struct PlaybackStatus(Arc<Mutex<Playback>>);

impl PlaybackStatus {
    pub fn snapshot(&self) -> ViewerStatus {
        let now = Instant::now();
        let mut state = self.0.lock().unwrap();
        while state
            .received
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1))
        {
            state.received.pop_front();
        }
        while state
            .presented
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(1))
        {
            state.presented.pop_front();
        }
        let mut snapshot = state.status.clone();
        snapshot.fps = state.presented.len();
        snapshot.kbps = state.received.iter().map(|(_, size)| size).sum::<usize>() * 8 / 1000;
        snapshot
    }

    pub(super) fn transition(
        &self,
        phase: ViewerPhase,
        codec: Option<Codec>,
        issue: Option<StreamIssue>,
    ) {
        let mut state = self.0.lock().unwrap();
        state.status = ViewerStatus {
            phase,
            codec,
            last_issue: issue.or(state.status.last_issue),
            last_issue_at: issue.map(|_| Instant::now()).or(state.status.last_issue_at),
            displays: if matches!(phase, ViewerPhase::Closed | ViewerPhase::Connecting) {
                DisplayTopology::default()
            } else {
                state.status.displays.clone()
            },
            media_resets: if matches!(phase, ViewerPhase::Closed | ViewerPhase::Connecting) {
                0
            } else {
                state.status.media_resets
            },
            ..Default::default()
        };
        state.received.clear();
        state.presented.clear();
    }

    /// Counts host-requested media resets that cost video frames
    /// (`SendBacklog` / `KeyframeRequested`); `SettingsChanged` is deliberate.
    pub(super) fn media_reset(&self, reason: Option<MediaResetReason>) {
        if matches!(
            reason,
            Some(MediaResetReason::SendBacklog | MediaResetReason::KeyframeRequested)
        ) {
            let mut state = self.0.lock().unwrap();
            state.status.media_resets = state.status.media_resets.saturating_add(1);
        }
    }

    pub(super) fn displays(&self, topology: DisplayTopology) {
        self.0.lock().unwrap().status.displays = topology;
    }

    pub(super) fn ready(&self, codec: Codec, backend: Option<EncoderBackend>) {
        let mut state = self.0.lock().unwrap();
        state.status.phase = ViewerPhase::WaitingForKeyframe;
        state.status.codec = Some(codec);
        state.status.encoder = Some(codec);
        state.status.encoder_backend = backend;
    }

    pub(super) fn switching_in_session(&self, codec: Codec) {
        let mut state = self.0.lock().unwrap();
        state.status.phase = ViewerPhase::Switching;
        state.status.codec = Some(codec);
        state.status.decoder = None;
        state.received.clear();
        state.presented.clear();
    }

    pub(super) fn epoch_ready(&self, codec: Codec, backend: Option<EncoderBackend>) {
        let mut state = self.0.lock().unwrap();
        let codec_changed = state.status.codec != Some(codec);
        if codec_changed || state.status.phase == ViewerPhase::Switching {
            state.status.decoder = None;
            state.received.clear();
            state.presented.clear();
        }
        if state.status.phase != ViewerPhase::Live && state.status.phase != ViewerPhase::Switching {
            state.status.phase = ViewerPhase::WaitingForKeyframe;
        }
        state.status.codec = Some(codec);
        state.status.encoder = Some(codec);
        state.status.encoder_backend = backend;
    }

    pub(super) fn decoder(&self, codec: Codec, stop: &CancellationToken) {
        let mut state = self.0.lock().unwrap();
        if !stop.is_cancelled() {
            state.status.decoder = Some(codec);
        }
    }

    pub(super) fn path(&self, route: Option<MemberPathKind>, rtt_ms: Option<u64>) {
        let mut state = self.0.lock().unwrap();
        state.status.route = route;
        state.status.rtt_ms = rtt_ms;
    }

    pub(super) fn received(&self, size: usize) {
        // Only retain one second of encoded payload measurements.
        let now = Instant::now();
        let mut state = self.0.lock().unwrap();
        while state
            .received
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1))
        {
            state.received.pop_front();
        }
        state.received.push_back((now, size));
    }

    pub(super) fn presented(&self, decode_started: Instant) {
        let now = Instant::now();
        let mut state = self.0.lock().unwrap();
        while state
            .presented
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(1))
        {
            state.presented.pop_front();
        }
        state.presented.push_back(now);
        state.status.phase = ViewerPhase::Live;
        state.status.decode_present_ms =
            Some(now.duration_since(decode_started).as_millis() as u64);
    }
}
