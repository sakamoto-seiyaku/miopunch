//! Opt-in desktop stream over the admitted member session. Video has no byte recovery.
use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant as IssueTime},
};

use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{ReadError, RecvStream, SendStream, WriteError},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    desktop_stream_wire::{self as wire, Version},
    native_client::{ClientError, NativeClient},
    native_member_services::{MemberService, ServiceTransport},
    native_services::NativeServices,
    path_selection::MemberPathKind,
    service_policy::{Service, ServiceAccess, ServiceAction, ServiceRule},
};

pub use crate::desktop_stream_wire::{Codec, EncoderBackend, Frame};

#[cfg(windows)]
mod playback_status;
#[cfg(any(windows, test))]
mod presentation;
#[cfg(test)]
mod session_tests;
#[cfg(any(windows, test))]
mod viewer_input;
#[cfg(windows)]
pub use playback_status::PlaybackStatus;
#[cfg(windows)]
mod windows_capture_host;
#[cfg(windows)]
mod windows_control;
#[cfg(windows)]
mod windows_evidence;
#[cfg(windows)]
mod windows_media;
#[cfg(windows)]
mod windows_player;
#[cfg(windows)]
pub mod windows_view;
#[cfg(windows)]
pub use windows_capture_host::{WindowsCaptureHost, WindowsVideoEncoder};
#[cfg(windows)]
pub use windows_control::WindowsInputSession;
#[cfg(windows)]
pub use windows_media::WindowsMedia;
#[cfg(windows)]
pub use windows_player::{DecodedPicture, WindowsVideoDecoder, play_windows_view};

const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const FRAME_WRITE_TIMEOUT: Duration = Duration::from_millis(750);
const PRESENT_TIMEOUT: Duration = Duration::from_millis(900);
const INPUT_IDLE: Duration = Duration::from_millis(1200);
const VIDEO_IDLE: Duration = Duration::from_millis(1400);
const VIDEO_HEARTBEAT: Duration = Duration::from_millis(400);
const IN_FLIGHT: usize = 4;
const DEFAULT_DESKTOP_SIZE: (u32, u32) = (1920, 1080);

const STOP_VIEWER: u32 = 1;
const STOP_DENIED: u32 = 2;
const STOP_BUSY: u32 = 3;
const STOP_HOST_ERROR: u32 = 4;
const STOP_RESTART: u32 = 5;
const STOP_HARDWARE: u32 = 6;
const STOP_INVALID_MEDIA: u32 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamIssue {
    Denied,
    Busy,
    Interrupted,
    Hardware,
    InvalidMedia,
    HostFailed,
    Connection,
    Window,
}

impl StreamIssue {
    pub fn from_error(error: &ClientError) -> Self {
        error
            .downcast_ref::<RemoteIssue>()
            .map(|issue| issue.0)
            .or_else(|| error.downcast_ref::<io::Error>().map(Self::from_io))
            .unwrap_or(if error.is::<tokio::time::error::Elapsed>() {
                Self::Interrupted
            } else {
                Self::Connection
            })
    }

    fn from_io(error: &io::Error) -> Self {
        if let Some(issue) = error
            .get_ref()
            .and_then(|error| error.downcast_ref::<RemoteIssue>())
        {
            return issue.0;
        }
        match error.kind() {
            io::ErrorKind::PermissionDenied => Self::Denied,
            io::ErrorKind::WouldBlock => Self::Busy,
            io::ErrorKind::InvalidData => Self::InvalidMedia,
            io::ErrorKind::Unsupported => Self::Hardware,
            io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected => Self::Interrupted,
            _ => Self::Connection,
        }
    }
}

