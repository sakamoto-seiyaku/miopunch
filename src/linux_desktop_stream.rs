//! Linux X11 capture/encode adapter. A listed encoder is only a candidate:
//! it must deliver a complete Annex-B bootstrap before the v3 handshake.
use miocube_types::desktop_stream::InputDeltaRemainder;

use crate::{
    desktop_input::{Button, Input, Point},
    desktop_stream::{
        Codec, CongestionRateController, DesktopStreamHost, DirectInput, DisplayDescriptor,
        DisplayTopology, Frame, HostControlItem, HostSession, HostStreamItem, InputCapabilities,
        MouseButton, RateAction, Rotation, StreamSettings, TargetFps, VerifiedCapture,
        VideoCaptureKind, ViewerCapabilities, ViewerEvent, effective_ceiling_kbps,
        encode_dimensions_for_cap,
    },
    desktop_stream_wire::{MAX_MEDIA_FRAME_BYTES, validate_first},
    linux_desktop_input::{X11, X11_WHEEL_BATCH_TICKS, screen_size},
    linux_desktop_session::{self as session, SessionKind},
};
use std::{
    future::Future,
    io,
    pin::Pin,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::mpsc,
    time::timeout,
};

pub const X11_INPUTS: InputCapabilities = InputCapabilities {
    absolute_pointer: true,
    keyboard: true,
    native_touch: false,
    max_contacts: 0,
    relative_pointer: true,
    extended_mouse_buttons: true,
    horizontal_scroll: true,
    text_commit: false,
    sas: false,
};

#[derive(Debug, serde::Serialize)]
pub struct StreamSupport {
    pub session: SessionKind,
    pub screen: Option<(u32, u32)>,
    pub pipewire: bool,
    pub screencast_portal: bool,
    pub encoders: Vec<&'static str>,
    pub h264_decoder: bool,
    pub inputs: InputCapabilities,
    pub reason: Option<String>,
}

impl StreamSupport {
    /// This describes a video-only viewer. Control must be supplied by the
    /// viewing window, never inferred from the host's XTEST capabilities.
    pub fn viewer(&self) -> Option<ViewerCapabilities> {
        (self.h264_decoder && self.session != SessionKind::Headless).then(|| ViewerCapabilities {
            codecs: vec![Codec::H264],
            profiles: Vec::new(),
            strict_codec: true,
            inputs: InputCapabilities::default(),
            opus_48k_stereo: false,
            datagrams: false,
        })
    }
}

const ENCODERS: [&str; 3] = ["h264_vaapi", "h264_nvenc", "libx264"];

fn listed(list: &str, name: &str) -> bool {
    list.lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}

fn source_error(kind: SessionKind, pipewire: bool, portal: bool) -> Option<&'static str> {
    match kind {
        SessionKind::Headless => Some("无图形会话，无法采集桌面"),
        SessionKind::Wayland if !pipewire || !portal => {
            Some("Wayland 缺少 PipeWire 或 ScreenCast 门户")
        }
        SessionKind::Wayland => Some("Wayland 未取得 ScreenCast 授权和 PipeWire 节点"),
        SessionKind::X11 => None,
    }
}

