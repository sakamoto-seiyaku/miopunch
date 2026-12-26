use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
#[cfg(windows)]
use tokio_util::sync::CancellationToken;

use crate::path_selection::MemberPathKind;

use super::{
    AudioHostState, Codec, CtrlAltDelFeedback, CtrlAltDelOutcome, DisplayTopology,
    MediaResetReason, StreamIssue, ViewerPhase, ViewerStatus, clamp_audio_volume_percent,
};

pub type PlaybackSnapshot = ViewerStatus;

const DECODE_DROP_WINDOW: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Playback {
    status: ViewerStatus,
    received: VecDeque<(Instant, usize)>,
    presented: VecDeque<Instant>,
    decode_drops: VecDeque<Instant>,
}

fn prune_decode_drops(drops: &mut VecDeque<Instant>, now: Instant) {
    while drops
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= DECODE_DROP_WINDOW)
    {
        drops.pop_front();
    }
}

#[derive(Clone, Default)]
pub struct PlaybackStatus(Arc<Mutex<Playback>>);

impl PlaybackStatus {
    pub fn set_supported_codecs(&self, supported_codecs: Vec<Codec>) {
        self.0.lock().unwrap().status.supported_codecs = supported_codecs;
    }

    pub fn set_encode_us(&self, encode_us: u64) {
        self.0.lock().unwrap().status.encode_us = Some(encode_us);
    }

    pub fn set_stream_size(&self, width: u32, height: u32) {
        let mut state = self.0.lock().unwrap();
        state.status.stream_width = (width > 0).then_some(width);
        state.status.stream_height = (height > 0).then_some(height);
    }

    pub fn audio_capture_kind(&self) -> super::AudioCaptureKind {
        self.0.lock().unwrap().status.audio_state.capture_kind()
    }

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

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn transition(
        &self,
        phase: ViewerPhase,
        codec: Option<Codec>,
        issue: Option<StreamIssue>,
    ) {
        let mut state = self.0.lock().unwrap();
        let reset_session = matches!(phase, ViewerPhase::Closed | ViewerPhase::Connecting);
        state.status = ViewerStatus {
            phase,
            codec,
            last_issue: issue.or(state.status.last_issue),
            last_issue_at: issue.map(|_| Instant::now()).or(state.status.last_issue_at),
            displays: if reset_session {
                DisplayTopology::default()
            } else {
                state.status.displays.clone()
            },
            media_resets: if reset_session {
                0
            } else {
                state.status.media_resets
            },
            audio_state: if reset_session {
                AudioHostState::Unavailable
            } else {
                state.status.audio_state
            },
            audio_bitrate_kbps: if reset_session {
                0
            } else {
                state.status.audio_bitrate_kbps
            },
            audio_jitter_ms: if reset_session {
                0
            } else {
                state.status.audio_jitter_ms
            },
            audio_buffer_ms: if reset_session {
                0
            } else {
                state.status.audio_buffer_ms
            },
            audio_non_silent_frames: if reset_session {
                0
            } else {
                state.status.audio_non_silent_frames
            },
            audio_playback_error: if reset_session {
                None
            } else {
                state.status.audio_playback_error.clone()
            },
            audio_underruns: if reset_session {
                0
            } else {
                state.status.audio_underruns
            },
            audio_resets: if reset_session {
                0
            } else {
                state.status.audio_resets
            },
            host_muted: if reset_session {
                false
            } else {
                state.status.host_muted
            },
            ctrl_alt_del_feedback: if reset_session {
                None
            } else {
                state.status.ctrl_alt_del_feedback.clone()
            },
            supported_codecs: if reset_session {
                Vec::new()
            } else {
                state.status.supported_codecs.clone()
            },
            encode_us: if reset_session {
                None
            } else {
                state.status.encode_us
            },
            decode_present_us: if reset_session {
                None
            } else {
                state.status.decode_present_us
            },
            decode_present_ms: if reset_session {
                None
            } else {
                state.status.decode_present_ms
            },
            stream_width: if reset_session {
                None
            } else {
                state.status.stream_width
            },
            stream_height: if reset_session {
                None
            } else {
                state.status.stream_height
            },
            audio_enabled: state.status.audio_enabled,
            audio_volume_percent: state.status.audio_volume_percent,
            ..Default::default()
        };
        state.received.clear();
        state.presented.clear();
        if reset_session {
            state.decode_drops.clear();
        }
    }

