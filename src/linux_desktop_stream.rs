//! Linux X11 capture/encode adapter. A listed encoder is only a candidate:
//! it must deliver a complete Annex-B bootstrap before the v3 handshake.
use crate::{
    desktop_input::{Button, Input, PhysicalKey, Point},
    desktop_stream::{
        Codec, DesktopStreamHost, DisplayDescriptor, DisplayTopology, Frame, HostSession,
        HostStreamItem, InputCapabilities, MouseButton, Rotation, StreamSettings, TargetFps,
        VerifiedCapture, VideoCaptureKind, ViewerCapabilities, ViewerEvent, effective_ceiling_kbps,
        encode_dimensions_for_cap,
    },
    desktop_stream_wire::{MAX_MEDIA_FRAME_BYTES, validate_first},
    linux_desktop_input::{X11, screen_size},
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
    io::AsyncReadExt,
    process::{Child, ChildStdout, Command},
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

#[derive(Default)]
struct AnnexB {
    bytes: Vec<u8>,
    scanned: usize,
    aud: bool,
}

impl AnnexB {
    // h264_metadata=aud=insert delimits access units even with sliced
    // encoders. Keep split start codes, and never emit a partial final unit.
    fn pop(&mut self) -> io::Result<Option<Vec<u8>>> {
        while self.scanned + 4 <= self.bytes.len() {
            let at = self.scanned;
            self.scanned += 1;
            if self.bytes[at..at + 3] != [0, 0, 1] || self.bytes[at + 3] & 31 != 9 {
                continue;
            }
            if self.aud {
                let split = if at > 0 && self.bytes[at - 1] == 0 {
                    at - 1
                } else {
                    at
                };
                if split > MAX_MEDIA_FRAME_BYTES {
                    return Err(invalid_frame());
                }
                let next = self.bytes.split_off(split);
                self.scanned = at + 1 - split;
                return Ok(Some(std::mem::replace(&mut self.bytes, next)));
            }
            self.aud = true;
        }
        if self.bytes.len() > MAX_MEDIA_FRAME_BYTES + 4 {
            return Err(invalid_frame());
        }
        Ok(None)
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

/// Real x11grab output. FFmpeg uses XCB shared memory when possible and
/// ordinary GetImage otherwise. Dropping this owner terminates capture.
pub struct LinuxCapture {
    process: Child,
    stdout: ChildStdout,
    annex: AnnexB,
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
            let support = probe().await?;
            if let Some(reason) = support.reason {
                return Err(io::Error::new(
                    if support.screen.is_none() {
                        io::ErrorKind::NotFound
                    } else {
                        io::ErrorKind::Unsupported
                    },
                    reason,
                ));
            }
            let source = support.screen.ok_or(io::ErrorKind::NotFound)?;
            Self::start(settings, source, &support.encoders).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "等待 Linux 桌面首帧超时"))?
    }

    async fn start(
        settings: StreamSettings,
        source: (u32, u32),
        encoders: &[&'static str],
    ) -> io::Result<Self> {
        if settings.codec != Codec::H264 || settings.display_id.is_some_and(|id| id != 1) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux 当前只提供 X11 根桌面 H.264",
            ));
        }
        let (w, h) = encode_dimensions_for_cap(source.0, source.1, settings.resolution_cap)?;
        let fps = settings.target_fps.as_u32();
        let bitrate = format!("{}k", effective_ceiling_kbps(settings, w, h, None));
        let display = std::env::var_os("DISPLAY").ok_or(io::ErrorKind::NotFound)?;
        for &encoder in encoders {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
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
                &bitrate,
            ]);
            let filter = match encoder {
                "h264_vaapi" => format!("scale={w}:{h},format=nv12,hwupload"),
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
            let mut process = cmd
                .args([
                    "-vf",
                    &filter,
                    "-bsf:v",
                    "h264_metadata=aud=insert",
                    "-flush_packets",
                    "1",
                    "-f",
                    "h264",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let stdout = process
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("无法读取 FFmpeg 输出"))?;
            let mut capture = Self {
                process,
                stdout,
                annex: AnnexB::default(),
                encoder,
                source,
                size: (w, h),
                first: None,
                sequence: 0,
                origin: Instant::now(),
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
        let mut buf = [0; 16384];
        loop {
            if let Some(data) = self.annex.pop()? {
                self.sequence = self.sequence.checked_add(1).ok_or_else(invalid_frame)?;
                return pack(
                    data,
                    self.sequence,
                    self.origin.elapsed().as_micros() as u64,
                );
            }
            let n = self.stdout.read(&mut buf).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "FFmpeg 桌面采集已结束",
                ));
            }
            self.annex.bytes.extend_from_slice(&buf[..n]);
        }
    }
}

#[derive(Default)]
struct Fraction(i64);
impl Fraction {
    fn take(&mut self, value: i32) -> i32 {
        self.0 += i64::from(value);
        let whole = self.0 / 65536;
        self.0 %= 65536;
        whole as i32
    }
}

#[derive(Default)]
struct Remainders {
    motion: [Fraction; 2],
    wheel: [Fraction; 2],
}

impl Remainders {
    fn release(&mut self, release_pressed: impl FnOnce()) {
        release_pressed();
        *self = Self::default();
    }
}

struct Injector {
    x: X11,
    screen: (u32, u32),
    pending: Remainders,
}