#[derive(Debug)]
struct RemoteIssue(StreamIssue, &'static str);
impl std::fmt::Display for RemoteIssue {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.1)
    }
}
impl std::error::Error for RemoteIssue {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ViewerPhase {
    #[default]
    Closed,
    Connecting,
    WaitingForKeyframe,
    Live,
    Reconnecting,
    Switching,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewerStatus {
    pub phase: ViewerPhase,
    pub codec: Option<Codec>,
    pub encoder: Option<Codec>,
    pub encoder_backend: Option<EncoderBackend>,
    pub decoder: Option<Codec>,
    pub fps: usize,
    pub kbps: usize,
    pub decode_present_ms: Option<u64>,
    pub route: Option<MemberPathKind>,
    pub rtt_ms: Option<u64>,
    pub last_issue: Option<StreamIssue>,
    pub last_issue_at: Option<IssueTime>,
}

impl ViewerStatus {
    pub fn encoder_name(&self) -> Option<&'static str> {
        Some(self.encoder_backend?.implementation_name(self.encoder?))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopStreamStatus {
    pub allowed: BTreeSet<VerifyingKey>,
    pub viewer: Option<VerifyingKey>,
    pub encoder: Option<Codec>,
    pub encoder_backend: Option<EncoderBackend>,
    pub route: Option<MemberPathKind>,
    pub last_issue: Option<StreamIssue>,
    pub last_issue_at: Option<IssueTime>,
}

impl DesktopStreamStatus {
    pub fn encoder_name(&self) -> Option<&'static str> {
        Some(self.encoder_backend?.implementation_name(self.encoder?))
    }
}

fn remote_stream_error(error: io::Error) -> io::Error {
    let Some(cause) = error.get_ref() else {
        return error;
    };
    let code = match cause.downcast_ref::<ReadError>() {
        Some(ReadError::Reset(code)) => Some(*code),
        _ => match cause.downcast_ref::<WriteError>() {
            Some(WriteError::Stopped(code)) => Some(*code),
            _ => None,
        },
    };
    match code.and_then(|code| u32::try_from(code.into_inner()).ok()) {
        Some(STOP_DENIED) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "desktop sharing is not available to this viewer",
        ),
        Some(STOP_BUSY) => io::Error::new(
            io::ErrorKind::WouldBlock,
            RemoteIssue(StreamIssue::Busy, "desktop sharing already has an active viewer"),
        ),
        Some(STOP_HOST_ERROR) => io::Error::other(RemoteIssue(
            StreamIssue::HostFailed,
            "Windows desktop sharing stopped at the host; see the host diagnostics",
        )),
        Some(STOP_HARDWARE) => io::Error::new(
            io::ErrorKind::Unsupported,
            "the controlled device cannot open the requested hardware encoder",
        ),
        Some(STOP_INVALID_MEDIA) => io::Error::new(
            io::ErrorKind::InvalidData,
            "desktop stream did not produce the requested codec's initial keyframe with headers",
        ),
        Some(STOP_RESTART) => io::Error::new(
            io::ErrorKind::TimedOut,
            "desktop stream expired; a fresh keyframe is required",
        ),
        _ => error,
    }
}

#[cfg(any(windows, test))]
fn retry_open(error: &ClientError) -> bool {
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(interrupted)
        || error.downcast_ref::<WriteError>()
            .is_some_and(|error| matches!(error, WriteError::ConnectionLost(_)))
}

#[cfg(any(windows, test))]
fn interrupted(error: &io::Error) -> bool {
    // A desktop rejection is definitive, unlike member-layer contention or
    // connection failures that arrive wrapped in io::ErrorKind::Other.
    let cause = error.get_ref();
    if cause.is_some_and(|cause| cause.is::<RemoteIssue>()) {
        return false;
    }
    if let Some(inner) = cause.and_then(|cause| cause.downcast_ref::<io::Error>()) {
        return interrupted(inner);
    }
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::Other
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerEvent {
    Presented { sequence: u64 },
    Pointer { x: u16, y: u16 },
    Button { button: MouseButton, down: bool },
    Key { usage: u16, down: bool },
    Wheel { delta: i16 },
    KeepAlive,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

pub trait DesktopStreamHost: Send + Sync {
    fn serve(
        &self,
        codec: Codec,
        session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>>;
}

pub struct HostSession {
    video: HostVideo,
    input: HostInput,
    cancel: CancellationToken,
    version: Version,
    codec: Codec,
    encoder: Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
    #[cfg(windows)]
    lease: Arc<SessionLease>,
}

impl HostSession {
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Legacy experiment readiness byte. Product sessions require a named
    /// hardware encoder and validate a fresh first access unit.
    pub async fn ready(self) -> io::Result<(HostVideo, HostInput)> {
        self.ready_with(None, DEFAULT_DESKTOP_SIZE).await
    }

    async fn ready_with(
        mut self,
        implementation: Option<&str>,
        frame_size: (u32, u32),
    ) -> io::Result<(HostVideo, HostInput)> {
        let backend = if self.version == Version::Session {
            let (header, ready) = wire::hardware_ready(
                self.codec,
                implementation.unwrap_or_default(),
                frame_size.0,
                frame_size.1,
            )?;
            self.video.send.write_all(&header).await?;
            Some(ready.backend)
        } else {
            self.video.send.write_all(&[1]).await?;
            implementation.and_then(|name| self.codec.hardware_encoder_backend(name))
        };
        if implementation.is_some() {
            *self.encoder.lock().unwrap() = Some((self.codec, backend));
        }
        Ok((self.video, self.input))
    }

    pub async fn serve_frames(
        self,
        frames: mpsc::Receiver<Frame>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        self.serve(None, DEFAULT_DESKTOP_SIZE, frames, input).await
    }

    pub async fn serve_hardware_frames(
        self,
        implementation: &str,
        frame_size: (u32, u32),
        frames: mpsc::Receiver<Frame>,
        input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        self.serve(Some(implementation), frame_size, frames, input)
            .await
    }

    /// Retire the epoch on any timeout, including all pending inputs. The
    /// sender never allows input before the initial picture is acknowledged.
    async fn serve(
        self,
        implementation: Option<&str>,
        frame_size: (u32, u32),
        mut frames: mpsc::Receiver<Frame>,
        mut input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let version = self.version;
        let codec = self.codec;
        let cancel = self.cancel.clone();
        let (mut video, mut actions) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            ready = self.ready_with(implementation, frame_size) => ready?,
        };
        let (acknowledge, mut presented) = mpsc::channel(IN_FLIGHT);
        let sent = Mutex::new(None::<(u64, u64)>);
        let receive_actions = async {
            let mut input_ready = version == Version::Experiment;
            loop {
                let Some(event) = tokio::time::timeout(INPUT_IDLE, actions.next_event()).await??
                else {
                    return Ok(()); // The viewer finished the input half at a record boundary.
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                match event {
                    ViewerEvent::Presented { sequence } => {
                        let Some((first, _)) = (*sent.lock().unwrap())
                            .filter(|&(first, latest)| (first..=latest).contains(&sequence))
                        else {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "presentation acknowledged an unsent frame",
                            ));
                        };
                        if version == Version::Session && !input_ready && sequence != first {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "initial desktop keyframe was not presented",
                            ));
                        }
                        input_ready = true;
                        acknowledge
                            .send(sequence)
                            .await
                            .map_err(|_| io::ErrorKind::BrokenPipe)?;
                    }
                    ViewerEvent::KeepAlive => {}
                    event if input_ready => input(event)?,
                    _ => {}
                }
            }
        };
        let send_frames = async {
            let mut in_flight = VecDeque::<(u64, Instant)>::new();
            let mut last_sent = None;
            let mut heartbeat =
                tokio::time::interval_at(Instant::now() + VIDEO_HEARTBEAT, VIDEO_HEARTBEAT);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let expires_at = in_flight.front().map(|(_, deadline)| *deadline);
                tokio::select! {
                    biased;
                    _ = async {
                        if let Some(deadline) = expires_at {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return Err(io::Error::new(io::ErrorKind::TimedOut, "desktop frame was not presented in time")),
                    ack = presented.recv() => {
                        let sequence = ack.ok_or(io::ErrorKind::BrokenPipe)?;
                        if last_sent.is_none_or(|last| sequence > last) {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "presentation acknowledged an unsent frame"));
                        }
                        while in_flight.front().is_some_and(|(sent, _)| *sent <= sequence) {
                            in_flight.pop_front();
                        }
                    }
                    frame = frames.recv(), if in_flight.len() < IN_FLIGHT => {
                        let frame = frame.ok_or(io::ErrorKind::UnexpectedEof)?;
                        if last_sent.map_or(!frame.random_access, |last: u64| last.checked_add(1) != Some(frame.sequence)) {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, "desktop stream lost its codec reference sequence"));
                        }
                        let started = Instant::now();
                        if last_sent.is_none() && version == Version::Session {
                            wire::validate_first(codec, &frame)?;
                        }
                        video.send(&frame).await?;
                        {
                            let mut sent = sent.lock().unwrap();
                            *sent = Some((sent.map_or(frame.sequence, |(first, _)| first), frame.sequence));
                        }
                        last_sent = Some(frame.sequence);
                        in_flight.push_back((frame.sequence, started + PRESENT_TIMEOUT));
                        heartbeat.reset();
                    }
                    _ = heartbeat.tick() => {
                        video.keep_alive().await?;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(()),
            result = send_frames => result,
            result = receive_actions => result,
        }
    }
}