async fn inventory(flag: &str) -> String {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", flag])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match timeout(Duration::from_secs(2), output).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

pub async fn probe() -> io::Result<StreamSupport> {
    let desktop = tokio::task::spawn_blocking(session::probe)
        .await
        .map_err(io::Error::other)?;
    let pipewire = desktop
        .libraries
        .get("libpipewire-0.3.so.0")
        .is_some_and(Option::is_some);
    let screencast_portal = desktop.portals.get("ScreenCast") == Some(&true);
    let mut support = StreamSupport {
        session: desktop.kind,
        screen: None,
        pipewire,
        screencast_portal,
        encoders: Vec::new(),
        h264_decoder: false,
        inputs: InputCapabilities::default(),
        reason: source_error(desktop.kind, pipewire, screencast_portal).map(str::to_owned),
    };
    if desktop.kind == SessionKind::Headless {
        return Ok(support);
    }
    let (encoders, decoders, devices) = tokio::join!(
        inventory("-encoders"),
        inventory("-decoders"),
        inventory("-devices")
    );
    support.h264_decoder = listed(&decoders, "h264");
    support.encoders = ENCODERS
        .into_iter()
        .filter(|name| listed(&encoders, name))
        .collect();
    if support.reason.is_some() {
        return Ok(support);
    }
    match tokio::task::spawn_blocking(screen_size)
        .await
        .map_err(io::Error::other)?
    {
        Err(error) => support.reason = Some(error.to_string()),
        Ok(size) => {
            support.screen = Some(size);
            if !listed(&devices, "x11grab") {
                support.reason = Some("缺少 FFmpeg 或 x11grab 采集设备".into());
            } else if support.encoders.is_empty() {
                support.reason = Some("FFmpeg 无可用的 H.264 编码器".into());
            } else if tokio::task::spawn_blocking(|| X11::open().is_ok())
                .await
                .unwrap_or(false)
            {
                support.inputs = X11_INPUTS;
            }
        }
    }
    Ok(support)
}

// tee writes one framecrc descriptor BEFORE the matching Annex-B bytes.
// Neither pipe needs another packet to delimit this one. Keep partial reads
// in the owner so a settings/telemetry select cannot desynchronize the pipes.
#[derive(Default)]
struct PacketReader {
    line: Vec<u8>,
    bytes: Vec<u8>,
    filled: usize,
    pts: u64,
}

impl PacketReader {
    async fn read(
        &mut self,
        index: &mut (impl tokio::io::AsyncBufRead + Unpin),
        data: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> io::Result<(u64, Vec<u8>)> {
        while self.bytes.is_empty() {
            if index.read_until(b'\n', &mut self.line).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if self.line.starts_with(b"#") {
                self.line.clear();
                continue;
            }
            let mut fields = std::str::from_utf8(&self.line)
                .map_err(|_| invalid_frame())?
                .split(',')
                .map(str::trim);
            if fields.next() != Some("0") {
                return Err(invalid_frame());
            }
            self.pts = fields
                .nth(1)
                .and_then(|n| n.parse().ok())
                .ok_or_else(invalid_frame)?;
            let length = fields
                .nth(1)
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=MAX_MEDIA_FRAME_BYTES).contains(n))
                .ok_or_else(invalid_frame)?;
            self.line.clear();
            self.bytes.resize(length, 0);
        }
        while self.filled < self.bytes.len() {
            let n = data.read(&mut self.bytes[self.filled..]).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.filled += n;
        }
        self.filled = 0;
        Ok((self.pts, std::mem::take(&mut self.bytes)))
    }
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "H.264 访问单元无效或超过帧上限")
}

fn pack(data: Vec<u8>, sequence: u64, capture_us: u64) -> io::Result<Frame> {
    let mut idr = false;
    let mut slice = false;
    for nal in data.windows(4).filter(|n| n[..3] == [0, 0, 1]) {
        match nal[3] & 31 {
            5 => idr = true,
            1 => slice = true,
            _ => {}
        }
    }
    if !idr && !slice {
        return Err(invalid_frame());
    }
    let frame = Frame {
        sequence,
        capture_us,
        random_access: idr,
        data,
    };
    frame.encode_header()?;
    if idr || sequence == 1 {
        validate_first(Codec::H264, &frame)?;
    }
    Ok(frame)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CapturePlan {
    source: (u32, u32),
    size: (u32, u32),
    fps: TargetFps,
    kbps: u32,
}

impl CapturePlan {
    fn new(settings: StreamSettings, source: (u32, u32)) -> io::Result<Self> {
        if settings.codec != Codec::H264
            || settings.display_id.is_some_and(|id| id != 1)
            || settings.host_display_mode == crate::desktop_stream::HostDisplayMode::UseClient
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux 仅支持 X11 根桌面 H.264，并保持主机显示模式",
            ));
        }
        let size = encode_dimensions_for_cap(source.0, source.1, settings.resolution_cap)?;
        Ok(Self {
            source,
            size,
            fps: settings.target_fps,
            kbps: effective_ceiling_kbps(settings, size.0, size.1, None),
        })
    }
}

// Keep the last working plan until the requested encoder has produced a
// validated bootstrap. Settings can change again while FFmpeg is starting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SwitchReason {
    Settings,
    Recovery,
    Congestion,
}

struct CaptureSwitch<T> {
    active: CapturePlan,
    // Last accepted user plan, independent of adaptive bitrate and recovery.
    desired: CapturePlan,
    pending: Option<(CapturePlan, T, SwitchReason)>,
}

impl<T> CaptureSwitch<T> {
    fn schedule(&mut self, plan: CapturePlan, worker: T, reason: SwitchReason) {
        self.pending = Some((plan, worker, reason));
    }

