//! A projection belongs to one admitted connection, never to the node or a peer.
#[cfg(any(test, feature = "host-runtime"))]
use miocube_types::desktop_stream::InputCapabilities;

#[cfg(any(test, feature = "host-runtime"))]
const DENIED: &str = "本机用户已拒绝屏幕共享授权。";

#[cfg(any(test, feature = "host-runtime"))]
#[derive(Default)]
struct Lease<T> {
    generation: i64,
    approved: bool,
    active: Option<T>,
}

#[cfg(any(test, feature = "host-runtime"))]
impl<T> Lease<T> {
    fn replace(&mut self, value: T) -> (i64, Option<T>) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("projection generation");
        self.approved = false;
        (self.generation, self.active.replace(value))
    }

    fn current(&mut self, generation: i64) -> Option<&mut T> {
        (self.generation == generation)
            .then_some(&mut self.active)
            .and_then(Option::as_mut)
    }

    fn release(&mut self, generation: i64) -> Option<T> {
        self.current(generation)?;
        self.approved = false;
        self.active.take()
    }

    fn authorized(&mut self, generation: i64) -> Option<&mut T> {
        if !self.approved {
            return None;
        }
        self.current(generation)
    }

    fn consent(&mut self, generation: i64, granted: bool) -> Result<bool, (T, &'static str)> {
        if self.approved || self.current(generation).is_none() {
            return Ok(false);
        }
        if !granted {
            return Err((self.release(generation).unwrap(), DENIED));
        }
        self.approved = true;
        Ok(true)
    }
}

#[cfg(any(test, feature = "host-runtime"))]
fn capabilities(authorized: bool) -> InputCapabilities {
    if !authorized {
        // The frozen v3 type spells the empty capability set Default.
        return InputCapabilities::default();
    }
    InputCapabilities {
        absolute_pointer: true,
        keyboard: true,
        native_touch: true,
        max_contacts: 10,
        relative_pointer: true,
        extended_mouse_buttons: true,
        horizontal_scroll: true,
        text_commit: true,
        sas: false,
    }
}

#[cfg(all(feature = "host-runtime", any(target_os = "android", test)))]
mod rate {
    use miocube_native::desktop_stream::{
        CongestionRateController, RateAction, StreamSettings, TargetFps, TransportSample,
    };
    use std::time::Instant;

    struct Candidate {
        revision: i64,
        size: (u32, u32),
        controller: CongestionRateController,
    }

    // One outstanding command. A display resize may still finish on the current
    // revision before the projection handler dequeues that command.
    pub(super) struct ProjectionRate {
        revision: i64,
        settings: StreamSettings,
        pending: Option<StreamSettings>,
        controller: Option<CongestionRateController>,
        candidate: Option<Candidate>,
        resets: u64,
    }

    impl ProjectionRate {
        pub(super) fn new(settings: StreamSettings, resets: u64) -> Self {
            Self {
                revision: 0,
                settings,
                pending: None,
                controller: None,
                candidate: None,
                resets,
            }
        }

        pub(super) fn prepare(
            &mut self,
            revision: i64,
            size: (u32, u32),
            fps: TargetFps,
            kbps: std::ops::RangeInclusive<u32>,
        ) -> Option<(u32, TargetFps)> {
            let settings = if revision == self.revision {
                self.settings
            } else if revision == self.revision + 1 {
                self.pending?
            } else {
                return None;
            };
            if self
                .candidate
                .as_ref()
                .is_some_and(|c| c.revision > revision)
            {
                return None;
            }
            let base = self.controller.clone().unwrap_or_else(|| {
                CongestionRateController::new(settings, size.0, size.1, None, Instant::now())
            });
            let controller = base.for_encoder(settings, size, fps, kbps)?;
            let target = (controller.target_bitrate_kbps(), controller.effective_fps());
            self.candidate = Some(Candidate {
                revision,
                size,
                controller,
            });
            Some(target)
        }

