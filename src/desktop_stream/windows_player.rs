use std::{
    collections::{BTreeMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::EndpointAddr;
use miocube_windows_media::{
    HardwareFrameEvidence, HardwareSessionInfo, HwBackend, is_device_lost,
};
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    native_client::{ClientError, NativeClient},
    path_selection::MemberPathKind,
    windows_service::user_bridge::{
        ProxyViewerInput, ProxyViewerVideo, UserControlClient, UserViewerClient,
        UserViewerOpenFailure,
    },
};

use super::{
    Codec, DisplayTopology, Frame, HostDisplayMode, KeyframeReason, PlaybackStatus, StreamIssue,
    StreamSettings, Viewer, ViewerEvent, ViewerInput, ViewerInputIntent, ViewerMediaEvent,
    ViewerPhase, ViewerVideo, interrupted, retry_open, stream_issue_from_error,
    viewer_input::HeldControls,
    viewer_prefs::{ViewerPrefs, ViewerPrefsPatch, ViewerPrefsStore},
    windows_audio_player::{self, ViewerAudioControls, ViewerAudioSource},
    windows_evidence::{
        DecodePoint, Sample, Timeline, attempt_directory, hardware_session, micros, write_json,
    },
    windows_media::{WindowsMedia, stream_codec},
    windows_view::{BgraFrame, ViewerInputSuspension, ViewerWindow, WindowSignal},
};

#[derive(Clone, Copy)]
enum ViewerOpenSource<'a> {
    Direct(&'a NativeClient),
    ServicePipe {
        pipe_name: &'a str,
        control: &'a UserControlClient,
    },
}

impl ViewerOpenSource<'_> {
    async fn open(
        self,
        target: EndpointAddr,
        settings: StreamSettings,
        intent: ViewerInputIntent,
    ) -> Result<ActiveViewer, ClientError> {
        match self {
            Self::Direct(client) => client
                .open_desktop_stream_with_input_intent_at(target, settings, intent)
                .await
                .map(ActiveViewer::Direct),
            Self::ServicePipe { pipe_name, control } => {
                UserViewerClient::open_named_pipe_with_intent(
                    pipe_name,
                    control.service_name(),
                    target.id.to_string(),
                    settings,
                    intent,
                )
                .await
                .map(ActiveViewer::Proxy)
                .map_err(proxy_open_failure_to_client_error)
            }
        }
    }
}

fn viewer_event_allowed(intent: ViewerInputIntent, event: &ViewerEvent) -> bool {
    intent == ViewerInputIntent::Interactive
        || matches!(
            event,
            ViewerEvent::Presented { .. }
                | ViewerEvent::KeepAlive
                | ViewerEvent::RequestKeyframe { .. }
        )
}

enum ActiveViewer {
    Direct(Viewer),
    Proxy(UserViewerClient),
}

enum ActiveViewerVideo {
    Direct(ViewerVideo),
    Proxy(ProxyViewerVideo),
}

enum ActiveViewerInput {
    Direct(ViewerInput),
    Proxy(ProxyViewerInput),
}

enum RouteMonitor {
    Direct(Option<super::DesktopPathMonitor>),
    Proxy(watch::Receiver<Option<(MemberPathKind, Option<u64>)>>),
}

impl ActiveViewer {
    fn codec(&self) -> Codec {
        match self {
            Self::Direct(v) => v.codec(),
            Self::Proxy(p) => p.info().codec,
        }
    }

    fn encoder_name(&self) -> Option<&str> {
        match self {
            Self::Direct(v) => v.encoder_name(),
            Self::Proxy(p) => p.info().encoder_name.as_deref(),
        }
    }

    fn displays(&self) -> &DisplayTopology {
        match self {
            Self::Direct(v) => v.displays(),
            Self::Proxy(p) => &p.info().displays,
        }
    }

    fn supported_codecs(&self) -> &[Codec] {
        match self {
            Self::Direct(v) => &v.ready().supported_codecs,
            Self::Proxy(p) => &p.info().supported_codecs,
        }
    }

    fn media_epoch(&self) -> u64 {
        match self {
            Self::Direct(v) => v.media_epoch(),
            Self::Proxy(p) => p.info().media_epoch,
        }
    }

    fn frame_size(&self) -> (u32, u32) {
        match self {
            Self::Direct(v) => v.frame_size(),
            Self::Proxy(p) => p.info().frame_size,
        }
    }

    fn direct_transport(&self) -> Option<crate::native_member_services::ServiceTransport> {
        match self {
            Self::Direct(v) => Some(v.transport.clone()),
            Self::Proxy(_) => None,
        }
    }

    fn into_parts(
        self,
    ) -> (
        ActiveViewerVideo,
        ActiveViewerInput,
        ViewerAudioSource,
        RouteMonitor,
    ) {
        match self {
            Self::Direct(v) => {
                let monitor = v.path_monitor.clone();
                let (video, input, audio) = v.into_parts_with_audio();
                (
                    ActiveViewerVideo::Direct(video),
                    ActiveViewerInput::Direct(input),
                    ViewerAudioSource::Direct(audio),
                    RouteMonitor::Direct(monitor),
                )
            }
            Self::Proxy(p) => {
                let (video, input, audio, route_rx) = p.into_parts();
                (
                    ActiveViewerVideo::Proxy(video),
                    ActiveViewerInput::Proxy(input),
                    ViewerAudioSource::Proxy(audio),
                    RouteMonitor::Proxy(route_rx),
                )
            }
        }
    }
}

impl ActiveViewerVideo {
    async fn next_event(&mut self) -> io::Result<ViewerMediaEvent> {
        match self {
            Self::Direct(v) => v.next_event().await,
            Self::Proxy(p) => p.next_event().await,
        }
    }
}

impl ActiveViewerInput {
    async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        match self {
            Self::Direct(i) => i.send(event).await,
            Self::Proxy(p) => p.send(event).await,
        }
    }

    async fn update_settings(&mut self, settings: StreamSettings) -> io::Result<()> {
        match self {
            Self::Direct(i) => i.update_settings(settings).await,
            Self::Proxy(p) => p.update_settings(settings).await,
        }
    }

    async fn set_audio_enabled(&mut self, enabled: bool) -> io::Result<()> {
        match self {
            Self::Direct(i) => i.set_audio_enabled(enabled).await,
            Self::Proxy(p) => p.set_audio_enabled(enabled).await,
        }
    }

    async fn request_keyframe(
        &mut self,
        media_epoch: u64,
        reason: KeyframeReason,
    ) -> io::Result<()> {
        match self {
            Self::Direct(i) => i.request_keyframe(media_epoch, reason).await,
            Self::Proxy(p) => p.request_keyframe(media_epoch, reason).await,
        }
    }

    async fn release_and_finish(&mut self, held: &HeldControls) -> io::Result<()> {
        match self {
            Self::Direct(i) => i.release_and_finish(held).await,
            Self::Proxy(p) => p.release_and_finish(held).await,
        }
    }
}

fn proxy_open_failure_to_client_error(err: UserViewerOpenFailure) -> ClientError {
    match err.issue {
        Some(StreamIssue::Interrupted) => {
            Box::new(io::Error::new(io::ErrorKind::ConnectionReset, err.message))
        }
        Some(StreamIssue::Connection) | None if err.retryable => {
            Box::new(io::Error::new(io::ErrorKind::ConnectionReset, err.message))
        }
        Some(issue) => Box::new(crate::desktop_stream::issue_to_io(issue, err.message)),
        None => Box::new(crate::desktop_stream::issue_to_io(
            StreamIssue::Connection,
            err.message,
        )),
    }
}

const RECOVERY_BUDGET: Duration = Duration::from_secs(8);
const CONTROL_BUDGET: Duration = Duration::from_millis(600);
const MAX_DECODE_TIMINGS: usize = 64;

/// Maximum interval between visible presents while draining a decode backlog.
/// Normal frames (when the mailbox has no newer frame queued) present immediately
/// with zero artificial throttle; during a burst backlog, intermediate frames
/// run `decode_only` up to `10 ms` (< 1 60Hz VBlank) so 68-120 FPS -> 60 Hz VSync
/// streams stay at full 60 FPS instead of stair-stepping down to 20-30 FPS.
const CATCH_UP_PRESENT_MAX_INTERVAL: Duration = Duration::from_millis(10);

fn should_skip_present_for_catch_up(
    mailbox_catch_up: bool,
    last_present_at: Option<Instant>,
    now: Instant,
) -> bool {
    mailbox_catch_up
        && last_present_at.is_some_and(|at| {
            now.saturating_duration_since(at) < CATCH_UP_PRESENT_MAX_INTERVAL
        })
}
/// Upper bound on queued encoded frames in `DecodeMailbox` before requesting
/// a recovery keyframe (prevents unbounded growth during GPU hangs while
/// allowing smooth 120 FPS -> 60 Hz VSync catch-up without stalling `receive`).
const MAX_DECODE_QUEUE_FRAMES: usize = 64;
const MAX_DECODE_QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Frames older than 150ms fast-forward via `decode_only` instead of dropping
/// the GOP; only genuinely stalled frames (>= 500ms) trigger `require_keyframe`
/// + `DecoderError` PLI so brief GPU/reopen hiccups never trigger IDR storms.
const DECODE_FAST_FORWARD_AGE: Duration = Duration::from_millis(150);
const MAX_DECODE_AGE: Duration = Duration::from_millis(500);

/// Imperative viewer commands dispatched out-of-band from host UI (e.g. NSH panel).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerCommand {
    SendCtrlAltDel,
}

/// Legacy CPU-readback decoder trait kept for API compatibility with offline probes.
pub trait WindowsVideoDecoder {
    fn hardware_session(&self) -> &HardwareSessionInfo;
    fn decode(&mut self, frame: Frame) -> io::Result<Vec<DecodedPicture>>;
}

/// Legacy CPU-readback decoded frame container.
pub struct DecodedPicture {
    pub pixels: BgraFrame,
    pub hardware: HardwareFrameEvidence,
}

/// Metadata for a single frame decoded and presented directly on the GPU.
pub struct PresentedPicture {
    pub sequence: u64,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub presented: bool,
    pub present_us: u32,
    pub hardware: HardwareFrameEvidence,
}

/// GPU-side D3D11 Flip-Model presenter that shares its D3D11VA device with every
/// hardware decoder created from it.
pub trait WindowsVideoPresenter: Send + 'static {
    type Decoder: WindowsZeroCopyDecoder<Self> + 'static;

    fn open_decoder(&self, codec: Codec) -> io::Result<Self::Decoder>;
    fn resize(&mut self, width: u32, height: u32) -> io::Result<()>;
    fn set_expected_size(&mut self, width: u32, height: u32) -> io::Result<()>;
    fn retire_candidate(&mut self);
    fn present_candidate(&mut self, vsync: bool) -> io::Result<Option<u64>>;
    fn repaint(&mut self, vsync: bool) -> io::Result<()>;
    fn clear(&mut self, vsync: bool) -> io::Result<()>;
    fn recover(&mut self, width: u32, height: u32) -> io::Result<()>;
}

/// Zero-copy hardware decoder that outputs D3D11 texture-array NV12 frames directly
/// into the shared `WindowsVideoPresenter` without CPU readback.
pub trait WindowsZeroCopyDecoder<P: ?Sized> {
    /// Return true only if all references and pending presentation identities
    /// from the old generation have been invalidated.
    fn flush_epoch(&mut self, _presenter: &mut P) -> io::Result<bool> {
        Ok(false)
    }

    fn hardware_session(&self) -> &HardwareSessionInfo;
    fn decode_and_present(
        &mut self,
        presenter: &mut P,
        frame: Frame,
        vsync: bool,
    ) -> io::Result<Vec<PresentedPicture>>;
    /// Decode `frame` on the GPU and update the presenter's candidate without
    /// waiting on swap-chain VSync or calling `Present`. Used when newer frames
    /// are already queued (e.g., 120 FPS stream on a 60 Hz VSync display) so
    /// inter-frame references stay intact while only the latest frame is shown.
    fn decode_only(&mut self, presenter: &mut P, frame: Frame)
    -> io::Result<Vec<PresentedPicture>>;
}

/// Watch until the user closes the window or access or hardware fails.
/// Uses the zero-copy D3D11 Flip-Model presenter pipeline with no CPU readback.
pub async fn play_windows_view<P: WindowsVideoPresenter>(
    client: &NativeClient,
    target: EndpointAddr,
    codec: Codec,
    title: &str,
    evidence_directory: Option<&Path>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    let prefs_store = ViewerPrefsStore::in_memory(ViewerPrefs {
        codec,
        ..ViewerPrefs::default()
    });
    let stop = CancellationToken::new();
    play(
        ViewerOpenSource::Direct(client),
        target,
        ViewerInputIntent::Interactive,
        prefs_store,
        stop,
        PlaybackStatus::default(),
        title,
        evidence_directory,
        false,
        None,
        None,
        open_presenter,
    )
    .await
}