pub struct HostVideo {
    send: SendStream,
}
impl HostVideo {
    /// Treat a write timeout as permanent for this stream: it may have
    /// written part of the frame. Start a fresh session at a random-access unit.
    pub async fn send(&mut self, frame: &Frame) -> io::Result<()> {
        tokio::time::timeout(
            FRAME_WRITE_TIMEOUT,
            wire::write_frame(&mut self.send, frame),
        )
        .await?
    }

    async fn keep_alive(&mut self) -> io::Result<()> {
        tokio::time::timeout(FRAME_WRITE_TIMEOUT, wire::write_keep_alive(&mut self.send)).await?
    }
}

pub struct HostInput {
    recv: RecvStream,
}
impl HostInput {
    pub async fn next(&mut self) -> io::Result<ViewerEvent> {
        self.next_event()
            .await?
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }

    async fn next_event(&mut self) -> io::Result<Option<ViewerEvent>> {
        let mut len = [0];
        if self.recv.read(&mut len).await?.is_none() {
            return Ok(None);
        }
        let len = usize::from(len[0]);
        let mut bytes = [0; u8::MAX as usize];
        AsyncReadExt::read_exact(&mut self.recv, &mut bytes[..len]).await?;
        serde_json::from_slice(&bytes[..len])
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

pub struct Viewer {
    video: ViewerVideo,
    input: ViewerInput,
    transport: ServiceTransport,
    encoder_backend: Option<EncoderBackend>,
    frame_size: (u32, u32),
}
impl Viewer {
    pub fn parts(&mut self) -> (&mut ViewerVideo, &mut ViewerInput) {
        (&mut self.video, &mut self.input)
    }

    pub fn encoder_backend(&self) -> Option<EncoderBackend> {
        self.encoder_backend
    }

    pub fn frame_size(&self) -> (u32, u32) {
        self.frame_size
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.transport.abort(STOP_VIEWER, b"desktop stream closed");
    }
}

pub struct ViewerVideo {
    recv: RecvStream,
    previous: Option<u64>,
    validate_codec: Option<Codec>,
}
impl ViewerVideo {
    pub async fn next(&mut self) -> io::Result<Frame> {
        loop {
            let item = tokio::time::timeout(VIDEO_IDLE, wire::read_frame(&mut self.recv))
                .await?
                .map_err(remote_stream_error)?;
            let Some(frame) = item else { continue };
            if self.previous.map_or(!frame.random_access, |last| {
                last.checked_add(1) != Some(frame.sequence)
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "desktop stream lost its codec reference sequence",
                ));
            }
            if self.previous.is_none()
                && let Some(codec) = self.validate_codec
            {
                wire::validate_first(codec, &frame)?;
            }
            self.previous = Some(frame.sequence);
            return Ok(frame);
        }
    }
}

pub struct ViewerInput {
    send: SendStream,
}
impl ViewerInput {
    #[cfg(any(windows, test))]
    async fn release_and_finish(&mut self, held: &viewer_input::HeldControls) -> io::Result<()> {
        for event in held.releases() {
            self.send(event).await?;
        }
        self.send.finish().map_err(io::Error::other)
    }