        pub(super) fn applied(
            &mut self,
            revision: i64,
            size: (u32, u32),
            kbps: u32,
            fps: TargetFps,
            now: Instant,
        ) -> bool {
            let Some(mut candidate) = self
                .candidate
                .take_if(|candidate| candidate.revision == revision && candidate.size == size)
            else {
                return false;
            };
            if revision != self.revision {
                self.revision = revision;
                self.settings = candidate.controller.settings();
                self.pending = None;
            }
            candidate.controller.mark_applied(now, kbps, fps);
            self.controller = Some(candidate.controller);
            true
        }

        pub(super) fn update(
            &mut self,
            now: Instant,
            desired: StreamSettings,
            resets: u64,
            sample: Option<TransportSample>,
        ) -> Option<i64> {
            // Keep feedback that arrives between configure and its acknowledgment.
            for controller in self.controller.iter_mut().chain(
                self.candidate
                    .iter_mut()
                    .map(|candidate| &mut candidate.controller),
            ) {
                if resets != self.resets {
                    controller.on_backlog_reset(now);
                }
                if let Some(sample) = sample {
                    controller.on_transport_sample(now, sample);
                }
            }
            self.resets = resets;
            if self.pending.is_some() || self.candidate.is_some() {
                return None;
            }
            if self.settings == desired
                && self.controller.as_ref()?.poll_action(now, true) == RateAction::None
            {
                return None;
            }
            self.pending = Some(desired);
            Some(self.revision + 1)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use miocube_native::{
            desktop_stream::{Codec, MaxBitrate, TargetFps::*},
            path_selection::MemberPathKind,
        };
        use std::time::Duration;

        #[test]
        fn aligned_candidates_use_configured_fps_and_only_commit_the_successful_plan() {
            for (cap, hd, reduced) in [
                (MaxBitrate::Auto, 20_000, 12_000),
                (MaxBitrate::Mbps10, 10_000, 10_000),
            ] {
                let mut settings = StreamSettings::with_codec(Codec::H264);
                settings.max_bitrate = cap;
                let mut rate = ProjectionRate::new(settings, 0);
                assert_eq!(
                    rate.prepare(0, (1920, 1080), Fps60, 1..=50_000),
                    Some((hd, Fps60))
                );
                let size = (1280, 720);
                assert_eq!(
                    rate.prepare(0, size, Fps30, 1..=50_000),
                    Some((reduced, Fps30))
                );
                assert_eq!(
                    rate.prepare(0, size, Fps30, 1..=8_000),
                    Some((8_000, Fps30))
                );
                let now = Instant::now();
                assert!(!rate.applied(0, (1920, 1080), hd, Fps60, now));
                assert!(rate.applied(0, size, 8_000, Fps30, now));
                assert!(!rate.applied(0, size, reduced, Fps60, now));
                let controller = rate.controller.as_ref().unwrap();
                assert_eq!(controller.applied_bitrate_kbps(), 8_000);
                assert_eq!(controller.applied_fps(), Fps30);
                assert_eq!(controller.settings().target_fps, Fps60);
                let later = now + Duration::from_secs(5);
                assert_eq!(
                    rate.update(later, settings, 0, Some(Default::default())),
                    None
                );
            }
        }

        #[test]
        fn live_settings_use_the_new_cap_without_committing_until_acknowledged() {
            let mut settings = StreamSettings::with_codec(Codec::H264);
            let mut rate = ProjectionRate::new(settings, 0);
            let size = (1920, 1080);
            let now = Instant::now();
            let prepare = |rate: &mut ProjectionRate, revision| {
                rate.prepare(revision, size, Fps60, 1..=30_000).unwrap()
            };
            assert_eq!(prepare(&mut rate, 0), (10_000, Fps60));
            assert!(rate.applied(0, size, 10_000, Fps60, now));
            settings.target_fps = Fps120;
            settings.max_bitrate = MaxBitrate::Auto;
            assert_eq!(rate.update(now, settings, 0, None), Some(1));
            assert_eq!(prepare(&mut rate, 1), (25_000, Fps60));
            assert_eq!(
                rate.controller.as_ref().unwrap().applied_bitrate_kbps(),
                10_000
            );
            assert!(rate.applied(1, size, 25_000, Fps60, now));
            assert_eq!(
                rate.controller.as_ref().unwrap().applied_bitrate_kbps(),
                25_000
            );
        }

        #[test]
        fn reset_deltas_and_path_feedback_drive_one_acknowledged_command_at_a_time() {
            let settings = StreamSettings::with_codec(Codec::H264);
            let mut rate = ProjectionRate::new(settings, 12);
            let size = (1920, 1080);
            let prepare = |rate: &mut ProjectionRate, revision| {
                rate.prepare(revision, size, Fps60, 1..=50_000).unwrap()
            };
            let t = Instant::now();
            let at = |ms| t + Duration::from_millis(ms);
            assert_eq!(prepare(&mut rate, 0), (10_000, Fps60));
            assert!(rate.applied(0, size, 10_000, Fps60, t));
            let direct = TransportSample {
                route: Some(MemberPathKind::Direct),
                path_id: Some(1),
                rtt_ms: Some(5),
                ..Default::default()
            };
            let relay = TransportSample {
                route: Some(MemberPathKind::Relay),
                path_id: Some(2),
                rtt_ms: Some(120),
                ..Default::default()
            };
            assert_eq!(rate.update(at(250), settings, 12, Some(direct)), None);
            assert_eq!(rate.update(at(500), settings, 12, Some(relay)), None);
            assert_eq!(rate.update(at(600), settings, 13, None), None);
            assert_eq!(rate.update(at(1100), settings, 13, None), Some(1));
            assert_eq!(prepare(&mut rate, 1), (7_000, Fps60));
            assert!(rate.prepare(0, size, Fps60, 1..=50_000).is_none());
            assert!(!rate.applied(0, size, 10_000, Fps60, at(1100)));
            assert_eq!(rate.update(at(1150), settings, 13, None), None);
            assert!(rate.applied(1, size, 7_000, Fps60, at(1200)));
            for (revision, expected) in [(2, 4900), (3, 3430), (4, 2401), (5, 2000)] {
                let now = at(revision * 2000);
                let loss = TransportSample {
                    packet_loss_delta: 4,
                    ..relay
                };
                assert_eq!(
                    rate.update(now, settings, 13, Some(loss)),
                    Some(revision as i64)
                );
                assert_eq!(prepare(&mut rate, revision as i64), (expected, Fps60));
                assert!(rate.applied(revision as i64, size, expected, Fps60, now));
            }
            assert_eq!(rate.update(at(12000), settings, 14, None), Some(6));
            assert_eq!(prepare(&mut rate, 6), (2000, Fps30));
            assert!(rate.applied(6, size, 2000, Fps30, at(12000)));
            assert_eq!(rate.update(at(13000), settings, 14, Some(relay)), None);
            assert_eq!(rate.update(at(15000), settings, 14, Some(relay)), None);
            assert_eq!(rate.update(at(17000), settings, 14, Some(relay)), Some(7));
            assert_eq!(prepare(&mut rate, 7), (5000, Fps30));
            assert!(rate.applied(7, size, 5000, Fps30, at(17000)));
            assert_eq!(rate.update(at(19000), settings, 14, Some(relay)), None);
            assert_eq!(rate.update(at(21000), settings, 14, Some(relay)), Some(8));
            assert_eq!(prepare(&mut rate, 8), (5000, Fps60));
        }
    }
}

#[cfg(any(test, all(target_os = "android", feature = "host-runtime")))]
#[derive(Default)]
struct AnnexB {
    headers: [Vec<u8>; 3],
}

#[cfg(any(test, all(target_os = "android", feature = "host-runtime")))]
impl AnnexB {
    // Accept Annex B and length-prefixed AUs. Preserve a valid start-code
    // body wholesale; parameter sets are retained only for this encoder.
    fn normalize(&mut self, data: &[u8], hevc: bool, config: bool) -> Option<(bool, Vec<u8>)> {
        const LIMIT: usize = 4 * 1024 * 1024;
        let prefix = |s: &[u8]| {
            if s.starts_with(&[0, 0, 0, 1]) {
                4
            } else if s.starts_with(&[0, 0, 1]) {
                3
            } else {
                0
            }
        };
        let annex = prefix(data) != 0;
        let mut at = 0;
        let mut key = false;
        let mut body = Vec::new();
        let mut run = 0;
        let mut has_body = false;
        while at < data.len() {
            let start = at;
            let nal = if annex {
                let skip = prefix(&data[at..]);
                if skip == 0 {
                    return None;
                }
                let from = at + skip;
                at = from;
                while at < data.len() && prefix(&data[at..]) == 0 {
                    at += 1;
                }
                &data[from..at]
            } else {
                let len = data[at..]
                    .get(..4)
                    .map(|n| u32::from_be_bytes(n.try_into().unwrap()) as usize);
                if config && at == 0 && !len.is_some_and(|n| n > 0 && n <= data.len() - 4) {
                    at = data.len();
                    data
                } else {
                    let from = at + 4;
                    at = from.checked_add(len?)?;
                    data.get(from..at)?
                }
            };
            let kind = if hevc {
                (nal.first()? >> 1) & 63
            } else {
                nal.first()? & 31
            };
            let header = if hevc {
                (32..=34).contains(&kind)
            } else {
                (7..=8).contains(&kind)
            };
            if header {
                let index = kind - if hevc { 32 } else { 7 };
                self.headers[index as usize] = nal.to_vec();
                if annex {
                    if run < start {
                        body.extend_from_slice(&data[run..start]);
                    }
                    run = at;
                }
            } else {
                key |= if hevc {
                    matches!(kind, 19 | 20)
                } else {
                    kind == 5
                };
                has_body = true;
                if !annex {
                    body.extend_from_slice(&[0, 0, 0, 1]);
                    body.extend_from_slice(nal);
                }
            }
        }
        if !has_body || (config && !key) {
            return Some((false, Vec::new()));
        }
        if annex && !key && run == 0 {
            return Some((false, data.to_vec()));
        }
        let tail = if annex { &data[run..] } else { &[] };
        if !key {
            body.extend_from_slice(tail);
            return Some((false, body));
        }
        let headers = &self.headers[..if hevc { 3 } else { 2 }];
        let size = body.len() + tail.len() + headers.iter().map(|h| 4 + h.len()).sum::<usize>();
        if size > LIMIT || headers.iter().any(Vec::is_empty) {
            return None;
        }
        let mut out = Vec::with_capacity(size);
        for header in headers {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(header);
        }
        out.extend_from_slice(&body);
        out.extend_from_slice(tail);
        Some((true, out))
    }
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(crate) use host::*;

#[cfg(all(target_os = "android", feature = "host-runtime"))]
mod host {
    use super::*;
    use crate::android_bridge as bridge;
    use miocube_native::desktop_stream::{
        AudioCaptureKind, AudioFrame, AudioHostState, AudioSourceSequence, Codec,
        DesktopStreamHost, Frame, HostInputAvailability, HostSession, HostStreamItem, Rotation,
        StreamSettings, TargetFps, VerifiedCapture, VideoCaptureKind,
    };
    use std::{
        future::Future,
        io,
        pin::Pin,
        sync::{Mutex, MutexGuard, atomic::Ordering},
        time::{Duration, Instant},
    };
    use tokio::sync::{mpsc, oneshot, watch};