pub(super) async fn play_windows_view_with_audio<P: WindowsVideoPresenter>(
    client: &NativeClient,
    sender: EndpointAddr,
    codec: Codec,
    title: &str,
    evidence_directory: Option<&Path>,
    audio_backend: Arc<HwBackend>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    let prefs_store = ViewerPrefsStore::in_memory(ViewerPrefs {
        codec,
        ..ViewerPrefs::default()
    });
    let stop = CancellationToken::new();
    play(
        ViewerOpenSource::Direct(client),
        sender,
        ViewerInputIntent::Interactive,
        prefs_store,
        stop,
        PlaybackStatus::default(),
        title,
        evidence_directory,
        false,
        Some(audio_backend),
        None,
        open_presenter,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn play_product<P: WindowsVideoPresenter>(
    client: &NativeClient,
    target: EndpointAddr,
    prefs_store: ViewerPrefsStore,
    stop: watch::Receiver<bool>,
    status: PlaybackStatus,
    audio_backend: Arc<HwBackend>,
    commands: Option<mpsc::UnboundedReceiver<ViewerCommand>>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    play_product_with_source(
        ViewerOpenSource::Direct(client),
        target,
        ViewerInputIntent::Interactive,
        prefs_store,
        stop,
        status,
        audio_backend,
        commands,
        open_presenter,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn play_product_via_service_pipe<P: WindowsVideoPresenter>(
    pipe_name: &str,
    control: &UserControlClient,
    target: EndpointAddr,
    prefs_store: ViewerPrefsStore,
    stop: watch::Receiver<bool>,
    status: PlaybackStatus,
    audio_backend: Arc<HwBackend>,
    commands: Option<mpsc::UnboundedReceiver<ViewerCommand>>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    play_product_with_source(
        ViewerOpenSource::ServicePipe { pipe_name, control },
        target,
        ViewerInputIntent::Interactive,
        prefs_store,
        stop,
        status,
        audio_backend,
        commands,
        open_presenter,
    )
    .await
}

impl WindowsMedia {
    pub async fn run_viewer_with_intent(
        &self,
        client: &NativeClient,
        peer: iroh::EndpointId,
        intent: ViewerInputIntent,
        prefs: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
        commands: mpsc::UnboundedReceiver<ViewerCommand>,
    ) -> Result<(), ClientError> {
        self.run_viewer_on_source(
            ViewerOpenSource::Direct(client),
            peer,
            intent,
            prefs,
            stop,
            status,
            commands,
        )
        .await
    }

    pub async fn run_viewer_via_service_pipe_with_intent(
        &self,
        pipe_name: &str,
        control: &UserControlClient,
        peer: iroh::EndpointId,
        intent: ViewerInputIntent,
        prefs: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
        commands: mpsc::UnboundedReceiver<ViewerCommand>,
    ) -> Result<(), ClientError> {
        self.run_viewer_on_source(
            ViewerOpenSource::ServicePipe { pipe_name, control },
            peer,
            intent,
            prefs,
            stop,
            status,
            commands,
        )
        .await
    }

    async fn run_viewer_on_source(
        &self,
        source: ViewerOpenSource<'_>,
        peer: iroh::EndpointId,
        intent: ViewerInputIntent,
        prefs: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
        commands: mpsc::UnboundedReceiver<ViewerCommand>,
    ) -> Result<(), ClientError> {
        let backend = self.backend();
        play_product_with_source(
            source,
            EndpointAddr::new(peer),
            intent,
            prefs,
            stop,
            status,
            self.backend(),
            Some(commands),
            move |hwnd, width, height| backend.open_presenter(hwnd, width, height),
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn play_product_with_source<P: WindowsVideoPresenter>(
    source: ViewerOpenSource<'_>,
    target: EndpointAddr,
    intent: ViewerInputIntent,
    prefs_store: ViewerPrefsStore,
    mut stop: watch::Receiver<bool>,
    status: PlaybackStatus,
    audio_backend: Arc<HwBackend>,
    commands: Option<mpsc::UnboundedReceiver<ViewerCommand>>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    let stop_token = match source {
        ViewerOpenSource::Direct(_) => CancellationToken::new(),
        ViewerOpenSource::ServicePipe { control, .. } => control.session_cancellation(),
    };
    let cancel_task = {
        let stop_token = stop_token.clone();
        tokio::spawn(async move {
            loop {
                if *stop.borrow() || stop.changed().await.is_err() {
                    stop_token.cancel();
                    break;
                }
            }
        })
    };
    let result = play(
        source,
        target,
        intent,
        prefs_store,
        stop_token,
        status.clone(),
        match intent {
            ViewerInputIntent::Interactive => "MioCube — 桌面串流",
            ViewerInputIntent::ViewOnly => "MioCube — 桌面串流（仅观看）",
        },
        None,
        true,
        Some(audio_backend),
        commands,
        open_presenter,
    )
    .await;
    cancel_task.abort();
    status.transition(
        ViewerPhase::Closed,
        None,
        result.as_ref().err().map(stream_issue_from_error),
    );
    result
}

fn window_prefs(mut prefs: ViewerPrefs, intent: ViewerInputIntent) -> ViewerPrefs {
    if intent == ViewerInputIntent::ViewOnly {
        // Never install the immersive keyboard hook for a notification viewer.
        prefs.immersive_keys = false;
    }
    prefs
}

#[allow(clippy::too_many_arguments)]
async fn play<P: WindowsVideoPresenter>(
    source: ViewerOpenSource<'_>,
    target: EndpointAddr,
    intent: ViewerInputIntent,
    prefs_store: ViewerPrefsStore,
    stop_viewer: CancellationToken,
    status: PlaybackStatus,
    title: &str,
    evidence_directory: Option<&Path>,
    product: bool,
    audio_backend: Option<Arc<HwBackend>>,
    mut commands: Option<mpsc::UnboundedReceiver<ViewerCommand>>,
    open_presenter: impl Fn(isize, u32, u32) -> io::Result<P> + Send + Sync + 'static,
) -> Result<(), ClientError> {
    if let Some(directory) = evidence_directory {
        fs::create_dir(directory)?;
    }
    if stop_viewer.is_cancelled() {
        return Ok(());
    }
    let watch_started = Instant::now();
    let interactive = intent == ViewerInputIntent::Interactive;
    let suspension = match (intent, source) {
        (ViewerInputIntent::ViewOnly, _) => None,
        (ViewerInputIntent::Interactive, ViewerOpenSource::Direct(client)) if product => {
            let peer = p2panda_core::VerifyingKey::from_bytes(target.id.as_bytes())?;
            let runtime = client.runtime();
            tokio::select! {
                biased;
                _ = stop_viewer.cancelled() => return Ok(()),
                guard = runtime.desktop_input.suspend_for_stream(peer) => {
                    Some(ViewerInputSuspension::Direct { _guard: guard })
                }
            }
        }
        (_, ViewerOpenSource::ServicePipe { control, .. }) => {
            tokio::select! {
                biased;
                _ = stop_viewer.cancelled() => return Ok(()),
                lease = control.acquire_viewer_input(*target.id.as_bytes()) => {
                    Some(ViewerInputSuspension::Service { _lease: lease? })
                }
            }
        }
        (_, ViewerOpenSource::Direct(_)) => None,
    };
    if stop_viewer.is_cancelled() {
        return Ok(());
    }

    let mut prefs_rx = prefs_store.subscribe();
    let (initial_rev, initial_prefs) = *prefs_rx.borrow_and_update();
    let vsync_flag = Arc::new(AtomicBool::new(initial_prefs.vsync));
    let audio_controls = ViewerAudioControls::from_prefs(initial_prefs);
    status.set_audio_prefs(
        initial_prefs.audio_enabled,
        initial_prefs.audio_volume_percent,
    );

    let title = title.to_owned();
    let playback = status.clone();
    let open_presenter = Arc::new(open_presenter);
    let open = open_presenter.clone();
    let opening_stop = stop_viewer.clone();
    let opening = tokio::task::spawn_blocking(move || -> Result<_, ClientError> {
        let (window, signals) = ViewerWindow::spawn(
            &title,
            playback,
            window_prefs(initial_prefs, intent),
            product && interactive,
            suspension,
        )
        .map_err(|error| {
            eprintln!("Windows desktop viewer could not open: {error}");
            super::RemoteIssue(StreamIssue::Window, "could not open desktop viewer window")
        })?;
        if opening_stop.is_cancelled() || window.closed().is_cancelled() {
            return Ok(None);
        }
        let (w, h) = window.client_size();
        let mut presenter = open(window.hwnd(), w.max(1), h.max(1))?;
        if !opening_stop.is_cancelled() && !window.closed().is_cancelled() {
            presenter.clear(initial_prefs.vsync)?;
            Ok(Some((window, signals, presenter)))
        } else {
            Ok(None)
        }
    });
    let opened = tokio::select! {
        biased;
        _ = stop_viewer.cancelled() => return Ok(()),
        result = opening => result.map_err(io::Error::other)??,
    };
    let Some((window, mut signals, first_presenter)) = opened else {
        return Ok(());
    };
    let closed = window.closed();
    let hwnd = window.hwnd();
    let mut presenter = Some(first_presenter);

    let (mut generation, _) = window.next_generation()?;
    let mut deadline = watch_started + crate::connection_budget::DEFAULT;
    let mut phase = ViewerPhase::Connecting;
    let mut retrying = false;
    let mut ever_presented = false;
    let mut issue = None;
    let monitor = window.monitor_size();
    let mut preferences = ViewerPreferenceConsumer {
        last_rev: initial_rev,
        last_prefs: initial_prefs,
        settings: session_settings(initial_prefs, monitor),
        monitor,
        vsync: &vsync_flag,
        apply_audio: &|prefs| audio_controls.apply_prefs(prefs),
        status: &status,
        set_window: &|prefs| window.set_prefs(window_prefs(prefs, intent)),
    };

    let result = 'watch: loop {
        let requested_codec = preferences.settings.codec;
        status.transition(phase, Some(requested_codec), issue.take());
        let dial_target = &target;
        let dial_settings = preferences.settings;
        let attempt = async move {
            if retrying {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            // The watch lifetime owns the intent; no recovery path renegotiates it.
            source
                .open(dial_target.clone(), dial_settings, intent)
                .await
        };
        let open = async move {
            if product || phase == ViewerPhase::Connecting {
                tokio::time::timeout_at(deadline, attempt).await?
            } else {
                attempt.await
            }
        };
        tokio::pin!(open);
        let viewer = loop {
            let change = tokio::select! {
                biased;
                _ = closed.cancelled() => break 'watch Ok(()),
                _ = stop_viewer.cancelled() => break 'watch Ok(()),
                changed = prefs_rx.changed() => {
                    if changed.is_err() {
                        break 'watch Ok(());
                    }
                    let snapshot = *prefs_rx.borrow_and_update();
                    ViewerPreferenceChange::Saved(snapshot, PrefsSource::Viewer)
                }
                signal = signals.recv() => {
                    let Some(signal) = signal else {
                        break 'watch Ok(());
                    };
                    match signal {
                        WindowSignal::UpdatePrefs(patch) => {
                            ViewerPreferenceChange::apply_patch_or_in_memory(
                                &prefs_store,
                                patch,
                                PrefsSource::Viewer,
                            )
                            .await
                        }
                        WindowSignal::SelectDisplay(id) => {
                            ViewerPreferenceChange::select_display_or_in_memory(
                                &prefs_store,
                                id,
                                PrefsSource::Viewer,
                            )
                            .await
                        }
                        WindowSignal::ClientMonitor { width, height } => {
                            ViewerPreferenceChange::Monitor(width, height)
                        }
                        WindowSignal::Resized { width, height } => {
                            let mut idle = presenter.take();
                            let vsync = vsync_flag.load(Ordering::Acquire);
                            presenter = tokio::task::spawn_blocking(move || {
                                resize_idle_presenter(&mut idle, width, height, vsync, ever_presented);
                                idle
                            }).await.map_err(io::Error::other)?;
                            continue;
                        }
                        WindowSignal::Input { .. } | WindowSignal::Focus(_) | WindowSignal::Visibility(_) | WindowSignal::Pointer(_) | WindowSignal::SendCtrlAltDel => continue,
                    }
                }
                cmd = async {
                    match commands.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if cmd.is_none() {
                        commands = None;
                    }
                    continue;
                }
                result = &mut open => match result {
                    Ok(viewer) => break viewer,
                    Err(error) => {
                        let switch_handoff_busy = phase == ViewerPhase::Switching
                            && stream_issue_from_error(&error) == StreamIssue::Busy;
                        let can_retry = (retry_open(&error) || switch_handoff_busy)
                            && ((!product && phase != ViewerPhase::Connecting)
                                || Instant::now() < deadline);
                        if !can_retry {
                            break 'watch Err(error);
                        }
                        retrying = true;
                        continue 'watch;
                    }
                },
            };
            let action = preferences.apply(change, PrefsPhase::Opening);
            if action == PrefsAction::Redial {
                phase = ViewerPhase::Switching;
                issue = None;
                retrying = false;
                deadline = Instant::now() + RECOVERY_BUDGET;
                continue 'watch;
            }
        };

        let negotiated_codec = viewer.codec();
        preferences.sync_negotiated_codec(negotiated_codec);

        let active_presenter = match presenter.take() {
            Some(p) => p,
            None => {
                let (w, h) = window.client_size();
                let open = open_presenter.clone();
                tokio::task::spawn_blocking(move || open(hwnd, w.max(1), h.max(1)))
                    .await
                    .map_err(io::Error::other)??
            }
        };

        if product {
            status.ready(
                negotiated_codec,
                viewer.encoder_name().map(str::to_owned),
                viewer.frame_size(),
            );
        }
        status.displays(viewer.displays().clone());
        status.set_supported_codecs(viewer.supported_codecs().to_vec());
        let evidence = evidence_directory
            .map(|directory| attempt_directory(directory, generation))
            .transpose()?
            .map(|directory| AttemptEvidence {
                directory,
                codec: negotiated_codec,
                watch_started,
            });
        if let (Some(evidence), Some(transport)) = (&evidence, viewer.direct_transport()) {
            let path = transport.status();
            write_json(
                &evidence.directory.join("member-stream.json"),
                &json!({
                    "opened_us": micros(watch_started.elapsed()),
                    "connection": path["connection"],
                    "stream": path["stream"],
                    "initial_data_path": path["initial_data_path"],
                }),
            )?;
        }
        let mut presented = false;
        let (session, returned_presenter) = play_attempt(
            viewer,
            active_presenter,
            &mut preferences,
            &window,
            &mut signals,
            &mut generation,
            evidence,
            &prefs_store,
            &mut prefs_rx,
            &vsync_flag,
            &audio_controls,
            audio_backend.as_ref(),
            &mut commands,
            &stop_viewer,
            &status,
            product,
            intent,
            &mut presented,
        )
        .await;
        presenter = returned_presenter;
        ever_presented |= presented;
        match session {
            Ok(End::Closed) => break Ok(()),
            Err(AttemptError::Stream(error)) if interrupted(&error) => {
                phase = ViewerPhase::Reconnecting;
                issue = Some(StreamIssue::Interrupted);
                retrying = true;
                if presented {
                    deadline = Instant::now() + RECOVERY_BUDGET;
                }
            }
            Err(AttemptError::Stream(error) | AttemptError::Local(error)) => {
                break Err(error.into());
            }
        }
    };
    let finish = tokio::task::spawn_blocking(move || {
        drop(presenter);
        window.join()
    })
    .await
    .map_err(io::Error::other)?
    .map_err(|error| {
        eprintln!("Windows desktop viewer closed: {error}");
        Box::new(super::RemoteIssue(
            StreamIssue::Window,
            "Windows desktop viewer failed",
        )) as ClientError
    });
    result.and(finish)
}

/// Per-session settings: persisted prefs (including the picked host display) and,
/// only for host `UseClient` mode, the viewer monitor's physical resolution.
fn session_settings(prefs: ViewerPrefs, monitor: Option<(u32, u32)>) -> StreamSettings {
    let mut settings = prefs.stream_settings();
    settings.client_monitor_size = (settings.host_display_mode == HostDisplayMode::UseClient)
        .then_some(monitor)
        .flatten();
    settings
}

/// A store revision names a complete snapshot, regardless of which field its writer edited.
struct ViewerPreferenceConsumer<'a> {
    last_rev: u64,
    last_prefs: ViewerPrefs,
    settings: StreamSettings,
    monitor: Option<(u32, u32)>,
    vsync: &'a AtomicBool,
    apply_audio: &'a (dyn Fn(ViewerPrefs) + Sync),
    status: &'a PlaybackStatus,
    set_window: &'a (dyn Fn(ViewerPrefs) + Sync),
}

enum ViewerPreferenceChange {
    Saved((u64, ViewerPrefs), PrefsSource),
    InMemoryPatch(ViewerPrefsPatch, PrefsSource),
    Monitor(u32, u32),
}

impl ViewerPreferenceChange {
    async fn apply_patch_or_in_memory(
        store: &ViewerPrefsStore,
        patch: ViewerPrefsPatch,
        source: PrefsSource,
    ) -> Self {
        match store.apply_patch_async(patch).await {
            Ok(snapshot) => Self::Saved(snapshot, source),
            Err(error) => {
                eprintln!(
                    "MioCube viewer prefs save failed for {patch:?} (applying in-memory only): {error}"
                );
                Self::InMemoryPatch(patch, source)
            }
        }
    }

    async fn adopt_display(
        store: &ViewerPrefsStore,
        expected: Option<u32>,
        id: u32,
        available: Vec<u32>,
    ) -> io::Result<Self> {
        let saved = store.adopt_display(expected, id, available).await?;
        let source = if saved.1.display_id == Some(id) {
            PrefsSource::HostTopology
        } else {
            PrefsSource::Viewer
        };
        Ok(Self::Saved(saved, source))
    }

    async fn adopt_display_or_in_memory(
        store: &ViewerPrefsStore,
        expected: Option<u32>,
        id: u32,
        available: Vec<u32>,
    ) -> Self {
        match Self::adopt_display(store, expected, id, available).await {
            Ok(change) => change,
            Err(error) => {
                eprintln!(
                    "MioCube viewer prefs save failed while adopting host display {id} (applying in-memory only): {error}"
                );
                Self::InMemoryPatch(
                    ViewerPrefsPatch::DisplayId(Some(id)),
                    PrefsSource::HostTopology,
                )
            }
        }
    }

    async fn select_display_or_in_memory(
        store: &ViewerPrefsStore,
        id: u32,
        source: PrefsSource,
    ) -> Self {
        Self::apply_patch_or_in_memory(store, ViewerPrefsPatch::DisplayId(Some(id)), source).await
    }
}

enum PrefsSource {
    Viewer,
    HostTopology,
}

enum PrefsPhase<'a> {
    Opening,
    Playing(&'a mut DisplayAdoptionGuard),
}

#[derive(Debug, PartialEq, Eq)]
enum PrefsAction {
    None,
    Redial,
    SetAudioEnabled(bool),
    UpdateSettings { codec_changed: bool },
}

impl ViewerPreferenceConsumer<'_> {
    /// Align the in-session baseline codec with the host-negotiated codec
    /// without mutating persisted disk preferences.
    fn sync_negotiated_codec(&mut self, codec: Codec) {
        self.settings.codec = codec;
    }

    fn apply(&mut self, change: ViewerPreferenceChange, phase: PrefsPhase<'_>) -> PrefsAction {
        match change {
            ViewerPreferenceChange::Saved(snapshot, source) => {
                self.consume(snapshot, source, phase)
            }
            ViewerPreferenceChange::InMemoryPatch(patch, source) => {
                self.consume_in_memory_patch(patch, source, phase)
            }
            ViewerPreferenceChange::Monitor(width, height) => {
                self.set_monitor((width, height), phase)
            }
        }
    }

    fn consume(
        &mut self,
        (rev, prefs): (u64, ViewerPrefs),
        source: PrefsSource,
        phase: PrefsPhase<'_>,
    ) -> PrefsAction {
        if rev <= self.last_rev {
            return PrefsAction::None;
        }
        let action = self.apply_prefs(prefs, source, phase);
        self.last_rev = rev;
        action
    }

    fn consume_in_memory_patch(
        &mut self,
        patch: ViewerPrefsPatch,
        source: PrefsSource,
        phase: PrefsPhase<'_>,
    ) -> PrefsAction {
        let mut next_prefs = self.last_prefs;
        patch.apply(&mut next_prefs);
        next_prefs = next_prefs.normalized();
        self.apply_prefs(next_prefs, source, phase)
    }

    fn apply_prefs(
        &mut self,
        prefs: ViewerPrefs,
        source: PrefsSource,
        phase: PrefsPhase<'_>,
    ) -> PrefsAction {
        self.vsync.store(prefs.vsync, Ordering::Release);
        (self.apply_audio)(prefs);
        self.status
            .set_audio_prefs(prefs.audio_enabled, prefs.audio_volume_percent);
        (self.set_window)(prefs);

        if matches!(source, PrefsSource::HostTopology) {
            // The host already selected this display. Other merged fields still need comparison.
            self.settings.display_id = prefs.display_id;
        }
        let mut next = session_settings(prefs, self.monitor);
        if prefs.codec == self.last_prefs.codec {
            // When the user edited an unrelated preference (e.g. OSD, orb position,
            // bitrate, FPS, or VSync) after the host downgraded the codec, preserve
            // the live negotiated codec rather than re-requesting the unsupported one.
            next.codec = self.settings.codec;
        }
        self.last_prefs = prefs;
        self.transition(next, phase)
    }

    fn set_monitor(&mut self, size: (u32, u32), phase: PrefsPhase<'_>) -> PrefsAction {
        self.monitor = Some(size);
        let mut next = self.settings;
        if next.host_display_mode == HostDisplayMode::UseClient {
            next.client_monitor_size = self.monitor;
        }
        self.transition(next, phase)
    }

    fn transition(&mut self, next: StreamSettings, phase: PrefsPhase<'_>) -> PrefsAction {
        let previous = std::mem::replace(&mut self.settings, next);
        if next == previous {
            return PrefsAction::None;
        }
        let PrefsPhase::Playing(display_guard) = phase else {
            return PrefsAction::Redial;
        };
        let audio_only = StreamSettings {
            audio_enabled: next.audio_enabled,
            ..previous
        };
        if next == audio_only {
            return PrefsAction::SetAudioEnabled(next.audio_enabled);
        }
        if previous.display_id != next.display_id
            && let Some(id) = next.display_id
        {
            display_guard.request(id, Instant::now());
        }
        PrefsAction::UpdateSettings {
            codec_changed: previous.codec != next.codec,
        }
    }
}

enum End {
    Closed,
}

enum AttemptError {
    Stream(io::Error),
    Local(io::Error),
}

#[derive(Clone)]
struct AttemptEvidence {
    directory: PathBuf,
    codec: Codec,
    watch_started: Instant,
}

const DISPLAY_SWITCH_ADOPT_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
struct LatestHostDisplays {
    active_display_id: Option<u32>,
    display_ids: Vec<u32>,
}

/// Guards viewer-side adoption of `DisplaysUpdated` against reverting an
/// in-flight `SelectDisplay` request with a stale topology notification.
#[derive(Default)]
struct DisplayAdoptionGuard {
    requested: Option<(u32, Instant)>,
    pending_host: Option<LatestHostDisplays>,
}

impl DisplayAdoptionGuard {
    fn request(&mut self, display_id: u32, now: Instant) {
        self.requested = Some((display_id, now));
    }

    fn observe(&mut self, latest: LatestHostDisplays) {
        self.pending_host = Some(latest);
    }

    fn next_adoptable(&mut self, now: Instant) -> Option<LatestHostDisplays> {
        let latest = self.pending_host.as_ref()?;
        if let Some((requested_id, since)) = self.requested {
            let confirmed = latest.active_display_id == Some(requested_id);
            let disappeared =
                !latest.display_ids.is_empty() && !latest.display_ids.contains(&requested_id);
            let expired = now.saturating_duration_since(since) >= DISPLAY_SWITCH_ADOPT_GRACE;
            if confirmed || disappeared || expired {
                self.requested = None;
            } else {
                return None;
            }
        }
        self.pending_host.take()
    }
}

struct PendingReset {
    rotation: Option<super::Rotation>,
    generation: u64,
    epoch: u64,
    codec: Codec,
    expected_size: (u32, u32),
}

struct QueuedFrame {
    generation: u64,
    frame: Frame,
    received: Instant,
}

enum NextDecodeWork {
    ResetEpoch(PendingReset),
    Resize {
        width: u32,
        height: u32,
        has_pending_frames: bool,
    },
    Frame {
        generation: u64,
        frame: Frame,
        received: Instant,
        catch_up_only: bool,
    },
    Closed,
}

struct DecodeQueueState {
    closed: bool,
    codec: Codec,
    chain: super::ViewerGop,
    pending_reset: Option<PendingReset>,
    pending_resize: Option<(u32, u32)>,
    frames: VecDeque<QueuedFrame>,
    bytes: usize,
}

/// Non-blocking prioritized mailbox between the async `receive`/`send` tasks
/// and the blocking D3D11VA decode/present worker.
///
/// Prevents 60 Hz VSync `Present(1, 0)` blocking from stalling `receive` when
/// frames arrive at 120 FPS: `ResetEpoch` preempts and discards stale frames,
/// `Resize` coalesces to the latest dimensions, and intermediate burst frames
/// are marked `catch_up_only = true` so the worker decodes them without calling
/// `Present` and presents only the latest frame in the burst.
#[derive(Clone)]
struct DecodeMailbox {
    inner: Arc<(Mutex<DecodeQueueState>, Condvar)>,
}

impl DecodeMailbox {
    fn new(generation: u64, codec: Codec) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(DecodeQueueState {
                    closed: false,
                    codec,
                    chain: super::ViewerGop::new(generation),
                    pending_reset: None,
                    pending_resize: None,
                    frames: VecDeque::new(),
                    bytes: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    fn require_keyframe(&self, generation: u64, keep_queued_keyframe: bool) {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.chain.generation() != generation
            || (keep_queued_keyframe
                && state.frames.front().is_some_and(|queued| {
                    super::wire::validate_first(state.codec, &queued.frame).is_ok()
                }))
        {
            return;
        }
        state.frames.clear();
        state.bytes = 0;
        state.chain.reset(generation);
    }

    #[cfg(test)]
    fn push_reset(
        &self,
        generation: u64,
        epoch: u64,
        codec: Codec,
        expected_size: (u32, u32),
    ) -> bool {
        self.push_reset_with_rotation(None, generation, epoch, codec, expected_size)
    }

    fn push_reset_with_rotation(
        &self,
        rotation: Option<super::Rotation>,
        generation: u64,
        epoch: u64,
        codec: Codec,
        expected_size: (u32, u32),
    ) -> bool {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return false;
        }
        if !state.chain.reset(generation) {
            return true;
        }
        state.codec = codec;
        state.frames.clear();
        state.bytes = 0;
        state.pending_reset = Some(PendingReset {
            rotation,
            generation,
            epoch,
            codec,
            expected_size,
        });
        cv.notify_one();
        true
    }

    fn push_resize(&self, width: u32, height: u32) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        state.pending_resize = Some((width, height));
        cv.notify_one();
    }

    /// Enqueue a video frame without ever blocking `receive`.
    /// Returns `(accepted, overflowed)`.
    fn push_frame(&self, generation: u64, frame: Frame, received: Instant) -> (bool, bool) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return (false, false);
        }
        let codec = state.codec;
        let congested = state.frames.len() >= MAX_DECODE_QUEUE_FRAMES
            || state.bytes + frame.data.len() > MAX_DECODE_QUEUE_BYTES
            || state
                .frames
                .front()
                .is_some_and(|q| received.saturating_duration_since(q.received) >= MAX_DECODE_AGE);
        use super::VideoAdmission;
        match state.chain.admit(generation, codec, &frame, congested) {
            VideoAdmission::Ignore => return (true, false),
            VideoAdmission::Append => {}
            action => {
                state.frames.clear();
                state.bytes = 0;
                if action == VideoAdmission::Recover {
                    return (true, true);
                }
            }
        }
        state.bytes += frame.data.len();
        state.frames.push_back(QueuedFrame {
            generation,
            frame,
            received,
        });
        cv.notify_one();
        (true, false)
    }

    fn close(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.frames.clear();
        state.bytes = 0;
        cv.notify_all();
    }

    fn recv_blocking(&self) -> NextDecodeWork {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.closed {
                return NextDecodeWork::Closed;
            }
            if let Some(reset) = state.pending_reset.take() {
                return NextDecodeWork::ResetEpoch(reset);
            }
            if let Some((width, height)) = state.pending_resize.take() {
                return NextDecodeWork::Resize {
                    width,
                    height,
                    has_pending_frames: !state.frames.is_empty(),
                };
            }
            if let Some(queued) = state.frames.pop_front() {
                state.bytes -= queued.frame.data.len();
                let catch_up_only = !state.frames.is_empty() || state.pending_reset.is_some();
                return NextDecodeWork::Frame {
                    generation: queued.generation,
                    frame: queued.frame,
                    received: queued.received,
                    catch_up_only,
                };
            }
            state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[derive(Default)]
struct KeyframeRequestSlot {
    pending: Mutex<Option<(u64, KeyframeReason)>>,
    notify: tokio::sync::Notify,
}

impl KeyframeRequestSlot {
    fn put(&self, epoch: u64, reason: KeyframeReason) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_none_or(|(previous, _)| epoch > previous) {
            *pending = Some((epoch, reason));
            self.notify.notify_one();
        }
    }

    async fn recv(&self) -> (u64, KeyframeReason) {
        loop {
            if let Some(request) = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return request;
            }
            self.notify.notified().await;
        }
    }
}

struct CloseMailboxOnDrop(DecodeMailbox);

impl Drop for CloseMailboxOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Apply a window resize while no decode worker is active (connecting,
/// reconnecting, or switching). Drops the presenter on DXGI device loss so the
/// next attempt opens a fresh D3D11 device cleanly.
fn resize_idle_presenter<P: WindowsVideoPresenter>(
    presenter: &mut Option<P>,
    width: u32,
    height: u32,
    vsync: bool,
    ever_presented: bool,
) {
    let device_lost = if let Some(p) = presenter.as_mut() {
        match p.resize(width, height) {
            Ok(()) => {
                let paint_res = if ever_presented {
                    // Retain the last valid presented frame during switch/reconnect
                    // resizes rather than wiping the surface to black.
                    p.repaint(vsync)
                } else {
                    p.clear(vsync)
                };
                paint_res.err().is_some_and(|err| is_device_lost(&err))
            }
            Err(err) => is_device_lost(&err),
        }
    } else {
        false
    };
    if device_lost {
        *presenter = None;
    }
}

fn decoder_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264/d3d11va",
        Codec::Hevc => "hevc/d3d11va",
        Codec::Av1 => "av1/d3d11va",
    }
}

fn validate_decoder(codec: Codec, actual: Codec, name: &str, surface: &str) -> io::Result<()> {
    if actual != codec
        || name != decoder_name(codec)
        || !(surface == "d3d11" || surface.starts_with("d3d11/"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "desktop decoder is not the requested hardware implementation",
        ));
    }
    Ok(())
}

fn open_and_validate_decoder<P: WindowsVideoPresenter>(
    presenter: &P,
    codec: Codec,
    product: bool,
    status: &PlaybackStatus,
    stop: &CancellationToken,
) -> io::Result<P::Decoder> {
    let decoder = presenter.open_decoder(codec)?;
    if product {
        let info = decoder.hardware_session();
        validate_decoder(
            codec,
            stream_codec(info.codec),
            &info.implementation,
            &info.hardware_frame_format,
        )?;
        status.decoder(codec, &info.implementation, stop);
    }
    Ok(decoder)
}

// Verify that an Annex-B keyframe carries inline parameter sets (H.264 SPS/PPS;
// HEVC VPS/SPS/PPS) before its first IDR slice so a reused D3D11VA decoder can
// flush cleanly into a new epoch. In-band VUI/HRD parameter-set changes (such
// as seamless bitrate reopens) are handled natively by FFmpeg
// `h264_d3d11va`/`hevc_d3d11va` without comparing or copying header bytes; AV1
// still reopens on epoch reset.
fn has_parameter_sets(codec: Codec, frame: &Frame) -> bool {
    codec != Codec::Av1
        && frame.random_access
        && super::wire::validate_first(codec, frame).is_ok()
}

struct DecodeWorkerState {
    rotation: Option<super::Rotation>,
    check_headers: bool,
    active_codec: Codec,
    current_generation: u64,
    current_epoch: u64,
    expected_size: (u32, u32),
    last_client_size: (u32, u32),
    decode_timings: BTreeMap<u64, Instant>,
    first_input: Option<u64>,
    first_output: bool,
    /// Tracks whether the currently open hardware decoder has ever produced a
    /// valid frame. Unlike `first_output`, this is NOT cleared on `EpochReset`
    /// so back-to-back `EpochReset`s (e.g. 36ms apart) keep reusing D3D11VA
    /// instead of tearing down and recreating the hardware decoder.
    decoder_has_decoded_any: bool,
    skipped_present_in_burst: bool,
    last_catch_up: Option<(u64, Instant)>,
    last_present_at: Option<Instant>,
}

impl DecodeWorkerState {
    fn new(
        codec: Codec,
        generation: u64,
        epoch: u64,
        expected_size: (u32, u32),
        client_size: (u32, u32),
    ) -> Self {
        Self {
            rotation: None,
            check_headers: false,
            active_codec: codec,
            current_generation: generation,
            current_epoch: epoch,
            expected_size,
            last_client_size: client_size,
            decode_timings: BTreeMap::new(),
            first_input: None,
            first_output: true,
            decoder_has_decoded_any: false,
            skipped_present_in_burst: false,
            last_catch_up: None,
            last_present_at: None,
        }
    }

    fn accepts_visible_size(&self, width: u32, height: u32) -> bool {
        let (expected_w, expected_h) = self.expected_size;
        (width, height) == self.expected_size
            || (self.active_codec == Codec::Av1
                && width >= expected_w
                && height >= expected_h
                && width - expected_w < 64
                && height - expected_h < 64)
    }

    fn flush_candidate<P: WindowsVideoPresenter>(
        &mut self,
        presenter: &mut P,
        vsync: bool,
    ) -> io::Result<Option<(u64, Instant)>> {
        let Some((expected, started)) = self.last_catch_up.take() else {
            return Ok(None);
        };
        match presenter.present_candidate(vsync)? {
            Some(seq) if seq == expected => Ok(Some((seq, started))),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected presentation receipt",
            )),
            None => Ok(None),
        }
    }

    fn bootstrap_needs_reopen<P: WindowsVideoPresenter>(
        &mut self,
        frame: &Frame,
        presenter: &mut P,
        decoder: &mut Option<P::Decoder>,
    ) -> bool {
        if !std::mem::take(&mut self.check_headers) {
            // Mid-epoch IDR (or initial epoch) with unchanged `(active_codec, expected_size)`:
            // FFmpeg `hevc_d3d11va`/`h264_d3d11va` handles in-band VPS/SPS/VUI/HRD updates
            // (such as seamless bitrate reopens) natively without tearing down D3D11VA.
            return false;
        }
        // Codec, expected_size, rotation, and client_size were already verified
        // identical in `handle_reset_epoch`. Do NOT byte-compare raw VPS/SPS
        // (which vary on VUI HRD / bitrate reopens); flush the active D3D11VA
        // decoder cleanly and only reopen if the IDR lacks parameter sets or
        // `flush_epoch` fails.
        !(has_parameter_sets(self.active_codec, frame)
            && decoder
                .as_mut()
                .is_some_and(|active| active.flush_epoch(presenter).unwrap_or(false)))
    }

    fn reset_decode_tracking(&mut self) {
        self.check_headers = false;
        self.decode_timings.clear();
        self.first_input = None;
        self.first_output = true;
        self.skipped_present_in_burst = false;
        self.last_catch_up = None;
        self.last_present_at = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn recover_device<P: WindowsVideoPresenter>(
        &mut self,
        presenter: &mut P,
        decoder: &mut Option<P::Decoder>,
        width: u32,
        height: u32,
        product: bool,
        status: &PlaybackStatus,
        stop: &CancellationToken,
        mailbox: &DecodeMailbox,
        keyframes: &KeyframeRequestSlot,
    ) -> io::Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        // Always drop the hardware decoder before recovering the shared D3D11 device.
        decoder.take();
        presenter.recover(w, h)?;
        presenter.set_expected_size(self.expected_size.0, self.expected_size.1)?;
        *decoder = Some(open_and_validate_decoder(
            presenter,
            self.active_codec,
            product,
            status,
            stop,
        )?);
        self.last_client_size = (w, h);
        self.decoder_has_decoded_any = false;
        self.reset_decode_tracking();
        mailbox.require_keyframe(self.current_generation, true);
        keyframes.put(self.current_epoch, KeyframeReason::DecoderError);
        Ok(())
    }

    /// Returns `Ok(true)` when a `DeviceLostError` triggered full device
    /// recovery (caller should `continue` and await the requested keyframe),
    /// or `Ok(false)` when a fresh decoder opened cleanly on the existing device.
    #[allow(clippy::too_many_arguments)]
    fn open_or_recover_decoder<P: WindowsVideoPresenter>(
        &mut self,
        presenter: &mut P,
        decoder: &mut Option<P::Decoder>,
        client_size: (u32, u32),
        product: bool,
        status: &PlaybackStatus,
        stop: &CancellationToken,
        mailbox: &DecodeMailbox,
        keyframes: &KeyframeRequestSlot,
    ) -> io::Result<bool> {
        // Drop the old decoder before opening the next codec on the same shared
        // D3D11VA device so the swap chain keeps its last frame intact.
        presenter.retire_candidate();
        self.decoder_has_decoded_any = false;
        self.last_catch_up = None;
        self.skipped_present_in_burst = false;
        self.last_present_at = None;
        decoder.take();
        let opened = presenter
            .set_expected_size(self.expected_size.0, self.expected_size.1)
            .and_then(|()| {
                open_and_validate_decoder(presenter, self.active_codec, product, status, stop)
            });
        match opened {
            Ok(active) => {
                *decoder = Some(active);
                Ok(false)
            }
            Err(err) if is_device_lost(&err) => {
                self.recover_device(
                    presenter,
                    decoder,
                    client_size.0,
                    client_size.1,
                    product,
                    status,
                    stop,
                    mailbox,
                    keyframes,
                )?;
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_reset_epoch<P: WindowsVideoPresenter>(
        &mut self,
        reset: PendingReset,
        presenter: &mut P,
        decoder: &mut Option<P::Decoder>,
        client_size: (u32, u32),
        product: bool,
        status: &PlaybackStatus,
        stop: &CancellationToken,
        mailbox: &DecodeMailbox,
        keyframes: &KeyframeRequestSlot,
    ) -> io::Result<()> {
        let reuse = reset.rotation.is_some()
            && self.rotation == reset.rotation
            && reset.codec == self.active_codec
            && self.expected_size == reset.expected_size
            && self.decoder_has_decoded_any
            && self.last_client_size == client_size;
        self.rotation = reset.rotation;
        self.active_codec = reset.codec;
        self.current_generation = reset.generation;
        self.current_epoch = reset.epoch;
        self.expected_size = reset.expected_size;
        self.reset_decode_tracking();
        if reuse {
            presenter.retire_candidate();
            self.check_headers = true;
            return Ok(());
        }
        let _ = self.open_or_recover_decoder(
            presenter,
            decoder,
            client_size,
            product,
            status,
            stop,
            mailbox,
            keyframes,
        )?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn play_attempt<P: WindowsVideoPresenter>(
    viewer: ActiveViewer,
    mut presenter: P,
    preferences: &mut ViewerPreferenceConsumer<'_>,
    window: &ViewerWindow,
    signals: &mut mpsc::Receiver<WindowSignal>,
    generation: &mut u64,
    evidence: Option<AttemptEvidence>,
    prefs_store: &ViewerPrefsStore,
    prefs_rx: &mut watch::Receiver<(u64, ViewerPrefs)>,
    vsync_flag: &Arc<AtomicBool>,
    audio_controls: &ViewerAudioControls,
    audio_backend: Option<&Arc<HwBackend>>,
    commands: &mut Option<mpsc::UnboundedReceiver<ViewerCommand>>,
    stop_viewer: &CancellationToken,
    status: &PlaybackStatus,
    product: bool,
    intent: ViewerInputIntent,
    presented: &mut bool,
) -> (Result<End, AttemptError>, Option<P>) {
    let initial_codec = viewer.codec();
    // Display the host actually captures (HostReady / DisplaysUpdated). The send
    // loop adopts it as the session request so a stale pick (unplugged display,
    // host fallback) can neither be silently deduplicated nor re-trigger a switch.
    let host_displays = std::sync::Mutex::new(Some(LatestHostDisplays {
        active_display_id: viewer.displays().active_display_id,
        display_ids: viewer.displays().displays.iter().map(|d| d.id).collect(),
    }));
    let active_generation = Arc::new(AtomicU64::new(*generation));
    let initial_epoch = viewer.media_epoch();
    if let Some(evidence) = &evidence {
        window.start_paint_trace(evidence.watch_started);
    }
    let mailbox = DecodeMailbox::new(*generation, initial_codec);
    let _close_mailbox = CloseMailboxOnDrop(mailbox.clone());
    let worker_mailbox = mailbox.clone();
    let keyframes = Arc::new(KeyframeRequestSlot::default());
    let (presented_tx, mut presented_rx) = mpsc::channel::<(u64, u64)>(64);
    let presentation = window.presentation();
    let stop = CancellationToken::new();
    let _stop_worker = stop.clone().drop_guard();
    let worker_stop = stop.clone();
    let decode_evidence = evidence.clone();
    let decode_status = status.clone();
    let worker_vsync = vsync_flag.clone();
    let worker_keyframes = keyframes.clone();
    let presented_any = Arc::new(AtomicBool::new(false));
    let worker_presented_any = presented_any.clone();
    let initial_rotation = match &viewer {
        ActiveViewer::Direct(v) => Some(v.ready().rotation),
        ActiveViewer::Proxy(p) => Some(p.info().rotation),
    };
    let initial_expected_size = viewer.frame_size();
    let initial_generation = *generation;

    let mut decode = tokio::task::spawn_blocking(move || -> (io::Result<()>, P) {
        let mut trace = decode_evidence
            .as_ref()
            .map(|_| (Sample::new(), Timeline::new()));
        let mut hardware = None;
        let result = (|| -> io::Result<()> {
            if worker_stop.is_cancelled() {
                return Ok(());
            }
            let initial_client_size = presentation.client_size();
            let mut state = DecodeWorkerState::new(
                initial_codec,
                initial_generation,
                initial_epoch,
                initial_expected_size,
                initial_client_size,
            );
            state.rotation = initial_rotation;
            let mut decoder: Option<P::Decoder> = None;
            let _ = state.open_or_recover_decoder(
                &mut presenter,
                &mut decoder,
                initial_client_size,
                product,
                &decode_status,
                &worker_stop,
                &worker_mailbox,
                &worker_keyframes,
            )?;

            let mut notified_epoch = None;
            super::diag_log::refresh_enabled();
            let mut d_sec_at = Instant::now();
            let mut d_decoded: u64 = 0;
            let mut d_presented: u64 = 0;
            let mut d_catchup: u64 = 0;
            let mut d_stale: u64 = 0;
            let mut d_resets: u64 = 0;
            let mut d_idrs: u64 = 0;
            let mut d_bytes: u64 = 0;
            let mut d_dec_max_us: u64 = 0;
            let mut d_gap_max_ms: u64 = 0;
            let mut d_last_present: Option<Instant> = None;
            loop {
                if super::diag_log::enabled() && d_sec_at.elapsed() >= Duration::from_secs(1) {
                    let ms = d_sec_at.elapsed().as_millis().max(1) as u64;
                    d_sec_at = Instant::now();
                    super::diag_log::emit(
                        "viewer-player",
                        &format!(
                            "\"event\":\"sec\",\"ms\":{},\"dec\":{},\"pres\":{},\"catchup\":{},\"stale\":{},\"resets\":{},\"idr\":{},\"bytes\":{},\"dec_max_us\":{},\"gap_max_ms\":{},\"epoch\":{}",
                            ms,
                            d_decoded,
                            d_presented,
                            d_catchup,
                            d_stale,
                            d_resets,
                            d_idrs,
                            d_bytes,
                            d_dec_max_us,
                            d_gap_max_ms,
                            state.current_epoch,
                        ),
                    );
                    d_decoded = 0;
                    d_presented = 0;
                    d_catchup = 0;
                    d_stale = 0;
                    d_resets = 0;
                    d_idrs = 0;
                    d_bytes = 0;
                    d_dec_max_us = 0;
                    d_gap_max_ms = 0;
                }
                let work = worker_mailbox.recv_blocking();
                if worker_stop.is_cancelled() {
                    break;
                }
                let (frame, received, catch_up_only) = match work {
                    NextDecodeWork::Closed => break,
                    NextDecodeWork::ResetEpoch(reset) => {
                        d_resets += 1;
                        if super::diag_log::enabled() {
                            super::diag_log::emit(
                                "viewer-player",
                                &format!(
                                    "\"event\":\"reset_epoch\",\"epoch\":{},\"w\":{},\"h\":{}",
                                    reset.epoch, reset.expected_size.0, reset.expected_size.1
                                ),
                            );
                        }
                        state.handle_reset_epoch(
                            reset,
                            &mut presenter,
                            &mut decoder,
                            presentation.client_size(),
                            product,
                            &decode_status,
                            &worker_stop,
                            &worker_mailbox,
                            &worker_keyframes,
                        )?;
                        continue;
                    }
                    NextDecodeWork::Resize {
                        width,
                        height,
                        has_pending_frames,
                    } => {
                        let (cw, ch) = presentation.client_size();
                        let (w, h) = if cw > 0 && ch > 0 {
                            (cw, ch)
                        } else if width > 0 && height > 0 {
                            (width, height)
                        } else {
                            continue;
                        };
                        if (w, h) != state.last_client_size {
                            let vsync = worker_vsync.load(Ordering::Acquire);
                            if let Err(err) = presenter.resize(w, h) {
                                if is_device_lost(&err) {
                                    state.recover_device(
                                        &mut presenter,
                                        &mut decoder,
                                        w,
                                        h,
                                        product,
                                        &decode_status,
                                        &worker_stop,
                                        &worker_mailbox,
                                        &worker_keyframes,
                                    )?;
                                    continue;
                                }
                                return Err(err);
                            }
                            state.last_client_size = (w, h);
                            if !has_pending_frames && let Err(err) = presenter.repaint(vsync) {
                                if is_device_lost(&err) {
                                    state.recover_device(
                                        &mut presenter,
                                        &mut decoder,
                                        w,
                                        h,
                                        product,
                                        &decode_status,
                                        &worker_stop,
                                        &worker_mailbox,
                                        &worker_keyframes,
                                    )?;
                                } else {
                                    return Err(err);
                                }
                            }
                        }
                        continue;
                    }
                    NextDecodeWork::Frame {
                        generation,
                        frame,
                        received,
                        catch_up_only,
                    } => {
                        if generation != state.current_generation {
                            continue;
                        }
                        let frame_age = received.elapsed();
                        if frame_age >= MAX_DECODE_AGE {
                            d_stale += 1;
                            decode_status.record_decode_drop();
                            if super::diag_log::enabled() {
                                super::diag_log::emit(
                                    "viewer-player",
                                    &format!(
                                        "\"event\":\"stale_drop\",\"seq\":{},\"age_ms\":{},\"epoch\":{}",
                                        frame.sequence,
                                        frame_age.as_millis(),
                                        state.current_epoch
                                    ),
                                );
                            }
                            worker_mailbox.require_keyframe(generation, true);
                            worker_keyframes.put(state.current_epoch, KeyframeReason::DecoderError);
                            continue;
                        }
                        let aged_fast_forward = catch_up_only && frame_age >= DECODE_FAST_FORWARD_AGE;
                        let catch_up_only = aged_fast_forward
                            || should_skip_present_for_catch_up(
                                catch_up_only,
                                state.last_present_at,
                                Instant::now(),
                            );
                        if catch_up_only {
                            d_catchup += 1;
                            decode_status.record_decode_drop();
                        }
                        d_decoded += 1;
                        d_bytes += frame.data.len() as u64;
                        if frame.random_access {
                            d_idrs += 1;
                        }
                        (frame, received, catch_up_only)
                    }
                };

                // Apply any coalesced window resize before blitting the next frame.
                let latest_size = presentation.client_size();
                if latest_size != state.last_client_size && latest_size.0 > 0 && latest_size.1 > 0 {
                    if let Err(err) = presenter.resize(latest_size.0, latest_size.1) {
                        if is_device_lost(&err) {
                            state.recover_device(
                                &mut presenter,
                                &mut decoder,
                                latest_size.0,
                                latest_size.1,
                                product,
                                &decode_status,
                                &worker_stop,
                                &worker_mailbox,
                                &worker_keyframes,
                            )?;
                            continue;
                        }
                        return Err(err);
                    }
                    state.last_client_size = latest_size;
                }

                if frame.random_access
                    && state.bootstrap_needs_reopen(&frame, &mut presenter, &mut decoder)
                    && state.open_or_recover_decoder(
                        &mut presenter,
                        &mut decoder,
                        presentation.client_size(),
                        product,
                        &decode_status,
                        &worker_stop,
                        &worker_mailbox,
                        &worker_keyframes,
                    )?
                {
                    continue;
                }
                let sequence = frame.sequence;
                let capture = frame.capture_us;
                let length = frame.data.len();
                if let Some((sample, _)) = &mut trace {
                    sample.record(&frame);
                }
                let started = Instant::now();
                let presented_seq = presentation.presented_sequence(state.current_generation);
                while state
                    .decode_timings
                    .first_key_value()
                    .is_some_and(|(&seq, _)| presented_seq.is_some_and(|p| seq <= p))
                {
                    state.decode_timings.pop_first();
                }
                if state.decode_timings.len() == MAX_DECODE_TIMINGS {
                    state.decode_timings.pop_first();
                }
                state.decode_timings.insert(sequence, started);
                state.first_input.get_or_insert(sequence);

                let vsync = worker_vsync.load(Ordering::Acquire);
                let decode_result = {
                    let active_decoder = decoder.as_mut().expect("decoder active");
                    if catch_up_only {
                        active_decoder.decode_only(&mut presenter, frame)
                    } else {
                        active_decoder.decode_and_present(&mut presenter, frame, vsync)
                    }
                };
                let presented_frames = match decode_result {
                    Ok(frames) => frames,
                    Err(err) if is_device_lost(&err) => {
                        let (w, h) = presentation.client_size();
                        state.recover_device(
                            &mut presenter,
                            &mut decoder,
                            w,
                            h,
                            product,
                            &decode_status,
                            &worker_stop,
                            &worker_mailbox,
                            &worker_keyframes,
                        )?;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let mut any_presented = false;
                let dec_elapsed_us = micros(started.elapsed());
                d_dec_max_us = d_dec_max_us.max(dec_elapsed_us);
                if catch_up_only && !presented_frames.is_empty() {
                    state.skipped_present_in_burst = true;
                }

                if let Some((_, timeline)) = &mut trace
                    && let Some(evidence) = &decode_evidence
                {
                    timeline.record(DecodePoint {
                        sequence,
                        sender_capture_us: capture,
                        viewer_received_us: micros(received.duration_since(evidence.watch_started)),
                        decode_us: micros(started.elapsed()),
                        encoded_bytes: length,
                        output_pictures: presented_frames.len(),
                    });
                }

                for picture in presented_frames {
                    if worker_stop.is_cancelled() {
                        return Ok(());
                    }
                    if product {
                        let info = decoder.as_ref().expect("decoder active").hardware_session();
                        validate_decoder(
                            state.active_codec,
                            stream_codec(info.codec),
                            &info.implementation,
                            &picture.hardware.format,
                        )?;
                        if picture.hardware.adapter_luid != info.adapter.luid
                            || !state
                                .accepts_visible_size(picture.visible_width, picture.visible_height)
                            || picture.hardware.texture_width < picture.visible_width
                            || picture.hardware.texture_height < picture.visible_height
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid hardware decoder surface",
                            ));
                        }
                        if state.first_output && Some(picture.sequence) != state.first_input {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "initial desktop keyframe did not decode first",
                            ));
                        }
                    }
                    state.first_output = false;
                    state.decoder_has_decoded_any = true;
                    if presented_seq.is_some_and(|p| picture.sequence <= p) {
                        continue;
                    }
                    let decode_started = state
                        .decode_timings
                        .remove(&picture.sequence)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "decoder returned an unknown desktop frame",
                            )
                        })?;
                    if trace.is_some() && hardware.is_none() {
                        let info = decoder.as_ref().expect("decoder active").hardware_session();
                        hardware = Some(json!({
                            "decoder": hardware_session(info),
                            "first_hardware_frame": {
                                "sequence": picture.sequence,
                                "adapter_luid": picture.hardware.adapter_luid.to_string(),
                                "format": picture.hardware.format,
                                "texture_size": [picture.hardware.texture_width, picture.hardware.texture_height],
                                "visible_size": [picture.hardware.visible_width, picture.hardware.visible_height],
                                "zero_copy": true,
                                "present_us": picture.present_us,
                            },
                        }));
                    }
                    if picture.presented {
                        any_presented = true;
                        d_presented += 1;
                        let now_p = Instant::now();
                        state.last_present_at = Some(now_p);
                        if let Some(prev_p) = d_last_present {
                            let gap_ms = now_p.duration_since(prev_p).as_millis() as u64;
                            d_gap_max_ms = d_gap_max_ms.max(gap_ms);
                            if gap_ms >= 50 && super::diag_log::enabled() {
                                super::diag_log::emit(
                                    "viewer-player",
                                    &format!(
                                        "\"event\":\"present_gap\",\"gap_ms\":{},\"seq\":{},\"epoch\":{}",
                                        gap_ms, picture.sequence, state.current_epoch
                                    ),
                                );
                            }
                        }
                        d_last_present = Some(now_p);
                        state.skipped_present_in_burst = false;
                        state.last_catch_up = None;
                        if presentation.record_presented(
                            state.current_generation,
                            picture.sequence,
                            state.expected_size,
                            decode_started.into_std(),
                        ) {
                            worker_presented_any.store(true, Ordering::Release);
                            if notified_epoch != Some(state.current_epoch)
                                && presented_tx
                                    .try_send((state.current_epoch, picture.sequence))
                                    .is_ok()
                            {
                                notified_epoch = Some(state.current_epoch);
                            }
                        }
                    } else {
                        state.last_catch_up = Some((picture.sequence, decode_started));
                    }
                }
                if !catch_up_only && !any_presented && state.skipped_present_in_burst {
                    state.skipped_present_in_burst = false;
                    match state.flush_candidate(&mut presenter, vsync) {
                        Ok(receipt) => {
                            if let Some((seq, decode_started)) = receipt {
                                let now_p = Instant::now();
                                state.last_present_at = Some(now_p);
                                d_presented += 1;
                                if let Some(prev_p) = d_last_present {
                                    let gap_ms = now_p.duration_since(prev_p).as_millis() as u64;
                                    d_gap_max_ms = d_gap_max_ms.max(gap_ms);
                                }
                                d_last_present = Some(now_p);
                                if presentation.record_presented(
                                    state.current_generation,
                                    seq,
                                    state.expected_size,
                                    decode_started.into_std(),
                                ) {
                                    worker_presented_any.store(true, Ordering::Release);
                                    if notified_epoch != Some(state.current_epoch)
                                        && presented_tx.try_send((state.current_epoch, seq)).is_ok()
                                    {
                                        notified_epoch = Some(state.current_epoch);
                                    }
                                }
                            }
                        }
                        Err(err) if is_device_lost(&err) => {
                            let (w, h) = presentation.client_size();
                            state.recover_device(
                                &mut presenter,
                                &mut decoder,
                                w,
                                h,
                                product,
                                &decode_status,
                                &worker_stop,
                                &worker_mailbox,
                                &worker_keyframes,
                            )?;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Ok(())
        })();
        presenter.retire_candidate();
        if let (Some((sample, timeline)), Some(evidence)) = (trace, decode_evidence) {
            let logged = timeline.write(&evidence.directory.join("decoded.json"));
            let sampled = sample.write(&evidence.directory, evidence.codec);
            let hardware = match hardware {
                Some(record) => write_json(&evidence.directory.join("decode-device.json"), &record),
                None => Ok(()),
            };
            return (result.and(logged).and(sampled).and(hardware), presenter);
        }
        (result, presenter)
    });

    let closed = window.closed();
    let (active_codec_tx, mut active_codec_rx) = watch::channel(viewer.codec());
    let mut path_trace = evidence.as_ref().map(|_| Timeline::new());
    let transport = viewer.direct_transport();
    let path_evidence = evidence.as_ref().and_then(|evidence| {
        transport
            .as_ref()
            .map(|t| (t.clone(), evidence.watch_started))
    });
    let paths = &mut path_trace;
    let (mut video, mut controls, audio_rx, mut route_monitor) = viewer.into_parts();
    let monitor_path = async {
        match &mut route_monitor {
            RouteMonitor::Direct(monitor) => {
                let mut clock = tokio::time::interval(Duration::from_secs(1));
                loop {
                    clock.tick().await;
                    if let Some(monitor) = monitor {
                        let (kind, rtt) = monitor.kind_and_rtt();
                        status.path(kind, rtt);
                    }
                }
            }
            RouteMonitor::Proxy(route_rx) => {
                if let Some((kind, rtt)) = *route_rx.borrow() {
                    status.path(Some(kind), rtt);
                }
                loop {
                    if route_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                    let latest = *route_rx.borrow_and_update();
                    if let Some((kind, rtt)) = latest {
                        status.path(Some(kind), rtt);
                    } else {
                        status.path(None, None);
                    }
                }
            }
        }
    };
    let audio_worker = audio_backend.map(|backend| {
        windows_audio_player::spawn_viewer_audio(
            backend.clone(),
            audio_rx,
            audio_controls.clone(),
            status.clone(),
            stop.clone(),
        )
    });
    let latest_epoch = AtomicU64::new(initial_epoch);
    let receive_generation = active_generation.clone();
    let receive_mailbox = mailbox.clone();
    let receive = async {
        let mut receive_epoch = initial_epoch;
        let mut next_path_sample = Instant::now();
        let mut first_frame_deadline = product.then(|| Instant::now() + Duration::from_secs(3));
        loop {
            let event = if let Some(deadline) = first_frame_deadline {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => {
                        if window.minimized() {
                            first_frame_deadline = None;
                            continue;
                        }
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "desktop video first frame timed out"));
                    }
                    event = video.next_event() => event?,
                }
            } else {
                video.next_event().await?
            };
            match event {
                ViewerMediaEvent::EpochReset {
                    media_epoch,
                    reason,
                    rotation,
                    codec: next_codec,
                    encoder_name,
                    width,
                    height,
                } => {
                    if media_epoch < receive_epoch {
                        continue;
                    }
                    if product {
                        status.media_reset(reason);
                    }
                    let next_gen = window.restart_epoch()?;
                    receive_generation.store(next_gen, Ordering::Release);
                    if product && media_epoch > receive_epoch && !window.minimized() {
                        first_frame_deadline = Some(Instant::now() + Duration::from_secs(3));
                    }
                    receive_epoch = media_epoch;
                    latest_epoch.store(media_epoch, Ordering::Release);
                    if product {
                        status.epoch_ready(next_codec, encoder_name, (width, height));
                    }
                    active_codec_tx.send_replace(next_codec);
                    if !receive_mailbox.push_reset_with_rotation(
                        Some(rotation),
                        next_gen,
                        media_epoch,
                        next_codec,
                        (width, height),
                    ) {
                        return std::future::pending::<io::Result<()>>().await;
                    }
                }
                ViewerMediaEvent::DisplaysUpdated {
                    displays,
                    active_display_id,
                    mode_notice,
                } => {
                    if let Ok(mut latest) = host_displays.lock() {
                        *latest = Some(LatestHostDisplays {
                            active_display_id,
                            display_ids: displays.iter().map(|d| d.id).collect(),
                        });
                    }
                    status.displays(DisplayTopology {
                        displays,
                        active_display_id,
                        mode_notice,
                    });
                }
                ViewerMediaEvent::SequenceGap { media_epoch, .. } => {
                    if media_epoch == receive_epoch {
                        let frame_gen = receive_generation.load(Ordering::Acquire);
                        receive_mailbox.require_keyframe(frame_gen, false);
                        keyframes.put(media_epoch, KeyframeReason::SequenceGap);
                    }
                }
                ViewerMediaEvent::Cursor(update) => window.apply_cursor(update),
                ViewerMediaEvent::CtrlAltDelResult { outcome, detail } => {
                    status.set_ctrl_alt_del_result(outcome, detail);
                }
                ViewerMediaEvent::HostTelemetry { encode_us } => {
                    status.set_encode_us(encode_us);
                }
                ViewerMediaEvent::Frame { media_epoch, frame } => {
                    if media_epoch != receive_epoch {
                        continue;
                    }
                    if window.minimized() {
                        first_frame_deadline = None;
                        continue;
                    }
                    let received = Instant::now();
                    let random_access = frame.random_access;
                    status.received(frame.data.len());
                    if received >= next_path_sample
                        && let (Some((transport, started)), Some(paths)) =
                            (&path_evidence, &mut *paths)
                    {
                        let status = transport.status();
                        paths.record(json!({
                            "viewer_received_us": micros(received.duration_since(*started)),
                            "sequence": frame.sequence,
                            "paths": status["paths"],
                        }));
                        next_path_sample = received + Duration::from_secs(1);
                    }
                    let frame_gen = receive_generation.load(Ordering::Acquire);
                    let (accepted, overflowed) =
                        receive_mailbox.push_frame(frame_gen, frame, received);
                    if !accepted {
                        return std::future::pending::<io::Result<()>>().await;
                    }
                    if overflowed {
                        status.record_decode_drop();
                        keyframes.put(receive_epoch, KeyframeReason::DecoderError);
                    } else if random_access {
                        first_frame_deadline = None;
                    }
                }
            }
        }
    };

    let interactive = intent == ViewerInputIntent::Interactive;
    let mut sent = HeldControls::default();
    let mut writing = false;
    let send_generation = active_generation.clone();
    let send_mailbox = mailbox.clone();
    let send = async {
        let mut heartbeat = tokio::time::interval(Duration::from_millis(250));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut display_guard = DisplayAdoptionGuard::default();
        let mut focused = true;
        let mut retry_receipt = super::PresentationRetry::default();
        let mut restoring = None;
        let mut hidden = window.minimized();
        if hidden && let ActiveViewerInput::Proxy(proxy) = &mut controls {
            tokio::time::timeout(CONTROL_BUDGET, proxy.set_video_paused(true)).await??;
        }
        let presentation = window.presentation();
        loop {
            if let Some(latest) = host_displays.lock().ok().and_then(|mut slot| slot.take()) {
                display_guard.observe(latest);
            }
            let adopt_display = display_guard
                .next_adoptable(Instant::now())
                .and_then(|topology| {
                    let id = topology.active_display_id?;
                    (preferences.settings.display_id != Some(id)).then_some((id, topology))
                });
            enum Outgoing {
                Event(ViewerEvent, Instant),
                Keyframe(u64, KeyframeReason),
                Preferences(ViewerPreferenceChange),
                SendCtrlAltDel,
                Close,
            }
            let outgoing = tokio::select! {
                biased;
                _ = stop_viewer.cancelled() => Outgoing::Close,
                Some((id, topology)) = std::future::ready(adopt_display) => {
                    let change = ViewerPreferenceChange::adopt_display_or_in_memory(
                        prefs_store, preferences.settings.display_id, id, topology.display_ids.clone(),
                    ).await;
                    if matches!(change, ViewerPreferenceChange::Saved(_, PrefsSource::Viewer)) {
                        display_guard.observe(topology);
                    }
                    Outgoing::Preferences(change)
                }
                changed = prefs_rx.changed() => {
                    if changed.is_err() {
                        Outgoing::Close
                    } else {
                        let snapshot = *prefs_rx.borrow_and_update();
                        Outgoing::Preferences(ViewerPreferenceChange::Saved(snapshot, PrefsSource::Viewer))
                    }
                }
                changed = active_codec_rx.changed() => {
                    if changed.is_ok() {
                        preferences.sync_negotiated_codec(*active_codec_rx.borrow_and_update());
                    }
                    continue;
                }
                _ = heartbeat.tick() => {
                    let readiness = match &controls {
                        ActiveViewerInput::Direct(v) => v.readiness(),
                        ActiveViewerInput::Proxy(v) => v.readiness(),
                    };
                    if (interactive && !focused) || window.minimized() {
                        retry_receipt.release();
                    }
                    let event = retry_receipt.retry(latest_epoch.load(Ordering::Acquire), readiness, Instant::now().into_std());
                    Outgoing::Event(event.unwrap_or(ViewerEvent::KeepAlive), Instant::now())
                }
                (media_epoch, reason) = keyframes.recv() => Outgoing::Keyframe(media_epoch, reason),
                pres = presented_rx.recv() => {
                    let Some((media_epoch, sequence)) = pres else { continue };
                    if media_epoch != latest_epoch.load(Ordering::Acquire)
                        || restoring == Some(media_epoch) || (interactive && !focused) || window.minimized() {
                        continue;
                    }
                    restoring = None;
                    let now = Instant::now();
                    Outgoing::Event(retry_receipt.presented(media_epoch, sequence, now.into_std()), now)
                }
                signal = signals.recv() => {
                    let Some(signal) = signal else { return Ok(()) };
                    match signal {
                        WindowSignal::Pointer(slot) => {
                            let Some((generation, event, created)) = slot.lock().unwrap().take() else { continue };
                            if generation != send_generation.load(Ordering::Acquire) { continue; }
                            Outgoing::Event(event, created.into())
                        }
                        WindowSignal::Visibility(visible) => {
                            if visible != hidden { continue; }
                            hidden = !visible;
                            retry_receipt.release();
                            send_mailbox.require_keyframe(send_generation.load(Ordering::Acquire), false);
                            let epoch = latest_epoch.load(Ordering::Acquire);
                            if let ActiveViewerInput::Proxy(proxy) = &mut controls {
                                writing = true;
                                tokio::time::timeout(CONTROL_BUDGET, proxy.set_video_paused(hidden)).await??;
                                writing = false;
                                if visible { restoring = Some(epoch); }
                                else if interactive { sent.record(ViewerEvent::ReleaseInput); }
                                continue;
                            }
                            if visible {
                                if matches!(&controls, ActiveViewerInput::Direct(v) if v.awaiting_bootstrap(epoch)) {
                                    continue;
                                }
                                restoring = Some(epoch);
                                Outgoing::Keyframe(epoch, KeyframeReason::Explicit)
                            } else if interactive {
                                Outgoing::Event(ViewerEvent::ReleaseInput, Instant::now())
                            } else {
                                continue;
                            }
                        }
                        WindowSignal::Focus(active) => {
                            if !interactive { continue; }
                            focused = active;
                            retry_receipt.release();
                            if !active {
                                Outgoing::Event(ViewerEvent::ReleaseInput, Instant::now())
                            } else {
                                let media_epoch = latest_epoch.load(Ordering::Acquire);
                                if window.minimized() || restoring == Some(media_epoch) { continue; }
                                let Some(sequence) = presentation.presented_sequence(send_generation.load(Ordering::Acquire)) else { continue };
                                let now = Instant::now();
                                Outgoing::Event(retry_receipt.presented(media_epoch, sequence, now.into_std()), now)
                            }
                        }
                        WindowSignal::Resized { width, height } => {
                            send_mailbox.push_resize(width, height);
                            continue;
                        }
                        WindowSignal::UpdatePrefs(patch) => {
                            let change = ViewerPreferenceChange::apply_patch_or_in_memory(
                                prefs_store,
                                patch,
                                PrefsSource::Viewer,
                            )
                            .await;
                            Outgoing::Preferences(change)
                        }
                        WindowSignal::SelectDisplay(id) => {
                            let change = ViewerPreferenceChange::select_display_or_in_memory(
                                prefs_store,
                                id,
                                PrefsSource::Viewer,
                            )
                            .await;
                            Outgoing::Preferences(change)
                        }
                        WindowSignal::ClientMonitor { width, height } => Outgoing::Preferences(
                            ViewerPreferenceChange::Monitor(width, height)
                        ),
                        WindowSignal::SendCtrlAltDel => Outgoing::SendCtrlAltDel,
                        WindowSignal::Input { generation, event, created } => {
                            if generation != send_generation.load(Ordering::Acquire) {
                                continue;
                            }
                            Outgoing::Event(event, created.into())
                        }
                    }
                }
                cmd = async {
                    match commands.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match cmd {
                        Some(ViewerCommand::SendCtrlAltDel) => Outgoing::SendCtrlAltDel,
                        None => {
                            *commands = None;
                            continue;
                        }
                    }
                }
            };
            match outgoing {
                Outgoing::Close => return Ok(()),
                Outgoing::SendCtrlAltDel => {
                    if !interactive {
                        continue;
                    }
                    let releases = sent.releases();
                    writing = true;
                    for release in releases {
                        tokio::time::timeout(CONTROL_BUDGET, controls.send(release.clone()))
                            .await??;
                        sent.record(release);
                    }
                    tokio::time::timeout(
                        CONTROL_BUDGET,
                        controls.send(ViewerEvent::SendCtrlAltDel),
                    )
                    .await??;
                    writing = false;
                }
                Outgoing::Preferences(change) => match preferences
                    .apply(change, PrefsPhase::Playing(&mut display_guard))
                {
                    PrefsAction::None => continue,
                    PrefsAction::Redial => unreachable!("already playing"),
                    PrefsAction::SetAudioEnabled(enabled) => {
                        writing = true;
                        tokio::time::timeout(CONTROL_BUDGET, controls.set_audio_enabled(enabled))
                            .await??;
                        writing = false;
                    }
                    PrefsAction::UpdateSettings { codec_changed } => {
                        let next_settings = preferences.settings;
                        if product && codec_changed {
                            status.switching_in_session(next_settings.codec);
                        }
                        writing = true;
                        tokio::time::timeout(
                            CONTROL_BUDGET,
                            controls.update_settings(next_settings),
                        )
                        .await??;
                        writing = false;
                    }
                },
                Outgoing::Keyframe(media_epoch, reason) => {
                    writing = true;
                    tokio::time::timeout(
                        CONTROL_BUDGET,
                        controls.request_keyframe(media_epoch, reason),
                    )
                    .await??;
                    writing = false;
                }
                Outgoing::Event(event, created) => {
                    if !viewer_event_allowed(intent, &event) {
                        continue;
                    }
                    let deadline = created + CONTROL_BUDGET;
                    if Instant::now() >= deadline {
                        if should_drop_expired_input(&event) {
                            continue;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "desktop input expired",
                        ));
                    }
                    writing = true;
                    tokio::time::timeout_at(deadline, controls.send(event.clone())).await??;
                    writing = false;
                    sent.record(event);
                }
            }
        }
    };

    let mut returned_presenter = None;
    let (result, worker_ended) = tokio::select! {
        biased;
        _ = closed.cancelled() => (Ok(End::Closed), false),
        _ = stop_viewer.cancelled() => (Ok(End::Closed), false),
        join_res = &mut decode => {
            match join_res {
                Ok((res, p)) => {
                    returned_presenter = Some(p);
                    (res.map(|()| End::Closed).map_err(AttemptError::Local), true)
                }
                Err(err) => (Err(AttemptError::Local(io::Error::other(err))), true),
            }
        }
        result = receive => (result.map(|()| End::Closed).map_err(AttemptError::Stream), false),
        result = send => (result.map(|()| End::Closed).map_err(AttemptError::Stream), false),
        never = monitor_path => never,
    };

    let closes_window = matches!(result, Ok(End::Closed) | Err(AttemptError::Local(_)))
        || matches!(&result, Err(AttemptError::Stream(error)) if !interrupted(error));
    // Bump generation BEFORE hiding/stopping so we never race against window teardown,
    // and never destroy the HWND until `decode` exits and drops `HwPresenter`.
    let next_generation = window.next_generation();
    if closes_window {
        window.prepare_close();
    }
    stop.cancel();
    mailbox.close();
    if let Some(audio_worker) = audio_worker.as_ref() {
        audio_worker.cancel_now();
    }

    let close_requested = async {
        tokio::select! {
            _ = closed.cancelled() => {}
            _ = stop_viewer.cancelled() => {}
        }
    };
    tokio::pin!(close_requested);

    let mut closed_during_drain = false;
    if !writing {
        let drain = tokio::time::timeout(CONTROL_BUDGET, async {
            controls.release_and_finish(&sent).await?;
            if let Some(transport) = &transport {
                transport.peer_end().await;
            }
            Ok::<_, io::Error>(())
        });
        tokio::select! {
            biased;
            _ = &mut close_requested, if product && !closes_window => {
                window.prepare_close();
                closed_during_drain = true;
            }
            _ = drain => {}
        }
    }
    // Always release/close control & video streams BEFORE awaiting WASAPI audio
    // teardown so an interrupted control write can never hold remote input.
    drop((video, controls));
    if let Some(audio_worker) = audio_worker {
        audio_worker.stop_async().await;
    }
    // Always wait for the decode worker to exit and hand back `HwPresenter`
    // before returning, so the presenter (and its DXGI swap chain bound to the
    // HWND) is guaranteed dropped before `ViewerWindow::close()` destroys the HWND.
    let mut worker_error = None;
    if !worker_ended {
        match decode.await {
            Ok((worker_res, p)) => {
                returned_presenter = Some(p);
                if let Err(error) = worker_res {
                    worker_error = Some(error);
                }
            }
            Err(error) => {
                worker_error = Some(io::Error::other(error));
            }
        }
    }
    *presented = presented_any.load(Ordering::Acquire);
    // The outer blocking reaper drops the presenter before destroying the HWND.
    if closed_during_drain {
        return (Ok(End::Closed), returned_presenter);
    }
    if closes_window {
        if let Ok((next_gen, paints)) = next_generation {
            *generation = next_gen;
            if let Some(evidence) = evidence {
                let write_res = tokio::task::spawn_blocking(move || {
                    let paint_result = paints
                        .map(|paints| paints.write(&evidence.directory.join("painted.json")))
                        .transpose();
                    let path_result = path_trace
                        .map(|paths| paths.write(&evidence.directory.join("member-paths.json")))
                        .transpose();
                    paint_result.and(path_result).map(|_| ())
                })
                .await
                .map_err(io::Error::other)
                .and_then(|r| r);
                if let Err(error) = write_res
                    && result.is_ok()
                {
                    return (Err(AttemptError::Local(error)), returned_presenter);
                }
            }
        }
        return (result, returned_presenter);
    }
    let (next_generation, paints) = match next_generation {
        Ok(next) => next,
        Err(error) => {
            return (Err(AttemptError::Local(error)), returned_presenter);
        }
    };
    if let Some(error) = worker_error {
        return (Err(AttemptError::Local(error)), returned_presenter);
    }
    let evidence_write = evidence.map(|evidence| {
        tokio::task::spawn_blocking(move || {
            let paint_result = paints
                .map(|paints| paints.write(&evidence.directory.join("painted.json")))
                .transpose();
            let path_result = path_trace
                .map(|paths| paths.write(&evidence.directory.join("member-paths.json")))
                .transpose();
            paint_result.and(path_result).map(|_| ())
        })
    });
    if let Some(evidence_write) = evidence_write
        && let Err(error) = evidence_write
            .await
            .map_err(io::Error::other)
            .and_then(|r| r)
    {
        return (Err(AttemptError::Local(error)), returned_presenter);
    }
    *generation = next_generation;
    (result, returned_presenter)
}