    /// Records a real viewer-side decode backlog drop (catch-up present skip,
    /// stale frame drop, or decode mailbox overflow) into the trailing 3-second
    /// sliding window. Never called for normal VSync `Present` waits.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn record_decode_drop(&self) {
        self.record_decode_drop_at(Instant::now());
    }

    /// Returns the number of real viewer-side decode drops observed within the
    /// trailing 3 seconds.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn recent_decode_drops(&self) -> usize {
        self.recent_decode_drops_at(Instant::now())
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn record_decode_drop_at(&self, now: Instant) {
        let mut state = self.0.lock().unwrap();
        prune_decode_drops(&mut state.decode_drops, now);
        state.decode_drops.push_back(now);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn recent_decode_drops_at(&self, now: Instant) -> usize {
        let mut state = self.0.lock().unwrap();
        prune_decode_drops(&mut state.decode_drops, now);
        state.decode_drops.len()
    }

    pub fn set_audio_state(&self, audio_state: AudioHostState, host_muted: bool) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_state = audio_state;
        state.status.host_muted = host_muted;
    }

    pub fn set_audio_prefs(&self, audio_enabled: bool, audio_volume_percent: u8) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_enabled = audio_enabled;
        state.status.audio_volume_percent = clamp_audio_volume_percent(audio_volume_percent);
    }

    pub fn record_audio_reset(&self) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_resets = state.status.audio_resets.saturating_add(1);
    }

    pub fn update_audio_metrics(&self, bitrate_kbps: u32, jitter_ms: u32, underruns: u64) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_bitrate_kbps = bitrate_kbps;
        state.status.audio_jitter_ms = jitter_ms;
        state.status.audio_underruns = underruns;
    }

    pub fn update_audio_render_metrics(&self, buffer_ms: u16, non_silent_frames: u64) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_buffer_ms = buffer_ms;
        state.status.audio_non_silent_frames = non_silent_frames;
    }

    pub fn set_audio_playback_error(&self, error: Option<String>) {
        let mut state = self.0.lock().unwrap();
        state.status.audio_playback_error = error;
    }

    pub fn set_ctrl_alt_del_result(&self, outcome: CtrlAltDelOutcome, detail: Option<String>) {
        let mut state = self.0.lock().unwrap();
        state.status.ctrl_alt_del_feedback = Some(CtrlAltDelFeedback {
            outcome,
            detail,
            at: Instant::now(),
        });
    }

    /// Counts host-requested media resets that cost video frames
    /// (`SendBacklog` / `KeyframeRequested`); `SettingsChanged` is deliberate.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn media_reset(&self, reason: Option<MediaResetReason>) {
        if matches!(
            reason,
            Some(MediaResetReason::SendBacklog | MediaResetReason::KeyframeRequested)
        ) {
            let mut state = self.0.lock().unwrap();
            state.status.media_resets = state.status.media_resets.saturating_add(1);
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn displays(&self, topology: DisplayTopology) {
        self.0.lock().unwrap().status.displays = topology;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn ready(
        &self,
        codec: Codec,
        encoder_name: Option<String>,
        stream_size: (u32, u32),
    ) {
        let mut state = self.0.lock().unwrap();
        state.status.phase = ViewerPhase::WaitingForKeyframe;
        state.status.codec = Some(codec);
        state.status.encoder = Some(codec);
        state.status.encoder_name = encoder_name;
        state.status.stream_width = (stream_size.0 > 0).then_some(stream_size.0);
        state.status.stream_height = (stream_size.1 > 0).then_some(stream_size.1);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn switching_in_session(&self, codec: Codec) {
        let mut state = self.0.lock().unwrap();
        state.status.phase = ViewerPhase::Switching;
        state.status.codec = Some(codec);
        state.status.decoder = None;
        state.status.decoder_name = None;
        state.status.encode_us = None;
        state.status.decode_present_us = None;
        state.status.decode_present_ms = None;
        state.received.clear();
        state.presented.clear();
        state.decode_drops.clear();
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn epoch_ready(
        &self,
        codec: Codec,
        encoder_name: Option<String>,
        stream_size: (u32, u32),
    ) {
        let mut state = self.0.lock().unwrap();
        let codec_changed = state.status.codec != Some(codec);
        if codec_changed || state.status.phase == ViewerPhase::Switching {
            state.status.decoder = None;
            state.status.decoder_name = None;
            state.status.encode_us = None;
            state.status.decode_present_us = None;
            state.status.decode_present_ms = None;
            state.received.clear();
            state.presented.clear();
        }
        if state.status.phase != ViewerPhase::Live && state.status.phase != ViewerPhase::Switching {
            state.status.phase = ViewerPhase::WaitingForKeyframe;
        }
        state.status.codec = Some(codec);
        state.status.encoder = Some(codec);
        state.status.encoder_name = encoder_name;
        state.status.stream_width = (stream_size.0 > 0).then_some(stream_size.0);
        state.status.stream_height = (stream_size.1 > 0).then_some(stream_size.1);
    }

    #[cfg(windows)]
    pub(super) fn decoder(&self, codec: Codec, name: &str, stop: &CancellationToken) {
        let mut state = self.0.lock().unwrap();
        if !stop.is_cancelled() {
            state.status.decoder = Some(codec);
            state.status.decoder_name = Some(name.to_owned());
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn path(&self, route: Option<MemberPathKind>, rtt_ms: Option<u64>) {
        let mut state = self.0.lock().unwrap();
        state.status.route = route;
        state.status.rtt_ms = rtt_ms;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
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

    #[cfg_attr(not(windows), allow(dead_code))]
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
        let elapsed = now.duration_since(decode_started);
        state.status.decode_present_us = Some(elapsed.as_micros() as u64);
        state.status.decode_present_ms = Some(elapsed.as_millis() as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream_wire::CtrlAltDelOutcome;

    #[test]
    fn ctrl_alt_del_feedback_is_non_fatal_and_clears_on_connecting_and_closed() {
        let status = PlaybackStatus::default();
        status.transition(ViewerPhase::Live, None, None);
        assert_eq!(status.snapshot().phase, ViewerPhase::Live);
        assert!(status.snapshot().ctrl_alt_del_feedback.is_none());

        status.set_ctrl_alt_del_result(
            CtrlAltDelOutcome::PolicyBlocked,
            Some("SoftwareSASGeneration disabled".into()),
        );
        let snap = status.snapshot();
        assert_eq!(snap.phase, ViewerPhase::Live);
        assert!(snap.last_issue.is_none());
        let fb = snap
            .ctrl_alt_del_feedback
            .expect("PolicyBlocked feedback recorded");
        assert_eq!(fb.outcome, CtrlAltDelOutcome::PolicyBlocked);
        assert_eq!(fb.detail.as_deref(), Some("SoftwareSASGeneration disabled"));

        status.set_ctrl_alt_del_result(CtrlAltDelOutcome::Sent, None);
        let snap = status.snapshot();
        assert_eq!(snap.phase, ViewerPhase::Live);
        assert_eq!(
            snap.ctrl_alt_del_feedback.as_ref().map(|f| f.outcome),
            Some(CtrlAltDelOutcome::Sent)
        );

        status.transition(ViewerPhase::Connecting, None, None);
        assert!(status.snapshot().ctrl_alt_del_feedback.is_none());

        status.set_ctrl_alt_del_result(
            CtrlAltDelOutcome::Unavailable,
            Some("standalone mode".into()),
        );
        assert!(status.snapshot().ctrl_alt_del_feedback.is_some());

        status.transition(ViewerPhase::Closed, None, None);
        assert!(status.snapshot().ctrl_alt_del_feedback.is_none());
    }

    #[test]
    fn stream_size_updates_on_ready_and_epoch_ready_and_clears_on_closed() {
        let status = PlaybackStatus::default();
        assert_eq!(status.snapshot().stream_width, None);
        assert_eq!(status.snapshot().stream_height, None);

        status.ready(Codec::Av1, Some("av1_nvenc".into()), (2560, 1440));
        let snap = status.snapshot();
        assert_eq!(snap.stream_width, Some(2560));
        assert_eq!(snap.stream_height, Some(1440));

        status.epoch_ready(Codec::Hevc, Some("hevc_nvenc".into()), (1920, 1080));
        let snap = status.snapshot();
        assert_eq!(snap.stream_width, Some(1920));
        assert_eq!(snap.stream_height, Some(1080));

        status.transition(ViewerPhase::Reconnecting, Some(Codec::Hevc), None);
        let snap = status.snapshot();
        assert_eq!(snap.stream_width, Some(1920));
        assert_eq!(snap.stream_height, Some(1080));

        status.transition(ViewerPhase::Closed, None, None);
        let snap = status.snapshot();
        assert_eq!(snap.stream_width, None);
        assert_eq!(snap.stream_height, None);
    }

    #[test]
    fn decode_drop_window_prunes_after_three_seconds_and_clears_on_session_reset() {
        let status = PlaybackStatus::default();
        let t0 = Instant::now();
        assert_eq!(status.recent_decode_drops_at(t0), 0);

        status.record_decode_drop_at(t0);
        status.record_decode_drop_at(t0 + Duration::from_secs(1));
        status.record_decode_drop_at(t0 + Duration::from_secs(2));
        assert_eq!(
            status.recent_decode_drops_at(t0 + Duration::from_millis(2_500)),
            3
        );
        // First drop expires once 3 seconds have elapsed.
        assert_eq!(
            status.recent_decode_drops_at(t0 + Duration::from_secs(3)),
            2
        );
        // All drops expire after 5 seconds.
        assert_eq!(
            status.recent_decode_drops_at(t0 + Duration::from_secs(5)),
            0
        );

        // In-session Reconnecting preserves drops; Connecting and Closed clear them.
        status.record_decode_drop();
        status.record_decode_drop();
        assert_eq!(status.recent_decode_drops(), 2);

        status.transition(ViewerPhase::Reconnecting, None, None);
        assert_eq!(status.recent_decode_drops(), 2);

        status.transition(ViewerPhase::Connecting, None, None);
        assert_eq!(status.recent_decode_drops(), 0);

        status.record_decode_drop();
        assert_eq!(status.recent_decode_drops(), 1);
        status.transition(ViewerPhase::Closed, None, None);
        assert_eq!(status.recent_decode_drops(), 0);
    }
}
