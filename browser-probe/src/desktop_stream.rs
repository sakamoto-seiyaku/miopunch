//! Viewer for the fused member transport. Only the member dispatcher accepts
//! streams; never race file/clipboard traffic with a second accept loop.
use super::{BrowserGate, BrowserNetwork, FUSED_MEMBER_ALPN};
use crate::data_stream::{DataReader, DataStream, DataWriter};
use crate::desktop_stream_wire::{
    self as wire, AudioFrame, AudioStreamHeader, ClientHello, Codec, Frame, HostControl,
    HostHandshake, InputCapabilities, InputPacket, InputSequence, InputStamp, KeyframeReason,
    MediaHeader, ServerReady, StreamSettings, ViewerControl, ViewerEvent, ViewerInputIntent,
};
use crate::error;
use crate::member_service::MemberService;
use crate::service_policy::{Service, now};
use iroh::endpoint::{MemberConnection, MemberStream, RecvStream};
use js_sys::{Function, Uint8Array};
use n0_future::time::{Instant, sleep, timeout};
use p2panda_core::VerifyingKey;
use serde::Deserialize;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/src/audio_worklet.js")]
extern "C" {
    fn pcm_module_url() -> String;
}

const OPEN: Duration = Duration::from_secs(8);
const IDLE: Duration = Duration::from_secs(6);

#[derive(Deserialize)]
struct Capabilities {
    codecs: Vec<Codec>,
    #[serde(default)]
    profiles: Option<Vec<wire::VideoProfile>>,
    opus_48k_stereo: bool,
    inputs: InputCapabilities,
    input_intent: Option<ViewerInputIntent>,
    #[serde(default)]
    typed_media: bool,
}

fn authorize(gate: &BrowserGate, id: iroh::EndpointId) -> Result<(), JsValue> {
    let saved = gate.service_snapshot()?;
    if saved.guest.is_some() || !BrowserGate::permits(&saved, id, FUSED_MEMBER_ALPN) {
        return Err(error("desktop access unavailable"));
    }
    let access = saved.service_access()?;
    let peer = VerifyingKey::from_bytes(id.as_bytes()).map_err(error)?;
    let service = Service::DesktopStream;
    if peer == access.local
        || !access
            .ledger
            .allows(peer, service, access.local, &access.auth, now())
    {
        return Err(error("desktop unauthorized"));
    }
    if access
        .current_declaration(peer, service)
        .is_some_and(|d| !d.enabled || !d.capable)
    {
        return Err(error("desktop disabled"));
    }
    Ok(())
}

#[derive(Default)]
struct Input {
    grant: Option<InputStamp>,
    chain: InputSequence,
    seq: u64,
    barrier: u64,
    pointer: Option<(u16, u16)>,
}

struct Session {
    member: MemberConnection,
    hello: ClientHello,
    input_intent: ViewerInputIntent,
    callback: Function,
    typed_media: bool,
    presentation: Cell<wire::ViewerPresentation>,
    sound: RefCell<wire::ViewerAudioIntent>,
    audio_interrupted: Cell<bool>,
    inputs: RefCell<wire::LiveInputs>,
    ready: watch::Sender<Option<ServerReady>>,
    input: RefCell<Input>,
    video: RefCell<Option<wire::VideoEpoch>>,
    bootstrap: watch::Sender<Option<Instant>>,
    audio: Cell<u64>,
    outgoing: mpsc::Sender<ViewerControl>,
    closing: CancellationToken,
    stopped: CancellationToken,
}

// There is only one foreground viewer per page. Weak registration also
// covers the race where the first IDR arrives before the handshake reply.
thread_local! {
    static VIEWER: RefCell<Weak<Session>> = const { RefCell::new(Weak::new()) };
}

#[wasm_bindgen]
pub struct BrowserDesktopStream {
    session: Rc<Session>,
}

#[wasm_bindgen]
pub struct DesktopOpening(CancellationToken);

#[wasm_bindgen]
impl DesktopOpening {
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn desktop_opening(&self) -> DesktopOpening {
        DesktopOpening(self.incoming.cancellation().child_token())
    }

    pub async fn open_desktop_stream_cancellable(
        &self,
        opening: &DesktopOpening,
        target: String,
        capabilities: String,
        callback: Function,
    ) -> Result<BrowserDesktopStream, JsValue> {
        tokio::select! {
            biased;
            _ = opening.0.cancelled() => Err(error("desktop opening cancelled")),
            result = self.open_desktop_stream(target, capabilities, callback) => result,
        }
    }

    /// Events carry JSON metadata (decimal u64s) and a separate Uint8Array.
    /// The returned owner never holds a borrow of BrowserNetwork.
    pub async fn open_desktop_stream(
        &self,
        target: String,
        capabilities: String,
        callback: Function,
    ) -> Result<BrowserDesktopStream, JsValue> {
        let shutdown = self.incoming.cancellation();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(error("disconnected")),
            result = self.dial_desktop(target, capabilities, callback) => result,
        }
    }
}

impl BrowserNetwork {
    async fn dial_desktop(
        &self,
        target: String,
        capabilities: String,
        callback: Function,
    ) -> Result<BrowserDesktopStream, JsValue> {
        let caps: Capabilities = serde_json::from_str(&capabilities).map_err(error)?;
        let peer = target.parse().map_err(error)?;
        self.check_store().await?;
        authorize(&self.gate, peer)?;
        let address = self.service_target_address(peer)?;
        let dialer = self.service_dialer();
        let member = timeout(
            self.caller_budget,
            dialer.acquire_member(address, FUSED_MEMBER_ALPN),
        )
        .await
        .map_err(|_| error("desktop connection timed out"))?
        .map_err(|failure| error(failure.error()))?;

        let mut changes = self.gate.subscribe();
        authorize(&self.gate, peer)?;
        let gate = self.gate.clone();
        let shutdown = self.incoming.cancellation();
        let disconnected = async move {
            let revoked = async {
                while changes.changed().await.is_ok() && authorize(&gate, peer).is_ok() {}
            };
            tokio::select! {
                _ = shutdown.cancelled() => error("disconnected"),
                _ = revoked => error("desktop access revoked"),
            }
        };
        Session::open(
            member,
            caps,
            callback,
            || authorize(&self.gate, peer),
            disconnected,
        )
        .await
    }
}