    pub async fn send(&mut self, event: ViewerEvent) -> io::Result<()> {
        let body = serde_json::to_vec(&event).map_err(io::Error::other)?;
        let len = u8::try_from(body.len()).map_err(io::Error::other)?;
        self.send
            .write_all(&[len])
            .await
            .map_err(|error| remote_stream_error(error.into()))?;
        self.send
            .write_all(&body)
            .await
            .map_err(|error| remote_stream_error(error.into()))
    }
}

pub(crate) struct Provider {
    state: Mutex<State>,
    released: tokio::sync::watch::Sender<u64>,
}

impl Default for Provider {
    fn default() -> Self {
        let (released, _) = tokio::sync::watch::channel(0);
        Self {
            state: Mutex::new(State::default()),
            released,
        }
    }
}

#[derive(Default)]
struct State {
    host: Option<InstalledHost>,
    access: Option<ServiceAccess>,
    active: Option<Active>,
    last_issue: Option<(StreamIssue, IssueTime)>,
}

#[derive(Clone)]
struct InstalledHost {
    provider: Arc<dyn DesktopStreamHost>,
    version: Version,
}

struct Active {
    peer: VerifyingKey,
    transport: ServiceTransport,
    cancel: CancellationToken,
    encoder: Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
}

impl Active {
    fn revoke(&self) {
        self.cancel.cancel();
        self.transport
            .abort(STOP_DENIED, b"desktop sharing revoked");
    }
}

struct SessionLease(Arc<Provider>);
impl Drop for SessionLease {
    fn drop(&mut self) {
        if let Some(active) = self.0.state.lock().unwrap().active.take() {
            active.cancel.cancel();
        }
        self.0
            .released
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.member(access.local)
        && access.member(peer)
        && {
            let rule = access
                .ledger
                .rule(access.local, Service::DesktopStream)
                .rule;
            rule.allowed.contains(&peer) && !rule.denied.contains(&peer)
        }
        && access
            .ledger
            .declaration(access.local, Service::DesktopStream)
            .is_some_and(|decl| {
                decl.capable && decl.enabled && access.declaration_is_current(&decl)
            })
}

impl Provider {
    fn status(
        &self,
        classify: impl Fn(&iroh::TransportAddr) -> Option<MemberPathKind>,
    ) -> DesktopStreamStatus {
        let state = self.state.lock().unwrap();
        let active_encoder = state
            .active
            .as_ref()
            .and_then(|active| *active.encoder.lock().unwrap());
        DesktopStreamStatus {
            allowed: state
                .access
                .as_ref()
                .map(|access| {
                    access
                        .ledger
                        .rule(access.local, Service::DesktopStream)
                        .rule
                        .allowed
                        .into_iter()
                        .filter(|peer| permitted(access, *peer))
                        .collect()
                })
                .unwrap_or_default(),
            viewer: state.active.as_ref().map(|active| active.peer),
            encoder: active_encoder.map(|(codec, _)| codec),
            encoder_backend: active_encoder.and_then(|(_, backend)| backend),
            route: state
                .active
                .as_ref()
                .and_then(|active| active.transport.member_connection())
                .and_then(|connection| {
                    connection
                        .paths()
                        .iter()
                        .find(|path| path.is_selected())
                        .and_then(|path| classify(path.remote_addr()))
                }),
            last_issue: state.last_issue.map(|(issue, _)| issue),
            last_issue_at: state.last_issue.map(|(_, at)| at),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.state.lock().unwrap().host.is_some()
    }

    fn set_host(&self, host: Option<InstalledHost>, access: Arc<ServiceAccess>) {
        let mut state = self.state.lock().unwrap();
        if let Some(active) = &state.active {
            active.revoke();
        }
        state.access = host.as_ref().map(|_| access.as_ref().clone());
        state.host = host;
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        let mut state = self.state.lock().unwrap();
        if let Some(active) = &state.active
            && !permitted(access, active.peer)
            && !active.cancel.is_cancelled()
        {
            active.revoke();
            state.last_issue = Some((StreamIssue::Denied, IssueTime::now()));
        }
        if state.host.is_some() {
            state.access = Some(access.clone());
        }
    }

    async fn claim_or_handoff(
        self: &Arc<Self>,
        peer: VerifyingKey,
        transport: &ServiceTransport,
    ) -> Result<
        (
            InstalledHost,
            CancellationToken,
            Arc<Mutex<Option<(Codec, Option<EncoderBackend>)>>>,
            Arc<SessionLease>,
        ),
        u32,
    > {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut released = self.released.subscribe();
        loop {
            let need_wait = {
                let mut state = self.state.lock().unwrap();
                if !state
                    .access
                    .as_ref()
                    .is_some_and(|access| permitted(access, peer))
                {
                    return Err(STOP_DENIED);
                }
                if let Some(active) = &state.active {
                    if active.peer != peer || !active.cancel.is_cancelled() {
                        return Err(STOP_BUSY);
                    }
                    released.borrow_and_update();
                    true
                } else {
                    let host = state.host.clone().ok_or(STOP_DENIED)?;
                    let cancel = CancellationToken::new();
                    let encoder = Arc::new(Mutex::new(None));
                    state.last_issue = None;
                    state.active = Some(Active {
                        peer,
                        transport: transport.clone(),
                        cancel: cancel.clone(),
                        encoder: encoder.clone(),
                    });
                    return Ok((host, cancel, encoder, Arc::new(SessionLease(self.clone()))));
                }
            };
            if need_wait
                && tokio::time::timeout_at(deadline, released.changed())
                    .await
                    .is_err()
            {
                return Err(STOP_BUSY);
            }
        }
    }

    pub(crate) async fn receive(self: &Arc<Self>, transport: ServiceTransport) {
        let peer = match VerifyingKey::from_bytes(transport.remote_id().as_bytes()) {
            Ok(peer) => peer,
            Err(_) => {
                transport.abort(STOP_DENIED, b"desktop stream unauthorized or unavailable");
                return;
            }
        };
        let (host, cancel, encoder, _lease) = match self.claim_or_handoff(peer, &transport).await {
            Ok(session) => session,
            Err(code) => {
                transport.abort(code, b"desktop stream unauthorized or unavailable");
                return;
            }
        };
        let request = async {
            let (send, mut recv) = transport.stream_halves(false).await?;
            let (version, codec) =
                tokio::time::timeout(OPEN_TIMEOUT, wire::read_request(&mut recv)).await??;
            if version != host.version {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "desktop stream protocol is not supported by this host",
                ));
            }
            Ok::<_, io::Error>(HostSession {
                video: HostVideo { send },
                input: HostInput { recv },
                cancel: cancel.clone(),
                version,
                codec,
                encoder,
                #[cfg(windows)]
                lease: _lease.clone(),
            })
        };
        let request = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = transport.peer_end() => return,
            result = request => result,
        };
        let result = match request {
            Ok(session) => {
                let version = session.version;
                let run = host.provider.serve(session.codec, session);
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    result = &mut run => result,
                    _ = cancel.cancelled() => {
                        if version == Version::Session {
                            // The product host joins capture and releases input
                            // before another viewer can claim the display.
                            let _ = run.await;
                        }
                        return;
                    }
                    _ = transport.peer_end() => {
                        cancel.cancel();
                        if version == Version::Session {
                            let _ = run.await;
                        }
                        return;
                    }
                }
            }
            Err(error) => Err(error),
        };
        if cancel.is_cancelled() {
            return;
        }
        let (code, issue) = match result {
            Ok(()) => (STOP_RESTART, None),
            Err(error) => {
                let issue = match error.kind() {
                    io::ErrorKind::Unsupported => StreamIssue::Hardware,
                    io::ErrorKind::InvalidData => StreamIssue::InvalidMedia,
                    _ if StreamIssue::from_io(&error) == StreamIssue::Interrupted => {
                        StreamIssue::Interrupted
                    }
                    _ => StreamIssue::HostFailed,
                };
                if issue != StreamIssue::Interrupted {
                    eprintln!("Windows desktop sharing stopped: {error}");
                }
                let code = match issue {
                    StreamIssue::Interrupted => STOP_RESTART,
                    StreamIssue::Hardware => STOP_HARDWARE,
                    StreamIssue::InvalidMedia => STOP_INVALID_MEDIA,
                    _ => STOP_HOST_ERROR,
                };
                (code, Some(issue))
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            if cancel.is_cancelled() {
                return;
            }
            state.last_issue = issue.map(|issue| (issue, IssueTime::now()));
            transport.abort(code, b"desktop stream stopped");
        }
    }
}