    struct Capture {
        rate: rate::ProjectionRate,
        ready: Option<oneshot::Sender<VerifiedCapture>>,
        stopped: oneshot::Sender<String>,
        geometry: Option<VerifiedCapture>,
        units: std::sync::Arc<Mutex<AnnexB>>,
        video: mpsc::Sender<io::Result<HostStreamItem>>,
        audio: mpsc::Sender<(u64, AudioFrame)>,
        source: AudioSourceSequence,
        generation: Option<u64>,
        availability: HostInputAvailability,
        audible: watch::Sender<bool>,
        silent: bool,
        control: InputCapabilities,
        input_lost: bool,
        pending_epoch: Option<u64>,
        sequence: u64,
    }

    static HOST: Mutex<Lease<Capture>> = Mutex::new(Lease {
        generation: 0,
        approved: false,
        active: None,
    });

    fn lease() -> MutexGuard<'static, Lease<Capture>> {
        HOST.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn status() -> (Option<i64>, &'static str) {
        let slot = lease();
        let detail = match slot.active.as_ref() {
            None => return (None, "未授权 · 每次共享都需本机确认"),
            Some(c) if c.ready.is_some() => "等待本机确认或开始采集…",
            Some(c) if c.control != InputCapabilities::default() => "共享中 · Shizuku 增强控制模式",
            Some(_) => "共享中 · 仅观看模式",
        };
        (Some(slot.generation), detail)
    }