impl Session {
    async fn open(
        member: MemberConnection,
        caps: Capabilities,
        callback: Function,
        reauthorize: impl FnOnce() -> Result<(), JsValue>,
        disconnected: impl Future<Output = JsValue> + 'static,
    ) -> Result<BrowserDesktopStream, JsValue> {
        let codec = *caps.codecs.first().ok_or_else(|| error("NoCommonVideo"))?;
        // A codec-only WebCodecs probe offers just the default settings
        // for each tested codec, never arbitrary combinations of caps/FPS.
        let profiles = caps.profiles.unwrap_or_else(|| {
            caps.codecs
                .iter()
                .map(|&codec| StreamSettings::with_codec(codec).into())
                .collect()
        });
        let first = profiles.first().ok_or_else(|| error("NoCommonVideo"))?;
        let settings = StreamSettings {
            resolution_cap: first.resolution_cap,
            target_fps: first.target_fps,
            audio_enabled: caps.opus_48k_stereo && !caps.typed_media,
            ..StreamSettings::with_codec(codec)
        };
        let input_intent = caps.input_intent.unwrap_or(ViewerInputIntent::Interactive);
        let hello = ClientHello {
            version: wire::PROTOCOL_VERSION,
            session_id: rand::random::<u64>().max(1),
            codecs: caps.codecs,
            strict_codec: false,
            profiles,
            settings,
            inputs: input_intent.offered(caps.inputs),
            opus_48k_stereo: caps.opus_48k_stereo,
            datagrams: member
                .connection()
                .max_datagram_size()
                .is_some_and(|n| n >= wire::POINTER_DATAGRAM_BYTES),
        };
        hello.validate().map_err(error)?;
        let (outgoing, queue) = mpsc::channel(128);
        let session = Rc::new(Session {
            member,
            typed_media: caps.typed_media,
            presentation: Cell::new(wire::ViewerPresentation {
                cursor_visibility_only: caps.typed_media,
                video_paused: false,
            }),
            sound: RefCell::new(wire::ViewerAudioIntent::new(
                hello.settings.audio_enabled,
                wire::AudioHostState::Unavailable,
            )),
            audio_interrupted: Cell::new(false),
            inputs: RefCell::new(wire::LiveInputs::new(hello.inputs)),
            hello,
            input_intent,
            callback,
            ready: watch::channel(None).0,
            input: RefCell::default(),
            video: RefCell::default(),
            bootstrap: watch::channel(None).0,
            audio: Cell::new(0),
            outgoing,
            closing: CancellationToken::new(),
            stopped: CancellationToken::new(),
        });
        VIEWER.with_borrow_mut(|slot| {
            if slot.upgrade().is_some_and(|s| !s.closing.is_cancelled()) {
                return Err(error("desktop busy"));
            }
            *slot = Rc::downgrade(&session);
            Ok(())
        })?;
        // A track may already hold an Rc while waiting for HostReady.
        // Retire the slot even in that case if the dial future is dropped.
        let opening = session.closing.clone().drop_guard();
        let guard = session.stopped.clone().drop_guard();
        let mut disconnected = Box::pin(disconnected);
        let handshake = timeout(OPEN, async {
            let stream = MemberService::DesktopStream
                .open(&session.member)
                .await
                .map_err(error)?;
            let (send, recv, lease) = stream.into_parts();
            let (mut writer, mut reader) = DataStream::from_parts(send, recv).split();
            let mut offer = json!(session.hello);
            if session.typed_media {
                // Optional hint only: v3 hosts may ignore unknown hello fields.
                offer["viewer_presentation"] = json!(session.presentation.get());
            }
            writer
                .write_control_limited(&offer, wire::HELLO_BYTES)
                .await
                .map_err(error)?;
            let response = reader
                .read_control_limited(wire::HOST_CONTROL_BYTES)
                .await
                .map_err(error)?;
            let ready = match response {
                HostHandshake::Ready(ready) => ready,
                HostHandshake::Rejected { issue, .. } => return Err(error(format!("{issue:?}"))),
            };
            session.hello.validate_ready(&ready).map_err(error)?;
            Ok((reader, writer, lease, ready))
        });
        let (reader, writer, lease, ready) = tokio::select! {
            biased;
            reason = &mut disconnected => return Err(reason),
            result = handshake => result.map_err(|_| error("desktop handshake timed out"))??,
        };
        reauthorize()?;
        session.inputs.replace(wire::LiveInputs::new(ready.inputs));
        session.sound.replace(wire::ViewerAudioIntent::new(
            session.hello.settings.audio_enabled,
            ready.audio_state,
        ));
        session.emit(json!({"type":"ready", "ready":ready}), &[])?;
        session.announce(ready);
        opening.disarm();
        let owner = BrowserDesktopStream {
            session: session.clone(),
        };
        wasm_bindgen_futures::spawn_local(async move {
            let _lease = lease;
            let _guard = guard;
            let result = tokio::select! {
                biased;
                reason = disconnected => Err(reason),
                _ = session.stopped.cancelled() => Err(error("desktop queue overflow")),
                _ = async {
                    session.closing.cancelled().await;
                    sleep(Duration::from_millis(300)).await;
                } => Ok(()),
                _ = session.bootstrap_expired() => Err(error("desktop video recovery timed out")),
                result = session.read(reader) => result,
                result = session.write(writer, queue) => result,
            };
            session.input.replace(Input::default());
            session.closing.cancel();
            session.stopped.cancel();
            let _ = session.emit(
                json!({"type":"closed", "error":result.err().and_then(|e| e.as_string())}),
                &[],
            );
        });
        Ok(owner)
    }
}