    fn request(
        &mut self,
        settings: StreamSettings,
        start: impl FnOnce(CapturePlan) -> T,
    ) -> io::Result<()> {
        let plan = match CapturePlan::new(settings, self.active.source) {
            Ok(plan) => plan,
            Err(error) => {
                if matches!(self.pending, Some((_, _, SwitchReason::Settings))) {
                    self.pending = None;
                    self.desired = self.active;
                }
                return Err(error);
            }
        };
        if plan == self.desired {
            return Ok(());
        }
        self.desired = plan;
        self.pending = (plan != self.active).then(|| (plan, start(plan), SwitchReason::Settings));
        Ok(())
    }

    fn complete<R>(&mut self, result: io::Result<R>) -> io::Result<R> {
        let (plan, _, reason) = self
            .pending
            .take()
            .expect("only a pending capture can finish");
        match result {
            Ok(replacement) => {
                self.active = plan;
                Ok(replacement)
            }
            Err(error) => {
                if reason == SwitchReason::Settings {
                    self.desired = self.active;
                }
                Err(error)
            }
        }
    }

    // Linearize bootstrap against the latest settings. A completed future
    // must be consumed even if a newer request wins the race.
    fn commit<R>(
        &mut self,
        latest: StreamSettings,
        unread: bool,
        result: io::Result<R>,
    ) -> Option<io::Result<R>> {
        if unread
            && matches!(self.pending, Some((_, _, SwitchReason::Settings)))
            && CapturePlan::new(latest, self.active.source).ok() != Some(self.desired)
        {
            self.pending = None;
            self.desired = self.active;
            return None;
        }
        Some(self.complete(result))
    }
}

/// Real x11grab output. FFmpeg uses XCB shared memory when possible and
/// ordinary GetImage otherwise. Dropping this owner terminates capture.
pub struct LinuxCapture {
    process: Child,
    stdout: ChildStdout,
    index: BufReader<ChildStderr>,
    packet: PacketReader,
    fps: u32,
    pub encoder: &'static str,
    pub source: (u32, u32),
    pub size: (u32, u32),
    first: Option<Frame>,
    sequence: u64,
    origin: Instant,
}

impl LinuxCapture {
    pub async fn open(settings: StreamSettings) -> io::Result<Self> {
        timeout(Duration::from_secs(7), async {
            if !session::session_kind().can_host_desktop_stream() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "需要原生 X11 图形会话",
                ));
            }
            let source = tokio::task::spawn_blocking(screen_size)
                .await
                .map_err(io::Error::other)??;
            Self::start(CapturePlan::new(settings, source)?, &ENCODERS).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "等待 Linux 桌面首帧超时"))?
    }

    async fn start(plan: CapturePlan, encoders: &[&'static str]) -> io::Result<Self> {
        let source = plan.source;
        let (w, h) = plan.size;
        let fps = plan.fps.as_u32();
        let bitrate = format!("{}k", plan.kbps);
        let display = std::env::var_os("DISPLAY").ok_or(io::ErrorKind::NotFound)?;
        for &encoder in encoders {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-nostdin", "-hide_banner", "-loglevel", "quiet"]);
            if encoder == "h264_vaapi" {
                let device = "/dev/dri/renderD128";
                if !std::path::Path::new(device).exists() {
                    continue;
                }
                cmd.args(["-vaapi_device", device]);
            }
            cmd.args([
                "-f",
                "x11grab",
                "-framerate",
                &fps.to_string(),
                "-video_size",
                &format!("{}x{}", source.0, source.1),
                "-i",
            ])
            .arg(&display)
            .args([
                "-an",
                "-map",
                "0:v:0",
                "-vsync",
                "0",
                "-c:v",
                encoder,
                "-bf",
                "0",
                "-g",
                &(fps / 2).to_string(),
                "-b:v",
                &bitrate,
                "-maxrate",
                &bitrate,
                "-bufsize",
                &crate::desktop_stream::tight_vbv_buffer_bits(plan.kbps, fps).to_string(),
            ]);
            let filter = match encoder {
                "h264_vaapi" => format!("format=bgra,hwupload,scale_vaapi=w={w}:h={h}:format=nv12"),
                "h264_nvenc" => {
                    cmd.args(["-tune", "ull", "-zerolatency", "1"]);
                    format!("scale={w}:{h},format=yuv420p")
                }
                _ => {
                    cmd.args([
                        "-preset",
                        "ultrafast",
                        "-tune",
                        "zerolatency",
                        "-x264-params",
                        "repeat-headers=1:scenecut=0",
                    ]);
                    format!("scale={w}:{h},format=yuv420p")
                }
            };
            let origin = Instant::now();
            let mut process = cmd
                .args([
                    "-vf",
                    &filter,
                    "-f",
                    "tee",
                    "[f=framecrc:flush_packets=1]pipe:2|[f=h264:flush_packets=1]pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let stdout = process
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("无法读取 FFmpeg 输出"))?;
            let index = BufReader::new(process.stderr.take().ok_or_else(invalid_frame)?);
            let mut capture = Self {
                process,
                stdout,
                index,
                packet: PacketReader::default(),
                fps,
                encoder,
                source,
                size: (w, h),
                first: None,
                sequence: 0,
                origin,
            };
            if let Ok(Ok(frame)) = timeout(Duration::from_millis(1500), capture.next_frame()).await
            {
                capture.first = Some(frame);
                return Ok(capture);
            }
            let _ = capture.process.kill().await;
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "X11 采集失败或 H.264 编码器未产生有效 SPS、PPS 和 IDR",
        ))
    }

    fn verified(&self, fps: TargetFps, source: VideoCaptureKind) -> io::Result<VerifiedCapture> {
        VerifiedCapture::linux(
            Codec::H264,
            self.size.0,
            self.size.1,
            fps,
            source,
            Rotation::R0,
            Some(self.encoder.to_owned()),
        )
    }

    pub async fn next_frame(&mut self) -> io::Result<Frame> {
        if let Some(frame) = self.first.take() {
            return Ok(frame);
        }
        let (pts, data) = self.packet.read(&mut self.index, &mut self.stdout).await?;
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid_frame)?;
        pack(
            data,
            self.sequence,
            pts.saturating_mul(1_000_000) / u64::from(self.fps),
        )
    }
}