    pub(crate) fn is_current(id: i64) -> bool {
        lease().current(id).is_some()
    }

    pub(crate) fn busy() -> bool {
        lease().active.is_some()
    }

    pub(crate) fn consent(id: i64, granted: bool) -> bool {
        match lease().consent(id, granted) {
            Ok(current) => current,
            Err((c, message)) => {
                let _ = c.stopped.send(message.into());
                false
            }
        }
    }

    pub(crate) fn stopped(id: i64, message: String) {
        if let Some(c) = lease().release(id) {
            let _ = c.stopped.send(message);
        }
    }

    pub(crate) fn stop_active() {
        let id = lease().generation;
        stop_session(id);
    }

    pub(crate) fn stop_session(id: i64) {
        if is_current(id) {
            stopped(id, "本机已停止共享。".into());
            bridge::stop_projection(id);
        }
    }

    pub(crate) fn input_lost(id: i64) {
        if let Some(c) = lease().current(id) {
            c.input_lost = true;
            c.control = InputCapabilities::default();
            c.availability.restrict(c.control);
        }
    }

    pub(crate) fn audio_state(id: i64, generation: u64, active: bool) {
        if let Some(c) = lease().authorized(id) {
            if active {
                if !c.source.activate(generation) {
                    return;
                }
                c.generation = Some(generation);
            } else {
                c.source.retire(generation);
                if c.generation.is_some_and(|current| current > generation) {
                    return;
                }
                c.generation = None;
            }
            c.audible.send_replace(active);
        }
    }