impl NativeClient {
    pub fn desktop_stream_status(&self) -> DesktopStreamStatus {
        let runtime = self.runtime();
        runtime
            .desktop_stream
            .status(runtime.resources.member_path_classifier())
    }

    /// Add just this member, installing a capture provider on the first grant
    /// of this process. A prior process's dormant grants do not reopen.
    pub async fn set_desktop_stream_access(
        &self,
        peer: VerifyingKey,
        grant: Option<Arc<dyn DesktopStreamHost>>,
    ) -> Result<(), ClientError> {
        self.update_desktop_stream_policy(move |access, running| {
            if !access.member(access.local)
                || (grant.is_some() && (peer == access.local || !access.member(peer)))
            {
                return Err("desktop sharing requires another admitted member".into());
            }
            if !running && grant.is_none() {
                return Ok((Vec::new(), None));
            }
            let service = Service::DesktopStream;
            let current = access.ledger.rule(access.local, service);
            let mut rule = ServiceRule {
                members: false,
                guests: false,
                allowed: if running {
                    current.rule.allowed.clone()
                } else {
                    BTreeSet::new()
                },
                denied: current.rule.denied.clone(),
            };
            if grant.is_some() {
                rule.denied.remove(&peer);
                rule.allowed.insert(peer);
            } else {
                rule.allowed.remove(&peer);
            }
            let mut actions = Vec::new();
            if current.rule != rule {
                actions.push(ServiceAction::SetRule {
                    provider: access.local,
                    service,
                    previous: current.revision,
                    rule,
                });
            }
            let host = grant.filter(|_| !running).map(|provider| {
                actions.extend(access.declaration_change(service, true, true));
                Some(InstalledHost {
                    provider,
                    version: Version::Session,
                })
            });
            Ok((actions, host))
        }).await
    }