impl Session {
    fn await_bootstrap(&self) {
        if self.presentation.get().video_paused {
            return;
        }
        self.bootstrap.send_if_modified(|deadline| {
            if deadline.is_some() {
                return false;
            }
            *deadline = Some(Instant::now() + IDLE);
            true
        });
    }

    async fn bootstrap_expired(&self) {
        let mut deadlines = self.bootstrap.subscribe();
        loop {
            let deadline = *deadlines.borrow_and_update();
            if let Some(at) = deadline {
                if timeout(
                    at.saturating_duration_since(Instant::now()),
                    deadlines.changed(),
                )
                .await
                .is_err()
                {
                    return;
                }
            } else {
                let _ = deadlines.changed().await;
            }
        }
    }

    fn announce(&self, ready: ServerReady) {
        self.video
            .replace(Some(wire::VideoEpoch::announced(MediaHeader {
                session_id: ready.session_id,
                media_epoch: ready.media_epoch,
                codec: ready.codec,
                width: ready.width,
                height: ready.height,
            })));
        self.await_bootstrap();
        if let Some(stamp) = self.input.take().grant {
            self.inputs.borrow_mut().release(stamp);
        }
        self.ready.send_replace(Some(ready));
    }

    fn retire(&self, epoch: u64) -> Result<(), JsValue> {
        if self.closing.is_cancelled() || !self.video.borrow_mut().as_mut().unwrap().retire(epoch) {
            return Ok(());
        }
        self.await_bootstrap();
        let grant = self.input.borrow().grant;
        // The release follows all prior reliable barriers on the same writer.
        self.input(ViewerEvent::ReleaseInput, true)?;
        if !self.presentation.get().video_paused {
            self.send(ViewerControl::RequestKeyframe {
                media_epoch: epoch,
                reason: KeyframeReason::SequenceGap,
            })?;
        }
        if let Some(stamp) = grant {
            self.emit(
                json!(HostControl::<serde_json::Value>::Released { stamp }),
                &[],
            )?;
        }
        Ok(())
    }

    fn emit(&self, meta: serde_json::Value, bytes: &[u8]) -> Result<(), JsValue> {
        self.callback.call2(
            &JsValue::UNDEFINED,
            &JsValue::from_str(&meta.to_string()),
            &Uint8Array::from(bytes),
        )?;
        Ok(())
    }

    fn send(&self, control: ViewerControl) -> Result<(), JsValue> {
        if self.closing.is_cancelled() {
            return Err(error("desktop closed"));
        }
        self.outgoing.try_send(control).map_err(|_| {
            // Never drop a reliable key-up and keep pulsing its lease.
            self.stopped.cancel();
            error("desktop queue overflow")
        })
    }

    async fn write(
        &self,
        mut writer: DataWriter,
        mut queue: mpsc::Receiver<ViewerControl>,
    ) -> Result<(), JsValue> {
        // Release must reference the last barrier actually written, even when
        // retirement discards queued presses for the failed reader.
        let mut last_reliable: Option<(InputStamp, u64)> = None;
        let pulse = sleep(Duration::from_millis(300));
        tokio::pin!(pulse);
        loop {
            let mut control = tokio::select! {
                biased;
                _ = self.closing.cancelled() => {
                    match queue.try_recv() {
                        Ok(control) => control,
                        Err(_) => return writer.finish().map_err(error),
                    }
                }
                _ = &mut pulse => {
                    pulse.set(sleep(Duration::from_millis(300)));
                    match self.input.borrow().grant {
                        Some(stamp) => ViewerControl::LeasePulse { stamp },
                        None => ViewerControl::KeepAlive,
                    }
                }
                Some(control) = queue.recv() => control,
            };
            {
                let video = self.video.borrow();
                let video = video.as_ref().unwrap();
                match &mut control {
                    ViewerControl::Input(packet) if packet.event == ViewerEvent::ReleaseInput => {
                        packet.barrier = last_reliable
                            .filter(|(stamp, _)| *stamp == packet.stamp)
                            .map_or(0, |(_, seq)| seq);
                        last_reliable = None;
                    }
                    ViewerControl::Input(packet) => {
                        if !video.allows_input(packet.stamp.media_epoch)
                            || !self.inputs.borrow().current().allows(&packet.event)
                        {
                            continue;
                        }
                        last_reliable = Some((packet.stamp, packet.seq));
                    }
                    ViewerControl::Presented { media_epoch, .. }
                        if !video.allows_input(*media_epoch) =>
                    {
                        continue;
                    }
                    ViewerControl::RequestKeyframe { media_epoch, .. }
                        if *media_epoch != video.epoch() =>
                    {
                        continue;
                    }
                    _ => {}
                }
            }
            timeout(
                Duration::from_secs(1),
                writer.write_control_limited(&control, wire::VIEWER_CONTROL_BYTES),
            )
            .await
            .map_err(|_| error("desktop write timed out"))?
            .map_err(error)?;
        }
    }

