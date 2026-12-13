//! Viewer for the fused member transport. Only the member dispatcher accepts
//! streams; never race file/clipboard traffic with a second accept loop.
use super::{BrowserGate, BrowserNetwork, FUSED_MEMBER_ALPN};
use crate::data_stream::{DataReader, DataStream, DataWriter};
use crate::desktop_stream_wire::{
    self as wire, AudioFrame, AudioStreamHeader, ClientHello, Codec, Frame, HostControl,
    HostHandshake, InputCapabilities, InputPacket, InputSequence, InputStamp, KeyframeReason,
    MediaHeader, ServerReady, StreamSettings, ViewerControl, ViewerEvent,
};
use crate::error;
use crate::member_service::MemberService;
use crate::service_policy::{Service, now};
use iroh::endpoint::{MemberConnection, MemberStream, RecvStream};
use js_sys::{Function, Uint8Array};
use n0_future::time::{sleep, timeout};
use p2panda_core::VerifyingKey;
use serde::Deserialize;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use wasm_bindgen::prelude::*;

const OPEN: Duration = Duration::from_secs(8);
const IDLE: Duration = Duration::from_secs(6);

#[derive(Deserialize)]
struct Capabilities {
    codecs: Vec<Codec>,
    opus_48k_stereo: bool,
    inputs: InputCapabilities,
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
    caps: InputCapabilities,
    chain: InputSequence,
    seq: u64,
    barrier: u64,
    pointer: Option<(u16, u16)>,
}