    pub async fn open_desktop_stream(
        &self,
        peer: EndpointId,
        codec: Codec,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_at(EndpointAddr::new(peer), codec, Version::Session)
            .await
    }

    /// Restrict the experiment to one admitted receiver, or revoke all
    /// receivers. This updates the same signed rule enforced by the host.
    pub async fn set_experimental_desktop_stream_viewer(
        &self,
        viewer: Option<VerifyingKey>,
    ) -> Result<(), ClientError> {
        self.update_desktop_stream_policy(move |access, _| {
            if !access.member(access.local) {
                return Err("desktop sharing requires a member node".into());
            }
            if viewer.is_some_and(|viewer| !access.member(viewer)) {
                return Err("desktop viewer is not an admitted member".into());
            }
            let service = Service::DesktopStream;
            let current = access.ledger.rule(access.local, service);
            let rule = ServiceRule {
                members: false,
                guests: false,
                allowed: viewer.into_iter().collect(),
                denied: Default::default(),
            };
            let action = (current.rule != rule).then_some(ServiceAction::SetRule {
                provider: access.local,
                service,
                previous: current.revision,
                rule,
            });
            Ok((action.into_iter().collect(), None))
        }).await
    }

    pub async fn set_experimental_desktop_stream_host(
        &self,
        host: Option<Arc<dyn DesktopStreamHost>>,
    ) -> Result<(), ClientError> {
        self.update_desktop_stream_policy(move |access, _| {
            if !access.member(access.local) {
                return Err("desktop sharing requires a member node".into());
            }
            let enabled = host.is_some();
            let action = access.declaration_change(Service::DesktopStream, enabled, enabled);
            let host = host.map(|provider| InstalledHost {
                provider,
                version: Version::Experiment,
            });
            Ok((action.into_iter().collect(), Some(host)))
        }).await
    }