    async fn read(&self, mut reader: DataReader) -> Result<(), JsValue> {
        loop {
            let mut control: HostControl =
                timeout(IDLE, reader.read_control_limited(wire::HOST_CONTROL_BYTES))
                    .await
                    .map_err(|_| error("desktop control timed out"))?
                    .map_err(error)?;
            let mut ready = self.ready.borrow().clone().unwrap();
            match &mut control {
                HostControl::MediaReset {
                    media_epoch,
                    geometry_generation,
                    rotation,
                    width,
                    height,
                    codec,
                    ..
                } => {
                    if *media_epoch <= ready.media_epoch
                        || geometry_generation != media_epoch
                        || !self.hello.codecs.contains(codec)
                    {
                        return Err(error("invalid desktop media epoch"));
                    }
                    wire::validate_stream_size(*width, *height).map_err(error)?;
                    ready.media_epoch = *media_epoch;
                    ready.geometry_generation = *geometry_generation;
                    ready.rotation = *rotation;
                    ready.codec = *codec;
                    ready.width = *width;
                    ready.height = *height;
                    self.announce(ready);
                }
                HostControl::AudioState { state, .. } => {
                    let mut sound = self.sound.borrow_mut();
                    if sound.subscribed() {
                        if !sound.observe(*state) {
                            continue;
                        }
                    } else {
                        // Availability may recover while muted. Keep the button
                        // current without starting playback or sending settings.
                        *sound = wire::ViewerAudioIntent::new(false, *state);
                    }
                }
                HostControl::AudioReset { audio_epoch, .. } => {
                    if !self.hello.opus_48k_stereo || *audio_epoch <= ready.audio_epoch {
                        return Err(error("invalid desktop audio epoch"));
                    }
                    ready.audio_epoch = *audio_epoch;
                    self.ready.send_replace(Some(ready));
                }
                HostControl::InputsChanged { caps } => {
                    *caps = self.input_intent.offered(*caps);
                    self.inputs.borrow_mut().apply(*caps, None).map_err(error)?;
                    self.input.replace(Input::default());
                }
                HostControl::InputGranted { stamp, caps } => {
                    if !stamp.valid()
                        || stamp.media_epoch > ready.media_epoch
                        || stamp.session_id != ready.session_id
                    {
                        return Err(error("invalid desktop input grant"));
                    }
                    if self.input_intent == ViewerInputIntent::ViewOnly
                        || self.input.borrow().grant.is_some()
                        || !self
                            .video
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .allows_input(stamp.media_epoch)
                    {
                        continue;
                    }
                    self.inputs
                        .borrow_mut()
                        .apply(*caps, Some(*stamp))
                        .map_err(error)?;
                    self.input.replace(Input {
                        grant: Some(*stamp),
                        ..Input::default()
                    });
                }
                HostControl::Released { stamp } => {
                    if stamp.media_epoch != ready.media_epoch
                        || !self
                            .video
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .live(stamp.media_epoch)
                    {
                        continue;
                    }
                    if self.input.borrow().grant != Some(*stamp) {
                        continue;
                    }
                    self.inputs.borrow_mut().release(*stamp);
                    self.input.replace(Input::default());
                }
                HostControl::CursorUpdate {
                    visible,
                    clear_shape,
                    ..
                } if self.typed_media => {
                    self.emit(
                        json!({"type":"cursor_update","visible":visible,"clear_shape":clear_shape}),
                        &[],
                    )?;
                    continue;
                }
                HostControl::Error { issue, .. } => return Err(error(format!("{issue:?}"))),
                HostControl::KeepAlive => continue,
                _ => {}
            }
            self.emit(json!(control), &[])?;
        }
    }

    fn input(&self, mut event: ViewerEvent, reliable: bool) -> Result<(), JsValue> {
        let mut input = self.input.borrow_mut();
        let Some(stamp) = input.grant else {
            return Ok(());
        };
        let caps = self.inputs.borrow().current();
        if !self.inputs.borrow().allows(stamp, &event) {
            return Ok(());
        }
        if let Some(position) = event.reliable_pointer_before(input.pointer) {
            drop(input);
            self.input(position, true)?;
            input = self.input.borrow_mut();
        }
        let seq = input
            .seq
            .checked_add(1)
            .ok_or_else(|| error("input overflow"))?;
        match &mut event {
            ViewerEvent::TouchFrame(f) => f.seq = seq,
            ViewerEvent::TextCommit(t) => t.tx = seq,
            _ => {}
        }
        let release = event == ViewerEvent::ReleaseInput;
        let packet = InputPacket {
            stamp,
            seq,
            barrier: input.barrier,
            event,
        };
        let datagram = (!reliable && self.ready.borrow().as_ref().is_some_and(|r| r.datagrams))
            .then(|| packet.encode_datagram())
            .flatten()
            .filter(|bytes| {
                self.member
                    .connection()
                    .max_datagram_size()
                    .is_some_and(|max| bytes.len() <= max)
            });
        input
            .chain
            .accept(stamp, caps, &packet, datagram.is_none())
            .map_err(error)?;
        input.seq = seq;
        if let Some(bytes) = datagram {
            if self.member.connection().send_datagram(bytes.into()).is_ok() {
                if let ViewerEvent::Pointer { x, y } = packet.event {
                    input.pointer = Some((x, y));
                }
                return Ok(());
            }
            drop(input);
            return self.input(packet.event, true);
        }
        if matches!(
            packet.event,
            ViewerEvent::Pointer { .. } | ViewerEvent::RelativePointer { .. }
        ) {
            input.pointer = None;
        }
        self.send(ViewerControl::Input(packet))?;
        input.barrier = seq;
        if release {
            self.inputs.borrow_mut().release(stamp);
            *input = Input::default();
        }
        Ok(())
    }
}

#[wasm_bindgen]
impl BrowserDesktopStream {
    pub fn audio_worklet_url(&self) -> String {
        pcm_module_url()
    }

