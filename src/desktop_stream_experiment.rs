//! Opt-in desktop stream over the admitted member session. Video has no byte recovery.
use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use iroh::{
    EndpointAddr,
    endpoint::{ReadError, RecvStream, SendStream, WriteError},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    desktop_stream_wire as wire,
    native_client::{ClientError, NativeClient},
    native_member_services::{MemberService, ServiceTransport},
    service_policy::{Service, ServiceAccess, ServiceAction, ServiceRule},
};

pub use crate::desktop_stream_wire::{Codec, Frame};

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
#[cfg(windows)]
const DESKTOP_SIZE: (u32, u32) = (1920, 1080);

const STOP_VIEWER: u32 = 1;
const STOP_DENIED: u32 = 2;
const STOP_BUSY: u32 = 3;
const STOP_HOST_ERROR: u32 = 4;
const STOP_RESTART: u32 = 5;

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
            "desktop sharing already has an active viewer",
        ),
        Some(STOP_HOST_ERROR) => io::Error::other(
            "Windows desktop sharing stopped at the host; see the host diagnostics",
        ),
        Some(STOP_RESTART) => io::Error::new(
            io::ErrorKind::TimedOut,
            "desktop stream expired; a fresh keyframe is required",
        ),
        _ => error,
    }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
}

impl HostSession {
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Call only after opening the requested hardware encoder. A failure
    /// before this point must close the stream rather than substitute a codec.
    pub async fn ready(mut self) -> io::Result<(HostVideo, HostInput)> {
        self.video
            .send
            .write_all(&[1])
            .await
            .map_err(io::Error::from)?;
        Ok((self.video, self.input))
    }

    /// Publish an already-open hardware encoder's ordered access units. The
    /// producer should use a one-frame queue before this presentation window.
    /// On any timeout the whole stream retires, including queued input.
    pub async fn serve_frames(
        self,
        mut frames: mpsc::Receiver<Frame>,
        mut input: impl FnMut(ViewerEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut video, mut actions) = self.ready().await?;
        let (acknowledge, mut presented) = mpsc::channel(IN_FLIGHT);
        let receive_actions = async {
            loop {
                match tokio::time::timeout(INPUT_IDLE, actions.next()).await?? {
                    ViewerEvent::Presented { sequence } => acknowledge
                        .send(sequence)
                        .await
                        .map_err(|_| io::ErrorKind::BrokenPipe)?,
                    ViewerEvent::KeepAlive => {}
                    event => input(event)?,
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
                        video.send(&frame).await?;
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
            result = receive_actions => result,
            result = send_frames => result,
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
        let len = self.recv.read_u8().await? as usize;
        let mut bytes = [0; u8::MAX as usize];
        AsyncReadExt::read_exact(&mut self.recv, &mut bytes[..len]).await?;
        serde_json::from_slice(&bytes[..len])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

pub struct Viewer {
    video: ViewerVideo,
    input: ViewerInput,
    transport: ServiceTransport,
}
impl Viewer {
    pub fn parts(&mut self) -> (&mut ViewerVideo, &mut ViewerInput) {
        (&mut self.video, &mut self.input)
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
            self.previous = Some(frame.sequence);
            return Ok(frame);
        }
    }
}

pub struct ViewerInput {
    send: SendStream,
}
impl ViewerInput {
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

#[derive(Default)]
pub(crate) struct Provider(Mutex<State>);

#[derive(Default)]
struct State {
    host: Option<Arc<dyn DesktopStreamHost>>,
    access: Option<ServiceAccess>,
    active: Option<Active>,
}

struct Active {
    peer: VerifyingKey,
    transport: ServiceTransport,
    cancel: CancellationToken,
}

impl Active {
    fn revoke(&self) {
        self.transport
            .abort(STOP_DENIED, b"desktop sharing revoked");
        self.cancel.cancel();
    }
}

struct SessionLease<'a>(&'a Provider);
impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        if let Some(active) = self.0.0.lock().unwrap().active.take() {
            active.cancel.cancel();
        }
    }
}

fn permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.member(access.local)
        && access.member(peer)
        && access.permits_service(Service::DesktopStream, peer)
        && access
            .ledger
            .declaration(access.local, Service::DesktopStream)
            .is_some_and(|decl| {
                decl.capable && decl.enabled && access.declaration_is_current(&decl)
            })
}

impl Provider {
    pub(crate) fn enabled(&self) -> bool {
        self.0.lock().unwrap().host.is_some()
    }