#[derive(Default)]
struct Remainders {
    motion: [InputDeltaRemainder; 2],
    wheel: [InputDeltaRemainder; 2],
}

impl Remainders {
    fn release(&mut self, release_pressed: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        *self = Self::default();
        release_pressed()
    }

    fn wheel(
        &mut self,
        delta_x: i32,
        delta_y: i32,
        release_pending: &dyn Fn() -> bool,
        mut inject_batch: impl FnMut(bool, i32) -> io::Result<()>,
    ) -> io::Result<()> {
        let x = self.wheel[0].take_whole(delta_x);
        let y = self.wheel[1].take_whole(delta_y);
        for (horizontal, mut ticks) in [(true, x), (false, y)] {
            while ticks != 0 {
                if release_pending() {
                    return Ok(());
                }
                let batch = ticks.clamp(-X11_WHEEL_BATCH_TICKS, X11_WHEEL_BATCH_TICKS);
                inject_batch(horizontal, batch)?;
                ticks -= batch;
            }
        }
        Ok(())
    }
}

struct Injector {
    x: X11,
    screen: (u32, u32),
    pending: Remainders,
}

impl Injector {
    fn event(&mut self, event: ViewerEvent, release_pending: &dyn Fn() -> bool) -> io::Result<()> {
        match event {
            ViewerEvent::ReleaseInput => self.pending.release(|| self.x.release_all()),
            ViewerEvent::Pointer { x, y } => {
                let scale = |value: u16, extent: u32| {
                    (u64::from(value) * u64::from(extent - 1) / 65535) as i32
                };
                self.x
                    .place(Point::new(scale(x, self.screen.0), scale(y, self.screen.1)))
            }
            ViewerEvent::Key { usage, down } => self.x.inject_stream_key(usage, down),
            ViewerEvent::Button { button, down } => {
                let button = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                    MouseButton::X1 => Button::Back,
                    MouseButton::X2 => Button::Forward,
                };
                self.x.inject(Input::Button { button, down })
            }
            ViewerEvent::RelativePointer { dx, dy } => {
                let delta = Point::new(
                    self.pending.motion[0].take_whole(dx),
                    self.pending.motion[1].take_whole(dy),
                );
                if delta != Point::default() {
                    self.x.inject(Input::Motion(delta))?;
                }
                Ok(())
            }
            ViewerEvent::Wheel { delta_x, delta_y } => {
                self.pending
                    .wheel(delta_x, delta_y, release_pending, |horizontal, ticks| {
                        self.x.inject_wheel_batch(horizontal, ticks)
                    })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "未协商此输入类型",
            )),
        }
    }
}

pub struct LinuxDesktopStreamHost {
    source: VideoCaptureKind,
}