    pub fn set_video_paused(&self, paused: bool) -> Result<(), JsValue> {
        let session = &self.session;
        let mut state = session.presentation.get();
        if state.video_paused == paused {
            return Ok(());
        }
        let next = wire::ViewerPresentation {
            video_paused: paused,
            ..state
        };
        let restore = state.replace(next);
        session.presentation.set(state);
        if restore {
            // Also recover a track that ended during a hidden interval.
            let epoch = session.ready.borrow().as_ref().unwrap().media_epoch;
            session.video.borrow_mut().as_mut().unwrap().retire(epoch);
            session.await_bootstrap();
            session.send(ViewerControl::RequestKeyframe {
                media_epoch: epoch,
                reason: KeyframeReason::Explicit,
            })?;
        } else {
            session.bootstrap.send_replace(None);
            session.input(ViewerEvent::ReleaseInput, true)?;
        }
        Ok(())
    }

    pub fn pointer(&self, x: u16, y: u16) -> Result<(), JsValue> {
        self.session.input(ViewerEvent::Pointer { x, y }, false)
    }

    pub fn relative_pointer(&self, dx: i32, dy: i32) -> Result<(), JsValue> {
        self.session
            .input(ViewerEvent::RelativePointer { dx, dy }, true)
    }

    pub fn finger_moves(
        &self,
        gesture_id: u64,
        sample_us: u64,
        points: &[u16],
    ) -> Result<(), JsValue> {
        let Some(stamp) = self.session.input.borrow().grant else {
            return Ok(());
        };
        if points.is_empty()
            || points.len() > 4 * usize::from(wire::MAX_CONTACTS)
            || points.len() % 4 != 0
        {
            return Err(error("invalid desktop contacts"));
        }
        let mut contacts = Vec::with_capacity(points.len() / 4);
        for point in points.chunks_exact(4) {
            contacts.push(wire::TouchContact {
                pointer_id: point[0].try_into().map_err(error)?,
                x: point[1],
                y: point[2],
                pressure: Some(point[3]),
                phase: wire::TouchPhase::Move,
                tool: wire::TouchTool::Finger,
            });
        }
        self.session.input(
            ViewerEvent::TouchFrame(wire::TouchFrame {
                geometry_generation: stamp.geometry_generation,
                gesture_id,
                sample_us,
                seq: 0,
                contacts,
            }),
            false,
        )
    }

    pub fn send_input(&self, event: &str) -> Result<(), JsValue> {
        if event.len() > wire::HELLO_BYTES {
            return Err(error("oversized desktop input"));
        }
        self.session
            .input(serde_json::from_str(event).map_err(error)?, false)
    }

    pub fn presented(&self, media_epoch: u64, sequence: u64) -> Result<(), JsValue> {
        if self.session.presentation.get().video_paused
            || self.session.input.borrow().grant.is_some()
        {
            return Ok(());
        }
        if self
            .session
            .video
            .borrow_mut()
            .as_mut()
            .unwrap()
            .present(media_epoch, sequence)
        {
            self.session.send(ViewerControl::Presented {
                media_epoch,
                sequence,
            })?;
        }
        Ok(())
    }

    pub fn request_keyframe(&self) -> Result<(), JsValue> {
        self.session.keyframe(KeyframeReason::Explicit)
    }

    pub fn update_settings(&self, settings: &str) -> Result<(), JsValue> {
        let control: ViewerControl = serde_json::from_str(settings).map_err(error)?;
        if let ViewerControl::UpdateSettings {
            codec,
            audio_enabled,
            ..
        } = &control
            && codec.is_none_or(|c| self.session.hello.codecs.contains(&c))
            && (*audio_enabled != Some(true) || self.session.hello.opus_48k_stereo)
        {
            let audio = *audio_enabled;
            self.session.send(control)?;
            if let Some(enabled) = audio {
                self.session.sound.borrow_mut().set_enabled(enabled);
                if !enabled {
                    self.session.audio_interrupted.set(false);
                }
            }
            return Ok(());
        }
        Err(error("unsupported desktop settings"))
    }

    pub fn close(&self) {
        if !self.session.closing.is_cancelled() {
            let _ = self.session.input(ViewerEvent::ReleaseInput, true);
            self.session.closing.cancel();
        }
    }
}

impl Drop for BrowserDesktopStream {
    fn drop(&mut self) {
        self.close();
    }
}

impl Session {
    fn keyframe(&self, reason: KeyframeReason) -> Result<(), JsValue> {
        let media_epoch = self.ready.borrow().as_ref().unwrap().media_epoch;
        if !self.video.borrow().as_ref().unwrap().live(media_epoch) {
            return Ok(());
        }
        self.send(ViewerControl::RequestKeyframe {
            media_epoch,
            reason,
        })
    }
}

async fn exact(reader: &mut RecvStream, bytes: &mut [u8]) -> Result<(), JsValue> {
    reader.read_exact(bytes).await.map_err(error)?;
    Ok(())
}

async fn video_frames(
    session: &Session,
    reader: &mut RecvStream,
    header: MediaHeader,
) -> Result<(), JsValue> {
    let mut data = Vec::new();
    let mut scratch = Uint8Array::new_with_length(0);
    let mut raw = [0; wire::MEDIA_FRAME_HEADER_BYTES];
    loop {
        exact(reader, &mut raw).await?;
        let (sequence, capture_us, random_access, length) =
            Frame::decode_header(&raw).map_err(error)?;
        data.resize(length, 0);
        let mut frame = Frame {
            sequence,
            capture_us,
            random_access,
            data,
        };
        exact(reader, &mut frame.data).await?;
        if !session
            .video
            .borrow()
            .as_ref()
            .unwrap()
            .live(header.media_epoch)
        {
            return Ok(());
        }
        session
            .video
            .borrow_mut()
            .as_mut()
            .unwrap()
            .accept(&frame)
            .map_err(error)?;
        if session.bootstrap.borrow().is_some() {
            session.bootstrap.send_replace(None);
        }
        data = frame.data;
        if session.presentation.get().video_paused {
            continue;
        }
        if session.typed_media {
            let view = media_bytes(&mut scratch, &data);
            let credit = session.callback.call6(
                &JsValue::UNDEFINED,
                &"video".into(),
                &view,
                &header.media_epoch.into(),
                &sequence.into(),
                &capture_us.into(),
                &random_access.into(),
            )?;
            if credit.is_instance_of::<js_sys::Promise>() {
                timeout(
                    Duration::from_secs(9),
                    wasm_bindgen_futures::JsFuture::from(
                        credit.unchecked_into::<js_sys::Promise>(),
                    ),
                )
                .await
                .map_err(|_| error("desktop decoder stalled"))??;
            }
        } else {
            session.emit(
                json!({"type":"video", "media_epoch":header.media_epoch.to_string(),
                    "sequence":sequence.to_string(), "capture_us":capture_us.to_string(),
                    "random_access":random_access}),
                &data,
            )?;
        }
    }
}

