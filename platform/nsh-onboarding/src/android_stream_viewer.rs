//! Android's bounded decoder mailbox and adapter to the v3 desktop viewer.
#[cfg(feature = "host-runtime")]
use miocube_native::desktop_stream::{Frame, VideoAdmission, ViewerGop};
use miocube_types::desktop_stream::Codec;
use std::collections::VecDeque;

const VIDEO_FRAME: i32 = 1;
const EPOCH_RESET: i32 = 2;
const AUDIO_FRAME: i32 = 3;
const AUDIO_RESET: i32 = 4;
#[cfg(any(target_os = "android", all(test, feature = "host-runtime")))]
pub(crate) const CLOSED: i32 = 5;
#[cfg(any(target_os = "android", all(test, feature = "host-runtime")))]
pub(crate) const ERROR: i32 = 6;
#[cfg(target_os = "android")]
const CURSOR: i32 = 7;
const VIDEO_LIMIT: usize = 8;
const VIDEO_BYTES: usize = 8 * 1024 * 1024;
const AUDIO_LIMIT: usize = 4;

#[derive(Clone, Copy)]
struct VideoFormat {
    epoch: u64,
    codec: Codec,
    width: u32,
    height: u32,
    rotation: i64,
}

impl VideoFormat {
    fn meta(self) -> [i64; 8] {
        [
            self.epoch as i64,
            self.rotation,
            0,
            0,
            self.codec as i64,
            self.width.into(),
            self.height.into(),
            0,
        ]
    }
}

struct Event {
    code: i32,
    meta: [i64; 8],
    data: Vec<u8>,
}

impl Event {
    fn reset(code: i32, meta: [i64; 8]) -> Self {
        Self {
            code,
            meta,
            data: Vec::new(),
        }
    }

    fn video(
        format: VideoFormat,
        sequence: u64,
        capture_us: u64,
        keyframe: bool,
        data: Vec<u8>,
    ) -> Self {
        let mut meta = format.meta();
        meta[1] = sequence as i64;
        meta[2] = capture_us as i64;
        meta[3] = keyframe as i64;
        Self {
            code: VIDEO_FRAME,
            meta,
            data,
        }
    }

    fn copy_to(self, dst: &mut [u8], meta: &mut [i64; 8]) -> Result<i32, usize> {
        let length = self.data.len();
        let target = dst.get_mut(..length).ok_or(length)?;
        target.copy_from_slice(&self.data);
        *meta = self.meta;
        meta[7] = length as i64;
        Ok(self.code)
    }
}

#[cfg(feature = "host-runtime")]
struct Mailbox {
    events: VecDeque<Event>,
    cursor: Option<Event>,
    gop: ViewerGop,
    bootstrap_received: bool,
}

#[cfg(feature = "host-runtime")]
impl Default for Mailbox {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
            cursor: None,
            gop: ViewerGop::new(0),
            bootstrap_received: false,
        }
    }
}

#[cfg(feature = "host-runtime")]
impl Mailbox {
    fn forget_video(&mut self) {
        self.events.retain(|event| event.code != VIDEO_FRAME);
        self.gop.reset(self.gop.generation());
    }

    fn reset_video(&mut self, format: VideoFormat) {
        if !self.gop.reset(format.epoch) {
            return;
        }
        self.bootstrap_received = false;
        self.events
            .retain(|e| !matches!(e.code, VIDEO_FRAME | EPOCH_RESET));
        self.events
            .push_back(Event::reset(EPOCH_RESET, format.meta()));
    }

    fn push_video(&mut self, format: VideoFormat, frame: Frame) -> bool {
        let video = self.events.iter().filter(|e| e.code == VIDEO_FRAME);
        let congested = video.clone().count() >= VIDEO_LIMIT
            || video.map(|e| e.data.len()).sum::<usize>() + frame.data.len() > VIDEO_BYTES;
        match self
            .gop
            .admit(format.epoch, format.codec, &frame, congested)
        {
            VideoAdmission::Ignore => return false,
            VideoAdmission::Recover => {
                self.events.retain(|e| e.code != VIDEO_FRAME);
                return true;
            }
            VideoAdmission::Replace => {
                self.events.retain(|e| e.code != VIDEO_FRAME);
                self.bootstrap_received = true;
            }
            VideoAdmission::Append => {}
        }
        self.events.push_back(Event::video(
            format,
            frame.sequence,
            frame.capture_us,
            frame.random_access,
            frame.data,
        ));
        false
    }

    fn push_audio(&mut self, event: Event) {
        if event.code == AUDIO_RESET {
            self.events
                .retain(|e| !matches!(e.code, AUDIO_FRAME | AUDIO_RESET));
        } else if self.events.iter().filter(|e| e.code == AUDIO_FRAME).count() >= AUDIO_LIMIT
            && let Some(oldest) = self.events.iter().position(|e| e.code == AUDIO_FRAME)
        {
            self.events.remove(oldest);
        }
        self.events.push_back(event);
    }
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(crate) use transport::*;

#[cfg(all(feature = "host-runtime", any(target_os = "android", test)))]
mod transport {
    use super::*;
    #[cfg(target_os = "android")]
    use crate::android_bridge;
    use miocube_native::desktop_stream::{
        DisplayTopology, EncodeResolutionCap, HostDisplayMode, InputCapabilities, InputStamp,
        KeyframeReason, MaxBitrate, MouseButton, PresentationRetry, StreamSettings, TargetFps,
        TextCommit, VideoProfile, ViewerEvent, ViewerInputIntent, ViewerPrefs, ViewerPrefsStore,
    };
    use miocube_types::desktop_stream::{
        MAX_CUSTOM_MAX_BITRATE_MBPS, MIN_CUSTOM_MAX_BITRATE_MBPS, ViewerPrefsPatch,
    };
    #[cfg(target_os = "android")]
    use miocube_native::desktop_stream::{
        InputReadiness, Rotation, TouchContact, TouchFrame, TouchPhase, TouchTool,
        VideoCaptureKind, ViewerCapabilities,
    };
    #[cfg(target_os = "android")]
    use miocube_native::{
        desktop_stream::{
            AudioStreamReceiver, Viewer, ViewerAudioEvent, ViewerInput, ViewerMediaEvent,
            ViewerVideo,
        },
        native_client::{EndpointId, NativeClient},
    };
    #[cfg(target_os = "android")]
    use miocube_types::links::MemberPathKind;
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Condvar, Mutex, Weak,
            atomic::{AtomicI64, AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };
    #[cfg(target_os = "android")]
    use std::{future::pending, io, sync::LazyLock};
    use tokio::{sync::Notify, task::JoinHandle};

    const TIMEOUT: i32 = 0;
    const INPUT_LIMIT: usize = 64;
    const TERMINATED_LIMIT: usize = 8;
    const NO_ENCODE_US: u64 = u64::MAX;
    #[cfg(target_os = "android")]
    const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
    #[cfg(target_os = "android")]
    const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(250);
    #[cfg(target_os = "android")]
    pub(crate) const POLL_TIMEOUT: Duration = Duration::from_millis(12);

    static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
    #[cfg(target_os = "android")]
    pub(crate) static SESSIONS: LazyLock<Arc<AndroidStreamSessionManager>> =
        LazyLock::new(Default::default);

    #[derive(Default)]
    pub(crate) struct AndroidStreamSessionManager {
        sessions: Mutex<Sessions>,
    }

    type RunningSession = (i64, Arc<AndroidStreamSession>, JoinHandle<()>);

    #[derive(Default)]
    struct Sessions {
        active: Option<RunningSession>,
        terminated: BTreeMap<i64, Arc<AndroidStreamSession>>,
        // A task can still be releasing remote input after its handle stops being active.
        closing: Vec<JoinHandle<()>>,
    }

    impl Sessions {
        fn take_active(&mut self, handle: i64) -> Option<RunningSession> {
            if self.active.as_ref().is_some_and(|(id, _, _)| *id == handle) {
                self.active.take()
            } else {
                None
            }
        }

        fn track_closing(&mut self, task: JoinHandle<()>) {
            self.closing.retain(|task| !task.is_finished());
            self.closing.push(task);
        }
    }

    impl AndroidStreamSessionManager {
        fn start_session(
            self: &Arc<Self>,
            format: Option<VideoFormat>,
            intent: ViewerInputIntent,
            prefs_store: Option<ViewerPrefsStore>,
            has_persisted_prefs: bool,
            spawn: impl FnOnce(Arc<AndroidStreamSession>) -> JoinHandle<()>,
        ) -> Result<i64, String> {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.active.is_some() {
                return Err("请先关闭当前的远程桌面窗口。".into());
            }
            let handle = NEXT_HANDLE
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| "远程桌面会话编号已用尽。")?;
            let session = Arc::new(AndroidStreamSession::new_with_prefs_store(
                handle,
                Arc::downgrade(self),
                format,
                intent,
                prefs_store,
                has_persisted_prefs,
            ));
            let task = spawn(session.clone());
            sessions.active = Some((handle, session, task));
            Ok(handle)
        }

        pub(crate) fn get(&self, handle: i64) -> Option<Arc<AndroidStreamSession>> {
            self.sessions
                .lock()
                .unwrap()
                .active
                .as_ref()
                .filter(|(id, _, _)| *id == handle)
                .map(|(_, session, _)| session.clone())
        }

        fn get_for_poll(&self, handle: i64) -> Option<Arc<AndroidStreamSession>> {
            let sessions = self.sessions.lock().unwrap();
            if let Some((id, session, _)) = &sessions.active
                && *id == handle
            {
                return Some(session.clone());
            }
            sessions.terminated.get(&handle).cloned()
        }

        pub(crate) fn poll_event(
            &self,
            handle: i64,
            dst: &mut [u8],
            meta: &mut [i64; 8],
            timeout: Duration,
        ) -> i32 {
            *meta = [0; 8];
            self.get_for_poll(handle)
                .map_or(CLOSED, |session| session.poll_event(dst, meta, timeout))
        }

        pub(crate) fn last_error(&self, handle: i64) -> Option<String> {
            self.get_for_poll(handle)?
                .state
                .lock()
                .unwrap()
                .last_error
                .clone()
        }

        fn terminate(&self, handle: i64, error: Option<String>) {
            let mut sessions = self.sessions.lock().unwrap();
            let Some((_, session, task)) = sessions.take_active(handle) else {
                return;
            };
            sessions.terminated.insert(handle, session.clone());
            if sessions.terminated.len() > TERMINATED_LIMIT {
                // Handles never repeat and the only active session terminates in start order.
                sessions.terminated.pop_first();
            }
            sessions.track_closing(task);
            // Publish the terminal event and wake poll while the registry transition is
            // still serialized. No path holding the session state takes the registry lock.
            session.mark_finished(error);
        }

        pub(crate) fn close(&self, handle: i64) {
            let mut sessions = self.sessions.lock().unwrap();
            if let Some((_, session, task)) = sessions.take_active(handle) {
                session.mark_finished(None);
                sessions.track_closing(task);
            } else {
                sessions.terminated.remove(&handle);
            }
        }

        pub(crate) async fn close_all(&self) {
            let closing = {
                let mut sessions = self.sessions.lock().unwrap();
                if let Some((_, session, task)) = sessions.active.take() {
                    session.mark_finished(None);
                    sessions.track_closing(task);
                }
                // Retired handles already have a terminal event and cannot wait in poll.
                sessions.terminated.clear();
                std::mem::take(&mut sessions.closing)
            };
            for task in closing {
                let _ = task.await;
            }
        }
    }

    enum Input {
        Event(ViewerEvent),
        #[cfg(target_os = "android")]
        Settings(StreamSettings),
        #[cfg(target_os = "android")]
        Audio(bool),
        ReliablePointer(u16, u16),
        Click {
            x: u16,
            y: u16,
            button: MouseButton,
            down: bool,
        },
    }

    fn merge_delta(last: &mut ViewerEvent, next: &ViewerEvent) -> bool {
        use ViewerEvent::{RelativePointer, Wheel};
        let (x, y, a, b) = match (last, next) {
            (RelativePointer { dx, dy }, RelativePointer { dx: a, dy: b }) => (dx, dy, a, b),
            (
                Wheel { delta_x, delta_y },
                Wheel {
                    delta_x: a,
                    delta_y: b,
                },
            ) => (delta_x, delta_y, a, b),
            _ => return false,
        };
        if x.signum() != a.signum() || y.signum() != b.signum() {
            return false;
        }
        let (Some(dx), Some(dy)) = (x.checked_add(*a), y.checked_add(*b)) else {
            return false;
        };
        *x = dx;
        *y = dy;
        true
    }

    #[derive(Default)]
    struct State {
        mailbox: Mailbox,
        audio: Mailbox,
        #[cfg(target_os = "android")]
        offer: Option<tokio::sync::oneshot::Sender<i32>>,
        capabilities: i32,
        #[cfg(target_os = "android")]
        audio_active: bool,
        settings: Option<StreamSettings>,
        update: Option<StreamSettings>,
        #[cfg(target_os = "android")]
        audio_toggle: Option<bool>,
        #[cfg(target_os = "android")]
        touch: Option<TouchFrame>,
        supported_codecs: Vec<Codec>,
        displays: DisplayTopology,
        stream_width: u32,
        stream_height: u32,
        custom_max_fps: Option<u16>,
        custom_max_bitrate_mbps: Option<u16>,
        rtt_ms: Option<u64>,
        path_kind: i64,
        vsync: bool,
        bitrate_samples: VecDeque<(Instant, usize)>,
        terminal: Option<i32>,
        last_error: Option<String>,
        inputs: VecDeque<Input>,
        motion: Option<(u16, u16)>,
        presented: Option<(u64, u64)>,
        retry: PresentationRetry,
        surfaced: bool,
        #[cfg(target_os = "android")]
        decoder_interrupt: bool,
        highest_presented: Option<u64>,
        grant: Option<InputStamp>,
        suspended: bool,
        keyframe: Option<(u64, KeyframeReason)>,
        last_keyframe: Option<u64>,
    }

    fn supported_codecs_mask(codecs: &[Codec]) -> i32 {
        if codecs.is_empty() {
            return 7;
        }
        let mut mask = 0;
        for codec in codecs {
            mask |= match codec {
                Codec::H264 => 1,
                Codec::Hevc => 2,
                Codec::Av1 => 4,
            };
        }
        if mask == 0 { 7 } else { mask }
    }

    fn res_cap_to_i64(cap: EncodeResolutionCap) -> i64 {
        match cap {
            EncodeResolutionCap::Original => 2160,
            EncodeResolutionCap::P1440 => 1440,
            EncodeResolutionCap::P1080 => 1080,
            EncodeResolutionCap::P720 => 720,
        }
    }