impl LinuxDesktopStreamHost {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            source: VideoCaptureKind::LinuxX11,
        })
    }

    async fn run(&self, mut session: HostSession, capture: &mut LinuxCapture) -> io::Result<()> {
        let initial = session.initial_settings();
        let mut settings = session.settings_updates();
        let verified = capture.verified(initial.target_fps, self.source)?;
        let screen = capture.source;
        let topology = DisplayTopology {
            displays: vec![DisplayDescriptor {
                id: 1,
                name: "X11 桌面".into(),
                width: screen.0,
                height: screen.1,
                origin_x: 0,
                origin_y: 0,
                refresh_hz: 0,
                primary: true,
                device_name: String::new(),
            }],
            active_display_id: Some(1),
            mode_notice: None,
        };
        session.set_displays(topology.clone());
        let mut injector =
            if session.offer().inputs.intersection(X11_INPUTS) != InputCapabilities::default() {
                tokio::task::spawn_blocking(X11::open)
                    .await
                    .map_err(io::Error::other)?
                    .ok()
                    .map(|x| Injector {
                        x,
                        screen,
                        pending: Remainders::default(),
                    })
            } else {
                None
            };
        let granted = if injector.is_some() {
            X11_INPUTS
        } else {
            InputCapabilities::default()
        };
        let allowed = session.offer().inputs.intersection(granted);
        session.set_input_capabilities(granted);
        let (tx, rx) = mpsc::channel(2);
        let (controls, control_rx) = mpsc::channel(4);
        let mut recovery = session.recovery_epochs();
        let backlog = session.backlog_signal();
        let resets = session.media_backlog_resets();
        let mut telemetry = session.telemetry();
        let mut input = DirectInput::start_interruptible(&session, move || {
            move |event, release_pending: &dyn Fn() -> bool| {
                let Some(event) = event else { return Ok(false) };
                if event != ViewerEvent::ReleaseInput && !allowed.allows(&event) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                match &mut injector {
                    Some(input) => input.event(event, release_pending)?,
                    None if event == ViewerEvent::ReleaseInput => (),
                    None => return Err(io::ErrorKind::PermissionDenied.into()),
                }
                Ok(false)
            }
        })?;
        let mut input_done = input.completion();
        let serve =
            session.serve_capture(verified, rx, Some(control_rx), |event| input.enqueue(event));
        let feed = async {
            type Bootstrap = io::Result<(LinuxCapture, VerifiedCapture, Frame)>;
            let active = CapturePlan::new(initial, screen)?;
            let mut switch = CaptureSwitch::<futures_util::future::BoxFuture<'_, Bootstrap>> {
                active,
                desired: active,
                pending: None,
            };
            let notice = |error: io::Error| {
                controls.send(HostControlItem::Displays(DisplayTopology {
                    mode_notice: Some(error.to_string()),
                    ..topology.clone()
                }))
            };
            let mut sequence = 0u64;
            let origin = capture.origin;
            let mut rate = CongestionRateController::new(
                initial,
                capture.size.0,
                capture.size.1,
                telemetry.route(),
                origin,
            );
            let mut seen = 0;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let start = |plan: CapturePlan,
                         encoder: &'static str|
             -> futures_util::future::BoxFuture<'_, Bootstrap> {
                Box::pin(async move {
                    let mut replacement = LinuxCapture::start(plan, &[encoder]).await?;
                    let verified = replacement.verified(plan.fps, self.source)?;
                    let first = replacement.next_frame().await?;
                    Ok((replacement, verified, first))
                })
            };
            let geometry = async {
                crate::linux_desktop_input::screen_size_changed(screen).await?;
                Err::<(), _>(io::Error::other("桌面尺寸已改变，请重新连接"))
            };
            tokio::pin!(geometry);
            let mut dropping = false;
            loop {
                let item = tokio::select! {
                    biased;
                    result = &mut geometry => return result,
                    changed = recovery.changed() => {
                        changed.map_err(|_| io::ErrorKind::BrokenPipe)?;
                        if recovery.borrow_and_update().is_some() {
                            dropping = true;
                            if switch.pending.is_none() {
                                let mut plan = switch.active;
                                let current = resets.load(std::sync::atomic::Ordering::Acquire);
                                if seen != current {
                                    seen = current;
                                    rate.on_backlog_reset(Instant::now());
                                    plan.kbps = rate.target_bitrate_kbps();
                                    plan.fps = rate.effective_fps();
                                }
                                switch.schedule(plan, start(plan, capture.encoder), SwitchReason::Recovery);
                            }
                        }
                        continue;
                    }
                    _ = tick.tick() => {
                        let now = Instant::now();
                        let current = resets.load(std::sync::atomic::Ordering::Acquire);
                        if current != seen {
                            seen = current;
                            rate.on_backlog_reset(now);
                        }
                        let (sample, drained) = telemetry.sample_with_drain();
                        rate.observe_delivery(now, sample, drained);
                        if switch.pending.is_none()
                            && let RateAction::ReopenEncoder { bitrate_kbps, fps, .. } = rate.poll_action(now, false)
                        {
                            let plan = CapturePlan { kbps: bitrate_kbps, fps, ..switch.active };
                            switch.schedule(plan, start(plan, capture.encoder), SwitchReason::Congestion);
                        }
                        continue;
                    }
                    changed = settings.changed() => {
                        changed.map_err(|_| io::ErrorKind::BrokenPipe)?;
                        let next = *settings.borrow_and_update();
                        let previous = switch.desired;
                        if let Err(error) = switch.request(next, |plan| start(plan, capture.encoder)) {
                            notice(error).await.map_err(|_| io::ErrorKind::BrokenPipe)?;
                        } else if previous != switch.desired && switch.desired == switch.active {
                            let plan = switch.active;
                            rate.on_settings_changed(Instant::now(), next, plan.size.0, plan.size.1, telemetry.route());
                        }
                        if dropping && switch.pending.is_none() {
                            switch.schedule(switch.active, start(switch.active, capture.encoder), SwitchReason::Recovery);
                        }
                        continue;
                    }
                    result = async {
                        let (_, start, _) = switch.pending.as_mut().unwrap();
                        start.await
                    }, if switch.pending.is_some() => {
                        let old = switch.active;
                        let (latest, apply_settings, completed) = {
                            let snapshot = settings.borrow();
                            let apply = matches!(switch.pending, Some((_, _, SwitchReason::Settings)));
                            (*snapshot, apply, switch.commit(*snapshot, snapshot.has_changed(), result))
                        };
                        let Some(completed) = completed else { continue };
                        match completed {
                            Err(error) => {
                                dropping = false;
                                notice(error).await.map_err(|_| io::ErrorKind::BrokenPipe)?;
                                continue;
                            }
                            Ok((replacement, verified, mut first_frame)) => {
                                *capture = replacement;
                                let plan = switch.active;
                                let now = Instant::now();
                                if apply_settings {
                                    rate.on_settings_changed(now, latest, plan.size.0, plan.size.1, telemetry.route());
                                }
                                rate.mark_applied(now, plan.kbps, plan.fps);
                                dropping = false;
                                sequence += 1;
                                first_frame.sequence = sequence;
                                first_frame.capture_us += capture.origin.duration_since(origin).as_micros() as u64;
                                if old.size == plan.size && old.fps == plan.fps {
                                    HostStreamItem::Frame(first_frame)
                                } else {
                                    HostStreamItem::Reconfigured {
                                        capture: verified,
                                        first_frame,
                                        topology: Some(topology.clone()),
                                        on_epoch_switch: None,
                                    }
                                }
                            }
                        }
                    }
                    frame = capture.next_frame() => {
                        let mut frame = frame?;
                        sequence += 1;
                        frame.sequence = sequence;
                        frame.capture_us += capture.origin.duration_since(origin).as_micros() as u64;
                        if dropping && !frame.random_access { continue; }
                        dropping = false;
                        HostStreamItem::Frame(frame)
                    }
                };
                if matches!(&item, HostStreamItem::Frame(frame) if !frame.random_access) {
                    match tx.try_send(Ok(item)) {
                        Ok(()) => (),
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            dropping = true;
                            backlog.signal();
                            rate.on_backlog_reset(Instant::now());
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            return Err(io::ErrorKind::BrokenPipe.into());
                        }
                    }
                    continue;
                }
                tx.send(Ok(item))
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
        };
        let result = tokio::select! {
            biased;
            finished = &mut input_done => return finished.map_err(io::Error::other)?,
            result = serve => result,
            result = feed => result,
        };
        input.stop();
        result.and(input_done.await.map_err(io::Error::other)?)
    }
}