    pub(crate) fn audio(id: i64, generation: u64, pts: u64, data: Vec<u8>) -> bool {
        lease().authorized(id).is_some_and(|c| {
            if c.generation != Some(generation) {
                return false;
            }
            let frame = if data.is_empty() {
                AudioFrame::silence_heartbeat(0, pts)
            } else {
                AudioFrame::opus(0, pts, data)
            };
            c.audio.try_send((generation, frame)).is_ok()
        })
    }

    pub(crate) fn budget(id: i64, revision: i64, limits: [i32; 5]) -> Option<(u32, TargetFps)> {
        let [w, h, fps, min, max] = limits;
        lease().authorized(id)?.rate.prepare(
            revision,
            (w.try_into().ok()?, h.try_into().ok()?),
            TargetFps::from_u16(fps.try_into().ok()?)?,
            min.try_into().ok()?..=max.try_into().ok()?,
        )
    }

    pub(crate) fn applied(
        id: i64,
        revision: i64,
        format: [i32; 6],
        encoder: Option<String>,
    ) -> bool {
        let [codec, w, h, fps, rotation, kbps] = format;
        let codec = match codec {
            1 => Codec::H264,
            2 => Codec::Hevc,
            _ => return false,
        };
        let rotation = match rotation {
            0 => Rotation::R0,
            1 => Rotation::R90,
            2 => Rotation::R180,
            3 => Rotation::R270,
            _ => return false,
        };
        let Some(fps) = TargetFps::from_u16(fps as u16) else {
            return false;
        };
        let mut slot = lease();
        let Some(c) = slot.authorized(id) else {
            return false;
        };
        let size = (w as u32, h as u32);
        if kbps <= 0
            || !c
                .rate
                .applied(revision, size, kbps as u32, fps, Instant::now())
        {
            return false;
        }
        // Only a new encoder needs a media epoch and an IDR. In-place updates
        // acknowledge the actual hardware rate without fencing input or audio.
        if let Some(name) = encoder {
            let Ok(next) = VerifiedCapture::android(
                codec,
                size.0,
                size.1,
                fps,
                VideoCaptureKind::MediaProjection,
                rotation,
                Some(name),
            ) else {
                return false;
            };
            c.units = Default::default();
            c.geometry = Some(next);
        }
        true
    }