// The synchronous callback consumes this view before the next read.
// Keep the rest of WASM memory inaccessible even to a retaining callback.
fn media_bytes(scratch: &mut Uint8Array, bytes: &[u8]) -> Uint8Array {
    let len = bytes.len() as u32;
    if scratch.length() < len {
        *scratch = Uint8Array::new_with_length(len.next_power_of_two());
    }
    let view = scratch.subarray(0, len);
    view.copy_from(bytes);
    view
}

async fn audio_exact(reader: &mut RecvStream, bytes: &mut [u8]) -> Result<bool, JsValue> {
    use iroh::endpoint::{ReadError, ReadExactError};
    match reader.read_exact(bytes).await {
        Ok(()) => Ok(true),
        Err(ReadExactError::ReadError(ReadError::Reset(code)))
            if matches!(
                u32::try_from(code.into_inner()),
                Ok(wire::AUDIO_RESET_DISABLED
                    | wire::AUDIO_RESET_STOPPED
                    | wire::AUDIO_RESET_BACKLOG
                    | wire::AUDIO_RESET_DEVICE_CHANGED)
            ) =>
        {
            Ok(false)
        }
        Err(cause) => Err(error(cause)),
    }
}

async fn audio_frames(
    session: &Session,
    reader: &mut RecvStream,
    epoch: u64,
) -> Result<(), JsValue> {
    let mut payload = Vec::new();
    let mut scratch = Uint8Array::new_with_length(0);
    let mut raw = [0; wire::AUDIO_FRAME_HEADER_BYTES];
    loop {
        if !audio_exact(reader, &mut raw).await? {
            return Ok(());
        }
        let (seq, timestamp_us, flags, length) = AudioFrame::decode_header(&raw).map_err(error)?;
        payload.resize(length, 0);
        let mut frame = AudioFrame {
            seq,
            timestamp_us,
            flags,
            payload,
        };
        if !audio_exact(reader, &mut frame.payload).await?
            || session.closing.is_cancelled()
            || session
                .ready
                .borrow()
                .as_ref()
                .is_none_or(|r| r.audio_epoch != epoch)
        {
            return Ok(());
        }
        if session.sound.borrow().playing() {
            if session.audio_interrupted.replace(false) {
                session.emit(
                    json!({"type":"audio_recovered","audio_epoch":epoch.to_string()}),
                    &[],
                )?;
            }
            if session.typed_media {
                session.callback.call7(
                    &JsValue::UNDEFINED,
                    &"audio".into(),
                    &media_bytes(&mut scratch, &frame.payload),
                    &epoch.into(),
                    &seq.into(),
                    &timestamp_us.into(),
                    &frame.is_silence_heartbeat().into(),
                    &frame.is_discontinuity().into(),
                )?;
            } else {
                session.emit(
                    json!({"type":"audio", "audio_epoch":epoch.to_string(), "seq":seq,
                        "timestamp_us":timestamp_us.to_string(), "silence":frame.is_silence_heartbeat(),
                        "discontinuity":frame.is_discontinuity()}),
                    &frame.payload,
                )?;
            }
        }
        payload = frame.payload;
    }
}

/// Called after MemberService::classify. Dropping this handler releases only
/// the individual track lease, never the encrypted member connection.
pub(super) async fn receive(
    member: &MemberConnection,
    kind: MemberService,
    mut stream: MemberStream,
) {
    let Some(session) = VIEWER.with_borrow(Weak::upgrade) else {
        return;
    };
    if member.stable_id() != session.member.stable_id() || session.closing.is_cancelled() {
        return;
    }
    let reader = stream.streams().1;
    let opening = async {
        let (id, epoch, video) = match kind {
            MemberService::DesktopStreamMedia => {
                let mut raw = [0; wire::MEDIA_HEADER_BYTES];
                exact(reader, &mut raw).await.ok()?;
                let header = MediaHeader::decode(&raw).ok()?;
                (header.session_id, header.media_epoch, Some(header))
            }
            MemberService::DesktopStreamAudio if session.hello.opus_48k_stereo => {
                let mut raw = [0; wire::AUDIO_HEADER_BYTES];
                exact(reader, &mut raw).await.ok()?;
                let header = AudioStreamHeader::decode(&raw).ok()?;
                (header.session_id, header.audio_epoch, None)
            }
            _ => return None,
        };
        if id != session.hello.session_id {
            return None;
        }
        let mut updates = session.ready.subscribe();
        let current = |ready: &ServerReady| {
            if video.is_some() {
                ready.media_epoch
            } else {
                ready.audio_epoch
            }
        };
        {
            let state = updates
                .wait_for(|state| state.as_ref().is_some_and(|r| current(r) >= epoch))
                .await
                .ok()?;
            let ready = state.as_ref()?;
            if current(ready) != epoch {
                return None;
            }
            if let Some(header) = video {
                if !session.video.borrow_mut().as_mut()?.attach(header).ok()? {
                    return None;
                }
            } else {
                if epoch <= session.audio.get() {
                    return None;
                }
                session.audio.set(epoch);
            }
        }
        Some((epoch, video, updates))
    };
    let (epoch, video, mut updates) = tokio::select! {
        _ = session.stopped.cancelled() => return,
        result = timeout(OPEN, opening) => match result {
            Ok(Some(track)) => track,
            _ => return,
        }
    };
    let superseded = updates.wait_for(|state| {
        state.as_ref().is_none_or(|r| {
            if video.is_some() {
                r.media_epoch != epoch
            } else {
                r.audio_epoch != epoch
            }
        })
    });
    let frames = async {
        if let Some(header) = video {
            if video_frames(&session, reader, header).await.is_err()
                && session.retire(epoch).is_err()
            {
                session.stopped.cancel();
            }
        } else if audio_frames(&session, reader, epoch).await.is_err()
            && !session.closing.is_cancelled()
            && session.member.close_reason().is_none()
            && session.sound.borrow().playing()
            && session
                .ready
                .borrow()
                .as_ref()
                .is_some_and(|r| r.audio_epoch == epoch)
            && !session.audio_interrupted.replace(true)
        {
            let _ = session.emit(
                json!({"type":"audio_interrupted","audio_epoch":epoch.to_string()}),
                &[],
            );
        }
    };
    tokio::select! {
        biased;
        _ = session.stopped.cancelled() => {}
        _ = superseded => {}
        _ = frames => {}
    }
}