fn should_drop_expired_input(event: &ViewerEvent) -> bool {
    event.is_snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_only_allows_media_feedback_without_remote_input_or_local_keyboard_capture() {
        let intent = ViewerInputIntent::ViewOnly;
        assert!(viewer_event_allowed(intent, &ViewerEvent::KeepAlive));
        assert!(viewer_event_allowed(
            intent,
            &ViewerEvent::Presented {
                media_epoch: 2,
                sequence: 1
            }
        ));
        assert!(viewer_event_allowed(
            intent,
            &ViewerEvent::RequestKeyframe {
                media_epoch: 2,
                reason: KeyframeReason::Explicit
            }
        ));
        for event in [
            ViewerEvent::Pointer { x: 1, y: 1 },
            ViewerEvent::Key {
                usage: 4,
                down: true,
            },
            ViewerEvent::SendCtrlAltDel,
            ViewerEvent::ReleaseInput,
        ] {
            assert!(!viewer_event_allowed(intent, &event));
            assert!(viewer_event_allowed(ViewerInputIntent::Interactive, &event));
        }
        let prefs = ViewerPrefs {
            immersive_keys: true,
            ..Default::default()
        };
        assert!(!window_prefs(prefs, intent).immersive_keys);
        assert!(window_prefs(prefs, ViewerInputIntent::Interactive).immersive_keys);
    }

    #[test]
    fn decoder_requires_the_requested_codec_and_a_d3d11_surface() {
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "d3d11/nv12").is_ok());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "yuv420p").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "libdav1d", "d3d11").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::H264, "av1/d3d11va", "d3d11").is_err());
    }

    fn test_frame(sequence: u64, random_access: bool) -> Frame {
        Frame {
            sequence,
            capture_us: sequence * 8_333,
            random_access,
            data: if random_access {
                super::super::session_tests::sample_keyframe(Codec::H264)
            } else {
                vec![0xAA; 16]
            },
        }
    }

    #[test]
    fn decode_mailbox_marks_burst_intermediate_frames_catch_up_only() {
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let now = Instant::now();
        assert_eq!(
            mailbox.push_frame(1, test_frame(1, true), now),
            (true, false)
        );
        assert_eq!(
            mailbox.push_frame(1, test_frame(2, false), now),
            (true, false)
        );
        assert_eq!(
            mailbox.push_frame(1, test_frame(3, false), now),
            (true, false)
        );

        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(frame.sequence, 1);
                assert!(catch_up_only);
            }
            _ => panic!("expected frame 1"),
        }
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(frame.sequence, 2);
                assert!(catch_up_only);
            }
            _ => panic!("expected frame 2"),
        }
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(frame.sequence, 3);
                assert!(!catch_up_only, "latest frame in burst must Present");
            }
            _ => panic!("expected frame 3"),
        }
    }

    #[test]
    fn decode_mailbox_expires_by_time_or_bytes_before_count() {
        let now = Instant::now();
        for by_age in [true, false] {
            let mailbox = DecodeMailbox::new(1, Codec::H264);
            mailbox.push_frame(1, test_frame(1, true), now);
            let mut delta = test_frame(2, false);
            let arrival = if by_age {
                now + MAX_DECODE_AGE
            } else {
                delta.data.resize(MAX_DECODE_QUEUE_BYTES / 2, 0);
                assert_eq!(mailbox.push_frame(1, delta.clone(), now), (true, false));
                delta.sequence += 1;
                now
            };
            assert_eq!(mailbox.push_frame(1, delta, arrival), (true, true));
            assert_eq!(
                mailbox.push_frame(1, test_frame(4, false), arrival),
                (true, false)
            );
            assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
            assert_eq!(
                mailbox.push_frame(1, test_frame(5, true), arrival),
                (true, false)
            );
        }
    }

    #[test]
    fn decode_mailbox_reset_preempts_and_discards_stale_frames() {
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let now = Instant::now();
        mailbox.push_frame(1, test_frame(10, true), now);
        mailbox.push_frame(1, test_frame(11, false), now);
        assert!(mailbox.push_reset(2, 7, Codec::Hevc, (2560, 1440)));
        let mut keyframe = test_frame(0, true);
        keyframe.data = super::super::session_tests::sample_keyframe(Codec::Hevc);
        mailbox.push_frame(2, keyframe, now);

        match mailbox.recv_blocking() {
            NextDecodeWork::ResetEpoch(reset) => {
                assert_eq!(reset.generation, 2);
                assert_eq!(reset.epoch, 7);
                assert_eq!(reset.codec, Codec::Hevc);
                assert_eq!(reset.expected_size, (2560, 1440));
            }
            _ => panic!("expected ResetEpoch to preempt queued frames"),
        }
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                generation,
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(generation, 2);
                assert_eq!(frame.sequence, 0);
                assert!(!catch_up_only);
            }
            _ => panic!("expected new-epoch IDR frame 0"),
        }
    }

    #[test]
    fn decode_mailbox_coalesces_back_to_back_epoch_transitions_to_latest_epoch() {
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let now = Instant::now();
        mailbox.push_frame(1, test_frame(1, true), now);
        // Simulate worker already having popped epoch 1 frame while epochs 2 and 3 arrive.
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                generation, frame, ..
            } => {
                assert_eq!(generation, 1);
                assert_eq!(frame.sequence, 1);
            }
            _ => panic!("expected epoch 1 frame"),
        }
        assert!(mailbox.push_reset(2, 2, Codec::H264, (1920, 1080)));
        mailbox.push_frame(2, test_frame(0, true), now);
        assert!(mailbox.push_reset(3, 3, Codec::Av1, (2560, 1440)));
        let mut keyframe = test_frame(0, true);
        keyframe.data = super::super::session_tests::sample_keyframe(Codec::Av1);
        mailbox.push_frame(3, keyframe, now);

        match mailbox.recv_blocking() {
            NextDecodeWork::ResetEpoch(reset) => {
                assert_eq!(reset.generation, 3);
                assert_eq!(reset.epoch, 3);
                assert_eq!(reset.codec, Codec::Av1);
                assert_eq!(reset.expected_size, (2560, 1440));
            }
            _ => panic!("expected coalesced ResetEpoch for epoch 3"),
        }
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                generation, frame, ..
            } => {
                assert_eq!(generation, 3);
                assert_eq!(frame.sequence, 0);
            }
            _ => panic!("expected epoch 3 IDR"),
        }
    }

    #[tokio::test]
    async fn host_display_adoption_applies_unread_panel_preferences_before_watch_deduplication() {
        for (audio_enabled, codec, expected_action) in [
            (true, Codec::Av1, PrefsAction::None),
            (false, Codec::Av1, PrefsAction::SetAudioEnabled(false)),
            (
                false,
                Codec::Hevc,
                PrefsAction::UpdateSettings {
                    codec_changed: true,
                },
            ),
        ] {
            let initial = ViewerPrefs {
                display_id: Some(1),
                ..ViewerPrefs::default()
            };
            let store = ViewerPrefsStore::in_memory(initial);
            let mut rx = store.subscribe();
            let (initial_rev, _) = *rx.borrow_and_update();
            let vsync = AtomicBool::new(initial.vsync);
            let status = PlaybackStatus::default();
            let audio_updates = Mutex::new(Vec::new());
            let window_updates = Mutex::new(Vec::new());
            let mut consumer = ViewerPreferenceConsumer {
                last_rev: initial_rev,
                last_prefs: initial,
                settings: session_settings(initial, None),
                monitor: None,
                vsync: &vsync,
                apply_audio: &|prefs| {
                    audio_updates
                        .lock()
                        .unwrap()
                        .push((prefs.audio_enabled, prefs.audio_volume_percent));
                },
                status: &status,
                set_window: &|prefs| window_updates.lock().unwrap().push(prefs),
            };
            let mut guard = DisplayAdoptionGuard::default();

            store.set_audio_volume_percent(25).unwrap();
            store
                .update(|prefs| {
                    prefs.vsync = false;
                    prefs.audio_enabled = audio_enabled;
                    prefs.codec = codec;
                })
                .unwrap();
            assert!(rx.has_changed().unwrap());

            let host = ViewerPreferenceChange::adopt_display(&store, Some(1), 2, vec![1, 2])
                .await
                .unwrap();
            assert_eq!(
                consumer.apply(host, PrefsPhase::Playing(&mut guard)),
                expected_action
            );
            let (rev, merged) = store.current_with_rev();
            assert_eq!(consumer.last_rev, rev);
            assert_eq!(consumer.settings, merged.stream_settings());
            assert_eq!(merged.display_id, Some(2));
            assert!(guard.requested.is_none());
            assert!(!vsync.load(Ordering::Acquire));
            let playback = status.snapshot();
            assert_eq!(
                (playback.audio_enabled, playback.audio_volume_percent),
                (audio_enabled, 25)
            );
            assert_eq!(*audio_updates.lock().unwrap(), [(audio_enabled, 25)]);
            assert_eq!(*window_updates.lock().unwrap(), [merged]);

            let watched = *rx.borrow_and_update();
            assert_eq!(watched, (rev, merged));
            assert_eq!(
                consumer.apply(
                    ViewerPreferenceChange::Saved(watched, PrefsSource::Viewer),
                    PrefsPhase::Playing(&mut guard)
                ),
                PrefsAction::None
            );
            assert_eq!(audio_updates.lock().unwrap().len(), 1);
            assert_eq!(window_updates.lock().unwrap().len(), 1);
            store
                .apply_patch_async(super::super::ViewerPrefsPatch::DisplayId(Some(3)))
                .await
                .unwrap();
            let topology = ViewerPreferenceChange::adopt_display(&store, Some(2), 1, vec![1, 3])
                .await
                .unwrap();
            assert_eq!(
                consumer.apply(topology, PrefsPhase::Playing(&mut guard)),
                PrefsAction::UpdateSettings {
                    codec_changed: false
                }
            );
            assert_eq!(consumer.settings.display_id, Some(3));
            assert_eq!(store.current().display_id, Some(3));
        }
    }

    #[test]
    fn opening_preferences_redial_only_for_changed_session_settings() {
        let initial = ViewerPrefs::default();
        let store = ViewerPrefsStore::in_memory(initial);
        let mut consumer = ViewerPreferenceConsumer {
            last_rev: 0,
            last_prefs: initial,
            settings: session_settings(initial, None),
            monitor: None,
            vsync: &AtomicBool::new(initial.vsync),
            apply_audio: &|_| {},
            status: &PlaybackStatus::default(),
            set_window: &|_| {},
        };
        let local = store
            .update(|prefs| {
                prefs.audio_volume_percent = 50;
                prefs.vsync = false;
            })
            .unwrap();
        assert_eq!(
            consumer.apply(
                ViewerPreferenceChange::Saved(local, PrefsSource::Viewer),
                PrefsPhase::Opening
            ),
            PrefsAction::None
        );
        let remote = store.set_audio_enabled(false).unwrap();
        assert_eq!(
            consumer.apply(
                ViewerPreferenceChange::Saved(remote, PrefsSource::Viewer),
                PrefsPhase::Opening
            ),
            PrefsAction::Redial
        );
        assert!(!consumer.settings.audio_enabled);
    }

    #[test]
    fn display_adoption_guard_skips_stale_updates_until_confirmed_removed_or_expired() {
        let mut guard = DisplayAdoptionGuard::default();
        let t0 = Instant::now();
        guard.request(2, t0);

        // Stale update still reporting display 1 while display 2 is present: skipped.
        guard.observe(LatestHostDisplays {
            active_display_id: Some(1),
            display_ids: vec![1, 2],
        });
        assert_eq!(guard.next_adoptable(t0 + Duration::from_secs(1)), None);

        // Once grace expires with no confirmation, adopts the host's actual display.
        assert_eq!(
            guard
                .next_adoptable(t0 + DISPLAY_SWITCH_ADOPT_GRACE)
                .and_then(|t| t.active_display_id),
            Some(1)
        );

        // New request confirmed immediately clears the guard and adopts 2.
        guard.request(2, t0);
        guard.observe(LatestHostDisplays {
            active_display_id: Some(2),
            display_ids: vec![1, 2],
        });
        assert_eq!(
            guard
                .next_adoptable(t0 + Duration::from_millis(50))
                .and_then(|t| t.active_display_id),
            Some(2)
        );

        // Requested display removed from topology immediately clears the guard and adopts 1.
        guard.request(3, t0);
        guard.observe(LatestHostDisplays {
            active_display_id: Some(1),
            display_ids: vec![1, 2],
        });
        assert_eq!(
            guard
                .next_adoptable(t0 + Duration::from_millis(50))
                .and_then(|t| t.active_display_id),
            Some(1)
        );
    }

    #[test]
    fn decode_mailbox_idr_supersedes_older_queued_frames_and_overflow_signals_keyframe() {
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let now = Instant::now();
        for seq in 0..5 {
            mailbox.push_frame(1, test_frame(seq, seq == 0), now);
        }
        // New IDR clears stale queued frames cleanly.
        assert_eq!(
            mailbox.push_frame(1, test_frame(100, true), now),
            (true, false)
        );
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(frame.sequence, 100);
                assert!(!catch_up_only);
            }
            _ => panic!("expected IDR 100"),
        }

        // Non-IDR overflow signals recovery keyframe without blocking.
        for seq in 0..MAX_DECODE_QUEUE_FRAMES as u64 {
            assert_eq!(
                mailbox.push_frame(1, test_frame(seq, false), now),
                (true, false)
            );
        }
        assert_eq!(
            mailbox.push_frame(1, test_frame(999, false), now),
            (true, true)
        );
        mailbox.push_frame(1, test_frame(1_000, false), now);
        assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
        mailbox.push_frame(2, test_frame(1_001, true), now);
        assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
        let mut invalid = test_frame(1_002, true);
        invalid.data.clear();
        assert_eq!(mailbox.push_frame(1, invalid, now), (true, true));
        assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
        mailbox.push_frame(1, test_frame(1_003, true), now);
        assert!(
            matches!(mailbox.recv_blocking(), NextDecodeWork::Frame { frame, .. } if frame.sequence == 1_003)
        );
    }

    #[test]
    fn decoder_reopen_drops_dependents_without_discarding_an_already_queued_idr() {
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let now = Instant::now();
        mailbox.push_frame(1, test_frame(1, true), now);
        mailbox.recv_blocking();
        mailbox.push_frame(1, test_frame(2, false), now);
        mailbox.require_keyframe(1, true);
        mailbox.push_frame(1, test_frame(3, false), now);
        assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
        mailbox.push_frame(1, test_frame(4, true), now);
        mailbox.push_frame(1, test_frame(5, false), now);
        mailbox.require_keyframe(1, true);
        assert!(
            matches!(mailbox.recv_blocking(), NextDecodeWork::Frame { frame, .. } if frame.sequence == 4)
        );
        assert!(
            matches!(mailbox.recv_blocking(), NextDecodeWork::Frame { frame, .. } if frame.sequence == 5)
        );
    }

    #[tokio::test]
    async fn pending_keyframe_request_is_not_evicted_by_older_epochs() {
        let slot = KeyframeRequestSlot::default();
        slot.put(7, KeyframeReason::SequenceGap);
        for _ in 0..10 {
            slot.put(6, KeyframeReason::DecoderError);
        }
        assert!(matches!(
            slot.recv().await,
            (7, KeyframeReason::SequenceGap)
        ));
        slot.put(7, KeyframeReason::DecoderError);
        slot.put(8, KeyframeReason::SequenceGap);
        assert!(matches!(
            slot.recv().await,
            (8, KeyframeReason::SequenceGap)
        ));
    }

    #[test]
    fn expired_pointer_events_are_dropped_while_non_pointer_events_fail() {
        assert!(should_drop_expired_input(&ViewerEvent::Pointer {
            x: 100,
            y: 200,
        }));
        assert!(!should_drop_expired_input(&ViewerEvent::Wheel {
            delta_x: 0,
            delta_y: 65536
        }));
        assert!(!should_drop_expired_input(&ViewerEvent::Button {
            button: super::super::MouseButton::Left,
            down: false,
        }));
    }

    struct MockDecoder {
        info: HardwareSessionInfo,
    }

    impl WindowsZeroCopyDecoder<MockPresenter> for MockDecoder {
        fn flush_epoch(&mut self, presenter: &mut MockPresenter) -> io::Result<bool> {
            presenter.flush_calls += 1;
            if presenter.fail_flush {
                return Err(io::Error::other("flush failed"));
            }
            Ok(true)
        }

        fn hardware_session(&self) -> &HardwareSessionInfo {
            &self.info
        }

        fn decode_only(
            &mut self,
            presenter: &mut MockPresenter,
            frame: Frame,
        ) -> io::Result<Vec<PresentedPicture>> {
            presenter.candidate = Some(frame.sequence);
            Ok(Vec::new())
        }

        fn decode_and_present(
            &mut self,
            presenter: &mut MockPresenter,
            frame: Frame,
            vsync: bool,
        ) -> io::Result<Vec<PresentedPicture>> {
            self.decode_only(presenter, frame)?;
            presenter.present_candidate(vsync)?;
            Ok(Vec::new())
        }
    }

    struct BridgeFault(i32, &'static str);

    impl BridgeFault {
        fn into_error(self) -> io::Error {
            HwBackend::error_from_status(self.0, self.1.to_owned())
        }
    }

    #[derive(Default)]
    struct MockPresenter {
        flush_calls: usize,
        fail_flush: bool,
        open_results: Mutex<VecDeque<Result<(), BridgeFault>>>,
        open_codecs: Mutex<Vec<Codec>>,
        recover_calls: Vec<(u32, u32)>,
        expected_sizes: Vec<(u32, u32)>,
        resize_calls: Vec<(u32, u32)>,
        candidate: Option<u64>,
        committed: Option<u64>,
        repainted: Option<u64>,
        skip_present: bool,
        clear_calls: Vec<bool>,
        resize_fault: Option<BridgeFault>,
        repaint_fault: Option<BridgeFault>,
    }

    impl MockPresenter {
        fn fail_next_open(&self, status: i32, diagnostic: &'static str) {
            self.open_results
                .lock()
                .unwrap()
                .push_back(Err(BridgeFault(status, diagnostic)));
        }

        fn session_info(codec: Codec) -> HardwareSessionInfo {
            HardwareSessionInfo {
                codec: match codec {
                    Codec::H264 => miocube_windows_media::Codec::H264,
                    Codec::Hevc => miocube_windows_media::Codec::Hevc,
                    Codec::Av1 => miocube_windows_media::Codec::Av1,
                },
                implementation: decoder_name(codec).to_string(),
                adapter: miocube_windows_media::AdapterInfo {
                    name: "Mock D3D11 Adapter".to_string(),
                    luid: 1,
                    vendor_id: 0x10de,
                    device_id: 0x1234,
                },
                ffmpeg_version: "mock".to_string(),
                hardware_frame_format: "d3d11".to_string(),
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1080,
                alignment: "none".to_string(),
            }
        }
    }

    impl WindowsVideoPresenter for MockPresenter {
        type Decoder = MockDecoder;

        fn open_decoder(&self, codec: Codec) -> io::Result<Self::Decoder> {
            self.open_codecs.lock().unwrap().push(codec);
            if let Some(Err(fault)) = self.open_results.lock().unwrap().pop_front() {
                return Err(fault.into_error());
            }
            Ok(MockDecoder {
                info: Self::session_info(codec),
            })
        }

        fn resize(&mut self, width: u32, height: u32) -> io::Result<()> {
            self.resize_calls.push((width, height));
            if let Some(fault) = self.resize_fault.take() {
                return Err(fault.into_error());
            }
            Ok(())
        }

        fn set_expected_size(&mut self, width: u32, height: u32) -> io::Result<()> {
            self.expected_sizes.push((width, height));
            Ok(())
        }

        fn retire_candidate(&mut self) {
            self.candidate = None;
        }

        fn present_candidate(&mut self, _: bool) -> io::Result<Option<u64>> {
            if self.skip_present {
                return Ok(None);
            }
            let receipt = self.candidate.take();
            if receipt.is_some() {
                self.committed = receipt;
            }
            Ok(receipt)
        }

        fn repaint(&mut self, _: bool) -> io::Result<()> {
            self.repainted = self.committed;
            if let Some(fault) = self.repaint_fault.take() {
                return Err(fault.into_error());
            }
            Ok(())
        }

        fn clear(&mut self, vsync: bool) -> io::Result<()> {
            self.clear_calls.push(vsync);
            Ok(())
        }

        fn recover(&mut self, width: u32, height: u32) -> io::Result<()> {
            self.candidate = None;
            self.committed = None;
            self.recover_calls.push((width, height));
            Ok(())
        }
    }

    #[tokio::test]
    async fn worker_startup_recovers_from_device_lost_on_reused_presenter() {
        for codec in [Codec::H264, Codec::Av1] {
            check_startup_recovery(codec).await;
        }
    }

    async fn check_startup_recovery(codec: Codec) {
        let mut presenter = MockPresenter::default();
        presenter.fail_next_open(HwBackend::ERR_DEVICE_LOST, "shared device unavailable");

        let status = PlaybackStatus::default();
        let stop = CancellationToken::new();
        let mailbox = DecodeMailbox::new(1, codec);
        let keyframes = KeyframeRequestSlot::default();
        let mut state = DecodeWorkerState::new(codec, 1, 3, (1920, 1080), (1280, 720));
        let mut decoder = None;

        state
            .open_or_recover_decoder(
                &mut presenter,
                &mut decoder,
                (1280, 720),
                true,
                &status,
                &stop,
                &mailbox,
                &keyframes,
            )
            .expect("device loss on startup must recover instead of terminating");

        assert!(decoder.is_some());
        assert_eq!(presenter.recover_calls, vec![(1280, 720)]);
        assert_eq!(*presenter.open_codecs.lock().unwrap(), vec![codec, codec]);
        assert_eq!(presenter.expected_sizes, vec![(1920, 1080), (1920, 1080)]);
        assert!(state.accepts_visible_size(1920, 1080));
        assert_eq!(state.accepts_visible_size(1920, 1082), codec == Codec::Av1);
        assert!(!state.accepts_visible_size(1920, 1144));
        assert_eq!(status.snapshot().decoder, Some(codec));
        assert_eq!(keyframes.recv().await, (3, KeyframeReason::DecoderError));
    }

    #[tokio::test]
    async fn reset_epoch_recovers_from_device_lost_and_requests_new_epoch_keyframe() {
        let mut presenter = MockPresenter::default();
        presenter.open_results.lock().unwrap().push_back(Ok(()));
        presenter.fail_next_open(HwBackend::ERR_DEVICE_LOST, "shared device unavailable");

        let status = PlaybackStatus::default();
        let stop = CancellationToken::new();
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let keyframes = KeyframeRequestSlot::default();
        let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1280, 720));
        let mut decoder = None;

        state
            .open_or_recover_decoder(
                &mut presenter,
                &mut decoder,
                (1280, 720),
                true,
                &status,
                &stop,
                &mailbox,
                &keyframes,
            )
            .expect("initial H.264 open");
        assert!(decoder.is_some());

        // Queue a ResetEpoch + new-epoch IDR before handling the reset.
        assert!(mailbox.push_reset(2, 5, Codec::Hevc, (2560, 1440)));
        // Neither the old generation's IDR nor a dependent frame can make
        // the new generation live before its own keyframe arrives.
        mailbox.push_frame(1, test_frame(0, true), Instant::now());
        mailbox.push_frame(2, test_frame(1, false), Instant::now());
        assert!(mailbox.inner.0.lock().unwrap().frames.is_empty());
        let mut hevc_idr = test_frame(0, true);
        hevc_idr.data = super::super::session_tests::sample_keyframe(Codec::Hevc);
        assert_eq!(
            mailbox.push_frame(2, hevc_idr, Instant::now()),
            (true, false)
        );
        let reset = match mailbox.recv_blocking() {
            NextDecodeWork::ResetEpoch(reset) => reset,
            _ => panic!("expected ResetEpoch"),
        };

        state
            .handle_reset_epoch(
                reset,
                &mut presenter,
                &mut decoder,
                (1600, 900),
                true,
                &status,
                &stop,
                &mailbox,
                &keyframes,
            )
            .expect("device loss during ResetEpoch must recover");

        assert!(decoder.is_some());
        assert_eq!(state.active_codec, Codec::Hevc);
        assert_eq!(state.current_generation, 2);
        assert_eq!(state.current_epoch, 5);
        assert_eq!(state.expected_size, (2560, 1440));
        assert_eq!(state.last_client_size, (1600, 900));
        assert_eq!(presenter.recover_calls, vec![(1600, 900)]);
        assert_eq!(
            *presenter.open_codecs.lock().unwrap(),
            vec![Codec::H264, Codec::Hevc, Codec::Hevc]
        );
        assert_eq!(status.snapshot().decoder, Some(Codec::Hevc));
        assert_eq!(keyframes.recv().await, (5, KeyframeReason::DecoderError));
        // Already-queued IDR for generation 2 must still be preserved for immediate decode.
        assert!(matches!(
            mailbox.recv_blocking(),
            NextDecodeWork::Frame {
                generation: 2,
                frame,
                ..
            } if frame.sequence == 0
        ));
    }

    #[test]
    fn open_or_recover_decoder_propagates_non_device_lost_errors_without_recovery() {
        let mut presenter = MockPresenter::default();
        presenter.fail_next_open(
            HwBackend::ERR_UNSUPPORTED,
            "unsupported profile (previous device: HRESULT 0x887A0005)",
        );

        let status = PlaybackStatus::default();
        let stop = CancellationToken::new();
        let mailbox = DecodeMailbox::new(1, Codec::Av1);
        let keyframes = KeyframeRequestSlot::default();
        let mut state = DecodeWorkerState::new(Codec::Av1, 1, 1, (1920, 1080), (1280, 720));
        let mut decoder = None;

        let err = state
            .open_or_recover_decoder(
                &mut presenter,
                &mut decoder,
                (1280, 720),
                true,
                &status,
                &stop,
                &mailbox,
                &keyframes,
            )
            .expect_err("non-device-lost error must fail");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(*presenter.open_codecs.lock().unwrap(), vec![Codec::Av1]);
        assert!(presenter.recover_calls.is_empty());
        assert!(decoder.is_none());
    }

    #[test]
    fn decoder_reuse_requires_rotation_prefix_and_successful_flush() {
        use super::super::Rotation::{R0, R90};
        // In-band VPS/SPS VUI/HRD changes (change_prefix=true) still reuse the
        // active D3D11VA decoder via `flush_epoch` when codec/size/rotation match.
        for (rotation, change_prefix, fail_flush, flushes, opens) in [
            (Some(R0), false, false, 1, 1),
            (Some(R0), false, true, 1, 2),
            (Some(R0), true, false, 1, 1),
            (Some(R90), false, false, 0, 2),
            (None, false, false, 0, 2),
        ] {
            let mut p = MockPresenter {
                fail_flush,
                ..Default::default()
            };
            let mut decoder = Some(p.open_decoder(Codec::H264).unwrap());
            let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1280, 720));
            state.rotation = Some(R0);
            state.first_output = false;
            state.decoder_has_decoded_any = true;
            p.candidate = Some(8);
            let mut frame = test_frame(9, true);
            assert!(!state.bootstrap_needs_reopen(&frame, &mut p, &mut decoder));
            if change_prefix {
                frame.data[4] = 2;
            }
            let status = PlaybackStatus::default();
            let stop = CancellationToken::new();
            let mailbox = DecodeMailbox::new(1, Codec::H264);
            let requests = KeyframeRequestSlot::default();
            mailbox.push_reset_with_rotation(rotation, 2, 2, Codec::H264, (1920, 1080));
            let NextDecodeWork::ResetEpoch(reset) = mailbox.recv_blocking() else {
                panic!()
            };
            state
                .handle_reset_epoch(
                    reset,
                    &mut p,
                    &mut decoder,
                    (1280, 720),
                    false,
                    &status,
                    &stop,
                    &mailbox,
                    &requests,
                )
                .unwrap();
            assert!(p.candidate.is_none());
            if state.bootstrap_needs_reopen(&frame, &mut p, &mut decoder) {
                state
                    .open_or_recover_decoder(
                        &mut p,
                        &mut decoder,
                        (1280, 720),
                        false,
                        &status,
                        &stop,
                        &mailbox,
                        &requests,
                    )
                    .unwrap();
            }
            decoder
                .as_mut()
                .unwrap()
                .decode_and_present(&mut p, frame, true)
                .unwrap();
            assert_eq!(p.committed, Some(9));
            assert_eq!(p.flush_calls, flushes);
            assert_eq!(p.open_codecs.lock().unwrap().len(), opens);
        }
    }

    #[test]
    fn mid_epoch_idr_reuses_decoder_across_vui_and_back_to_back_epoch_resets() {
        use super::super::Rotation::R0;
        let mut p = MockPresenter::default();
        let mut decoder = Some(p.open_decoder(Codec::H264).unwrap());
        let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1280, 720));
        state.rotation = Some(R0);
        state.first_output = false;
        state.decoder_has_decoded_any = true;

        // Initial IDR + mid-epoch IDR with changed VUI/SPS bytes never reopen D3D11VA.
        let idr1 = test_frame(1, true);
        assert!(!state.bootstrap_needs_reopen(&idr1, &mut p, &mut decoder));
        let mut idr3 = test_frame(3, true);
        idr3.data[4] = 2;
        assert!(!state.bootstrap_needs_reopen(&idr3, &mut p, &mut decoder));
        assert_eq!(p.flush_calls, 0);

        // Back-to-back EpochResets before any IDR output still reuse D3D11VA.
        let status = PlaybackStatus::default();
        let stop = CancellationToken::new();
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        let requests = KeyframeRequestSlot::default();
        for (gen_id, epoch) in [(2, 2), (3, 3)] {
            mailbox.push_reset_with_rotation(Some(R0), gen_id, epoch, Codec::H264, (1920, 1080));
            let NextDecodeWork::ResetEpoch(reset) = mailbox.recv_blocking() else {
                panic!();
            };
            state
                .handle_reset_epoch(
                    reset,
                    &mut p,
                    &mut decoder,
                    (1280, 720),
                    false,
                    &status,
                    &stop,
                    &mailbox,
                    &requests,
                )
                .unwrap();
        }
        assert_eq!(p.open_codecs.lock().unwrap().len(), 1);
        assert!(!state.bootstrap_needs_reopen(&idr3, &mut p, &mut decoder));
        assert_eq!(p.flush_calls, 1);

        // Post-reset IDR missing inline parameter sets must trigger reopen without calling flush.
        mailbox.push_reset_with_rotation(Some(R0), 4, 4, Codec::H264, (1920, 1080));
        let NextDecodeWork::ResetEpoch(reset) = mailbox.recv_blocking() else {
            panic!();
        };
        state
            .handle_reset_epoch(
                reset,
                &mut p,
                &mut decoder,
                (1280, 720),
                false,
                &status,
                &stop,
                &mailbox,
                &requests,
            )
            .unwrap();
        let idr_no_params = Frame {
            sequence: 4,
            capture_us: 33_332,
            random_access: true,
            data: vec![0, 0, 1, 0x65, 1],
        };
        assert!(!has_parameter_sets(Codec::H264, &idr_no_params));
        assert!(has_parameter_sets(Codec::H264, &idr1));
        assert!(!has_parameter_sets(
            Codec::Av1,
            &Frame {
                sequence: 5,
                capture_us: 41_665,
                random_access: true,
                data: super::super::session_tests::sample_keyframe(Codec::Av1),
            }
        ));
        assert!(state.bootstrap_needs_reopen(&idr_no_params, &mut p, &mut decoder));
        assert_eq!(p.flush_calls, 1);
    }

    #[test]
    fn catch_up_skip_to_latest_drains_backlog_without_blocking_normal_presents() {
        let t0 = Instant::now();
        // Before any frame has presented (initial / post-reset / post-recovery),
        // NEVER skip presenting even if the mailbox already has queued frames.
        assert!(!should_skip_present_for_catch_up(true, None, t0));
        assert!(!should_skip_present_for_catch_up(false, None, t0));

        // No backlog: never skip present regardless of how recently we presented.
        assert!(!should_skip_present_for_catch_up(false, Some(t0), t0));
        assert!(!should_skip_present_for_catch_up(
            false,
            Some(t0),
            t0 + Duration::from_millis(2),
        ));

        // Backlog active: skip intermediate presents up to the 10ms (< 1 60Hz VBlank) floor.
        assert!(should_skip_present_for_catch_up(true, Some(t0), t0));
        assert!(should_skip_present_for_catch_up(
            true,
            Some(t0),
            t0 + Duration::from_millis(9),
        ));
        assert!(!should_skip_present_for_catch_up(
            true,
            Some(t0),
            t0 + CATCH_UP_PRESENT_MAX_INTERVAL,
        ));
        assert!(!should_skip_present_for_catch_up(
            true,
            Some(t0),
            t0 + Duration::from_millis(80),
        ));

        // Resetting decode tracking clears last_present_at so post-reset /
        // post-recovery keyframes present immediately.
        let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1920, 1080));
        state.last_present_at = Some(t0);
        state.reset_decode_tracking();
        assert_eq!(state.last_present_at, None);

        // DecodeMailbox burst [F1, F2, F3]: F1 & F2 return catch_up_only == true
        // (skipped via decode_only), F3 (latest) returns catch_up_only == false.
        let mailbox = DecodeMailbox::new(1, Codec::H264);
        assert_eq!(mailbox.push_frame(1, test_frame(1, true), t0), (true, false));
        assert_eq!(
            mailbox.push_frame(1, test_frame(2, false), t0 + Duration::from_millis(5)),
            (true, false)
        );
        assert_eq!(
            mailbox.push_frame(1, test_frame(3, false), t0 + Duration::from_millis(10)),
            (true, false)
        );
        for (expected_seq, expected_catch_up) in [(1, true), (2, true), (3, false)] {
            match mailbox.recv_blocking() {
                NextDecodeWork::Frame {
                    frame,
                    catch_up_only,
                    ..
                } => {
                    assert_eq!(frame.sequence, expected_seq);
                    assert_eq!(catch_up_only, expected_catch_up);
                }
                _ => panic!("expected frame {expected_seq}"),
            }
        }

        // DecodeMailbox IDR peek fast-forward: [P4, P5, IDR6] drops P4/P5 and
        // hands IDR6 directly with catch_up_only == false.
        assert_eq!(
            mailbox.push_frame(1, test_frame(4, false), t0 + Duration::from_millis(15)),
            (true, false)
        );
        assert_eq!(
            mailbox.push_frame(1, test_frame(5, false), t0 + Duration::from_millis(20)),
            (true, false)
        );
        assert_eq!(
            mailbox.push_frame(1, test_frame(6, true), t0 + Duration::from_millis(25)),
            (true, false)
        );
        match mailbox.recv_blocking() {
            NextDecodeWork::Frame {
                frame,
                catch_up_only,
                ..
            } => {
                assert_eq!(frame.sequence, 6);
                assert!(frame.random_access);
                assert!(!catch_up_only);
            }
            _ => panic!("expected fast-forwarded IDR 6"),
        }
    }

    #[test]
    fn resize_idle_presenter_drops_lost_device_and_retains_healthy_presenter() {
        let mut p = MockPresenter::default();
        let mut decoder = p.open_decoder(Codec::H264).unwrap();
        decoder
            .decode_and_present(&mut p, test_frame(10, true), true)
            .unwrap();
        decoder.decode_only(&mut p, test_frame(11, false)).unwrap();
        let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1280, 720));
        state.last_catch_up = Some((11, Instant::now()));
        let mut decoder = Some(decoder);
        state
            .handle_reset_epoch(
                PendingReset {
                    rotation: None,
                    generation: 2,
                    epoch: 2,
                    codec: Codec::H264,
                    expected_size: (1280, 720),
                },
                &mut p,
                &mut decoder,
                (1280, 720),
                false,
                &PlaybackStatus::default(),
                &CancellationToken::new(),
                &DecodeMailbox::new(2, Codec::H264),
                &KeyframeRequestSlot::default(),
            )
            .unwrap();
        assert_eq!(p.candidate, None);
        assert!(state.flush_candidate(&mut p, true).unwrap().is_none());
        let mut presenter = Some(p);
        resize_idle_presenter(&mut presenter, 1280, 720, true, true);
        let p = presenter.as_ref().expect("healthy presenter retained");
        assert_eq!(p.resize_calls, vec![(1280, 720)]);
        assert_eq!(p.repainted, Some(10));
        assert!(p.clear_calls.is_empty());

        // Device loss on repaint drops the presenter so next attempt reopens cleanly.
        presenter.as_mut().unwrap().repaint_fault =
            Some(BridgeFault(HwBackend::ERR_DEVICE_LOST, "present failed"));
        resize_idle_presenter(&mut presenter, 1440, 900, false, true);
        assert!(presenter.is_none());

        // Device loss on resize itself also drops the presenter.
        let mut presenter2 = Some(MockPresenter {
            resize_fault: Some(BridgeFault(HwBackend::ERR_DEVICE_LOST, "")),
            ..MockPresenter::default()
        });
        resize_idle_presenter(&mut presenter2, 1600, 900, true, false);
        assert!(presenter2.is_none());
    }

    #[test]
    fn deferred_present_requires_a_matching_dxgi_receipt() {
        let mut p = MockPresenter {
            committed: Some(1),
            candidate: Some(2),
            skip_present: true,
            ..Default::default()
        };
        let mut state = DecodeWorkerState::new(Codec::H264, 1, 1, (1920, 1080), (1280, 720));
        let now = Instant::now();
        state.last_catch_up = Some((2, now));
        assert_eq!(state.flush_candidate(&mut p, false).unwrap(), None);
        assert_eq!(p.committed, Some(1));
        p.skip_present = false;
        state.last_catch_up = Some((2, now));
        assert_eq!(state.flush_candidate(&mut p, true).unwrap(), Some((2, now)));
        p.candidate = Some(3);
        p.recover(1280, 720).unwrap();
        assert_eq!((p.candidate, p.committed), (None, None));
    }

    #[test]
    fn sticky_presented_flag_survives_in_session_switching_phase() {
        let status = PlaybackStatus::default();
        let presented_any = AtomicBool::new(false);
        status.ready(Codec::H264, None, (1920, 1080));
        status.presented(std::time::Instant::now());
        presented_any.store(true, Ordering::Release);
        assert_eq!(status.snapshot().phase, ViewerPhase::Live);

        // Mid-session codec switch moves terminal phase out of Live to Switching.
        status.switching_in_session(Codec::Hevc);
        assert_eq!(status.snapshot().phase, ViewerPhase::Switching);
        assert!(
            presented_any.load(Ordering::Acquire),
            "sticky presented flag must stay true when disconnecting during Switching"
        );
    }

    #[tokio::test]
    async fn negotiated_codec_sync_avoids_redundant_switch_and_preserves_codec_on_local_edits() {
        let initial = ViewerPrefs::default(); // codec: Codec::Av1
        let store = ViewerPrefsStore::in_memory(initial);
        let vsync = AtomicBool::new(initial.vsync);
        let status = PlaybackStatus::default();
        let window_updates = Mutex::new(Vec::new());
        let mut consumer = ViewerPreferenceConsumer {
            last_rev: 0,
            last_prefs: initial,
            settings: session_settings(initial, None),
            monitor: None,
            vsync: &vsync,
            apply_audio: &|_| {},
            status: &status,
            set_window: &|prefs| window_updates.lock().unwrap().push(prefs),
        };
        let mut guard = DisplayAdoptionGuard::default();

        // Host does not support AV1 and negotiates HEVC on open.
        consumer.sync_negotiated_codec(Codec::Hevc);
        assert_eq!(consumer.settings.codec, Codec::Hevc);

        // Local overlay patches (OSD toggle + orb position) must not trigger
        // redundant network `UpdateSettings` or revert to unsupported AV1.
        let osd_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::OsdEnabled(true),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(osd_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::None
        );
        assert_eq!(consumer.settings.codec, Codec::Hevc);

        let orb_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::OrbPosition {
                x_bps: 4_200,
                y_bps: 6_800,
            },
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(orb_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::None
        );
        assert_eq!(consumer.settings.codec, Codec::Hevc);
        let last_win = *window_updates.lock().unwrap().last().unwrap();
        assert!(last_win.osd_enabled);
        assert_eq!(last_win.orb_x_bps, Some(4_200));
        assert_eq!(last_win.orb_y_bps, Some(6_800));

        // Changing FPS keeps the negotiated HEVC codec instead of reverting to disk AV1.
        let fps_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::TargetFps(super::super::TargetFps::Fps120),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(fps_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::UpdateSettings {
                codec_changed: false
            }
        );
        assert_eq!(consumer.settings.codec, Codec::Hevc);
        assert_eq!(consumer.settings.target_fps, super::super::TargetFps::Fps120);

        // Clicking the already-running negotiated codec (HEVC) persists to store
        // without triggering a redundant in-session codec switch.
        let same_codec = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::Codec(Codec::Hevc),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(same_codec, PrefsPhase::Playing(&mut guard)),
            PrefsAction::None
        );
        assert_eq!(store.current().codec, Codec::Hevc);

        // Explicitly switching to H.264 emits `UpdateSettings { codec_changed: true }`.
        let h264_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::Codec(Codec::H264),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(h264_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::UpdateSettings {
                codec_changed: true
            }
        );
        assert_eq!(consumer.settings.codec, Codec::H264);
    }

    #[tokio::test]
    async fn failed_prefs_disk_save_still_applies_in_memory_and_emits_update_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("readonly-blocker");
        fs::write(&blocker, b"not a directory").expect("create blocking file");

        let store = ViewerPrefsStore::open(blocker);
        let initial = store.current();
        let vsync = AtomicBool::new(initial.vsync);
        let status = PlaybackStatus::default();
        let window_updates = Mutex::new(Vec::new());
        let mut consumer = ViewerPreferenceConsumer {
            last_rev: 0,
            last_prefs: initial,
            settings: session_settings(initial, None),
            monitor: None,
            vsync: &vsync,
            apply_audio: &|_| {},
            status: &status,
            set_window: &|prefs| window_updates.lock().unwrap().push(prefs),
        };
        let mut guard = DisplayAdoptionGuard::default();

        // Disk save fails, yet codec change must still apply in memory and emit UpdateSettings.
        let codec_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::Codec(Codec::H264),
            PrefsSource::Viewer,
        )
        .await;
        assert!(matches!(
            codec_change,
            ViewerPreferenceChange::InMemoryPatch(ViewerPrefsPatch::Codec(Codec::H264), _)
        ));
        assert_eq!(
            consumer.apply(codec_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::UpdateSettings {
                codec_changed: true
            }
        );
        assert_eq!(consumer.settings.codec, Codec::H264);

        // A second failed save stacks on top of the in-memory state without losing H.264.
        let fps_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::TargetFps(super::super::TargetFps::Fps120),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(fps_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::UpdateSettings {
                codec_changed: false
            }
        );
        assert_eq!(consumer.settings.codec, Codec::H264);
        assert_eq!(consumer.settings.target_fps, super::super::TargetFps::Fps120);

        // Local overlay toggles still sync to the window without network UpdateSettings.
        let osd_change = ViewerPreferenceChange::apply_patch_or_in_memory(
            &store,
            ViewerPrefsPatch::OsdEnabled(true),
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(osd_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::None
        );
        let latest_win = *window_updates.lock().unwrap().last().unwrap();
        assert!(latest_win.osd_enabled);
        assert_eq!(latest_win.codec, Codec::H264);
        assert_eq!(latest_win.target_fps, super::super::TargetFps::Fps120);

        // Failed display pick still emits UpdateSettings for the chosen display.
        let display_change = ViewerPreferenceChange::select_display_or_in_memory(
            &store,
            2,
            PrefsSource::Viewer,
        )
        .await;
        assert_eq!(
            consumer.apply(display_change, PrefsPhase::Playing(&mut guard)),
            PrefsAction::UpdateSettings {
                codec_changed: false
            }
        );
        assert_eq!(consumer.settings.display_id, Some(2));
    }

    #[test]
    fn proxy_open_failure_maps_non_retryable_and_typed_issues_without_false_retries() {
        for (issue, retryable) in [
            (StreamIssue::Denied, false),
            (StreamIssue::Busy, true),
            (StreamIssue::Hardware, false),
            (StreamIssue::InvalidMedia, false),
            (StreamIssue::NoDisplay, false),
            (StreamIssue::HostFailed, false),
            (StreamIssue::Window, false),
            (StreamIssue::Connection, false),
        ] {
            let err = proxy_open_failure_to_client_error(UserViewerOpenFailure {
                issue: Some(issue),
                message: format!("detail:{issue:?}"),
                retryable,
            });
            assert_eq!(stream_issue_from_error(&err), issue, "{issue:?}");
            assert!(!retry_open(&err), "must not retry {issue:?}");
            assert!(err.to_string().contains(&format!("detail:{issue:?}")));
        }

        let unknown_terminal = proxy_open_failure_to_client_error(UserViewerOpenFailure {
            issue: None,
            message: "terminal pipe error".into(),
            retryable: false,
        });
        assert_eq!(
            stream_issue_from_error(&unknown_terminal),
            StreamIssue::Connection
        );
        assert!(!retry_open(&unknown_terminal));

        for (issue, retryable) in [
            (Some(StreamIssue::Interrupted), true),
            (Some(StreamIssue::Connection), true),
            (None, true),
        ] {
            let err = proxy_open_failure_to_client_error(UserViewerOpenFailure {
                issue,
                message: "transient".into(),
                retryable,
            });
            assert!(retry_open(&err), "expected retryable for {issue:?}");
        }
    }
}