    fn epoch_switched(id: i64, sequence: u64) {
        if let Some(c) = lease().current(id)
            && c.pending_epoch == Some(sequence)
        {
            c.pending_epoch = None;
        }
    }

    pub(crate) fn codec_video(id: i64, pts: u64, flags: i32, data: &[u8]) -> i32 {
        let (units, video) = {
            let mut slot = lease();
            let Some(c) = slot.authorized(id) else {
                return -1;
            };
            (c.units.clone(), c.video.clone())
        };
        // A config buffer still updates the headers if the queue is full.
        let permit = video.try_reserve_owned().ok();
        if flags & 1 == 0 && permit.is_none() {
            return -1;
        }
        let Some((key, frame)) =
            units
                .lock()
                .unwrap()
                .normalize(data, flags & 2 != 0, flags & 1 != 0)
        else {
            return -1;
        };
        if frame.is_empty() {
            return 0;
        }
        if flags & 4 != 0 && !key {
            return 0;
        }
        let Some(permit) = permit else {
            return -1;
        };
        if !video_frame(id, pts, key, frame, Some((&units, permit))) {
            return -1;
        }
        if key { 2 } else { 1 }
    }

    pub(crate) fn video(id: i64, pts: u64, key: bool, data: Vec<u8>) -> bool {
        video_frame(id, pts, key, data, None)
    }

    fn video_frame(
        id: i64,
        pts: u64,
        key: bool,
        data: Vec<u8>,
        reserved: Option<(
            &std::sync::Arc<Mutex<AnnexB>>,
            mpsc::OwnedPermit<io::Result<HostStreamItem>>,
        )>,
    ) -> bool {
        let mut slot = lease();
        let Some(c) = slot.authorized(id) else {
            return false;
        };
        let permit = match reserved {
            Some((source, permit)) if std::sync::Arc::ptr_eq(source, &c.units) => permit,
            Some(_) => return false,
            None => {
                let Ok(permit) = c.video.clone().try_reserve_owned() else {
                    return false;
                };
                permit
            }
        };
        if c.geometry.is_some() && !key {
            return false;
        }
        c.sequence += 1;
        let frame = Frame {
            sequence: c.sequence,
            capture_us: pts,
            random_access: key,
            data,
        };
        let item = match c.geometry.take() {
            Some(capture) => {
                let sequence = c.sequence;
                c.pending_epoch = Some(sequence);
                if let Some(ready) = c.ready.take() {
                    let _ = ready.send(capture.clone());
                }
                HostStreamItem::Reconfigured {
                    capture,
                    first_frame: frame,
                    topology: None,
                    on_epoch_switch: Some(Box::new(move || epoch_switched(id, sequence))),
                }
            }
            None if c.ready.is_none() => HostStreamItem::Frame(frame),
            None => return false,
        };
        permit.send(Ok(item));
        true
    }

    struct Projection(i64);

    impl Drop for Projection {
        fn drop(&mut self) {
            lease().release(self.0);
            bridge::stop_projection(self.0);
        }
    }

    pub(crate) struct AndroidDesktopStreamHost;

    impl DesktopStreamHost for AndroidDesktopStreamHost {
        fn serve(
            &self,
            session: HostSession,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(serve(session))
        }
    }

    fn plan(settings: StreamSettings) -> [i32; 5] {
        let (w, h) = settings.resolution_cap.max_dimensions();
        [
            settings.codec as i32,
            w as i32,
            h as i32,
            settings.target_fps.as_u32() as i32,
            settings.max_bitrate.cap_kbps().unwrap_or_default() as i32,
        ]
    }