    async fn update_desktop_stream_policy(
        &self,
        prepare: impl FnOnce(&ServiceAccess, bool) -> Result<
            (Vec<ServiceAction>, Option<Option<InstalledHost>>),
            ClientError,
        > + Send + 'static,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let commits = runtime.removal_commits.clone();
        // Once started, finish publishing the committed policy even if the
        // caller stops waiting. The writer reservation spans disk and publish.
        commits.spawn(async move {
            let _writer = NativeServices::lock_policy_writer(&runtime.services).await;
            runtime.require_ready()?;
            let (pending, host) = {
                let node = runtime.node.lock().await;
                let services = runtime.services.lock().await;
                let access = services.access_shared(&node)?;
                let (actions, host) = prepare(&access, runtime.desktop_stream.enabled())?;
                (services.prepare_policy_update(&node, &access, actions)?, host)
            };
            let saved = if let Some((path, records)) = pending {
                Some(tokio::task::spawn_blocking(move || {
                    crate::native_files::write_private_atomic(&path, &serde_json::to_vec(&records)?)?;
                    Ok::<_, ClientError>(records)
                }).await??)
            } else {
                None
            };
            if saved.is_some() || host.is_some() {
                let node = runtime.node.lock().await;
                let mut services = runtime.services.lock().await;
                let access = match saved {
                    Some(records) => services.publish_saved_policy(&node, &runtime.files, records)?,
                    None => services.access_shared(&node)?,
                };
                if let Some(host) = host {
                    runtime.desktop_stream.set_host(host, access);
                }
            }
            Ok(())
        }).await?
    }