// Pair two ephemeral, mutually pinned members. The harness controls the host
// wire, never the viewer's grant, reader state or clock.
#[cfg(all(target_arch = "wasm32", feature = "miocube-test-hooks"))]
mod fixture {
    use super::*;
    use iroh::{
        Endpoint, EndpointAddr, RelayMode,
        endpoint::{
            ControlConfirmation, ControlConnection, EndpointAdmission, MemberFusionAdmission,
            MemberFusionEndpoint, MemberStreamLease, PortmapperConfig, RelayResourcePolicy,
            RelayResourceUse, RestrictedEndpoint, presets,
        },
    };
    use iroh_base::{RelayUrl, SecretKey};
    use std::io;

    #[derive(Debug, Clone)]
    struct Peer(iroh::EndpointId);

    impl EndpointAdmission for Peer {
        fn is_current(&self, _: &ControlConnection) -> bool {
            false
        }
    }

    impl MemberFusionAdmission for Peer {
        async fn authorize(&self, c: &ControlConnection) -> io::Result<ControlConfirmation> {
            if c.remote_id() != self.0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(ControlConfirmation::new(async { Ok(()) }))
        }
        fn is_current(&self, c: &ControlConnection) -> bool {
            c.remote_id() == self.0
        }
    }

    async fn bind(
        key: SecretKey,
        peer: Peer,
        relay: RelayUrl,
    ) -> Result<(RestrictedEndpoint, MemberFusionEndpoint), JsValue> {
        let allowed = relay.clone();
        let endpoints =
            crate::endpoint_crypto::prefer_chacha20(Endpoint::builder(presets::Minimal))
                .secret_key(key)
                .portmapper_config(PortmapperConfig::Disabled)
                .relay_mode(RelayMode::custom([relay]))
                .relay_resource_policy(RelayResourcePolicy::new(move |url, usage| {
                    matches!(usage, RelayResourceUse::DataRelay) && url == &allowed
                }))
                .restricted_application(peer.clone())
                .bind_with_member_fusion(FUSED_MEMBER_ALPN, peer, Duration::from_secs(60))
                .await
                .map_err(error)?;
        endpoints.0.online().await;
        Ok(endpoints)
    }

    async fn incoming(member: &MemberConnection) -> io::Result<(MemberService, MemberStream)> {
        let stream = member.incoming_bi().await?.accept_unclassified().await?;
        MemberService::classify(stream).await
    }

    #[wasm_bindgen]
    pub struct DesktopStreamPeer {
        _endpoints: [(RestrictedEndpoint, MemberFusionEndpoint); 2],
        _lease: MemberStreamLease,
        handle: Option<BrowserDesktopStream>,
        host: MemberConnection,
        control: DataWriter,
        tracks: Vec<MemberStream>,
        file_tx: MemberStream,
        file_rx: MemberStream,
    }

    #[wasm_bindgen]
    impl DesktopStreamPeer {
        pub async fn open(
            relay: String,
            events: Function,
            controls: Function,
        ) -> Result<DesktopStreamPeer, JsValue> {
            timeout(
                Duration::from_secs(30),
                Self::pair(relay.parse().map_err(error)?, events, controls),
            )
            .await
            .map_err(|_| error("desktop fixture connection timeout"))?
        }

        pub fn viewer(&mut self) -> BrowserDesktopStream {
            self.handle.take().unwrap()
        }

        pub async fn send(&mut self, message: String) -> Result<(), JsValue> {
            let control: HostControl = serde_json::from_str(&message).map_err(error)?;
            self.control.write_control(&control).await.map_err(error)
        }

        pub async fn track(&mut self, audio: bool, data: Vec<u8>) -> Result<usize, JsValue> {
            let kind = if audio {
                MemberService::DesktopStreamAudio
            } else {
                MemberService::DesktopStreamMedia
            };
            let mut stream = kind.open(&self.host).await.map_err(error)?;
            stream.streams().0.write_all(&data).await.map_err(error)?;
            self.tracks.push(stream);
            Ok(self.tracks.len() - 1)
        }

        pub async fn append(&mut self, track: usize, data: Vec<u8>) -> Result<(), JsValue> {
            self.tracks[track]
                .streams()
                .0
                .write_all(&data)
                .await
                .map_err(error)
        }