impl Injector {
    fn event(&mut self, event: ViewerEvent) -> io::Result<()> {
        match event {
            ViewerEvent::ReleaseInput => {
                self.pending.release(|| self.x.release_all());
                Ok(())
            }
            ViewerEvent::Pointer { x, y } => {
                let scale = |value: u16, extent: u32| {
                    (u64::from(value) * u64::from(extent - 1) / 65535) as i32
                };
                self.x
                    .place(Point::new(scale(x, self.screen.0), scale(y, self.screen.1)))
            }
            ViewerEvent::Key { usage, down } => self.x.inject(Input::Key {
                key: PhysicalKey { page: 7, usage },
                down,
            }),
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
                    self.pending.motion[0].take(dx),
                    self.pending.motion[1].take(dy),
                );
                if delta != Point::default() {
                    self.x.inject(Input::Motion(delta))?;
                }
                Ok(())
            }
            ViewerEvent::Wheel { delta_x, delta_y } => {
                for (i, value) in [delta_x, delta_y].into_iter().enumerate() {
                    let ticks = self.pending.wheel[i].take(value).clamp(-32, 32);
                    if ticks != 0 {
                        self.x.inject(Input::Wheel {
                            horizontal: i == 0,
                            delta: (ticks * 120) as i16,
                        })?;
                    }
                }
                Ok(())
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
        session.set_displays(DisplayTopology {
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
        });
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
        let serve = session.serve_capture(verified, rx, None, move |event| {
            if !allowed.allows(&event) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            match &mut injector {
                Some(input) => input.event(event),
                None if event == ViewerEvent::ReleaseInput => Ok(()),
                None => Err(io::ErrorKind::PermissionDenied.into()),
            }
        });
        let feed = async {
            let mut active = initial;
            let mut sequence = 0u64;
            let origin = Instant::now();
            let mut geometry = tokio::time::interval(Duration::from_secs(1));
            loop {
                let item = tokio::select! {
                    _ = geometry.tick() => {
                        if tokio::task::spawn_blocking(screen_size).await.map_err(io::Error::other)?? != screen {
                            return Err(io::Error::other("桌面尺寸已改变，请重新连接"));
                        }
                        continue;
                    }
                    changed = settings.changed() => {
                        changed.map_err(|_| io::ErrorKind::BrokenPipe)?;
                        let next = *settings.borrow_and_update();
                        if next == active {
                            continue;
                        }
                        active = next;
                        capture.process.kill().await?;
                        *capture = LinuxCapture::start(next, screen, &[capture.encoder]).await?;
                        let verified = capture.verified(next.target_fps, self.source)?;
                        let mut first_frame = capture.next_frame().await?;
                        sequence += 1;
                        first_frame.sequence = sequence;
                        first_frame.capture_us = origin.elapsed().as_micros() as u64;
                        HostStreamItem::Reconfigured {
                            capture: verified,
                            first_frame,
                            topology: None,
                            on_epoch_switch: None,
                        }
                    }
                    frame = capture.next_frame() => {
                        let mut frame = frame?;
                        sequence += 1;
                        frame.sequence = sequence;
                        frame.capture_us = origin.elapsed().as_micros() as u64;
                        HostStreamItem::Frame(frame)
                    }
                };
                tx.send(Ok(item))
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
        };
        tokio::select! {
            biased;
            result = serve => result,
            result = feed => result,
        }
    }
}

impl DesktopStreamHost for LinuxDesktopStreamHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let cancel = session.cancellation();
            session.select_codec(&[Codec::H264])?;
            let mut capture = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                result = LinuxCapture::open(session.initial_settings()) => result?,
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(()),
                result = self.run(session, &mut capture) => result,
            };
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

    #[test]
    fn fragmented_access_units_require_bootstrap_and_do_not_mix_frames() {
        let first = [
            0, 0, 0, 1, 9, 16, 0, 0, 1, 103, 1, 0, 0, 1, 104, 1, 0, 0, 1, 101, 1,
        ];
        let second = [0, 0, 1, 9, 16, 0, 0, 1, 65, 2];
        let mut parser = AnnexB::default();
        let mut count = 0;
        for b in first.into_iter().chain(second).chain([0, 0, 0, 1, 9]) {
            parser.bytes.push(b);
            if let Some(unit) = parser.pop().unwrap() {
                count += 1;
                let frame = pack(unit, count, 10).unwrap();
                assert_eq!(frame.random_access, count == 1);
                if count == 1 {
                    assert_eq!(frame.data, first);
                } else {
                    assert_eq!(frame.data, second);
                }
            }
        }
        assert_eq!(count, 2);
        assert!(pack(second.to_vec(), 1, 1).is_err());
        assert!(pack(vec![0, 0, 1, 101, 1], 1, 1).is_err());
    }

    #[test]
    fn release_discards_subpixel_remainders() {
        let mut pending = Remainders::default();
        let mut released = false;
        assert_eq!(pending.motion[0].take(32768), 0);
        assert_eq!(pending.wheel[1].take(-32768), 0);
        pending.release(|| released = true);
        assert!(released);
        assert_eq!(pending.motion[0].take(32768), 0);
        assert_eq!(pending.motion[0].take(32768), 1);
        assert_eq!(pending.wheel[1].take(-32768), 0);
        assert_eq!(pending.wheel[1].take(-32768), -1);
    }
}