    fn res_cap_from_i32(value: i32) -> Option<EncodeResolutionCap> {
        match value {
            0 | 2160 => Some(EncodeResolutionCap::Original),
            1440 => Some(EncodeResolutionCap::P1440),
            1080 => Some(EncodeResolutionCap::P1080),
            720 => Some(EncodeResolutionCap::P720),
            _ => None,
        }
    }

    fn max_bitrate_to_i64(bitrate: MaxBitrate) -> i64 {
        match bitrate {
            MaxBitrate::Auto => 0,
            MaxBitrate::Mbps3 => 1,
            MaxBitrate::Mbps5 => 2,
            MaxBitrate::Mbps10 => 3,
            MaxBitrate::Mbps20 => 4,
            MaxBitrate::Mbps30 => 5,
            MaxBitrate::Mbps50 => 6,
            MaxBitrate::CustomMbps(mbps) => i64::from(
                mbps.clamp(MIN_CUSTOM_MAX_BITRATE_MBPS, MAX_CUSTOM_MAX_BITRATE_MBPS),
            ),
        }
    }

    fn max_bitrate_from_i32(value: i32) -> Option<MaxBitrate> {
        match value {
            0 => Some(MaxBitrate::Auto),
            1 => Some(MaxBitrate::Mbps3),
            2 => Some(MaxBitrate::Mbps5),
            3 => Some(MaxBitrate::Mbps10),
            4 => Some(MaxBitrate::Mbps20),
            5 => Some(MaxBitrate::Mbps30),
            6 => Some(MaxBitrate::Mbps50),
            v if (i32::from(MIN_CUSTOM_MAX_BITRATE_MBPS)..=i32::from(MAX_CUSTOM_MAX_BITRATE_MBPS))
                .contains(&v) =>
            {
                Some(MaxBitrate::CustomMbps(v as u16))
            }
            _ => None,
        }
    }

    fn host_display_mode_to_i64(mode: HostDisplayMode) -> i64 {
        match mode {
            HostDisplayMode::KeepHost => 0,
            HostDisplayMode::UseClient => 1,
            HostDisplayMode::P1440 => 2,
            HostDisplayMode::P1080 => 3,
            HostDisplayMode::P720 => 4,
        }
    }

    fn host_display_mode_from_i32(value: i32) -> Option<HostDisplayMode> {
        match value {
            0 => Some(HostDisplayMode::KeepHost),
            1 => Some(HostDisplayMode::UseClient),
            2 => Some(HostDisplayMode::P1440),
            3 => Some(HostDisplayMode::P1080),
            4 => Some(HostDisplayMode::P720),
            _ => None,
        }
    }