struct Session {
    member: MemberConnection,
    hello: ClientHello,
    callback: Function,
    ready: watch::Sender<Option<ServerReady>>,
    input: RefCell<Input>,
    video: Cell<u64>,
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
impl BrowserNetwork {
    /// Events carry JSON metadata (decimal u64s) and a separate Uint8Array.
    /// The returned owner never holds a borrow of BrowserNetwork.
    pub async fn open_desktop_stream(
        &self,
        target: String,
        capabilities: String,
        callback: Function,
    ) -> Result<BrowserDesktopStream, JsValue> {
        let caps: Capabilities = serde_json::from_str(&capabilities).map_err(error)?;
        let codec = *caps.codecs.first().ok_or_else(|| error("NoCommonVideo"))?;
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
        let hello = ClientHello {
            version: wire::PROTOCOL_VERSION,
            session_id: rand::random::<u64>().max(1),
            codecs: caps.codecs,
            strict_codec: false,
            settings: StreamSettings {
                audio_enabled: caps.opus_48k_stereo,
                ..StreamSettings::with_codec(codec)
            },
            inputs: caps.inputs,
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
            hello,
            callback,
            ready: watch::channel(None).0,
            input: RefCell::default(),
            video: Cell::new(0),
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
        let guard = session.stopped.clone().drop_guard();
        let (reader, writer, lease, ready) = timeout(OPEN, async {
            let stream = MemberService::DesktopStream
                .open(&session.member)
                .await
                .map_err(error)?;
            let (send, recv, lease) = stream.into_parts();
            let (mut writer, mut reader) = DataStream::from_parts(send, recv).split();
            writer
                .write_control_limited(&session.hello, wire::HELLO_BYTES)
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
        })
        .await
        .map_err(|_| error("desktop handshake timed out"))??;
        authorize(&self.gate, peer)?;
        session.emit(json!({"type":"ready", "ready":ready}), &[])?;
        session.ready.send_replace(Some(ready));
        let gate = self.gate.clone();
        let shutdown = self.incoming.cancellation();
        let owner = BrowserDesktopStream {
            session: session.clone(),
        };
        wasm_bindgen_futures::spawn_local(async move {
            let _lease = lease;
            let _guard = guard;
            let revoked = async {
                while changes.changed().await.is_ok() && authorize(&gate, peer).is_ok() {}
            };
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => Err(error("disconnected")),
                _ = revoked => Err(error("desktop access revoked")),
                _ = session.stopped.cancelled() => Err(error("desktop queue overflow")),
                result = session.read(reader) => result,
                result = session.write(writer, queue) => result,
            };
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
        let pulse = sleep(Duration::from_millis(300));
        tokio::pin!(pulse);
        loop {
            let control = tokio::select! {
                biased;
                _ = self.closing.cancelled() => {
                    let _ = timeout(Duration::from_millis(300), async {
                        while let Ok(control) = queue.try_recv() {
                            writer.write_control(&control).await?;
                        }
                        writer.finish()
                    }).await;
                    return Ok(());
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
            let control: HostControl =
                timeout(IDLE, reader.read_control_limited(wire::HOST_CONTROL_BYTES))
                    .await
                    .map_err(|_| error("desktop control timed out"))?
                    .map_err(error)?;
            let mut ready = self.ready.borrow().clone().unwrap();
            match &control {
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
                    self.input.replace(Input::default());
                    self.ready.send_replace(Some(ready));
                }
                HostControl::AudioReset { audio_epoch, .. } => {
                    if !self.hello.opus_48k_stereo || *audio_epoch <= ready.audio_epoch {
                        return Err(error("invalid desktop audio epoch"));
                    }
                    ready.audio_epoch = *audio_epoch;
                    self.ready.send_replace(Some(ready));
                }
                HostControl::InputGranted { stamp, caps } => {
                    if !stamp.valid()
                        || stamp.media_epoch != ready.media_epoch
                        || stamp.session_id != ready.session_id
                        || caps.intersection(ready.inputs) != *caps
                    {
                        return Err(error("invalid desktop input grant"));
                    }
                    self.input.replace(Input {
                        grant: Some(*stamp),
                        caps: *caps,
                        ..Input::default()
                    });
                }
                HostControl::Released { stamp } => {
                    if self.input.borrow().grant == Some(*stamp) {
                        self.input.replace(Input::default());
                    }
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
        let caps = input.caps;
        if !caps.allows(&event) {
            return Ok(());
        }
        if matches!(event, ViewerEvent::Button { .. })
            && let Some((x, y)) = input.pointer.take()
        {
            drop(input);
            self.input(ViewerEvent::Pointer { x, y }, true)?;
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
        let datagram = !reliable
            && self.ready.borrow().as_ref().is_some_and(|r| r.datagrams)
            && matches!(packet.event, ViewerEvent::Pointer { .. });
        input
            .chain
            .accept(stamp, caps, &packet, !datagram)
            .map_err(error)?;
        input.seq = seq;
        if datagram
            && let Some(bytes) = packet.encode_datagram()
            && self.member.connection().send_datagram(bytes.into()).is_ok()
        {
            if let ViewerEvent::Pointer { x, y } = packet.event {
                input.pointer = Some((x, y));
            }
            return Ok(());
        }
        if datagram {
            // Reissue the position on the reliable lane with a fresh sequence.
            drop(input);
            return self.input(packet.event, true);
        }
        self.send(ViewerControl::Input(packet))?;
        input.barrier = seq;
        input.pointer = None;
        if release {
            *input = Input::default();
        }
        Ok(())
    }
}

#[wasm_bindgen]
impl BrowserDesktopStream {
    pub fn send_input(&self, event: &str) -> Result<(), JsValue> {
        if event.len() > wire::HELLO_BYTES {
            return Err(error("oversized desktop input"));
        }
        self.session
            .input(serde_json::from_str(event).map_err(error)?, false)
    }

    pub fn presented(&self, media_epoch: u64, sequence: u64) -> Result<(), JsValue> {
        if self.session.ready.borrow().as_ref().unwrap().media_epoch == media_epoch {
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
            return self.session.send(control);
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
    let mut raw = [0; wire::MEDIA_FRAME_HEADER_BYTES];
    let mut offset = 0;
    if header.media_epoch > 1 {
        exact(reader, &mut raw[..1]).await?;
        // Untagged replacements start with the high byte of a bounded u32 length.
        match u32::from(raw[0]) {
            wire::MEDIA_RESET_BACKLOG | wire::MEDIA_RESET_KEYFRAME | wire::MEDIA_RESET_SETTINGS => {
            }
            0 => offset = 1,
            _ => return Err(error("invalid media reset")),
        }
    }
    let mut next = None;
    loop {
        exact(reader, &mut raw[offset..]).await?;
        offset = 0;
        let (sequence, capture_us, random_access, length) =
            Frame::decode_header(&raw).map_err(error)?;
        if next.is_some_and(|expected| expected != sequence) {
            return Err(error("desktop frame sequence gap"));
        }
        let mut frame = Frame {
            sequence,
            capture_us,
            random_access,
            data: vec![0; length],
        };
        exact(reader, &mut frame.data).await?;
        if next.is_none() {
            wire::validate_first(header.codec, &frame).map_err(error)?;
        }
        next = sequence.checked_add(1);
        session.emit(
            json!({"type":"video", "media_epoch":header.media_epoch.to_string(),
                "sequence":sequence.to_string(), "capture_us":capture_us.to_string(),
                "random_access":random_access}),
            &frame.data,
        )?;
    }
}

async fn audio_frames(
    session: &Session,
    reader: &mut RecvStream,
    epoch: u64,
) -> Result<(), JsValue> {
    let mut raw = [0; wire::AUDIO_FRAME_HEADER_BYTES];
    loop {
        exact(reader, &mut raw).await?;
        let (seq, timestamp_us, flags, length) = AudioFrame::decode_header(&raw).map_err(error)?;
        let mut frame = AudioFrame {
            seq,
            timestamp_us,
            flags,
            payload: vec![0; length],
        };
        exact(reader, &mut frame.payload).await?;
        session.emit(
            json!({"type":"audio", "audio_epoch":epoch.to_string(), "seq":seq,
                "timestamp_us":timestamp_us.to_string(), "silence":frame.is_silence_heartbeat(),
                "discontinuity":frame.is_discontinuity()}),
            &frame.payload,
        )?;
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
            let last = if let Some(header) = video {
                if (header.codec, header.width, header.height)
                    != (ready.codec, ready.width, ready.height)
                {
                    return None;
                }
                &session.video
            } else {
                &session.audio
            };
            if epoch <= last.get() {
                return None;
            }
            last.set(epoch);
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
                && session.ready.borrow().as_ref().unwrap().media_epoch == epoch
            {
                let _ = session.keyframe(KeyframeReason::SequenceGap);
            }
        } else {
            let _ = audio_frames(&session, reader, epoch).await;
        }
    };
    tokio::select! {
        biased;
        _ = session.stopped.cancelled() => {}
        _ = superseded => {}
        _ = frames => {}
    }
}