impl DesktopStreamHost for LinuxDesktopStreamHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let cancel = session.cancellation();
            let profiles: Vec<_> = session
                .offer()
                .initial_profiles()
                .filter(|profile| profile.codec == Codec::H264)
                .collect();
            let mut profiles = profiles.into_iter().peekable();
            let mut capture = loop {
                let profile = profiles
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "NoCommonVideo"))?;
                let settings = session.select_profile(|p| p == profile)?;
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(()),
                    result = LinuxCapture::open(settings) => result,
                };
                match result {
                    Err(e)
                        if e.kind() == io::ErrorKind::Unsupported && profiles.peek().is_some() =>
                    {
                        continue;
                    }
                    result => break result?,
                }
            };
            let result = self.run(session, &mut capture).await;
            // Dropping run releases held X11 input before waiting for FFmpeg to exit.
            let _ = capture.process.kill().await;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_effective_supported_video_changes_replace_capture() {
        use crate::desktop_stream::EncodeResolutionCap;
        let mut settings = StreamSettings::with_codec(Codec::H264);
        let active = CapturePlan::new(settings, (1920, 1080)).unwrap();
        let mut switch = CaptureSwitch {
            active,
            desired: active,
            pending: None,
        };
        settings.audio_enabled = false;
        settings.constant_fps = true;
        settings.display_id = Some(1);
        settings.client_monitor_size = Some((2560, 1440));
        settings.resolution_cap = EncodeResolutionCap::P1440;
        switch
            .request(settings, |_| panic!("no effective change"))
            .unwrap();
        assert!(switch.pending.is_none());
        settings.resolution_cap = EncodeResolutionCap::P720;
        switch.request(settings, |plan| plan.size).unwrap();
        assert_eq!(switch.pending.unwrap().1, (1280, 720));
        switch
            .request(settings, |_| panic!("already starting"))
            .unwrap();
        assert!(switch.complete::<()>(Err(invalid_frame())).is_err());
        assert_eq!(switch.active, active);
        assert!(switch.pending.is_none());
        switch.request(settings, |plan| plan.size).unwrap();
        let mut invalid = settings;
        invalid.host_display_mode = crate::desktop_stream::HostDisplayMode::UseClient;
        assert!(switch.commit(invalid, true, Ok(())).is_none());
        assert_eq!(switch.active, active);
        switch.request(settings, |plan| plan.size).unwrap();
        settings.audio_enabled = !settings.audio_enabled;
        assert_eq!(switch.commit(settings, true, Ok(7)).unwrap().unwrap(), 7);
        assert_eq!(switch.active.size, (1280, 720));
        switch.active = active;
        switch.desired = active;
        switch.request(settings, |plan| plan.size).unwrap();
        settings.codec = Codec::Hevc;
        assert!(switch.request(settings, |_| unreachable!()).is_err());
        assert!(switch.pending.is_none());
        settings.codec = Codec::H264;
        settings.display_id = Some(2);
        assert!(switch.request(settings, |_| unreachable!()).is_err());
        settings.display_id = None;
        settings.host_display_mode = crate::desktop_stream::HostDisplayMode::UseClient;
        assert!(switch.request(settings, |_| unreachable!()).is_err());
        assert_eq!(switch.active, active);
        settings.host_display_mode = crate::desktop_stream::HostDisplayMode::KeepHost;
        settings.target_fps = TargetFps::Fps30;
        settings.max_bitrate = crate::desktop_stream::MaxBitrate::Mbps5;
        switch.request(settings, |plan| plan.size).unwrap();
        switch.complete(Ok(())).unwrap();
        assert_eq!(switch.active.size, (1280, 720));
        assert_eq!(switch.active.fps, TargetFps::Fps30);
        assert_eq!(switch.active.kbps, 5000);
    }

    #[test]
    fn x11_host_uses_a_valid_linux_capture_source() {
        let host = LinuxDesktopStreamHost::new().unwrap();
        assert_eq!(host.source, VideoCaptureKind::LinuxX11);
        VerifiedCapture::linux(
            Codec::H264,
            1920,
            1080,
            TargetFps::Fps60,
            host.source,
            Rotation::R0,
            None,
        )
        .unwrap();
    }

    #[test]
    fn headless_and_ungranted_wayland_never_advertise_capture() {
        assert!(source_error(SessionKind::Headless, false, false).is_some());
        assert!(source_error(SessionKind::Wayland, true, true).is_some());
        assert!(source_error(SessionKind::Wayland, true, false).is_some());
        assert!(!listed(" V..... libx264rgb RGB", "libx264"));
        assert!(listed(" V..... libx264 AVC", "libx264"));
    }

    #[test]
    fn negotiate_only_injectable_controls() {
        assert_eq!(
            X11_INPUTS.intersection(InputCapabilities::WINDOWS),
            X11_INPUTS
        );
        assert!(X11_INPUTS.allows(&ViewerEvent::RelativePointer { dx: 1, dy: 2 }));
        assert!(X11_INPUTS.allows(&ViewerEvent::Button {
            button: MouseButton::X2,
            down: true
        }));
        assert!(X11_INPUTS.allows(&ViewerEvent::Wheel {
            delta_x: 1,
            delta_y: 0
        }));
        assert!(!X11_INPUTS.allows(&ViewerEvent::SendCtrlAltDel));
        assert!(
            !X11_INPUTS.native_touch && !X11_INPUTS.text_commit && X11_INPUTS.max_contacts == 0
        );
        assert_eq!(
            X11_INPUTS.intersection(InputCapabilities::default()),
            InputCapabilities::default()
        );
    }

    #[tokio::test]
    async fn one_packet_needs_no_following_aud() {
        let first = [
            0, 0, 0, 1, 9, 16, 0, 0, 1, 103, 1, 0, 0, 1, 104, 1, 0, 0, 1, 101, 1,
        ];
        let second = [0, 0, 1, 9, 16, 0, 0, 1, 65, 2];
        let mut parser = PacketReader::default();
        let index = format!("#tb 0: 1/60\n0, 0, 0, 1, {}, 0x1234\n", first.len());
        let mut descriptor = index.as_bytes();
        let (pts, data) = parser
            .read(&mut descriptor, &mut first.as_slice())
            .await
            .unwrap();
        assert_eq!(pts, 0);
        assert_eq!(pack(data, 1, 10).unwrap().data, first);
        assert!(pack(second.to_vec(), 1, 1).is_err());
        assert!(pack(vec![0, 0, 1, 101, 1], 1, 1).is_err());
    }

    #[test]
    fn release_discards_subpixel_remainders() {
        let mut pending = Remainders::default();
        let mut released = false;
        assert_eq!(pending.motion[0].take_whole(32768), 0);
        assert_eq!(pending.wheel[1].take_whole(-32768), 0);
        assert!(
            pending
                .release(|| {
                    released = true;
                    Err(io::Error::other("pending"))
                })
                .is_err()
        );
        assert!(released);
        assert_eq!(pending.motion[0].take_whole(32768), 0);
        assert_eq!(pending.motion[0].take_whole(32768), 1);
        assert_eq!(pending.wheel[1].take_whole(-32768), 0);
        assert_eq!(pending.wheel[1].take_whole(-32768), -1);
    }

    #[test]
    fn wheel_grouping_preserves_the_clicks_on_each_axis() -> io::Result<()> {
        let mut pending = Remainders::default();
        let mut clicks = Vec::new();
        for (deltas, batches) in [
            (&[20, 20][..], &[20, 20][..]),
            (&[40][..], &[32, 8][..]),
            (&[32, 8][..], &[32, 8][..]),
        ] {
            let mut observed = Vec::new();
            for &units in deltas {
                pending.wheel(0, units << 16, &|| false, |horizontal, ticks| {
                    observed.push(ticks);
                    clicks.extend((0..ticks).map(|_| horizontal));
                    Ok(())
                })?;
            }
            assert_eq!(observed.as_slice(), batches);
            assert_eq!(clicks, vec![false; 40]);
            clicks.clear();
        }

        let mut batches = Vec::new();
        for (x, y) in [
            (-(40 << 16) - 32768, (32 << 16) + 32768),
            (-32768, 32768),
            (2 << 16, -(2 << 16)),
        ] {
            pending.wheel(x, y, &|| false, |horizontal, ticks| {
                batches.push((horizontal, ticks));
                Ok(())
            })?;
        }
        assert_eq!(
            batches,
            [
                (true, -32),
                (true, -8),
                (false, 32),
                (true, -1),
                (false, 1),
                (true, 2),
                (false, -2),
            ]
        );
        Ok(())
    }

    #[test]
    fn wheel_release_stops_the_unstarted_batches_and_discards_carry() -> io::Result<()> {
        use std::cell::Cell;

        let release_pending = Cell::new(false);
        let mut pending = Remainders::default();
        let mut batches = Vec::new();
        pending.wheel(
            (40 << 16) + 32768,
            3 << 16,
            &|| release_pending.get(),
            |horizontal, ticks| {
                batches.push((horizontal, ticks));
                release_pending.set(true);
                Ok(())
            },
        )?;
        assert_eq!(batches, [(true, 32)]);
        pending.release(|| Ok(()))?;
        pending.wheel(32768, 0, &|| false, |_, _| {
            panic!("new input must not use the released wheel remainder")
        })?;
        Ok(())
    }
}