    fn prune_video_bytes(samples: &mut VecDeque<(Instant, usize)>, now: Instant) {
        while let Some((ts, _)) = samples.front() {
            if now.saturating_duration_since(*ts) > Duration::from_secs(1) {
                samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn record_video_bytes(samples: &mut VecDeque<(Instant, usize)>, now: Instant, bytes: usize) {
        samples.push_back((now, bytes));
        prune_video_bytes(samples, now);
    }

    fn current_kbps(samples: &mut VecDeque<(Instant, usize)>, now: Instant) -> i64 {
        prune_video_bytes(samples, now);
        let total: usize = samples.iter().map(|(_, n)| *n).sum();
        ((total as u64).saturating_mul(8) / 1000) as i64
    }

    #[cfg(target_os = "android")]
    fn default_telemetry() -> [i64; 17] {
        [0, -1, 0, 0, 0, 0, 60, 1080, 3, 0, 0, 0, -1, 0, 0, 0, 0]
    }

    #[cfg(target_os = "android")]
    pub(crate) fn shared_android_prefs_store() -> Option<ViewerPrefsStore> {
        static STORE: std::sync::OnceLock<ViewerPrefsStore> = std::sync::OnceLock::new();
        if let Some(store) = STORE.get() {
            return Some(store.clone());
        }
        let dir = android_bridge::app_data_dir()?;
        Some(STORE.get_or_init(|| ViewerPrefsStore::open(dir.to_path_buf())).clone())
    }

    #[cfg(target_os = "android")]
    fn open_android_prefs_store() -> (Option<ViewerPrefsStore>, bool) {
        match android_bridge::app_data_dir() {
            Some(dir) => {
                let existed = ViewerPrefs::path_in(dir).is_file();
                (shared_android_prefs_store(), existed)
            }
            None => (None, false),
        }
    }

    pub(crate) struct AndroidStreamSession {
        handle: i64,
        manager: Weak<AndroidStreamSessionManager>,
        intent: ViewerInputIntent,
        prefs_store: Option<ViewerPrefsStore>,
        has_persisted_prefs: bool,
        encode_us: AtomicU64,
        state: Mutex<State>,
        decoder_ready: Condvar,
        audio_ready: Condvar,
        #[cfg(target_os = "android")]
        cursor_ready: Condvar,
        input_ready: Notify,
        stopping: Notify,
    }

    impl AndroidStreamSession {
        #[cfg(test)]
        fn new(
            handle: i64,
            manager: Weak<AndroidStreamSessionManager>,
            format: Option<VideoFormat>,
            intent: ViewerInputIntent,
        ) -> Self {
            Self::new_with_prefs_store(handle, manager, format, intent, None, false)
        }

        fn new_with_prefs_store(
            handle: i64,
            manager: Weak<AndroidStreamSessionManager>,
            format: Option<VideoFormat>,
            intent: ViewerInputIntent,
            prefs_store: Option<ViewerPrefsStore>,
            has_persisted_prefs: bool,
        ) -> Self {
            let mut state = State::default();
            if let Some(store) = &prefs_store {
                let current = store.current();
                state.vsync = current.vsync;
                state.custom_max_fps = current.custom_max_fps;
                state.custom_max_bitrate_mbps = current.custom_max_bitrate_mbps;
            }
            if let Some(format) = format {
                state.stream_width = format.width;
                state.stream_height = format.height;
                state.mailbox.reset_video(format);
            }
            Self {
                handle,
                manager,
                intent,
                prefs_store,
                has_persisted_prefs,
                encode_us: AtomicU64::new(NO_ENCODE_US),
                state: Mutex::new(state),
                decoder_ready: Condvar::new(),
                audio_ready: Condvar::new(),
                #[cfg(target_os = "android")]
                cursor_ready: Condvar::new(),
                input_ready: Notify::new(),
                stopping: Notify::new(),
            }
        }

        fn initial_prefs(&self) -> (ViewerPrefs, bool) {
            match &self.prefs_store {
                Some(store) => (store.current(), self.has_persisted_prefs),
                None => (ViewerPrefs::default(), false),
            }
        }

        fn persist_prefs(&self, mutate: impl FnOnce(&mut ViewerPrefs) + Send + 'static) {
            let Some(store) = self.prefs_store.clone() else {
                return;
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    if let Err(error) = store.update(mutate) {
                        eprintln!("保存 Android 串流观看偏好失败：{error}");
                    }
                });
            } else if let Err(error) = store.update(mutate) {
                eprintln!("保存 Android 串流观看偏好失败：{error}");
            }
        }

        pub(crate) fn record_host_telemetry(&self, encode_us: u64) {
            self.encode_us.store(encode_us, Ordering::Relaxed);
        }

        fn interactive(&self) -> bool {
            self.intent == ViewerInputIntent::Interactive
        }

        fn offered_inputs(&self) -> InputCapabilities {
            self.intent.offered(InputCapabilities::WINDOWS)
        }

        fn reset_media(&self, state: &mut State, format: VideoFormat) {
            state.stream_width = format.width;
            state.stream_height = format.height;
            state.mailbox.reset_video(format);
            if let Some(settings) = &mut state.settings {
                if settings.codec != format.codec {
                    self.encode_us.store(NO_ENCODE_US, Ordering::Relaxed);
                }
                settings.codec = format.codec;
            }
            #[cfg(target_os = "android")]
            {
                state.touch = None;
            }
            state.presented = None;
            state.inputs.clear();
            state.motion = None;
            state.highest_presented = None;
            state.retry.release();
            state.grant = None;
            state.keyframe = None;
            self.decoder_ready.notify_one();
        }

        pub(crate) fn supported_codecs_mask(&self) -> i32 {
            let state = self.state.lock().unwrap();
            supported_codecs_mask(&state.supported_codecs)
        }

        pub(crate) fn telemetry_snapshot(&self) -> [i64; 17] {
            let mut state = self.state.lock().unwrap();
            let kbps = current_kbps(&mut state.bitrate_samples, Instant::now());
            let rtt_ms = state.rtt_ms.map(|ms| ms as i64).unwrap_or(-1);
            let path_kind = state.path_kind;
            let active_display_id = state
                .displays
                .active_display_id
                .or_else(|| state.settings.and_then(|s| s.display_id))
                .or_else(|| {
                    state
                        .displays
                        .displays
                        .iter()
                        .find(|d| d.primary)
                        .or_else(|| state.displays.displays.first())
                        .map(|d| d.id)
                })
                .unwrap_or(0) as i64;
            let display_count = state.displays.displays.len() as i64;
            let (codec_id, fps_target, res_cap, max_bitrate_id, host_display_mode, cfr_bit) =
                if let Some(settings) = state.settings {
                    (
                        settings.codec as i64,
                        settings.target_fps.as_u16() as i64,
                        res_cap_to_i64(settings.resolution_cap),
                        max_bitrate_to_i64(settings.max_bitrate),
                        host_display_mode_to_i64(settings.host_display_mode),
                        i64::from(settings.constant_fps),
                    )
                } else {
                    (0, 60, 1080, 3, 0, 0)
                };
            let encode_us = match self.encode_us.load(Ordering::Relaxed) {
                NO_ENCODE_US => -1,
                value => i64::try_from(value).unwrap_or(i64::MAX),
            };
            let (custom_max_fps, custom_max_bitrate_mbps) = match &self.prefs_store {
                Some(store) => {
                    let current = store.current();
                    (current.custom_max_fps, current.custom_max_bitrate_mbps)
                }
                None => (state.custom_max_fps, state.custom_max_bitrate_mbps),
            };
            [
                kbps,
                rtt_ms,
                path_kind,
                active_display_id,
                display_count,
                codec_id,
                fps_target,
                res_cap,
                max_bitrate_id,
                host_display_mode,
                i64::from(state.vsync),
                cfr_bit,
                encode_us,
                i64::from(state.stream_width),
                i64::from(state.stream_height),
                custom_max_fps.map(i64::from).unwrap_or(0),
                custom_max_bitrate_mbps.map(i64::from).unwrap_or(0),
            ]
        }

        pub(crate) fn mode_notice(&self) -> Option<String> {
            self.state
                .lock()
                .unwrap()
                .displays
                .mode_notice
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }

        pub(crate) fn displays_json(&self) -> String {
            let state = self.state.lock().unwrap();
            let active_id = state
                .displays
                .active_display_id
                .or_else(|| state.settings.and_then(|s| s.display_id))
                .or_else(|| {
                    state
                        .displays
                        .displays
                        .iter()
                        .find(|d| d.primary)
                        .or_else(|| state.displays.displays.first())
                        .map(|d| d.id)
                });
            let entries: Vec<serde_json::Value> = state
                .displays
                .displays
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "id": d.id,
                        "name": d.name,
                        "w": d.width,
                        "h": d.height,
                        "width": d.width,
                        "height": d.height,
                        "hz": d.refresh_hz,
                        "primary": d.primary,
                        "active": Some(d.id) == active_id,
                        "active_display_id": active_id,
                    })
                })
                .collect();
            serde_json::Value::Array(entries).to_string()
        }

        pub(crate) fn select_display(&self, display_id: i32) {
            let Ok(id) = u32::try_from(display_id) else {
                return;
            };
            {
                let mut state = self.state.lock().unwrap();
                if state.terminal.is_some() {
                    return;
                }
                let Some(mut settings) = state.settings else {
                    return;
                };
                settings.display_id = Some(id);
                state.displays.active_display_id = Some(id);
                state.settings = Some(settings);
                state.update = Some(settings);
                #[cfg(target_os = "android")]
                {
                    state.audio_toggle = None;
                }
                self.input_ready.notify_one();
            }
            self.persist_prefs(move |prefs| {
                prefs.display_id = Some(id);
            });
        }

        #[allow(clippy::too_many_arguments)]
        pub(crate) fn patch_prefs(
            &self,
            codec: i32,
            res_cap: i32,
            fps: i32,
            max_bitrate: i32,
            host_display_mode: i32,
            vsync: i32,
            cfr: i32,
        ) {
            let mut patches: Vec<ViewerPrefsPatch> = Vec::new();

            {
                let mut state = self.state.lock().unwrap();
                if state.terminal.is_some() {
                    return;
                }
                if vsync != -1 {
                    let next_vsync = vsync != 0;
                    state.vsync = next_vsync;
                    patches.push(ViewerPrefsPatch::Vsync(next_vsync));
                }
                if let Some(settings) = state.settings {
                    let (custom_max_fps, custom_max_bitrate_mbps) = match &self.prefs_store {
                        Some(store) => {
                            let current = store.current();
                            (current.custom_max_fps, current.custom_max_bitrate_mbps)
                        }
                        None => (state.custom_max_fps, state.custom_max_bitrate_mbps),
                    };
                    let mut effective = ViewerPrefs {
                        custom_max_fps,
                        custom_max_bitrate_mbps,
                        vsync: state.vsync,
                        ..ViewerPrefs::default()
                    }
                    .with_stream_settings(settings);

                    if codec != -1
                        && let Ok(wire) = u8::try_from(codec)
                        && let Some(next_codec) = Codec::from_wire(wire)
                    {
                        let allowed = state.supported_codecs.is_empty()
                            || state.supported_codecs.contains(&next_codec);
                        if allowed {
                            patches.push(ViewerPrefsPatch::Codec(next_codec));
                        }
                    }
                    if host_display_mode != -1
                        && let Some(next_mode) = host_display_mode_from_i32(host_display_mode)
                    {
                        patches.push(ViewerPrefsPatch::UnifiedResolution(next_mode));
                    }
                    if res_cap != -1
                        && let Some(next_cap) = res_cap_from_i32(res_cap)
                    {
                        patches.push(ViewerPrefsPatch::ResolutionCap(next_cap));
                    }
                    if fps != -1
                        && let Ok(fps_u16) = u16::try_from(fps)
                        && let Some(next_fps) = TargetFps::from_u16(fps_u16)
                    {
                        patches.push(ViewerPrefsPatch::TargetFps(next_fps));
                    }
                    if max_bitrate != -1
                        && let Some(next_bitrate) = max_bitrate_from_i32(max_bitrate)
                    {
                        patches.push(ViewerPrefsPatch::MaxBitrate(next_bitrate));
                    }
                    if cfr != -1 {
                        patches.push(ViewerPrefsPatch::ConstantFps(cfr != 0));
                    }

                    for &patch in &patches {
                        patch.apply(&mut effective);
                    }
                    let next_settings = StreamSettings {
                        client_monitor_size: settings.client_monitor_size,
                        ..effective.stream_settings()
                    };
                    if next_settings != settings {
                        state.settings = Some(next_settings);
                        state.update = Some(next_settings);
                        #[cfg(target_os = "android")]
                        {
                            state.audio_toggle = None;
                        }
                        self.input_ready.notify_one();
                    }
                }
            }

            if !patches.is_empty() {
                self.persist_prefs(move |prefs| {
                    for patch in patches {
                        patch.apply(prefs);
                    }
                });
            }
        }

        fn sync_custom_bounds_from_prefs(&self, latest: ViewerPrefs) {
            let latest = latest.normalized();
            let mut state = self.state.lock().unwrap();
            if state.terminal.is_some() {
                return;
            }
            state.custom_max_fps = latest.custom_max_fps;
            state.custom_max_bitrate_mbps = latest.custom_max_bitrate_mbps;
            if let Some(settings) = state.settings {
                let effective = ViewerPrefs {
                    codec: settings.codec,
                    resolution_cap: settings.resolution_cap,
                    target_fps: settings.target_fps,
                    max_bitrate: settings.max_bitrate,
                    vsync: state.vsync,
                    host_display_mode: settings.host_display_mode,
                    display_id: settings.display_id,
                    constant_fps: settings.constant_fps,
                    audio_enabled: settings.audio_enabled,
                    custom_max_fps: latest.custom_max_fps,
                    custom_max_bitrate_mbps: latest.custom_max_bitrate_mbps,
                    ..ViewerPrefs::default()
                }
                .normalized();
                // Keep active stream settings within the updated custom bounds.
                let next_settings = StreamSettings {
                    client_monitor_size: settings.client_monitor_size,
                    ..effective.stream_settings()
                };
                if next_settings != settings {
                    state.settings = Some(next_settings);
                    state.update = Some(next_settings);
                    self.input_ready.notify_one();
                }
            }
        }

        #[cfg(target_os = "android")]
        async fn watch_prefs_updates(&self) {
            let Some(store) = self.prefs_store.as_ref() else {
                pending::<()>().await;
                return;
            };
            let mut rx = store.subscribe();
            let mut seen_rev = rx.borrow().0;
            loop {
                if rx.changed().await.is_err() {
                    pending::<()>().await;
                    return;
                }
                let (rev, latest) = *rx.borrow_and_update();
                if rev == seen_rev {
                    continue;
                }
                seen_rev = rev;
                self.sync_custom_bounds_from_prefs(latest);
            }
        }

        fn poll_event(&self, dst: &mut [u8], meta: &mut [i64; 8], timeout: Duration) -> i32 {
            let state = self.state.lock().unwrap();
            let (mut state, _) = self
                .decoder_ready
                .wait_timeout_while(state, timeout, |state| {
                    state.terminal.is_none()
                        && state.mailbox.events.is_empty()
                        && state.mailbox.cursor.is_none()
                })
                .unwrap();
            if let Some(code) = state.terminal {
                // Sticky until close/eviction; a repeated poll never waits or reads another handle.
                return code;
            }
            let Some(event) = state
                .mailbox
                .cursor
                .take()
                .or_else(|| state.mailbox.events.pop_front())
            else {
                return TIMEOUT;
            };
            // The one decoder thread owns its queue order and the destination buffer.
            drop(state);
            let video_epoch = (event.code == VIDEO_FRAME).then_some(event.meta[0] as u64);
            match event.copy_to(dst, meta) {
                Ok(code) => code,
                Err(length) => {
                    let mut state = self.state.lock().unwrap();
                    if let Some(code) = state.terminal {
                        return code;
                    }
                    state.last_error = Some(format!(
                        "串流缓冲区过小：需要 {length} 字节，可用 {} 字节。",
                        dst.len()
                    ));
                    if let Some(epoch) = video_epoch
                        && epoch == state.mailbox.gop.generation()
                    {
                        state.mailbox.forget_video();
                        drop(state);
                        self.request_keyframe(epoch, KeyframeReason::DecoderError);
                    }
                    // Kotlin treats ERROR as terminal. Keep this session alive for recovery.
                    TIMEOUT
                }
            }
        }

        fn finish(&self, error: Option<String>) {
            if let Some(manager) = self.manager.upgrade() {
                manager.terminate(self.handle, error);
            }
        }

        fn mark_finished(&self, error: Option<String>) {
            {
                let mut state = self.state.lock().unwrap();
                if state.terminal.is_none() {
                    state.terminal = Some(if error.is_some() { ERROR } else { CLOSED });
                    if let Some(error) = error {
                        state.last_error = Some(error);
                    }
                    state.mailbox.events.clear();
                    state.mailbox.cursor = None;
                    state.audio.events.clear();
                    state.inputs.clear();
                    state.motion = None;
                    state.grant = None;
                    state.retry.release();
                    state.presented = None;
                    state.keyframe = None;
                }
            }
            self.encode_us.store(NO_ENCODE_US, Ordering::Relaxed);
            self.decoder_ready.notify_all();
            self.audio_ready.notify_all();
            #[cfg(target_os = "android")]
            self.cursor_ready.notify_all();
            self.stopping.notify_one();
            self.input_ready.notify_one();
        }

        pub(crate) fn report_presented(&self, epoch: u64, sequence: u64) {
            let mut state = self.state.lock().unwrap();
            if state.terminal.is_none()
                && epoch == state.mailbox.gop.generation()
                && state.highest_presented.is_none_or(|old| sequence > old)
            {
                let first = state.highest_presented.replace(sequence).is_none();
                if first && (!self.interactive() || (!state.suspended && state.grant.is_none())) {
                    state.presented.get_or_insert((epoch, sequence));
                    self.input_ready.notify_one();
                }
            }
        }

        pub(crate) fn request_keyframe(&self, epoch: u64, reason: KeyframeReason) {
            let mut state = self.state.lock().unwrap();
            if state.terminal.is_some()
                || epoch == 0
                || state.mailbox.gop.generation() != epoch
                || (!state.mailbox.bootstrap_received && matches!(reason, KeyframeReason::Explicit))
                || state.keyframe.is_some()
                || state.last_keyframe == Some(epoch)
            {
                return;
            }
            state.keyframe = Some((epoch, reason));
            self.input_ready.notify_one();
        }

        fn send_reliable(&self, input: Input) {
            if !self.interactive() {
                return;
            }
            let mut state = self.state.lock().unwrap();
            if state.terminal.is_some() || state.grant.is_none() {
                return;
            }
            #[cfg(target_os = "android")]
            if matches!(input, Input::Event(ViewerEvent::TouchFrame(_))) {
                state.touch = None;
            }
            if let Input::Event(event) = &input {
                if let Some(ViewerEvent::Pointer { x, y }) =
                    event.reliable_pointer_before(state.motion)
                {
                    state.motion = None;
                    state.inputs.push_back(Input::ReliablePointer(x, y));
                } else if matches!(event, ViewerEvent::RelativePointer { .. }) {
                    state.motion = None;
                } else if matches!(event, ViewerEvent::Key { .. })
                    && let Some((x, y)) = state.motion.take()
                {
                    state.inputs.push_back(Input::ReliablePointer(x, y));
                }
            }
            // Coalesce only adjacent, same-direction deltas; preserve reversals and edges.
            if let (Some(Input::Event(last)), Input::Event(next)) =
                (state.inputs.back_mut(), &input)
                && merge_delta(last, next)
            {
                return;
            }
            if state.inputs.len() >= INPUT_LIMIT {
                drop(state);
                // Never silently drop a key/button up event and strand pressed input.
                self.finish(Some("远程桌面输入积压，已释放控制。".into()));
                return;
            }
            if matches!(input, Input::ReliablePointer(..) | Input::Click { .. }) {
                state.motion = None;
            }
            state.inputs.push_back(input);
            self.input_ready.notify_one();
        }

        fn submit_edit(&self, chunks: Vec<String>, taps: &[i32]) -> bool {
            if !self.interactive() {
                return false;
            }
            let count = chunks.len() + 2 * taps.len();
            if count == 0
                || count > INPUT_LIMIT
                || chunks
                    .iter()
                    .any(|text| !(1..=1024).contains(&text.len()) || text.contains('\0'))
                || taps.iter().any(|usage| !(1..=255).contains(usage))
            {
                return false;
            }
            let mut state = self.state.lock().unwrap();
            if state.grant.is_none()
                || state.suspended
                || state.terminal.is_some()
                || state.inputs.len() + count > INPUT_LIMIT
            {
                return false;
            }
            if !state.surfaced
                || (!chunks.is_empty() && state.capabilities & 8 == 0)
                || (!taps.is_empty() && state.capabilities & 4 == 0)
            {
                return false;
            }
            for &usage in taps {
                for down in [true, false] {
                    state.inputs.push_back(Input::Event(ViewerEvent::Key {
                        usage: usage as u16,
                        down,
                    }));
                }
            }
            for text in chunks {
                state
                    .inputs
                    .push_back(Input::Event(ViewerEvent::TextCommit(TextCommit {
                        geometry_generation: 0,
                        tx: 0,
                        text,
                    })));
            }
            self.input_ready.notify_one();
            true
        }

        pub(crate) fn send_pointer(&self, x: u16, y: u16, reliable: bool) {
            if !self.interactive() {
                return;
            }
            if reliable {
                self.send_reliable(Input::ReliablePointer(x, y));
            } else {
                let mut state = self.state.lock().unwrap();
                if state.terminal.is_none() && state.grant.is_some() {
                    state.motion = Some((x, y));
                    self.input_ready.notify_one();
                }
            }
        }

        pub(crate) fn send_mouse_button(&self, button: MouseButton, down: bool, x: u16, y: u16) {
            self.send_reliable(Input::Click { x, y, button, down });
        }

        pub(crate) fn send_wheel(&self, delta_x: i32, delta_y: i16) {
            if delta_x != 0 || delta_y != 0 {
                self.send_reliable(Input::Event(ViewerEvent::wheel_units(
                    delta_x.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
                    delta_y,
                )));
            }
        }

        pub(crate) fn send_key(&self, usage: u16, down: bool) {
            self.send_reliable(Input::Event(ViewerEvent::Key { usage, down }));
        }

        pub(crate) fn release_input(&self) {
            if !self.interactive() {
                return;
            }
            let mut state = self.state.lock().unwrap();
            if state.terminal.is_some() || state.suspended {
                return;
            }
            state.suspended = true;
            state.retry.release();
            state.presented = None;
            state.grant = None;
            state.motion = None;
            #[cfg(target_os = "android")]
            {
                state.touch = None;
            }
            // Release even a Submitted presentation. A grant can arrive while
            // the writer is awaiting its 400 ms transport acknowledgement.
            if !state
                .inputs
                .iter()
                .any(|cmd| matches!(cmd, Input::Event(ViewerEvent::ReleaseInput)))
            {
                state
                    .inputs
                    .push_back(Input::Event(ViewerEvent::ReleaseInput));
            }
            self.input_ready.notify_one();
        }

        #[cfg(target_os = "android")]
        async fn run(self: Arc<Self>, viewer: Viewer, client: Arc<NativeClient>, peer: EndpointId) {
            let ready = viewer.ready();
            let initial_displays = viewer.displays().clone();
            let initial_route = viewer.route();
            {
                let mut state = self.state.lock().unwrap();
                if state.terminal.is_some() {
                    return;
                }
                let caps = self.intent.offered(ready.inputs);
                state.supported_codecs = ready.supported_codecs.clone();
                state.displays = initial_displays;
                if let Some((kind, rtt_ms)) = initial_route {
                    state.path_kind = match kind {
                        MemberPathKind::Direct => 1,
                        MemberPathKind::Relay => 2,
                    };
                    state.rtt_ms = rtt_ms;
                }
                let active_display_id = state.displays.active_display_id;
                let settings = state.settings.as_mut().unwrap();
                settings.codec = ready.codec;
                settings.resolution_cap = ready.resolution_cap;
                settings.target_fps = ready.target_fps;
                if active_display_id.is_some() {
                    settings.display_id = active_display_id;
                }
                let audio = settings.audio_enabled;
                state.capabilities = input_bits(caps)
                    | (i32::from(ready.resolution_cap == EncodeResolutionCap::P720) << 16)
                    | (i32::from(ready.target_fps == TargetFps::Fps30) << 17)
                    | ((ready.video_capture == VideoCaptureKind::Dxgi) as i32) << 7
                    | (audio as i32) << 12
                    | (matches!(
                        ready.video_capture,
                        VideoCaptureKind::MediaProjection | VideoCaptureKind::ShizukuMirror
                    ) as i32)
                        << 13;
                state.audio_active = ready.audio_state.active();
                self.reset_media(
                    &mut state,
                    VideoFormat {
                        epoch: ready.media_epoch,
                        codec: ready.codec,
                        width: ready.width,
                        height: ready.height,
                        rotation: degrees(ready.rotation),
                    },
                );
            }
            let (mut video, mut input, mut audio) = viewer.into_parts_with_audio();
            let mut held = Held::default();
            enum End {
                Control(io::Result<()>),
                Media(io::Result<()>),
            }
            let can_release = {
                let mut control = std::pin::pin!(self.drive_input(&mut input, &mut held));
                let end = tokio::select! {
                    biased;
                    _ = self.stopping.notified() => End::Media(Ok(())),
                    result = control.as_mut() => End::Control(result),
                    result = self.read_video(&mut video) => End::Media(result),
                    _ = self.read_audio(&mut audio) => unreachable!(),
                    _ = self.poll_route(client, peer) => unreachable!(),
                    _ = self.watch_prefs_updates() => unreachable!(),
                };
                match end {
                    End::Control(result) => {
                        let can_release = result.is_ok();
                        self.finish(stream_error(result));
                        can_release
                    }
                    End::Media(result) => {
                        self.finish(stream_error(result));
                        // Let a reliable message already being written complete before
                        // sending ReleaseInput on the same framed control stream.
                        control.await.is_ok()
                    }
                }
            };
            // Keep the receiver's transport guard alive through the release. A
            // failed control write instead closes the stream, releasing on the host.
            if can_release && self.interactive() {
                let _ = tokio::time::timeout(CONTROL_TIMEOUT, held.release(&mut input)).await;
            }
        }

        #[cfg(target_os = "android")]
        async fn read_video(&self, video: &mut ViewerVideo) -> io::Result<()> {
            loop {
                match video.next_event().await? {
                    ViewerMediaEvent::Frame { media_epoch, frame } => {
                        let (width, height) = video.frame_size();
                        let format = VideoFormat {
                            epoch: media_epoch,
                            codec: video.codec(),
                            width,
                            height,
                            rotation: degrees(video.rotation()),
                        };
                        let recover = {
                            let mut state = self.state.lock().unwrap();
                            if state.terminal.is_some() {
                                return Ok(());
                            }
                            record_video_bytes(
                                &mut state.bitrate_samples,
                                Instant::now(),
                                frame.data.len(),
                            );
                            if !state.surfaced {
                                if media_epoch == state.mailbox.gop.generation()
                                    && frame.random_access
                                {
                                    state.mailbox.bootstrap_received = true;
                                }
                                continue;
                            }
                            state.mailbox.push_video(format, frame)
                        };
                        if recover {
                            self.request_keyframe(media_epoch, KeyframeReason::SequenceGap);
                        } else {
                            self.decoder_ready.notify_one();
                        }
                    }
                    ViewerMediaEvent::EpochReset {
                        media_epoch,
                        codec,
                        width,
                        height,
                        rotation,
                        ..
                    } => {
                        let mut state = self.state.lock().unwrap();
                        if state.terminal.is_some() {
                            return Ok(());
                        }
                        if media_epoch < state.mailbox.gop.generation() {
                            continue;
                        }
                        self.reset_media(
                            &mut state,
                            VideoFormat {
                                epoch: media_epoch,
                                codec,
                                width,
                                height,
                                rotation: degrees(rotation),
                            },
                        );
                    }
                    ViewerMediaEvent::Cursor(update) => {
                        use miocube_native::desktop_stream::cursor_sync::CursorShapeKind;

                        let mut state = self.state.lock().unwrap();
                        let cursor = state
                            .mailbox
                            .cursor
                            .get_or_insert_with(|| Event::reset(CURSOR, [0; 8]));
                        cursor.meta[0] = update.visible as i64;
                        if update.clear_shape {
                            cursor.meta[1] = -1;
                            cursor.data.clear();
                        } else if let Some(shape) = update.shape {
                            if shape.validate().is_err() {
                                cursor.meta[1] = -1;
                                cursor.data.clear();
                            } else {
                                cursor.meta[1] = match shape.kind {
                                    CursorShapeKind::Color => 1,
                                    CursorShapeKind::MaskedColor => 2,
                                    CursorShapeKind::Monochrome => 3,
                                };
                                cursor.meta[2] = shape.width.into();
                                cursor.meta[3] = shape.logical_height().into();
                                cursor.meta[4] = shape.pitch.into();
                                cursor.meta[5] = shape.hotspot_x.into();
                                cursor.meta[6] = shape.hotspot_y.into();
                                cursor.data = shape.data;
                            }
                        }
                        self.cursor_ready.notify_one();
                    }
                    ViewerMediaEvent::SequenceGap { media_epoch, .. } => {
                        {
                            let mut state = self.state.lock().unwrap();
                            if state.mailbox.gop.generation() != media_epoch {
                                continue;
                            }
                            state.mailbox.forget_video();
                        }
                        self.request_keyframe(media_epoch, KeyframeReason::SequenceGap);
                    }
                    ViewerMediaEvent::DisplaysUpdated {
                        displays,
                        active_display_id,
                        mode_notice,
                    } => {
                        let mut state = self.state.lock().unwrap();
                        state.displays = DisplayTopology {
                            displays,
                            active_display_id,
                            mode_notice,
                        };
                        if let (Some(settings), Some(id)) = (&mut state.settings, active_display_id)
                        {
                            settings.display_id = Some(id);
                        }
                    }
                    ViewerMediaEvent::HostTelemetry { encode_us } => {
                        self.record_host_telemetry(encode_us);
                    }
                    _ => {}
                }
                tokio::task::yield_now().await;
            }
        }

        #[cfg(target_os = "android")]
        async fn poll_route(&self, client: Arc<NativeClient>, peer: EndpointId) {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let links = client.member_links().await;
                if let Some(link) = links.peers.iter().find(|p| p.peer == peer)
                    && let Some(sess) = &link.session
                    && let Some(path) = sess
                        .paths
                        .iter()
                        .find(|p| p.selected)
                        .or_else(|| sess.paths.first())
                {
                    let kind = match path.kind {
                        MemberPathKind::Direct => 1,
                        MemberPathKind::Relay => 2,
                    };
                    let rtt_ms = path.quality.rtt_us.map(|us| (us + 500) / 1000);
                    let mut state = self.state.lock().unwrap();
                    state.path_kind = kind;
                    state.rtt_ms = rtt_ms;
                }
            }
        }

        #[cfg(target_os = "android")]
        async fn read_audio(&self, audio: &mut AudioStreamReceiver) {
            while let Ok(event) = audio.next_event().await {
                let event = match event {
                    ViewerAudioEvent::Frame { audio_epoch, frame } => Event {
                        code: AUDIO_FRAME,
                        meta: [
                            audio_epoch as i64,
                            frame.seq.into(),
                            frame.timestamp_us as i64,
                            frame.flags.into(),
                            0,
                            0,
                            0,
                            0,
                        ],
                        data: frame.payload,
                    },
                    ViewerAudioEvent::EpochReset { audio_epoch, .. } => {
                        Event::reset(AUDIO_RESET, [audio_epoch as i64, 0, 0, 0, 0, 0, 0, 0])
                    }
                    ViewerAudioEvent::StateChanged { state: host, .. } => {
                        let mut state = self.state.lock().unwrap();
                        state.audio_active = host.active();
                        if !state.audio_active {
                            state.audio.push_audio(Event::reset(AUDIO_RESET, [0; 8]));
                            self.audio_ready.notify_one();
                        }
                        continue;
                    }
                };
                {
                    let mut state = self.state.lock().unwrap();
                    if state.terminal.is_none()
                        && (event.code == AUDIO_RESET
                            || state
                                .settings
                                .is_some_and(|settings| settings.audio_enabled))
                    {
                        state.audio.push_audio(event);
                    }
                }
                self.audio_ready.notify_one();
                tokio::task::yield_now().await;
            }
            self.state.lock().unwrap().audio_active = false;
            // Video/control own the session terminal state; audio can end independently.
            pending::<()>().await;
        }

        #[cfg(target_os = "android")]
        async fn drive_input(&self, input: &mut ViewerInput, held: &mut Held) -> io::Result<()> {
            let mut pulse_due = tokio::time::Instant::now() + KEEPALIVE_INTERVAL;
            loop {
                let next = {
                    let mut state = self.state.lock().unwrap();
                    if state.terminal.is_some() {
                        return Ok(());
                    }
                    let epoch = state.mailbox.gop.generation();
                    let readiness = if self.interactive() {
                        input.readiness()
                    } else {
                        InputReadiness::Released
                    };
                    let caps = self.intent.offered(input.capabilities());
                    state.capabilities = (state.capabilities & !0xf7f) | input_bits(caps);
                    let releasing = state
                        .inputs
                        .iter()
                        .any(|cmd| matches!(cmd, Input::Event(ViewerEvent::ReleaseInput)));
                    let grant = match readiness {
                        InputReadiness::Granted(stamp)
                            if stamp.media_epoch == epoch
                                && state.surfaced
                                && !state.suspended
                                && !releasing =>
                        {
                            Some(stamp)
                        }
                        _ => None,
                    };
                    if state.grant.is_some() && state.grant != grant {
                        state.touch = None;
                        state.motion = None;
                        state.inputs.clear();
                        if grant.is_none()
                            && !state.suspended
                            && caps != InputCapabilities::default()
                        {
                            state.presented = state.highest_presented.map(|s| (epoch, s));
                        }
                    }
                    state.grant = grant;
                    if tokio::time::Instant::now() >= pulse_due {
                        Some(Input::Event(ViewerEvent::KeepAlive))
                    } else if let Some(settings) = state.update.take() {
                        Some(Input::Settings(settings))
                    } else if let Some(enabled) = state.audio_toggle.take() {
                        Some(Input::Audio(enabled))
                    } else if releasing {
                        state.inputs.pop_front()
                    } else if let Some((media_epoch, sequence)) = state.presented.take() {
                        Some(Input::Event(state.retry.presented(
                            media_epoch,
                            sequence,
                            Instant::now(),
                        )))
                    } else if let Some(event) = state.retry.retry(epoch, readiness, Instant::now())
                    {
                        Some(Input::Event(event))
                    } else if let Some((media_epoch, reason)) = state.keyframe.take() {
                        state.last_keyframe = Some(media_epoch);
                        Some(Input::Event(ViewerEvent::RequestKeyframe {
                            media_epoch,
                            reason,
                        }))
                    } else if let Some(cmd) = state.inputs.pop_front() {
                        Some(cmd)
                    } else if let Some(frame) = state.touch.take() {
                        Some(Input::Event(ViewerEvent::TouchFrame(frame)))
                    } else {
                        state
                            .motion
                            .take()
                            .map(|(x, y)| Input::Event(ViewerEvent::Pointer { x, y }))
                    }
                };
                let cmd = if let Some(cmd) = next {
                    cmd
                } else {
                    tokio::select! {
                        _ = self.input_ready.notified() => continue,
                        _ = tokio::time::sleep_until(pulse_due) => continue,
                    }
                };
                if matches!(cmd, Input::Event(ViewerEvent::KeepAlive)) {
                    pulse_due = tokio::time::Instant::now() + KEEPALIVE_INTERVAL;
                }
                tokio::time::timeout(CONTROL_TIMEOUT, async {
                    match cmd {
                        Input::Settings(settings) => input.update_settings(settings).await,
                        Input::Audio(enabled) => input.set_audio_enabled(enabled).await,
                        Input::Event(ViewerEvent::ReleaseInput) => held.release(input).await,
                        Input::Event(event) => held.send(input, event).await,
                        Input::ReliablePointer(x, y) => input.send_pointer_fallback(x, y).await,
                        Input::Click { x, y, button, down } => {
                            input.send_pointer_fallback(x, y).await?;
                            held.send(input, ViewerEvent::Button { button, down }).await
                        }
                    }
                })
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "desktop input timed out")
                })??;
                tokio::task::yield_now().await;
            }
        }
    }

    #[cfg(target_os = "android")]
    fn input_bits(caps: InputCapabilities) -> i32 {
        caps.absolute_pointer as i32
            | (caps.relative_pointer as i32) << 1
            | (caps.keyboard as i32) << 2
            | (caps.text_commit as i32) << 3
            | (caps.extended_mouse_buttons as i32) << 4
            | (caps.horizontal_scroll as i32) << 5
            | (caps.sas as i32) << 6
            | i32::from(caps.max_contacts) << 8
    }

    #[cfg(target_os = "android")]
    fn stream_error(result: io::Result<()>) -> Option<String> {
        result.err().and_then(|error| match error.kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof => None,
            _ => Some(error.to_string()),
        })
    }

    #[cfg(target_os = "android")]
    fn degrees(rotation: Rotation) -> i64 {
        match rotation {
            Rotation::R0 => 0,
            Rotation::R90 => 90,
            Rotation::R180 => 180,
            Rotation::R270 => 270,
        }
    }

    // Only the writer knows which edges actually crossed the queue before close.
    #[cfg(target_os = "android")]
    #[derive(Default)]
    struct Held {
        stamp: Option<InputStamp>,
        keys: std::collections::BTreeSet<u16>,
        buttons: std::collections::BTreeSet<MouseButton>,
        touch: Option<TouchFrame>,
    }

    #[cfg(target_os = "android")]
    impl Held {
        async fn send(
            &mut self,
            input: &mut ViewerInput,
            mut event: ViewerEvent,
        ) -> io::Result<()> {
            let Some(stamp) = input.input_stamp() else {
                return input.send(event).await;
            };
            if self.stamp != Some(stamp) {
                *self = Self {
                    stamp: Some(stamp),
                    ..Default::default()
                };
            }
            match &mut event {
                ViewerEvent::Key { usage, down } => {
                    if *down {
                        self.keys.insert(*usage);
                    } else {
                        self.keys.remove(usage);
                    }
                }
                ViewerEvent::Button { button, down } => {
                    if *down {
                        self.buttons.insert(*button);
                    } else {
                        self.buttons.remove(button);
                    }
                }
                ViewerEvent::TouchFrame(frame) => {
                    let Some(seq) = input.next_input_seq() else {
                        return Ok(());
                    };
                    frame.geometry_generation = stamp.geometry_generation;
                    frame.seq = seq;
                    let mut live = frame.clone();
                    live.contacts
                        .retain(|c| matches!(c.phase, TouchPhase::Down | TouchPhase::Move));
                    self.touch = (!live.contacts.is_empty()).then_some(live);
                }
                ViewerEvent::TextCommit(text) => {
                    text.geometry_generation = stamp.geometry_generation;
                    text.tx = input.next_input_seq().unwrap_or_default();
                }
                _ => {}
            }
            input.send(event).await
        }

        async fn release(&mut self, input: &mut ViewerInput) -> io::Result<()> {
            if self.stamp == input.input_stamp() {
                if let Some(mut frame) = self.touch.take() {
                    for contact in &mut frame.contacts {
                        contact.phase = TouchPhase::Cancel;
                    }
                    self.send(input, ViewerEvent::TouchFrame(frame)).await?;
                }
                for usage in std::mem::take(&mut self.keys) {
                    input.send(ViewerEvent::Key { usage, down: false }).await?;
                }
                for button in std::mem::take(&mut self.buttons) {
                    input
                        .send(ViewerEvent::Button {
                            button,
                            down: false,
                        })
                        .await?;
                }
            }
            input.send(ViewerEvent::ReleaseInput).await
        }
    }

    // Four groups of three codec bits, in descending viewer preference.
    fn offered_profiles(mask: i32) -> Vec<VideoProfile> {
        let mut profiles = Vec::new();
        for (index, (resolution_cap, target_fps)) in [
            (EncodeResolutionCap::P1080, TargetFps::Fps60),
            (EncodeResolutionCap::P1080, TargetFps::Fps30),
            (EncodeResolutionCap::P720, TargetFps::Fps60),
            (EncodeResolutionCap::P720, TargetFps::Fps30),
        ]
        .into_iter()
        .enumerate()
        {
            for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
                if mask & (1 << (index * 3 + codec as usize - 1)) != 0 {
                    profiles.push(VideoProfile {
                        codec,
                        resolution_cap,
                        target_fps,
                    });
                }
            }
        }
        profiles
    }

    fn build_initial_offer(
        mask: i32,
        prefs: ViewerPrefs,
        has_persisted_prefs: bool,
    ) -> Option<(StreamSettings, Vec<Codec>, Vec<VideoProfile>)> {
        let prefs = prefs.normalized();
        let base_profiles = offered_profiles(mask);
        let first = *base_profiles.first()?;
        let mut codecs = Vec::new();
        for profile in &base_profiles {
            if !codecs.contains(&profile.codec) {
                codecs.push(profile.codec);
            }
        }
        let promote_codec = has_persisted_prefs
            || base_profiles.contains(&VideoProfile {
                codec: prefs.codec,
                ..first
            });
        if promote_codec && let Some(pos) = codecs.iter().position(|&c| c == prefs.codec) {
            let chosen = codecs.remove(pos);
            codecs.insert(0, chosen);
        }
        let preferred_codec = codecs[0];

        let mut profiles = Vec::with_capacity(base_profiles.len() + 1);
        if has_persisted_prefs {
            let desired = VideoProfile {
                codec: preferred_codec,
                resolution_cap: prefs.resolution_cap,
                target_fps: prefs.target_fps,
            };
            let device_supports_top_startup = base_profiles.contains(&VideoProfile {
                codec: preferred_codec,
                resolution_cap: EncodeResolutionCap::P1080,
                target_fps: TargetFps::Fps60,
            });
            let is_high_tier = matches!(
                prefs.resolution_cap,
                EncodeResolutionCap::Original | EncodeResolutionCap::P1440
            ) || matches!(prefs.target_fps, TargetFps::Fps120 | TargetFps::Custom(_));
            if base_profiles.contains(&desired) || (is_high_tier && device_supports_top_startup) {
                profiles.push(desired);
            }
        }
        for profile in base_profiles
            .iter()
            .copied()
            .filter(|p| p.codec == preferred_codec)
        {
            if !profiles.contains(&profile) {
                profiles.push(profile);
            }
        }
        for profile in base_profiles {
            if !profiles.contains(&profile) {
                profiles.push(profile);
            }
        }
        let chosen = *profiles.first()?;
        let opus_supported = mask & 4096 != 0;
        let mut settings = StreamSettings::with_codec(chosen.codec);
        settings.resolution_cap = chosen.resolution_cap;
        settings.target_fps = chosen.target_fps;
        settings.max_bitrate = prefs.max_bitrate;
        settings.host_display_mode = prefs.host_display_mode;
        settings.display_id = prefs.display_id;
        settings.constant_fps = prefs.constant_fps;
        settings.audio_enabled = prefs.audio_enabled && opus_supported;
        Some((settings, codecs, profiles))
    }

    #[cfg(target_os = "android")]
    async fn connect(
        client: &NativeClient,
        peer: EndpointId,
        session: &AndroidStreamSession,
        offer: tokio::sync::oneshot::Receiver<i32>,
    ) -> Result<Viewer, String> {
        let offer = async move {
            let mask = tokio::time::timeout(Duration::from_secs(10), offer)
                .await
                .map_err(|_| "等待 Android 解码器超时。")?
                .map_err(|_| "远程桌面窗口已关闭。")?;
            let (prefs, has_persisted_prefs) = session.initial_prefs();
            let (settings, codecs, profiles) =
                build_initial_offer(mask, prefs, has_persisted_prefs)
                    .ok_or("此设备没有可用的视频硬解码器。")?;
            {
                let mut state = session.state.lock().unwrap();
                state.settings = Some(settings);
                state.vsync = prefs.vsync;
                state.custom_max_fps = prefs.custom_max_fps;
                state.custom_max_bitrate_mbps = prefs.custom_max_bitrate_mbps;
            }
            let caps = ViewerCapabilities {
                codecs,
                profiles,
                strict_codec: false,
                opus_48k_stereo: mask & 4096 != 0,
                datagrams: true,
                inputs: session.offered_inputs(),
            };
            Ok((settings, caps))
        };
        client
            .open_desktop_stream_with_offer_at(peer.into(), offer)
            .await
            .map_err(|error| error.to_string())
    }

    #[cfg(target_os = "android")]
    pub(crate) async fn open_remote_desktop_stream(
        peer: EndpointId,
        label: String,
    ) -> Result<(), String> {
        open_remote_desktop_stream_with_intent(peer, label, ViewerInputIntent::Interactive).await
    }

    /// The Activity receives the same full peer ID for both intents. Its handle
    /// identifies the immutable Rust session, including through media resets.
    #[cfg(target_os = "android")]
    pub(crate) async fn open_remote_desktop_stream_with_intent(
        peer: EndpointId,
        label: String,
        intent: ViewerInputIntent,
    ) -> Result<(), String> {
        let client = android_bridge::running_client().ok_or("MioCube 节点未运行。")?;
        let peer_id = peer.to_string();
        let (prefs_store, has_persisted_prefs) = open_android_prefs_store();
        let prefs_store = prefs_store.map(|store| store.for_peer(&peer_id));
        let (offer_tx, offer_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = android_bridge::with_running_client(&client, || {
            let client = client.clone();
            SESSIONS.start_session(None, intent, prefs_store, has_persisted_prefs, |session| {
                session.state.lock().unwrap().offer = Some(offer_tx);
                tokio::spawn(async move {
                    let result = tokio::select! {
                        _ = session.stopping.notified() => return,
                        result = connect(&client, peer, &session, offer_rx) => result,
                    };
                    match result {
                        Ok(viewer) => {
                            let _ = ready_tx.send(Ok(()));
                            session.run(viewer, client, peer).await;
                        }
                        Err(error) => {
                            session.finish(Some(error.clone()));
                            let _ = ready_tx.send(Err(error));
                        }
                    }
                })
            })
        })?;
        let opened = tokio::task::spawn_blocking(move || {
            // Legacy launch hints describe the preferred request, never the selected codec.
            android_bridge::open_stream_viewer(
                handle,
                &peer_id,
                &label,
                Codec::H264 as i32,
                1920,
                1080,
            )
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        if opened.is_err() {
            SESSIONS.close(handle);
            return opened;
        }
        ready_rx.await.map_err(|_| "远程桌面窗口已关闭。")?
    }

    #[cfg(target_os = "android")]
    mod jni {
        use super::*;
        use android_bridge::{jni_boundary, jni_string};
        use nsh::jni::{
            JNIEnv,
            objects::{JByteBuffer, JIntArray, JLongArray, JObject, JObjectArray, JString},
        };

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeOffer(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            mask: i32,
        ) {
            jni_boundary(&mut env, (), |_| {
                if let Some(session) = SESSIONS.get(handle)
                    && let Some(tx) = session.state.lock().unwrap().offer.take()
                {
                    let _ = tx.send(mask);
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeViewOnly(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> u8 {
            jni_boundary(&mut env, 1, |_| {
                Ok(SESSIONS
                    .get(handle)
                    .is_none_or(|session| !session.interactive()) as u8)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeCaps(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> i32 {
            jni_boundary(&mut env, 0, |_| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(0);
                };
                let state = session.state.lock().unwrap();
                Ok(state.capabilities
                    | (state.audio_active as i32) << 14
                    | (state.grant.is_some() as i32) << 15)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativePresented(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            epoch: i64,
            sequence: i64,
        ) {
            jni_boundary(&mut env, (), |_| {
                if let Some(session) = SESSIONS.get(handle) {
                    session.report_presented(epoch as u64, sequence as u64);
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeKeyframe(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            epoch: i64,
            reason: i32,
        ) {
            jni_boundary(&mut env, (), |_| {
                if let Some(session) = SESSIONS.get(handle) {
                    let reason = match reason {
                        1 => KeyframeReason::DecoderError,
                        3 => KeyframeReason::Explicit,
                        _ => return Ok(()),
                    };
                    if matches!(reason, KeyframeReason::DecoderError) {
                        let mut state = session.state.lock().unwrap();
                        if state.mailbox.gop.generation() == epoch as u64 {
                            state.mailbox.forget_video();
                        }
                    }
                    session.request_keyframe(epoch as u64, reason);
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeClose(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) {
            jni_boundary(&mut env, (), |_| {
                SESSIONS.close(handle);
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeError(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> nsh::jni::sys::jstring {
            jni_boundary(&mut env, std::ptr::null_mut(), |env| {
                if let Some(error) = SESSIONS.last_error(handle) {
                    return jni_string(env, error);
                }
                Ok(std::ptr::null_mut())
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeVideo(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            buffer: JByteBuffer,
            meta: JLongArray,
            timeout_ms: i64,
        ) -> i32 {
            jni_boundary(&mut env, ERROR, |env| {
                let Some(session) = SESSIONS.get_for_poll(handle) else {
                    return Ok(CLOSED);
                };
                if env.get_array_length(&meta)? != 8 {
                    return Ok(ERROR);
                }
                // Peek before leasing an input buffer. A concurrent reset or replacement
                // invalidates the peek; never copy the replacement into an old lease.
                if buffer.is_null() {
                    if timeout_ms < 0 {
                        let mut expected = [0; 8];
                        env.get_long_array_region(&meta, 0, &mut expected)?;
                        let mut state = session.state.lock().unwrap();
                        if state
                            .mailbox
                            .events
                            .front()
                            .is_some_and(|e| e.code == VIDEO_FRAME && e.meta[..7] == expected[..7])
                        {
                            state.mailbox.forget_video();
                        }
                        return Ok(TIMEOUT);
                    }
                    let state = session.state.lock().unwrap();
                    let (mut state, _) = session
                        .decoder_ready
                        .wait_timeout_while(
                            state,
                            Duration::from_millis(timeout_ms.clamp(0, 86_400_000) as u64),
                            |s| {
                                s.terminal.is_none()
                                    && !s.decoder_interrupt
                                    && s.mailbox.events.is_empty()
                            },
                        )
                        .unwrap();
                    if let Some(code) = state.terminal {
                        return Ok(code);
                    }
                    if std::mem::take(&mut state.decoder_interrupt) {
                        return Ok(TIMEOUT);
                    }
                    let Some(front) = state.mailbox.events.front() else {
                        return Ok(TIMEOUT);
                    };
                    let mut values = front.meta;
                    values[7] = front.data.len() as i64;
                    let code = front.code;
                    if code != VIDEO_FRAME {
                        state.mailbox.events.pop_front();
                    }
                    drop(state);
                    env.set_long_array_region(&meta, 0, &values)?;
                    return Ok(code);
                }
                let mut expected = [0; 8];
                env.get_long_array_region(&meta, 0, &mut expected)?;
                let size = env.get_direct_buffer_capacity(&buffer)?;
                let ptr = env.get_direct_buffer_address(&buffer)?;
                let mut state = session.state.lock().unwrap();
                if !state.surfaced
                    || !state.mailbox.events.front().is_some_and(|e| {
                        e.code == VIDEO_FRAME
                            && e.meta[..7] == expected[..7]
                            && e.data.len() == expected[7] as usize
                            && e.data.len() <= size
                    })
                {
                    return Ok(TIMEOUT);
                }
                let event = state.mailbox.events.pop_front().unwrap();
                drop(state);
                // SAFETY: the decode owner lends a writable direct buffer until return.
                unsafe {
                    std::ptr::copy_nonoverlapping(event.data.as_ptr(), ptr, event.data.len())
                };
                Ok(VIDEO_FRAME)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeCursor(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            buffer: JByteBuffer,
            meta: JLongArray,
        ) -> i32 {
            jni_boundary(&mut env, ERROR, |env| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(CLOSED);
                };
                let mut state = session
                    .cursor_ready
                    .wait_while(session.state.lock().unwrap(), |s| {
                        s.terminal.is_none() && s.mailbox.cursor.is_none()
                    })
                    .unwrap();
                let Some(event) = state.mailbox.cursor.take() else {
                    return Ok(CLOSED);
                };
                drop(state);
                let size = env.get_direct_buffer_capacity(&buffer)?;
                if size != 262_144 || env.get_array_length(&meta)? != 8 {
                    return Ok(ERROR);
                }
                let ptr = env.get_direct_buffer_address(&buffer)?;
                // SAFETY: this buffer belongs exclusively to the cursor worker.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
                let mut values = [0; 8];
                let code = event.copy_to(dst, &mut values).unwrap_or(ERROR);
                env.set_long_array_region(&meta, 0, &values)?;
                Ok(code)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeAudio(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            buffer: JByteBuffer,
            meta: JLongArray,
        ) -> i32 {
            jni_boundary(&mut env, CLOSED, |env| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(CLOSED);
                };
                let event = {
                    let state = session.state.lock().unwrap();
                    let mut state = session
                        .audio_ready
                        .wait_while(state, |state| {
                            state.terminal.is_none() && state.audio.events.is_empty()
                        })
                        .unwrap();
                    if state.terminal.is_some() {
                        return Ok(CLOSED);
                    }
                    state.audio.events.pop_front()
                };
                let Some(event) = event else {
                    return Ok(TIMEOUT);
                };
                let size = env.get_direct_buffer_capacity(&buffer)?;
                if size != 4096 || env.get_array_length(&meta)? != 8 {
                    return Ok(ERROR);
                }
                let ptr = env.get_direct_buffer_address(&buffer)?;
                // SAFETY: the audio worker exclusively owns this writable direct buffer.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
                let mut values = [0; 8];
                let code = event.copy_to(dst, &mut values).unwrap_or(ERROR);
                env.set_long_array_region(&meta, 0, &values)?;
                Ok(code)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeControl(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            kind: i32,
            a: i32,
            b: i32,
        ) {
            jni_boundary(&mut env, (), |_| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(());
                };
                // Quality, audio and surface lifecycle are media controls, not remote input.
                if !session.interactive() && !matches!(kind, 5 | 6 | 12 | 13 | 14) {
                    return Ok(());
                }
                match kind {
                    1 if a != 0 || b != 0 => {
                        session.send_reliable(Input::Event(ViewerEvent::RelativePointer {
                            dx: a,
                            dy: b,
                        }));
                    }
                    2 if a != 0 || b != 0 => {
                        session.send_reliable(Input::Event(ViewerEvent::Wheel {
                            delta_x: a,
                            delta_y: b,
                        }));
                    }
                    3 => {
                        let button = match a {
                            0 => MouseButton::Left,
                            1 => MouseButton::Right,
                            2 => MouseButton::Middle,
                            3 => MouseButton::X1,
                            4 => MouseButton::X2,
                            _ => return Ok(()),
                        };
                        session.send_reliable(Input::Event(ViewerEvent::Button {
                            button,
                            down: b != 0,
                        }));
                    }
                    4 => session.send_reliable(Input::Event(ViewerEvent::SendCtrlAltDel)),
                    7 | 8 => {
                        if let (Ok(x), Ok(y)) = (u16::try_from(a), u16::try_from(b)) {
                            session.send_pointer(x, y, kind == 8);
                        }
                    }
                    9 if (1..=255).contains(&a) => session.send_key(a as u16, b != 0),
                    10 => session.release_input(),
                    12 => {
                        let mut state = session.state.lock().unwrap();
                        state.surfaced = a != 0;
                        state.retry.release();
                        state.mailbox.forget_video();
                        state.highest_presented = None;
                        state.presented = None;
                        state.decoder_interrupt = true;
                        let epoch = state.mailbox.gop.generation();
                        let recover = state.surfaced && state.mailbox.bootstrap_received;
                        drop(state);
                        session.decoder_ready.notify_one();
                        if a == 0 {
                            session.release_input();
                        }
                        if recover {
                            session.request_keyframe(epoch, KeyframeReason::Explicit);
                        }
                    }
                    13 => {
                        session.state.lock().unwrap().decoder_interrupt = true;
                        session.decoder_ready.notify_one();
                    }
                    14 => {
                        session
                            .state
                            .lock()
                            .unwrap()
                            .audio
                            .push_audio(Event::reset(AUDIO_RESET, [0; 8]));
                        session.audio_ready.notify_one();
                    }
                    11 => {
                        let mut state = session.state.lock().unwrap();
                        if state.suspended {
                            state.suspended = false;
                            state.presented = state
                                .highest_presented
                                .map(|seq| (state.mailbox.gop.generation(), seq));
                            session.input_ready.notify_one();
                        }
                    }
                    5 | 6 => {
                        let persisted = {
                            let mut state = session.state.lock().unwrap();
                            let Some(mut settings) = state.settings else {
                                return Ok(());
                            };
                            if kind == 5 {
                                settings.resolution_cap = match a {
                                    720 => EncodeResolutionCap::P720,
                                    1080 => EncodeResolutionCap::P1080,
                                    1440 => EncodeResolutionCap::P1440,
                                    2160 => EncodeResolutionCap::Original,
                                    _ => return Ok(()),
                                };
                                let Some(fps) =
                                    TargetFps::from_u16(u16::try_from(b).unwrap_or_default())
                                else {
                                    return Ok(());
                                };
                                settings.target_fps = fps;
                                state.update = Some(settings);
                                state.audio_toggle = None;
                            } else {
                                settings.audio_enabled = a != 0 && state.capabilities & 4096 != 0;
                                state.audio.push_audio(Event::reset(AUDIO_RESET, [0; 8]));
                                session.audio_ready.notify_one();
                                if state.update.is_some() {
                                    state.update = Some(settings);
                                } else {
                                    state.audio_toggle = Some(settings.audio_enabled);
                                }
                            }
                            state.settings = Some(settings);
                            session.input_ready.notify_one();
                            settings
                        };
                        if kind == 5 {
                            session.persist_prefs(move |prefs| {
                                prefs.resolution_cap = persisted.resolution_cap;
                                prefs.target_fps = persisted.target_fps;
                            });
                        }
                        // Note: kind == 6 (AUDIO) is driven by Activity focus/lifecycle
                        // transitions (onPause / onWindowFocusChanged); never persist it
                        // into `prefs.audio_enabled`, otherwise backgrounding the viewer
                        // would permanently mute future sessions.
                    }
                    _ => {}
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeText(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            chunks: JObjectArray,
            taps: JIntArray,
        ) -> nsh::jni::sys::jboolean {
            jni_boundary(&mut env, 0, |env| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(0);
                };
                let n = env.get_array_length(&chunks)? as usize;
                let k = env.get_array_length(&taps)? as usize;
                if n + 2 * k > INPUT_LIMIT {
                    return Ok(0);
                }
                let mut keys = vec![0; k];
                if k != 0 {
                    env.get_int_array_region(&taps, 0, &mut keys)?;
                }
                let mut parts = Vec::with_capacity(n);
                for i in 0..n {
                    let part = JString::from(env.get_object_array_element(&chunks, i as i32)?);
                    parts.push(String::from(env.get_string(&part)?));
                    env.delete_local_ref(part)?;
                }
                Ok(session.submit_edit(parts, &keys) as u8)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeSupportedCodecs(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> i32 {
            jni_boundary(&mut env, 7, |_| {
                Ok(SESSIONS
                    .get(handle)
                    .map_or(7, |session| session.supported_codecs_mask()))
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeTelemetry(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> nsh::jni::sys::jlongArray {
            jni_boundary(&mut env, std::ptr::null_mut(), |env| {
                let values = SESSIONS
                    .get(handle)
                    .map_or_else(default_telemetry, |session| session.telemetry_snapshot());
                let out = env.new_long_array(values.len() as i32)?;
                env.set_long_array_region(&out, 0, &values)?;
                Ok(out.into_raw())
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeDisplaysJson(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> nsh::jni::sys::jstring {
            jni_boundary(&mut env, std::ptr::null_mut(), |env| {
                let json = SESSIONS
                    .get(handle)
                    .map_or_else(|| "[]".to_owned(), |session| session.displays_json());
                jni_string(env, json)
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeModeNotice(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
        ) -> nsh::jni::sys::jstring {
            jni_boundary(&mut env, std::ptr::null_mut(), |env| {
                if let Some(notice) = SESSIONS.get(handle).and_then(|session| session.mode_notice())
                {
                    return jni_string(env, notice);
                }
                Ok(std::ptr::null_mut())
            })
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeSelectDisplay(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            display_id: i32,
        ) {
            jni_boundary(&mut env, (), |_| {
                if let Some(session) = SESSIONS.get(handle) {
                    session.select_display(display_id);
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        #[allow(clippy::too_many_arguments)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativePatchPrefs(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            codec: i32,
            res_cap: i32,
            fps: i32,
            max_bitrate: i32,
            host_display_mode: i32,
            vsync: i32,
            cfr: i32,
        ) {
            jni_boundary(&mut env, (), |_| {
                if let Some(session) = SESSIONS.get(handle) {
                    session.patch_prefs(
                        codec,
                        res_cap,
                        fps,
                        max_bitrate,
                        host_display_mode,
                        vsync,
                        cfr,
                    );
                }
                Ok(())
            });
        }

        #[unsafe(no_mangle)]
        pub extern "system" fn Java_org_miocube_onboarding_StreamViewerActivity_nativeTouch(
            mut env: JNIEnv,
            _: JObject,
            handle: i64,
            gesture: i64,
            sample: i64,
            packed: JIntArray,
        ) {
            jni_boundary(&mut env, (), |env| {
                let Some(session) = SESSIONS.get(handle) else {
                    return Ok(());
                };
                if !session.interactive() {
                    return Ok(());
                }
                let len = env.get_array_length(&packed)? as usize;
                if gesture <= 0 || sample < 0 || !(4..=40).contains(&len) || len % 4 != 0 {
                    return Ok(());
                }
                let mut values = [0; 40];
                env.get_int_array_region(&packed, 0, &mut values[..len])?;
                let mut contacts = Vec::with_capacity(len / 4);
                let mut ids = 0u32;
                for c in values[..len].chunks_exact(4) {
                    let (Ok(pointer_id @ 0..=31), Ok(x), Ok(y)) =
                        (u8::try_from(c[0]), u16::try_from(c[2]), u16::try_from(c[3]))
                    else {
                        return Ok(());
                    };
                    if ids & (1 << pointer_id) != 0 {
                        return Ok(());
                    }
                    ids |= 1 << pointer_id;
                    let phase = match c[1] {
                        0 => TouchPhase::Down,
                        1 => TouchPhase::Move,
                        2 => TouchPhase::Up,
                        3 => TouchPhase::Cancel,
                        _ => return Ok(()),
                    };
                    contacts.push(TouchContact {
                        pointer_id,
                        phase,
                        x,
                        y,
                        pressure: None,
                        tool: TouchTool::Finger,
                    });
                }
                let frame = TouchFrame {
                    geometry_generation: 0,
                    seq: 0,
                    gesture_id: gesture as u64,
                    sample_us: sample as u64,
                    contacts,
                };
                if frame.contacts.iter().all(|c| c.phase == TouchPhase::Move) {
                    let mut state = session.state.lock().unwrap();
                    if state.terminal.is_none() && state.grant.is_some() {
                        state.touch = Some(frame);
                        session.input_ready.notify_one();
                    }
                } else {
                    session.send_reliable(Input::Event(ViewerEvent::TouchFrame(frame)));
                }
                Ok(())
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const FORMAT: VideoFormat = VideoFormat {
            epoch: 5,
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            rotation: 0,
        };

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
        }

        fn start(manager: &Arc<AndroidStreamSessionManager>, epoch: u64) -> Result<i64, String> {
            manager.start_session(
                Some(VideoFormat { epoch, ..FORMAT }),
                ViewerInputIntent::Interactive,
                None,
                false,
                |session| tokio::spawn(async move { session.stopping.notified().await }),
            )
        }

        fn poll(manager: &AndroidStreamSessionManager, handle: i64) -> (i32, [i64; 8]) {
            let mut meta = [-1; 8];
            let code = manager.poll_event(handle, &mut [0; 1], &mut meta, Duration::ZERO);
            (code, meta)
        }

        #[test]
        fn startup_never_invents_a_high_h264_profile() {
            let profiles = offered_profiles(4096 | 2 | 64);
            assert_eq!(profiles.len(), 2);
            assert_eq!(profiles[0].codec, Codec::Hevc);
            assert_eq!(profiles[0].resolution_cap, EncodeResolutionCap::P1080);
            assert_eq!(profiles[1].codec, Codec::H264);
            assert_eq!(profiles[1].resolution_cap, EncodeResolutionCap::P720);
            assert_eq!(profiles[1].target_fps, TargetFps::Fps60);
            assert!(offered_profiles(4096).is_empty());

            use miocube_native::desktop_stream::{ClientHello, PROTOCOL_VERSION, StreamSettings};
            let mut hello = ClientHello {
                version: PROTOCOL_VERSION,
                session_id: 1,
                codecs: vec![Codec::Hevc, Codec::H264],
                settings: StreamSettings {
                    resolution_cap: profiles[0].resolution_cap,
                    target_fps: profiles[0].target_fps,
                    ..StreamSettings::with_codec(profiles[0].codec)
                },
                profiles,
                strict_codec: false,
                inputs: Default::default(),
                opus_48k_stereo: true,
                datagrams: true,
            };
            assert_eq!(
                VideoProfile::from(hello.select_profile(|_| true).unwrap()),
                hello.profiles[0]
            );
            assert_eq!(
                VideoProfile::from(hello.select_profile(|p| p.codec == Codec::H264).unwrap()),
                hello.profiles[1]
            );
            assert!(hello.select_profile(|p| p.codec == Codec::Av1).is_err());
            hello.strict_codec = true;
            assert!(hello.select_profile(|p| p.codec == Codec::H264).is_err());
        }

        #[test]
        fn view_only_media_replacement_keeps_receipts_without_accepting_input() {
            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::ViewOnly,
            );
            assert_eq!(session.offered_inputs(), InputCapabilities::default());
            for epoch in [FORMAT.epoch, FORMAT.epoch + 1] {
                {
                    let mut state = session.state.lock().unwrap();
                    session.reset_media(&mut state, VideoFormat { epoch, ..FORMAT });
                    // Even a stale grant must not admit input to a read-only session.
                    state.grant = Some(InputStamp::new(1, epoch, 1));
                    state.surfaced = true;
                    state.capabilities = 12;
                }
                session.send_key(4, true);
                session.send_pointer(20, 42, false);
                session.send_pointer(20, 42, true);
                session.send_mouse_button(MouseButton::Left, true, 20, 42);
                session.send_wheel(0, 120);
                session.send_reliable(Input::Event(ViewerEvent::SendCtrlAltDel));
                session.release_input();
                assert!(!session.submit_edit(vec!["hello".into()], &[4]));
                {
                    let state = session.state.lock().unwrap();
                    assert!(state.inputs.is_empty() && state.motion.is_none());
                    assert!(!state.suspended);
                }
                session.report_presented(epoch, 1);
                session.request_keyframe(epoch, KeyframeReason::SequenceGap);
                let state = session.state.lock().unwrap();
                assert_eq!(state.presented, Some((epoch, 1)));
                assert_eq!(state.keyframe, Some((epoch, KeyframeReason::SequenceGap)));
                assert_eq!(session.offered_inputs(), InputCapabilities::default());
            }
        }

        #[test]
        fn whole_edit_is_reserved_before_any_key_or_text() {
            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
            );
            assert!(!session.submit_edit(vec!["hello".into()], &[]));
            {
                let mut state = session.state.lock().unwrap();
                state.grant = Some(InputStamp::new(1, 5, 1));
                state.capabilities = 12;
                state.surfaced = true;
            }
            assert!(session.submit_edit(vec![], &[42; 17]));
            assert!(!session.submit_edit(vec![], &[42; 16]));
            assert!(!session.submit_edit(vec!["valid".into(), String::new()], &[]));
            assert!(session.submit_edit(vec!["hello".into()], &[]));
            assert_eq!(session.state.lock().unwrap().inputs.len(), 35);
        }

        #[test]
        fn adjacent_q16_deltas_keep_reversals_and_overflow_separate() {
            let wheel = |delta_x, delta_y| ViewerEvent::Wheel { delta_x, delta_y };
            let mut last = wheel(1, -3);
            assert!(merge_delta(&mut last, &wheel(5, -4)));
            assert_eq!(last, wheel(6, -7));
            assert!(!merge_delta(&mut last, &wheel(-1, -4)));
            assert!(!merge_delta(&mut last, &wheel(i32::MAX, -4)));
            assert_eq!(last, wheel(6, -7));
        }

        #[test]
        fn wheel_queue_preserves_whole_and_fractional_notches_across_groupings() {
            const NOTCH: i32 = 1 << 16;
            let queued = |parts: &[i32]| {
                let session = AndroidStreamSession::new(
                    1,
                    Weak::new(),
                    Some(FORMAT),
                    ViewerInputIntent::Interactive,
                );
                session.state.lock().unwrap().grant = Some(InputStamp::new(1, 5, 1));
                for &part in parts {
                    session.send_reliable(Input::Event(ViewerEvent::Wheel {
                        delta_x: part / 2,
                        delta_y: -part,
                    }));
                }
                let mut state = session.state.lock().unwrap();
                let [Input::Event(ViewerEvent::Wheel { delta_x, delta_y })] =
                    state.inputs.make_contiguous()
                else {
                    panic!("expected one coalesced wheel event");
                };
                (*delta_x, *delta_y)
            };
            for parts in [
                &[20 * NOTCH, 20 * NOTCH][..],
                &[40 * NOTCH],
                &[32 * NOTCH, 8 * NOTCH],
            ] {
                assert_eq!(queued(parts), (20 * NOTCH, -40 * NOTCH));
            }
            let part = 20 * NOTCH + NOTCH / 4;
            assert_eq!(queued(&[part, part]), queued(&[part * 2]));
        }

        #[test]
        fn attach_does_not_request_another_epoch_before_the_first_complete_idr() {
            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
            );
            session.request_keyframe(5, KeyframeReason::Explicit);
            assert!(session.state.lock().unwrap().keyframe.is_none());
            session
                .state
                .lock()
                .unwrap()
                .mailbox
                .push_video(FORMAT, test_frame(1, true));
            session.request_keyframe(5, KeyframeReason::Explicit);
            assert!(session.state.lock().unwrap().keyframe.is_some());
        }

        #[test]
        fn release_cancels_submitted_retry_even_on_a_static_frame() {
            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
            );
            session.report_presented(5, 1);
            let now = std::time::Instant::now();
            {
                let mut state = session.state.lock().unwrap();
                let (epoch, sequence) = state.presented.take().unwrap();
                let _ = state.retry.presented(epoch, sequence, now);
            }
            session.release_input();
            session.release_input();
            let mut state = session.state.lock().unwrap();
            assert!(
                state
                    .retry
                    .retry(
                        5,
                        miocube_native::desktop_stream::InputReadiness::Submitted,
                        now + Duration::from_secs(1)
                    )
                    .is_none()
            );
            assert!(matches!(
                state.inputs.make_contiguous(),
                [Input::Event(ViewerEvent::ReleaseInput)]
            ));
            assert!(state.grant.is_none());
        }

        #[test]
        fn grant_suppresses_receipts_but_not_local_progress() {
            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
            );
            session.report_presented(5, 1);
            session.report_presented(5, 2);
            {
                let mut state = session.state.lock().unwrap();
                assert_eq!(state.presented.take(), Some((5, 1)));
                state.grant = Some(InputStamp::new(1, 5, 1));
            }
            session.report_presented(5, 3);
            let state = session.state.lock().unwrap();
            assert_eq!(state.highest_presented, Some(3));
            assert_eq!(state.presented, None);
        }

        #[test]
        fn an_active_session_rejects_a_second_start() {
            runtime().block_on(async {
                let manager = Arc::new(AndroidStreamSessionManager::default());
                let handle = start(&manager, 5).unwrap();
                assert!(start(&manager, 6).is_err());
                assert_eq!(poll(&manager, handle), (EPOCH_RESET, FORMAT.meta()));
                manager.close_all().await;
            });
        }

        #[test]
        fn terminal_event_frees_the_slot_and_remains_readable_on_its_own_handle() {
            runtime().block_on(async {
                let manager = Arc::new(AndroidStreamSessionManager::default());
                for (error, code) in [(None, CLOSED), (Some("transport failed"), ERROR)] {
                    let old = start(&manager, 5).unwrap();
                    let session = manager.get(old).unwrap();
                    // Even a full unread media chain must not delay the terminal event.
                    {
                        let mut state = session.state.lock().unwrap();
                        for seq in 0..VIDEO_LIMIT as u64 {
                            assert!(!state.mailbox.push_video(FORMAT, test_frame(seq, seq == 0)));
                        }
                    }
                    session.finish(error.map(str::to_owned));
                    assert!(manager.get(old).is_none());
                    assert!(session.state.lock().unwrap().mailbox.events.is_empty());
                    let new = start(&manager, 6).unwrap();
                    assert!(new > old);
                    assert_eq!(poll(&manager, old), (code, [0; 8]));
                    assert_eq!(poll(&manager, old), (code, [0; 8]));
                    assert_eq!(manager.last_error(old).as_deref(), error);
                    assert_eq!(poll(&manager, new).0, EPOCH_RESET);
                    manager.close(new);
                    manager.close(old);
                }
                manager.close_all().await;
            });
        }

        #[test]
        fn old_handle_close_and_input_cannot_touch_the_replacement() {
            runtime().block_on(async {
                let manager = Arc::new(AndroidStreamSessionManager::default());
                let old = start(&manager, 5).unwrap();
                let stale = manager.get(old).unwrap();
                stale.finish(Some("transport failed".into()));
                let new = start(&manager, 6).unwrap();

                // JNI routes input, feedback and recovery via the active-only lookup.
                assert!(manager.get(old).is_none());
                // An input producer that cloned the old Arc before retirement is also harmless.
                stale.send_key(0x04, true);
                stale.send_pointer(20, 42, false);
                stale.send_pointer(20, 42, true);
                stale.send_mouse_button(MouseButton::Left, true, 20, 42);
                stale.send_wheel(0, 120);
                stale.release_input();
                stale.request_keyframe(5, KeyframeReason::Explicit);
                stale.report_presented(5, 1);
                {
                    let state = stale.state.lock().unwrap();
                    assert!(state.inputs.is_empty() && state.motion.is_none());
                    assert!(state.keyframe.is_none() && state.presented.is_none());
                }
                manager.close(old);
                manager.close(old);
                stale.finish(None);
                assert_eq!(poll(&manager, old), (CLOSED, [0; 8]));
                assert_eq!(
                    poll(&manager, new),
                    (EPOCH_RESET, VideoFormat { epoch: 6, ..FORMAT }.meta())
                );
                let current = manager.get(new).unwrap();
                assert!(current.state.lock().unwrap().inputs.is_empty());
                current.send_key(0x04, true);
                current.send_pointer(1, 2, false);
                {
                    let mut state = current.state.lock().unwrap();
                    assert!(state.inputs.is_empty() && state.motion.is_none());
                    state.grant = Some(InputStamp::new(1, 6, 1));
                }
                current.send_key(0x04, true);
                assert_eq!(current.state.lock().unwrap().inputs.len(), 1);
                current.send_pointer(20, 42, true);
                current.send_mouse_button(MouseButton::Left, true, 21, 43);
                current.send_pointer(31, 47, false);
                current.send_wheel(120, 0);
                current.send_wheel(0, 120);
                current.send_pointer(22, 44, false);
                current.release_input();
                {
                    let mut state = current.state.lock().unwrap();
                    assert!(state.motion.is_none());
                    assert!(matches!(
                        state.inputs.make_contiguous(),
                        [
                            Input::Event(ViewerEvent::Key {
                                usage: 0x04,
                                down: true,
                            }),
                            Input::ReliablePointer(20, 42),
                            Input::Click {
                                x: 21,
                                y: 43,
                                button: MouseButton::Left,
                                down: true,
                            },
                            Input::ReliablePointer(31, 47),
                            Input::Event(ViewerEvent::Wheel {
                                delta_x: 65536,
                                delta_y: 0
                            }),
                            Input::Event(ViewerEvent::Wheel {
                                delta_x: 0,
                                delta_y: 65536
                            }),
                            Input::Event(ViewerEvent::ReleaseInput),
                        ]
                    ));
                }
                manager.close_all().await;
            });
        }

        #[test]
        fn reliable_input_overflow_publishes_terminal_error_and_frees_the_slot() {
            runtime().block_on(async {
                let manager = Arc::new(AndroidStreamSessionManager::default());
                let old = start(&manager, 5).unwrap();
                let session = manager.get(old).unwrap();
                session.state.lock().unwrap().grant = Some(InputStamp::new(1, 5, 1));
                for _ in 0..INPUT_LIMIT {
                    session.send_key(0x04, true);
                }
                session.send_key(0x04, false);
                assert!(session.state.lock().unwrap().inputs.is_empty());
                assert!(start(&manager, 6).is_ok());
                assert_eq!(poll(&manager, old), (ERROR, [0; 8]));
                manager.close_all().await;
            });
        }

        #[test]
        fn terminated_handles_are_fifo_bounded_and_close_all_clears_every_slot() {
            runtime().block_on(async {
                let manager = Arc::new(AndroidStreamSessionManager::default());
                let retired: Vec<_> = (0..=TERMINATED_LIMIT)
                    .map(|_| {
                        let handle = start(&manager, 5).unwrap();
                        manager.get(handle).unwrap().finish(Some("retired".into()));
                        handle
                    })
                    .collect();
                assert_eq!(
                    manager.sessions.lock().unwrap().terminated.len(),
                    TERMINATED_LIMIT
                );
                assert_eq!(poll(&manager, retired[0]), (CLOSED, [0; 8]));
                for &handle in &retired[1..] {
                    assert_eq!(poll(&manager, handle), (ERROR, [0; 8]));
                }
                let active = start(&manager, 6).unwrap();
                let polling = manager.get(active).unwrap();
                manager.close_all().await;
                let sessions = manager.sessions.lock().unwrap();
                assert!(sessions.active.is_none() && sessions.terminated.is_empty());
                assert!(sessions.closing.is_empty());
                drop(sessions);
                assert_eq!(poll(&manager, active), (CLOSED, [0; 8]));
                assert_eq!(
                    polling.poll_event(&mut [], &mut [0; 8], Duration::ZERO),
                    CLOSED
                );
                for handle in retired {
                    assert_eq!(poll(&manager, handle), (CLOSED, [0; 8]));
                }
            });
        }

        #[test]
        fn supported_codecs_mask_defaults_to_all_when_unannounced() {
            assert_eq!(supported_codecs_mask(&[]), 7);
            assert_eq!(supported_codecs_mask(&[Codec::H264]), 1);
            assert_eq!(supported_codecs_mask(&[Codec::H264, Codec::Hevc]), 3);
            assert_eq!(
                supported_codecs_mask(&[Codec::H264, Codec::Hevc, Codec::Av1]),
                7
            );
        }

        #[test]
        fn telemetry_displays_select_and_patch_prefs_round_trip() {
            use miocube_native::desktop_stream::DisplayDescriptor;

            let session = AndroidStreamSession::new(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
            );
            assert_eq!(session.supported_codecs_mask(), 7);
            {
                let mut state = session.state.lock().unwrap();
                state.settings = Some(StreamSettings::with_codec(Codec::Hevc));
                state.supported_codecs = vec![Codec::H264, Codec::Hevc];
                state.rtt_ms = Some(14);
                state.path_kind = 1;
                state.displays = DisplayTopology {
                    displays: vec![
                        DisplayDescriptor {
                            id: 1,
                            name: "显示器 1".into(),
                            width: 2560,
                            height: 1440,
                            refresh_hz: 144,
                            origin_x: 0,
                            origin_y: 0,
                            primary: true,
                            device_name: "DISPLAY1".into(),
                        },
                        DisplayDescriptor {
                            id: 2,
                            name: "显示器 2".into(),
                            width: 1920,
                            height: 1080,
                            refresh_hz: 60,
                            origin_x: 2560,
                            origin_y: 0,
                            primary: false,
                            device_name: "DISPLAY2".into(),
                        },
                    ],
                    active_display_id: Some(1),
                    mode_notice: None,
                };
                record_video_bytes(&mut state.bitrate_samples, Instant::now(), 1_250_000);
            }

            assert_eq!(session.supported_codecs_mask(), 3);
            assert_eq!(session.mode_notice(), None);
            let tel = session.telemetry_snapshot();
            assert_eq!(tel[0], 10_000);
            assert_eq!(tel[1], 14);
            assert_eq!(tel[2], 1);
            assert_eq!(tel[3], 1);
            assert_eq!(tel[4], 2);
            assert_eq!(tel[5], Codec::Hevc as i64);
            assert_eq!(tel[6], 60);
            assert_eq!(tel[7], 2160);
            assert_eq!(tel[8], 3);
            assert_eq!(tel[9], 0);
            assert_eq!(tel[10], 0);
            assert_eq!(tel[11], 0);
            assert_eq!(tel[12], -1);
            assert_eq!(tel[13], 1920);
            assert_eq!(tel[14], 1080);
            assert_eq!(tel[15], 0);
            assert_eq!(tel[16], 0);

            session.record_host_telemetry(2_450);
            assert_eq!(session.telemetry_snapshot()[12], 2_450);

            {
                let mut state = session.state.lock().unwrap();
                state.displays.mode_notice = Some(" 主机已回退 GPU 缩放 ".into());
                session.reset_media(
                    &mut state,
                    VideoFormat {
                        epoch: FORMAT.epoch + 1,
                        codec: Codec::Hevc,
                        width: 2560,
                        height: 1440,
                        ..FORMAT
                    },
                );
            }
            assert_eq!(session.mode_notice().as_deref(), Some("主机已回退 GPU 缩放"));
            let tel_resized = session.telemetry_snapshot();
            assert_eq!(tel_resized[13], 2560);
            assert_eq!(tel_resized[14], 1440);

            let parsed: serde_json::Value =
                serde_json::from_str(&session.displays_json()).unwrap();
            assert_eq!(parsed.as_array().unwrap().len(), 2);
            assert_eq!(parsed[0]["id"], 1);
            assert_eq!(parsed[0]["w"], 2560);
            assert_eq!(parsed[0]["h"], 1440);
            assert_eq!(parsed[0]["width"], 2560);
            assert_eq!(parsed[0]["height"], 1440);
            assert_eq!(parsed[0]["primary"], true);
            assert_eq!(parsed[0]["active"], true);
            assert_eq!(parsed[0]["active_display_id"], 1);
            assert_eq!(parsed[1]["active"], false);

            // Switching display updates active display id and queues UpdateSettings.
            session.select_display(2);
            assert_eq!(session.telemetry_snapshot()[3], 2);
            assert_eq!(
                session.state.lock().unwrap().update.unwrap().display_id,
                Some(2)
            );

            // Unified resolution patches update both host_display_mode and fallback resolution_cap.
            session.patch_prefs(-1, -1, -1, -1, 2, -1, -1);
            let tel_2k = session.telemetry_snapshot();
            assert_eq!(tel_2k[9], 2);
            assert_eq!(tel_2k[7], 1440);

            session.patch_prefs(-1, -1, -1, -1, 4, -1, -1);
            let tel_720 = session.telemetry_snapshot();
            assert_eq!(tel_720[9], 4);
            assert_eq!(tel_720[7], 720);

            session.patch_prefs(-1, -1, -1, -1, 1, -1, -1);
            let tel_client = session.telemetry_snapshot();
            assert_eq!(tel_client[9], 1);
            assert_eq!(tel_client[7], 2160);

            // Unsupported AV1 codec is ignored; valid patches apply cleanly.
            // Custom tiers fall back to standard maxima until custom bounds are configured.
            session.patch_prefs(Codec::Av1 as i32, -1, 160, 150, 3, 1, 1);
            let tel2 = session.telemetry_snapshot();
            assert_eq!(tel2[5], Codec::Hevc as i64);
            assert_eq!(tel2[6], 120);
            assert_eq!(tel2[7], 1080);
            assert_eq!(tel2[8], 6);
            assert_eq!(tel2[9], 3);
            assert_eq!(tel2[10], 1);
            assert_eq!(tel2[11], 1);
            assert_eq!(tel2[12], 2_450);

            // Once custom upper bounds are configured, custom FPS and bitrate apply cleanly.
            {
                let mut state = session.state.lock().unwrap();
                state.custom_max_fps = Some(160);
                state.custom_max_bitrate_mbps = Some(150);
            }
            session.patch_prefs(-1, -1, 160, 150, -1, -1, -1);
            let tel3 = session.telemetry_snapshot();
            assert_eq!(tel3[6], 160);
            assert_eq!(tel3[8], 150);
            assert_eq!(tel3[15], 160);
            assert_eq!(tel3[16], 150);

            // Supported H264 codec patch applies cleanly.
            session.patch_prefs(Codec::H264 as i32, -1, -1, -1, -1, -1, -1);
            assert_eq!(session.telemetry_snapshot()[5], Codec::H264 as i64);
        }

        #[test]
        fn prefs_store_persists_patches_and_drives_initial_offer_with_fallback() {
            let dir = std::env::temp_dir().join(format!(
                "miocube-android-stream-prefs-test-{}-{}",
                std::process::id(),
                NEXT_HANDLE.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = ViewerPrefsStore::open(dir.clone());
            store
                .apply_patch(ViewerPrefsPatch::CustomMaxFps(Some(160)))
                .unwrap();
            store
                .apply_patch(ViewerPrefsPatch::CustomMaxBitrateMbps(Some(150)))
                .unwrap();
            let session = AndroidStreamSession::new_with_prefs_store(
                1,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
                Some(store),
                false,
            );
            {
                let mut state = session.state.lock().unwrap();
                state.settings = Some(StreamSettings::with_codec(Codec::H264));
                state.supported_codecs = vec![Codec::H264, Codec::Hevc, Codec::Av1];
            }

            session.patch_prefs(Codec::Hevc as i32, -1, 160, 150, 2, 0, 1);
            session.select_display(2);

            let reloaded = ViewerPrefs::load(&dir);
            assert_eq!(reloaded.codec, Codec::Hevc);
            assert_eq!(reloaded.resolution_cap, EncodeResolutionCap::P1440);
            assert_eq!(reloaded.target_fps, TargetFps::Custom(160));
            assert_eq!(reloaded.max_bitrate, MaxBitrate::CustomMbps(150));
            assert_eq!(reloaded.host_display_mode, HostDisplayMode::P1440);
            assert_eq!(reloaded.custom_max_fps, Some(160));
            assert_eq!(reloaded.custom_max_bitrate_mbps, Some(150));
            assert_eq!(reloaded.display_id, Some(2));
            assert!(!reloaded.vsync);
            assert!(reloaded.constant_fps);

            // Build initial offer on reconnect with persisted prefs and H264+HEVC 1080p60 device mask.
            let mask = 4096 | 1 | 2 | (1 << 6) | (2 << 6);
            let (settings, codecs, profiles) = build_initial_offer(mask, reloaded, true).unwrap();
            assert_eq!(codecs[0], Codec::Hevc);
            assert!(codecs.contains(&Codec::H264));
            assert_eq!(settings.codec, Codec::Hevc);
            assert_eq!(settings.resolution_cap, EncodeResolutionCap::P1440);
            assert_eq!(settings.target_fps, TargetFps::Custom(160));
            assert_eq!(settings.max_bitrate, MaxBitrate::CustomMbps(150));
            assert_eq!(settings.host_display_mode, HostDisplayMode::P1440);
            assert_eq!(settings.display_id, Some(2));
            assert!(settings.constant_fps);
            assert_eq!(profiles[0], VideoProfile::from(settings));

            // Strict_codec=false allows host fallback when host only supports H264.
            use miocube_native::desktop_stream::{ClientHello, PROTOCOL_VERSION};
            let hello = ClientHello {
                version: PROTOCOL_VERSION,
                session_id: 1,
                codecs,
                profiles,
                strict_codec: false,
                settings,
                inputs: Default::default(),
                opus_48k_stereo: true,
                datagrams: true,
            };
            hello.validate().unwrap();
            let negotiated = hello
                .select_profile(|p| p.codec == Codec::H264)
                .unwrap();
            assert_eq!(negotiated.codec, Codec::H264);
            assert_eq!(negotiated.max_bitrate, MaxBitrate::CustomMbps(150));
            assert_eq!(negotiated.host_display_mode, HostDisplayMode::P1440);
            assert_eq!(negotiated.display_id, Some(2));
            assert!(negotiated.constant_fps);

            // Disk write failure never blocks in-memory patch application.
            let blocker = dir.join("blocked-file");
            std::fs::write(&blocker, b"not a dir").unwrap();
            let failing_store = ViewerPrefsStore::open(blocker);
            let session2 = AndroidStreamSession::new_with_prefs_store(
                2,
                Weak::new(),
                None,
                ViewerInputIntent::Interactive,
                Some(failing_store.clone()),
                false,
            );
            {
                let mut state = session2.state.lock().unwrap();
                state.settings = Some(StreamSettings {
                    target_fps: TargetFps::Custom(160),
                    max_bitrate: MaxBitrate::CustomMbps(150),
                    ..StreamSettings::default()
                });
                state.custom_max_fps = Some(160);
                state.custom_max_bitrate_mbps = Some(150);
            }
            // Clearing custom upper bounds falls back active session settings immediately.
            session2.sync_custom_bounds_from_prefs(ViewerPrefs {
                custom_max_fps: None,
                custom_max_bitrate_mbps: None,
                ..ViewerPrefs::default()
            });
            {
                let state = session2.state.lock().unwrap();
                let updated = state.update.expect("custom bound removal queues settings update");
                assert_eq!(updated.target_fps, TargetFps::Fps120);
                assert_eq!(updated.max_bitrate, MaxBitrate::Mbps50);
                assert_eq!(state.settings.unwrap().target_fps, TargetFps::Fps120);
                assert_eq!(state.settings.unwrap().max_bitrate, MaxBitrate::Mbps50);
            }
            // Restore baseline for the rest of session2 test.
            let session2 = AndroidStreamSession::new_with_prefs_store(
                2,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
                Some(failing_store),
                false,
            );
            session2.state.lock().unwrap().settings = Some(StreamSettings::with_codec(Codec::H264));
            session2.patch_prefs(Codec::Hevc as i32, -1, 30, 2, 4, 0, 1);
            let tel = session2.telemetry_snapshot();
            assert_eq!(tel[5], Codec::Hevc as i64);
            assert_eq!(tel[6], 30);
            assert_eq!(tel[7], 720);
            assert_eq!(tel[8], 2);
            assert_eq!(tel[9], 4);
            assert_eq!(tel[10], 0);
            assert_eq!(tel[11], 1);
            assert_eq!(session2.initial_prefs().0, ViewerPrefs::default());

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn peer_scoped_prefs_store_isolates_android_sessions_and_tracks_live_cap_updates() {
            use miocube_types::desktop_stream::{PeerStreamCaps, PeerStreamCapsPatch};

            let dir = std::env::temp_dir().join(format!(
                "miocube-android-stream-peer-caps-test-{}-{}",
                std::process::id(),
                NEXT_HANDLE.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = ViewerPrefsStore::open(dir.clone());
            store
                .apply_peer_caps_patch("PEER-240", PeerStreamCapsPatch::CustomMaxFps(Some(240)))
                .unwrap();
            store
                .apply_peer_caps_patch(
                    "PEER-240",
                    PeerStreamCapsPatch::CustomMaxBitrateMbps(Some(200)),
                )
                .unwrap();

            let scoped_a = store.for_peer("peer-240");
            let mut rx_a = scoped_a.subscribe();
            let session_a = AndroidStreamSession::new_with_prefs_store(
                10,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
                Some(scoped_a),
                true,
            );
            {
                let mut state = session_a.state.lock().unwrap();
                state.settings = Some(StreamSettings::with_codec(Codec::H264));
                state.supported_codecs = vec![Codec::H264, Codec::Hevc, Codec::Av1];
            }
            session_a.patch_prefs(Codec::Hevc as i32, -1, 240, 200, -1, -1, -1);
            let tel_a = session_a.telemetry_snapshot();
            assert_eq!(tel_a[6], 240);
            assert_eq!(tel_a[8], 200);
            assert_eq!(tel_a[15], 240);
            assert_eq!(tel_a[16], 200);

            // Opening a second peer with default caps clamps back to 120 FPS / 50M without leaking custom slots.
            let scoped_b = store.for_peer("peer-default");
            let mut rx_b = scoped_b.subscribe();
            let session_b = AndroidStreamSession::new_with_prefs_store(
                11,
                Weak::new(),
                Some(FORMAT),
                ViewerInputIntent::Interactive,
                Some(scoped_b),
                true,
            );
            let (prefs_b, _) = session_b.initial_prefs();
            assert_eq!(prefs_b.custom_max_fps, None);
            assert_eq!(prefs_b.custom_max_bitrate_mbps, None);
            assert_eq!(prefs_b.target_fps, TargetFps::Fps120);
            assert_eq!(prefs_b.max_bitrate, MaxBitrate::Mbps50);
            let tel_b = session_b.telemetry_snapshot();
            assert_eq!(tel_b[15], 0);
            assert_eq!(tel_b[16], 0);

            // Persisted peer_caps survived patch_prefs on disk.
            let reopened = ViewerPrefsStore::open(dir.clone());
            assert_eq!(
                reopened.peer_caps("peer-240"),
                PeerStreamCaps {
                    custom_max_fps: Some(240),
                    custom_max_bitrate_mbps: Some(200),
                }
            );

            // Clearing peer-240 caps wakes only peer-240's watcher and clamps the active session.
            let _ = rx_a.borrow_and_update();
            let _ = rx_b.borrow_and_update();
            store
                .apply_peer_caps_patch("peer-240", PeerStreamCapsPatch::CustomMaxFps(None))
                .unwrap();
            store
                .apply_peer_caps_patch("peer-240", PeerStreamCapsPatch::CustomMaxBitrateMbps(None))
                .unwrap();
            assert!(rx_a.has_changed().unwrap());
            let latest_a = rx_a.borrow_and_update().1;
            session_a.sync_custom_bounds_from_prefs(latest_a);
            let tel_a_after = session_a.telemetry_snapshot();
            assert_eq!(tel_a_after[6], 120);
            assert_eq!(tel_a_after[8], 6);
            assert_eq!(tel_a_after[15], 0);
            assert_eq!(tel_a_after[16], 0);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(all(test, feature = "host-runtime"))]
fn test_frame(sequence: u64, random_access: bool) -> Frame {
    let data = if random_access {
        vec![0, 0, 1, 103, 1, 0, 0, 1, 104, 1, 0, 0, 1, 101, 1]
    } else {
        vec![1]
    };
    Frame {
        sequence,
        capture_us: 0,
        random_access,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: VideoFormat = VideoFormat {
        epoch: 5,
        codec: Codec::Hevc,
        width: 1920,
        height: 1080,
        rotation: 0,
    };

    #[test]
    fn video_uses_kotlin_metadata_order_and_bounds_the_copy() {
        let event = || Event::video(FORMAT, 81, 900, true, vec![1, 2, 3]);
        let mut meta = [0; 8];
        let mut dst = [0; 4];
        assert_eq!(event().copy_to(&mut dst, &mut meta), Ok(VIDEO_FRAME));
        assert_eq!(meta, [5, 81, 900, 1, 2, 1920, 1080, 3]);
        assert_eq!(dst, [1, 2, 3, 0]);
        assert_eq!(event().copy_to(&mut dst[..2], &mut meta), Err(3));
        assert_eq!(dst, [1, 2, 3, 0]);
    }

    #[cfg(feature = "host-runtime")]
    #[test]
    fn byte_limit_drops_dependent_video_without_losing_format() {
        let mut mailbox = Mailbox::default();
        mailbox.reset_video(FORMAT);
        let mut key = test_frame(1, true);
        key.data.resize(VIDEO_BYTES / 2, 1);
        assert!(!mailbox.push_video(
            VideoFormat {
                codec: Codec::H264,
                ..FORMAT
            },
            key
        ));
        let mut delta = test_frame(2, false);
        delta.data.resize(VIDEO_BYTES / 2, 1);
        assert!(!mailbox.push_video(
            VideoFormat {
                codec: Codec::H264,
                ..FORMAT
            },
            delta
        ));
        assert!(mailbox.push_video(
            VideoFormat {
                codec: Codec::H264,
                ..FORMAT
            },
            test_frame(3, false)
        ));
        assert_eq!(mailbox.events.len(), 1);
        assert_eq!(mailbox.events.front().unwrap().code, EPOCH_RESET);
    }

    #[cfg(feature = "host-runtime")]
    #[test]
    fn backpressure_discards_a_broken_chain_and_resumes_at_newest_keyframe() {
        let mut queue = Mailbox::default();
        let format = VideoFormat {
            codec: Codec::H264,
            ..FORMAT
        };
        queue.reset_video(format);
        assert!(!queue.push_video(format, test_frame(1, false)));
        assert!(!queue.push_video(format, test_frame(2, true)));
        for seq in 3..=9 {
            assert!(!queue.push_video(format, test_frame(seq, false)));
        }
        assert!(queue.push_video(format, test_frame(10, false)));
        assert!(!queue.push_video(format, test_frame(11, false)));
        assert!(!queue.push_video(format, test_frame(12, true)));
        assert!(!queue.push_video(format, test_frame(13, false)));
        assert!(!queue.push_video(format, test_frame(14, true)));
        assert_eq!(queue.events.len(), 2);
        assert_eq!(queue.events[0].code, EPOCH_RESET);
        assert_eq!(queue.events[1].meta[1], 14);
    }

    #[cfg(feature = "host-runtime")]
    #[test]
    fn video_reset_discards_old_epochs_without_consuming_audio_reset() {
        let mut queue = Mailbox::default();
        let format = VideoFormat {
            codec: Codec::H264,
            ..FORMAT
        };
        queue.reset_video(format);
        assert!(!queue.push_video(format, test_frame(1, true)));
        queue.push_audio(Event::reset(AUDIO_RESET, [0; 8]));
        queue.reset_video(VideoFormat { epoch: 6, ..FORMAT });
        queue.reset_video(format);
        assert!(!queue.push_video(format, test_frame(2, true)));
        assert!(!queue.push_video(format, test_frame(3, false)));
        assert_eq!(queue.events.len(), 2);
        assert_eq!(queue.events[0].code, AUDIO_RESET);
        assert_eq!(queue.events[1].meta, [6, 0, 0, 0, 2, 1920, 1080, 0]);
    }
}