        pub fn finish(&mut self, track: usize) -> Result<(), JsValue> {
            self.tracks[track].streams().0.finish().map_err(error)
        }

        pub async fn file_chunk(&mut self, data: Vec<u8>) -> Result<Vec<u8>, JsValue> {
            self.file_tx
                .streams()
                .0
                .write_all(&data)
                .await
                .map_err(error)?;
            let mut bytes = vec![0; data.len()];
            exact(self.file_rx.streams().1, &mut bytes).await?;
            Ok(bytes)
        }
    }

    impl DesktopStreamPeer {
        async fn pair(
            relay: RelayUrl,
            events: Function,
            controls: Function,
        ) -> Result<Self, JsValue> {
            let a = SecretKey::generate();
            let b = SecretKey::generate();
            let (client, server) = tokio::try_join!(
                bind(a.clone(), Peer(b.public()), relay.clone()),
                bind(b, Peer(a.public()), relay.clone())
            )?;
            let address = EndpointAddr::new(server.1.id()).with_relay_url(relay);
            let accept = async {
                let offer = server
                    .0
                    .accept()
                    .await
                    .ok_or_else(|| error("fixture stopped"))?;
                offer.accept().map_err(error)?.await.map_err(error)?;
                server
                    .1
                    .accept()
                    .await
                    .ok_or_else(|| error("member stopped"))?
                    .map_err(error)
            };
            let (viewer, host) = tokio::try_join!(
                async { client.1.connect(address).await.map_err(error) },
                accept
            )?;
            let caps = || Capabilities {
                codecs: vec![Codec::Hevc],
                profiles: None,
                inputs: InputCapabilities::WINDOWS,
                input_intent: None,
                typed_media: false,
                opus_48k_stereo: true,
            };
            // Withhold HostReady until we know the first attempt was
            // cancelled. Reopen immediately on this same encrypted member.
            let stop = CancellationToken::new();
            let cancel = stop.clone();
            let stalled = Session::open(
                viewer.clone(),
                Capabilities {
                    input_intent: Some(ViewerInputIntent::ViewOnly),
                    ..caps()
                },
                events.clone(),
                || Ok(()),
                async move {
                    stop.cancelled().await;
                    error("fixture cancelled")
                },
            );
            let withheld = async {
                let (kind, stream) = incoming(&host).await.map_err(error)?;
                assert_eq!(kind, MemberService::DesktopStream);
                let (send, recv, lease) = stream.into_parts();
                let (writer, mut reader) = DataStream::from_parts(send, recv).split();
                let hello: ClientHello = reader
                    .read_control_limited(wire::HELLO_BYTES)
                    .await
                    .map_err(error)?;
                assert_eq!(hello.inputs, InputCapabilities::default());
                cancel.cancel();
                Ok::<_, JsValue>((writer, lease))
            };
            let (result, held) = tokio::join!(stalled, withheld);
            let held = held?;
            assert_eq!(
                result.err().and_then(|e| e.as_string()).as_deref(),
                Some("fixture cancelled")
            );
            drop(held);
            let handshake = async {
                let (kind, stream) = incoming(&host).await.map_err(error)?;
                assert_eq!(kind, MemberService::DesktopStream);
                let (send, recv, lease) = stream.into_parts();
                let (mut writer, mut reader) = DataStream::from_parts(send, recv).split();
                let hello: ClientHello = reader
                    .read_control_limited(wire::HELLO_BYTES)
                    .await
                    .map_err(error)?;
                hello.validate().map_err(error)?;
                let ready = ServerReady {
                    version: wire::PROTOCOL_VERSION,
                    session_id: hello.session_id,
                    media_epoch: 1,
                    geometry_generation: 1,
                    rotation: wire::Rotation::R0,
                    video_capture: wire::VideoCaptureKind::Dxgi,
                    audio_capture: wire::AudioCaptureKind::WindowsLoopback,
                    inputs: hello.inputs,
                    datagrams: hello.datagrams,
                    codec: Codec::Hevc,
                    resolution_cap: hello.settings.resolution_cap,
                    target_fps: hello.settings.target_fps,
                    width: 1280,
                    height: 720,
                    encoder_name: None,
                    displays: vec![],
                    active_display_id: None,
                    mode_notice: None,
                    audio_state: wire::AudioHostState::ProcessLoopback,
                    audio_epoch: 1,
                    host_muted: false,
                };
                writer
                    .write_control(&HostHandshake::Ready(ready))
                    .await
                    .map_err(error)?;
                Ok::<_, JsValue>((writer, reader, lease))
            };
            let (handle, (control, mut reader, lease)) = tokio::try_join!(
                Session::open(
                    viewer.clone(),
                    caps(),
                    events,
                    || Ok(()),
                    std::future::pending()
                ),
                handshake
            )?;
            wasm_bindgen_futures::spawn_local(async move {
                while let Ok(message) = reader.read_control::<ViewerControl>().await {
                    if controls
                        .call1(
                            &JsValue::UNDEFINED,
                            &JsValue::from_str(&json!(message).to_string()),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let file_tx = MemberService::Files.open(&viewer).await.map_err(error)?;
            let (kind, file_rx) = incoming(&host).await.map_err(error)?;
            assert_eq!(kind, MemberService::Files);
            wasm_bindgen_futures::spawn_local(async move {
                while let Ok((kind, stream)) = incoming(&viewer).await {
                    let member = viewer.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        receive(&member, kind, stream).await
                    });
                }
            });
            Ok(Self {
                _endpoints: [client, server],
                _lease: lease,
                handle: Some(handle),
                host,
                control,
                tracks: vec![],
                file_tx,
                file_rx,
            })
        }
    }
}