    pub async fn open_experimental_desktop_stream(
        &self,
        target: EndpointAddr,
        codec: Codec,
    ) -> Result<Viewer, ClientError> {
        self.open_desktop_stream_at(target, codec, Version::Experiment)
            .await
    }

    async fn open_desktop_stream_at(
        &self,
        target: EndpointAddr,
        codec: Codec,
        version: Version,
    ) -> Result<Viewer, ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let transport = runtime
            .resources
            .connect_service(target, MemberService::DesktopStream)
            .await?;
        let (send, recv) = transport.stream_halves(true).await?;
        let mut viewer = Viewer {
            video: ViewerVideo {
                recv,
                previous: None,
                validate_codec: (version == Version::Session).then_some(codec),
            },
            input: ViewerInput { send },
            transport,
            encoder_backend: None,
            frame_size: DEFAULT_DESKTOP_SIZE,
        };
        tokio::time::timeout(OPEN_TIMEOUT, async {
            wire::write_request(&mut viewer.input.send, version, codec)
                .await
                .map_err(remote_stream_error)?;
            if version == Version::Session {
                let mut header = [0; 7];
                AsyncReadExt::read_exact(&mut viewer.video.recv, &mut header)
                    .await
                    .map_err(remote_stream_error)?;
                let ready = wire::validate_ready(codec, header)?;
                viewer.encoder_backend = Some(ready.backend);
                viewer.frame_size = (ready.width, ready.height);
            } else if viewer
                .video
                .recv
                .read_u8()
                .await
                .map_err(remote_stream_error)?
                != 1
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid desktop stream response",
                ));
            }
            Ok::<_, io::Error>(())
        })
        .await??;
        Ok(viewer)
    }
}