    async fn serve(mut session: HostSession) -> io::Result<()> {
        let mask = bridge::projection_codecs().map_err(io::Error::other)?;
        let codecs: Vec<_> = [Codec::Hevc, Codec::H264]
            .into_iter()
            .filter(|codec| mask & (*codec as i32) != 0)
            .collect();
        let bitrate = session
            .initial_settings()
            .max_bitrate
            .cap_kbps()
            .unwrap_or_default();
        let settings = session.select_profile(|profile| {
            let (width, height) = profile.resolution_cap.max_dimensions();
            codecs.contains(&profile.codec)
                && bridge::projection_profile(
                    profile.codec as i32,
                    width as i32,
                    height as i32,
                    profile.target_fps.as_u32() as i32,
                    bitrate as i32,
                )
        })?;
        let offer = session.offer();
        let inputs = offer.inputs;
        let opus = offer.opus_48k_stereo;
        let cancel = session.cancellation();
        let (video, frames) = mpsc::channel(3);
        let (audio, mut packets) = mpsc::channel(4);
        let (audible, mut sound) = watch::channel(false);
        let (ready, initial) = oneshot::channel();
        let (stopped, mut stop) = oneshot::channel();
        let resets = session.media_backlog_resets();
        let mut telemetry = session.telemetry();
        let (id, previous) = lease().replace(Capture {
            rate: rate::ProjectionRate::new(settings, resets.load(Ordering::Acquire)),
            ready: Some(ready),
            stopped,
            geometry: None,
            units: Default::default(),
            video,
            audio,
            source: Default::default(),
            generation: None,
            availability: session.input_availability(),
            audible,
            silent: false,
            control: InputCapabilities::default(),
            input_lost: false,
            pending_epoch: None,
            sequence: 0,
        });
        if let Some(old) = previous {
            let _ = old.stopped.send("共享已被新会话接替。".into());
        }
        let _projection = Projection(id);
        bridge::start_projection_plan(
            id,
            plan(settings),
            opus,
            opus && settings.audio_enabled,
            settings.constant_fps,
        )
        .map_err(io::Error::other)?;
        let reason = |msg: Result<String, _>| {
            io::Error::other(msg.unwrap_or_else(|_| "屏幕共享已结束。".into()))
        };
        let capture = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            msg = &mut stop => return Err(reason(msg)),
            result = initial => result.map_err(|_| io::Error::other("屏幕采集已取消。"))?,
            _ = tokio::time::sleep(Duration::from_millis(7500)) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "屏幕共享授权或启动超时，请在本机确认后重试。"));
            }
        };
        let authorized = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            msg = &mut stop => return Err(reason(msg)),
            result = tokio::task::spawn_blocking(move || bridge::projection_control(id)) => result.unwrap_or(false),
        };
        {
            let mut slot = lease();
            let Some(c) = slot.current(id) else {
                return Ok(());
            };
            c.control = inputs.intersection(capabilities(authorized && !c.input_lost));
            session.set_input_capabilities(c.control);
        }
        let state = |active| {
            if active {
                AudioHostState::AndroidPlaybackCapture
            } else {
                AudioHostState::Unavailable
            }
        };
        let active = *sound.borrow_and_update();
        session.set_audio_capture(if active {
            AudioCaptureKind::AndroidPlaybackCapture
        } else {
            AudioCaptureKind::None
        });
        session.set_initial_audio_state(state(active), false);
        let mut sender = session.audio_sender();
        let mut updates = session.settings_updates();
        let mut recovery = session.recovery_epochs();
        let stream = session.serve_capture(capture, frames, None, move |event| {
            let allowed = lease().current(id).is_some_and(|c| {
                c.control != InputCapabilities::default()
                    && c.control.allows(&event)
                    && c.geometry.is_none()
                    && c.pending_epoch.is_none()
            });
            if allowed {
                let json = serde_json::to_string(&event)?;
                if !bridge::projection_input(id, &json) {
                    input_lost(id);
                }
            }
            Ok(())
        });
        tokio::pin!(stream);
        // AudioState can wait for HostReady. Keep polling the video handshake
        // and cancellation even if playback is revoked during that wait.
        let playback = async move {
            loop {
                tokio::select! {
                    biased;
                    Ok(()) = sound.changed() => {
                        let active = *sound.borrow_and_update();
                        let _ = sender.update_host_state(state(active), false).await;
                    }
                    Some((generation, frame)) = packets.recv() => {
                        // Retire packets that were already queued at the JNI boundary.
                        if let Some(c) = lease().authorized(id)
                            && let Some(mut frame) = c.source.admit(generation, frame)
                        {
                            let silent = frame.is_silence_heartbeat();
                            if c.silent && !silent {
                                frame.flags |= miocube_native::desktop_stream::AUDIO_FLAG_DISCONTINUITY;
                            }
                            c.silent = silent;
                            let _ = sender.enqueue_realtime_at(frame, Instant::now());
                        }
                    }
                    else => break,
                }
            }
        };
        tokio::pin!(playback);
        let apply = |desired: StreamSettings, sample| -> io::Result<()> {
            let revision = lease().authorized(id).and_then(|c| {
                c.rate.update(
                    Instant::now(),
                    desired,
                    resets.load(Ordering::Acquire),
                    sample,
                )
            });
            if let Some(revision) = revision {
                bridge::update_projection_plan(
                    id,
                    revision,
                    plan(desired),
                    opus && desired.audio_enabled,
                    desired.constant_fps,
                )
                .map_err(io::Error::other)?;
            }
            Ok(())
        };
        let mut desired = settings;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut stream => return result,
                _ = cancel.cancelled() => return Ok(()),
                msg = &mut stop => return Err(reason(msg)),
                Ok(()) = updates.changed() => {
                    let next = *updates.borrow_and_update();
                    if codecs.contains(&next.codec) {
                        desired = next;
                        apply(desired, None)?;
                    }
                }
                _ = tick.tick() => apply(desired, Some(telemetry.sample()))?,
                Ok(()) = recovery.changed() => {
                    if recovery.borrow_and_update().is_some() {
                        bridge::projection_keyframe(id).map_err(io::Error::other)?;
                    }
                }
                _ = &mut playback => return Err(reason(stop.await)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_sets_and_random_access_survive_length_and_start_code_input() {
        let mut units = AnnexB::default();
        let csd = [0, 0, 1, 103, 1, 0, 0, 1, 104, 2];
        assert!(units.normalize(&csd, false, true).unwrap().1.is_empty());
        let idr = [0, 0, 0, 2, 101, 3];
        let (key, bytes) = units.normalize(&idr, false, false).unwrap();
        assert!(key);
        assert_eq!(
            bytes,
            [0, 0, 0, 1, 103, 1, 0, 0, 0, 1, 104, 2, 0, 0, 0, 1, 101, 3]
        );
        let delta = [0, 0, 1, 65, 4];
        assert_eq!(
            units.normalize(&delta, false, false),
            Some((false, delta.to_vec()))
        );
        assert_eq!(units.normalize(&[0, 0, 0, 9, 65], false, false), None);
    }

    #[test]
    fn handoff_fences_late_consent_and_cleanup() {
        let mut slot = Lease::default();
        let (old, _) = slot.replace(1);
        assert!(slot.authorized(old).is_none());
        assert_eq!(slot.consent(old, true), Ok(true));
        assert_eq!(slot.consent(old, true), Ok(false));
        assert_eq!(slot.authorized(old).copied(), Some(1));
        let (new, retired) = slot.replace(2);
        assert_eq!(retired, Some(1));
        assert_eq!(slot.consent(old, false), Ok(false));
        assert_eq!(slot.consent(old, true), Ok(false));
        assert!(slot.authorized(new).is_none());
        assert_eq!(slot.release(old), None);
        assert_eq!(slot.current(new).copied(), Some(2));
    }

    #[test]
    fn watch_only_without_authorized_binder() {
        assert_eq!(capabilities(false), InputCapabilities::default());
        assert!(capabilities(true).native_touch);
        assert!(!capabilities(true).sas);
    }

    #[test]
    fn denial_is_terminal_and_explicit() {
        let mut slot = Lease::default();
        let (id, _) = slot.replace(());
        assert_eq!(
            slot.consent(id, false),
            Err(((), "本机用户已拒绝屏幕共享授权。"))
        );
        assert_eq!(slot.consent(id, true), Ok(false));
    }

    #[test]
    fn close_drops_capture_exactly_once() {
        let mut slot = Lease::default();
        let (id, _) = slot.replace(String::from("display"));
        assert_eq!(slot.consent(id, true), Ok(true));
        assert_eq!(slot.release(id).as_deref(), Some("display"));
        assert_eq!(slot.release(id), None);
        assert!(slot.active.is_none());
    }
}