    fn set_host(&self, host: Option<Arc<dyn DesktopStreamHost>>, access: Arc<ServiceAccess>) {
        let mut state = self.0.lock().unwrap();
        if let Some(active) = &state.active {
            active.revoke();
        }
        state.access = host.as_ref().map(|_| access.as_ref().clone());
        state.host = host;
    }

    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        let mut state = self.0.lock().unwrap();
        if let Some(active) = &state.active
            && !permitted(access, active.peer)
        {
            active.revoke();
        }
        if state.host.is_some() {
            state.access = Some(access.clone());
        }
    }

    fn claim(
        &self,
        peer: VerifyingKey,
        transport: &ServiceTransport,
    ) -> Result<
        (
            Arc<dyn DesktopStreamHost>,
            CancellationToken,
            SessionLease<'_>,
        ),
        u32,
    > {
        let mut state = self.0.lock().unwrap();
        if !state
            .access
            .as_ref()
            .is_some_and(|access| permitted(access, peer))
        {
            return Err(STOP_DENIED);
        }
        if state.active.is_some() {
            return Err(STOP_BUSY);
        }
        let host = state.host.clone().ok_or(STOP_DENIED)?;
        let cancel = CancellationToken::new();
        state.active = Some(Active {
            peer,
            transport: transport.clone(),
            cancel: cancel.clone(),
        });
        Ok((host, cancel, SessionLease(self)))
    }

    pub(crate) async fn receive(&self, transport: ServiceTransport) {
        let (host, cancel, _lease) =
            match VerifyingKey::from_bytes(transport.remote_id().as_bytes())
                .map_err(|_| STOP_DENIED)
                .and_then(|peer| self.claim(peer, &transport))
            {
                Ok(session) => session,
                Err(code) => {
                    transport.abort(code, b"desktop stream unauthorized or unavailable");
                    return;
                }
            };
        let run = async {
            let (send, mut recv) = transport.stream_halves(false).await?;
            let codec = tokio::time::timeout(OPEN_TIMEOUT, wire::read_request(&mut recv)).await??;
            host.serve(
                codec,
                HostSession {
                    video: HostVideo { send },
                    input: HostInput { recv },
                    cancel: cancel.clone(),
                },
            )
            .await
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            _ = transport.peer_end() => {},
            result = run => {
                let code = match result {
                    Ok(()) => STOP_RESTART,
                    Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut) => STOP_RESTART,
                    Err(error) => {
                        eprintln!("Windows desktop sharing stopped: {error}");
                        STOP_HOST_ERROR
                    }
                };
                transport.abort(code, b"desktop stream stopped");
            },
        }
    }
}

impl NativeClient {
    /// Restrict the experiment to one admitted receiver, or revoke all
    /// receivers. This updates the same signed rule enforced by the host.
    pub async fn set_experimental_desktop_stream_viewer(
        &self,
        viewer: Option<VerifyingKey>,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let node = runtime.node.lock().await;
        let mut services = runtime.services.lock().await;
        let access = services.access_shared(&node)?;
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
        if current.rule != rule {
            services
                .apply(
                    &node,
                    &runtime.files,
                    ServiceAction::SetRule {
                        provider: access.local,
                        service,
                        previous: current.revision,
                        rule,
                    },
                )
                .await?;
        }
        Ok(())
    }

    pub async fn set_experimental_desktop_stream_host(
        &self,
        host: Option<Arc<dyn DesktopStreamHost>>,
    ) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let node = runtime.node.lock().await;
        let mut services = runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        if !access.member(access.local) {
            return Err("desktop sharing requires a member node".into());
        }
        let enabled = host.is_some();
        if let Some(action) = access.declaration_change(Service::DesktopStream, enabled, enabled) {
            services.apply(&node, &runtime.files, action).await?;
        }
        runtime
            .desktop_stream
            .set_host(host, services.access_shared(&node)?);
        Ok(())
    }

    pub async fn open_experimental_desktop_stream(
        &self,
        target: EndpointAddr,
        codec: Codec,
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
            },
            input: ViewerInput { send },
            transport,
        };
        tokio::time::timeout(OPEN_TIMEOUT, async {
            wire::write_request(&mut viewer.input.send, codec)
                .await
                .map_err(remote_stream_error)?;
            if viewer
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
