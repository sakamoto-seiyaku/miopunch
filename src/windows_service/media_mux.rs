//! Conn #2 media queues and MCIP v1 binary payloads.
//!
//! The Agent wire carries the logical session ID; audio epochs are delimited
//! by ordered reset controls. The dedicated viewer pipe already identifies its
//! session, and MCIP v1 puts the track epoch in the first eight payload bytes.
//! Only this wire adapter interprets that legacy header slot.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use super::ipc::{BinaryChannelKind, BinaryFrame, IpcError, IpcFrame};
use crate::desktop_stream_wire::{
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_SILENCE_HEARTBEAT, AudioFrame, Frame,
    MAX_AUDIO_FRAME_BYTES, MAX_MEDIA_FRAME_BYTES,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionScope {
    pub stream_id: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EpochScope {
    pub media_epoch: u64,
    pub audio_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackKind {
    Video,
    Audio,
}

impl EpochScope {
    fn advance(&mut self, track: TrackKind, epoch: u64) -> bool {
        let current = match track {
            TrackKind::Video => &mut self.media_epoch,
            TrackKind::Audio => &mut self.audio_epoch,
        };
        if epoch <= *current {
            return false;
        }
        *current = epoch;
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MediaWire {
    Agent,
    ViewerProxy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TrackScope {
    pub session: SessionScope,
    pub epoch: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ScopedFrame<T> {
    pub scope: TrackScope,
    pub frame: T,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct VideoPacket {
    pub media: ScopedFrame<Frame>,
    pub reconfigured: bool,
}

impl MediaWire {
    fn leading_id(self, scope: TrackScope) -> u64 {
        match self {
            Self::Agent => scope.session.stream_id,
            Self::ViewerProxy => scope.epoch,
        }
    }

    fn track_scope(self, session: SessionScope, leading_id: u64, agent_epoch: u64) -> TrackScope {
        match self {
            Self::Agent => TrackScope {
                session: SessionScope {
                    stream_id: leading_id,
                },
                epoch: agent_epoch,
            },
            Self::ViewerProxy => TrackScope {
                session,
                epoch: leading_id,
            },
        }
    }
}

/// Maximum video payload bytes per single IPC fragment so the single writer
/// re-evaluates P0/P1 queues between every 64 KiB chunk of a large keyframe.
pub const VIDEO_FRAGMENT_BYTES: usize = 64 * 1024;
/// Maximum reassembled video frame payload matching the wire contract (4 MiB).
pub const MAX_VIDEO_FRAME_BYTES: usize = MAX_MEDIA_FRAME_BYTES;
/// Maximum audio frame payload matching the wire contract (4,096 bytes).
pub const MAX_AGENT_AUDIO_FRAME_BYTES: usize = MAX_AUDIO_FRAME_BYTES;

// leading_id(8) + seq(8) + capture_us(8) + flags(1) + frag_idx(2) + frag_count(2)
// + total_len(4) + reconfig_epoch(8) = 41 bytes.
const VIDEO_HEADER_LEN: usize = 41;
const VIDEO_FLAG_KEYFRAME: u8 = 0x01;
const VIDEO_FLAG_RECONFIGURED: u8 = 0x02;
const VIDEO_FLAGS_VALID_MASK: u8 = VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_RECONFIGURED;

const AUDIO_HEADER_LEN: usize = 21; // leading_id(8) + seq(4) + timestamp_us(8) + flags(1)
const AUDIO_FLAGS_VALID_MASK: u8 = AUDIO_FLAG_SILENCE_HEARTBEAT | AUDIO_FLAG_DISCONTINUITY;

/// Agent video input with the logical stream ID and capture reconfigure epoch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentVideoFrame {
    pub stream_id: u64,
    pub frame: Frame,
    /// Marks the first IDR frame belonging to the immediately preceding
    /// [`super::ipc::ControlMessage::StreamReconfigured`] control message.
    pub reconfigured: bool,
    /// Stream reconfiguration epoch associated with `reconfigured == true`.
    pub reconfig_epoch: u64,
}

/// Decoded single video fragment on the wire before reassembly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct VideoFragment<'a> {
    leading_id: u64,
    pub sequence: u64,
    pub capture_us: u64,
    pub random_access: bool,
    pub reconfigured: bool,
    pub reconfig_epoch: u64,
    pub frag_index: u16,
    pub frag_count: u16,
    pub total_len: usize,
    pub chunk: &'a [u8],
}

/// Agent audio input; its epoch comes from the ordered reset barrier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentAudioFrame {
    pub stream_id: u64,
    pub frame: AudioFrame,
}

fn validate_video_frame(frame: &Frame, reconfigured: bool) -> Result<(), IpcError> {
    if frame.data.is_empty() {
        return Err(IpcError::ProtocolViolation("empty video frame".to_owned()));
    }
    if frame.data.len() > MAX_VIDEO_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: frame.data.len(),
            limit: MAX_VIDEO_FRAME_BYTES,
        });
    }
    if reconfigured && !frame.random_access {
        return Err(IpcError::ProtocolViolation(
            "reconfigured video frame must carry random_access (IDR)".to_owned(),
        ));
    }
    Ok(())
}

impl From<AgentVideoFrame> for VideoPacket {
    fn from(value: AgentVideoFrame) -> Self {
        Self {
            media: ScopedFrame {
                scope: TrackScope {
                    session: SessionScope {
                        stream_id: value.stream_id,
                    },
                    epoch: value.reconfig_epoch,
                },
                frame: value.frame,
            },
            reconfigured: value.reconfigured,
        }
    }
}

/// A writer emits one fragment at a time, checking control/audio priority
/// between chunks without making a second copy of the complete frame.
pub(super) struct VideoFragments {
    wire: MediaWire,
    packet: Arc<VideoPacket>,
    next_index: usize,
}

impl VideoFragments {
    fn take_one(&mut self) -> Option<Self> {
        if self.next_index * VIDEO_FRAGMENT_BYTES >= self.packet.media.frame.data.len() {
            return None;
        }
        let descriptor = Self {
            wire: self.wire,
            packet: self.packet.clone(),
            next_index: self.next_index,
        };
        self.next_index += 1;
        Some(descriptor)
    }

    pub(super) fn parts(&self) -> ([u8; VIDEO_HEADER_LEN], &[u8]) {
        let packet = &self.packet;
        let frame = &packet.media.frame;
        let count = frame.data.len().div_ceil(VIDEO_FRAGMENT_BYTES);
        let start = self.next_index * VIDEO_FRAGMENT_BYTES;
        let end = (start + VIDEO_FRAGMENT_BYTES).min(frame.data.len());
        let chunk = &frame.data[start..end];
        let mut flags = 0;
        if frame.random_access {
            flags |= VIDEO_FLAG_KEYFRAME;
        }
        if packet.reconfigured {
            flags |= VIDEO_FLAG_RECONFIGURED;
        }
        let mut header = [0; VIDEO_HEADER_LEN];
        header[..8].copy_from_slice(&self.wire.leading_id(packet.media.scope).to_le_bytes());
        header[8..16].copy_from_slice(&frame.sequence.to_le_bytes());
        header[16..24].copy_from_slice(&frame.capture_us.to_le_bytes());
        header[24] = flags;
        header[25..27].copy_from_slice(&(self.next_index as u16).to_le_bytes());
        header[27..29].copy_from_slice(&(count as u16).to_le_bytes());
        header[29..33].copy_from_slice(&(frame.data.len() as u32).to_le_bytes());
        if self.wire == MediaWire::Agent {
            header[33..].copy_from_slice(&packet.media.scope.epoch.to_le_bytes());
        }
        (header, chunk)
    }

    pub(super) fn encode(self) -> IpcFrame {
        let (header, chunk) = self.parts();
        let mut payload = Vec::with_capacity(VIDEO_HEADER_LEN + chunk.len());
        payload.extend_from_slice(&header);
        payload.extend_from_slice(chunk);
        IpcFrame::Binary(BinaryFrame {
            channel: BinaryChannelKind::VideoFrame,
            payload,
        })
    }
}

#[cfg(test)]
impl Iterator for VideoFragments {
    type Item = IpcFrame;
    fn next(&mut self) -> Option<Self::Item> {
        self.take_one().map(Self::encode)
    }
}

#[cfg(test)]
pub fn encode_video_frame_fragments(msg: &AgentVideoFrame) -> Result<Vec<IpcFrame>, IpcError> {
    validate_video_frame(&msg.frame, msg.reconfigured)?;
    Ok(VideoFragments {
        wire: MediaWire::Agent,
        packet: Arc::new(msg.clone().into()),
        next_index: 0,
    }
    .collect())
}

#[cfg(test)]
pub fn encode_video_frame(msg: &AgentVideoFrame) -> Result<IpcFrame, IpcError> {
    if msg.frame.data.len() > VIDEO_FRAGMENT_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: msg.frame.data.len(),
            limit: VIDEO_FRAGMENT_BYTES,
        });
    }
    Ok(encode_video_frame_fragments(msg)?.remove(0))
}

/// Validates and decodes one wire video fragment WITHOUT copying the payload.
pub(super) fn decode_video_fragment(payload: &[u8]) -> Result<VideoFragment<'_>, IpcError> {
    if payload.len() < VIDEO_HEADER_LEN {
        return Err(IpcError::ProtocolViolation(format!(
            "truncated video binary frame: {} bytes",
            payload.len()
        )));
    }
    let leading_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let sequence = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let capture_us = u64::from_le_bytes(payload[16..24].try_into().unwrap());
    let flags = payload[24];
    if (flags & !VIDEO_FLAGS_VALID_MASK) != 0 {
        return Err(IpcError::ProtocolViolation(format!(
            "unknown video frame flags: 0x{flags:02x}"
        )));
    }
    let random_access = (flags & VIDEO_FLAG_KEYFRAME) != 0;
    let reconfigured = (flags & VIDEO_FLAG_RECONFIGURED) != 0;
    if reconfigured && !random_access {
        return Err(IpcError::ProtocolViolation(
            "reconfigured video fragment must carry random_access (IDR)".to_owned(),
        ));
    }
    let frag_index = u16::from_le_bytes(payload[25..27].try_into().unwrap());
    let frag_count = u16::from_le_bytes(payload[27..29].try_into().unwrap());
    let total_len = u32::from_le_bytes(payload[29..33].try_into().unwrap()) as usize;
    let reconfig_epoch = u64::from_le_bytes(payload[33..41].try_into().unwrap());
    let chunk = &payload[VIDEO_HEADER_LEN..];

    if total_len == 0 {
        return Err(IpcError::ProtocolViolation(
            "empty video frame total_len=0".to_owned(),
        ));
    }
    if total_len > MAX_VIDEO_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: total_len,
            limit: MAX_VIDEO_FRAME_BYTES,
        });
    }
    if frag_count == 0 || frag_index >= frag_count {
        return Err(IpcError::ProtocolViolation(format!(
            "invalid video fragment index {frag_index}/{frag_count}"
        )));
    }
    let expected_frag_count = total_len.div_ceil(VIDEO_FRAGMENT_BYTES);
    if usize::from(frag_count) != expected_frag_count {
        return Err(IpcError::ProtocolViolation(format!(
            "video fragment count {frag_count} does not match expected {expected_frag_count} for total_len={total_len}"
        )));
    }
    let expected_len =
        (total_len - usize::from(frag_index) * VIDEO_FRAGMENT_BYTES).min(VIDEO_FRAGMENT_BYTES);
    if chunk.len() != expected_len {
        return Err(IpcError::ProtocolViolation(format!(
            "invalid video fragment {frag_index}/{frag_count}: {} bytes, expected {expected_len}",
            chunk.len()
        )));
    }

    Ok(VideoFragment {
        leading_id,
        sequence,
        capture_us,
        random_access,
        reconfigured,
        reconfig_epoch,
        frag_index,
        frag_count,
        total_len,
        chunk,
    })
}

/// Decodes a single-fragment (`frag_count == 1`) video binary payload.
#[cfg(test)]
pub fn decode_video_frame(payload: &[u8]) -> Result<AgentVideoFrame, IpcError> {
    let frag = decode_video_fragment(payload)?;
    if frag.frag_count != 1 || frag.frag_index != 0 || frag.chunk.len() != frag.total_len {
        return Err(IpcError::ProtocolViolation(format!(
            "expected complete single-fragment video frame, got frag {}/{} ({}/{})",
            frag.frag_index,
            frag.frag_count,
            frag.chunk.len(),
            frag.total_len
        )));
    }
    Ok(AgentVideoFrame {
        stream_id: frag.leading_id,
        frame: Frame {
            sequence: frag.sequence,
            capture_us: frag.capture_us,
            random_access: frag.random_access,
            data: frag.chunk.to_vec(),
        },
        reconfigured: frag.reconfigured,
        reconfig_epoch: frag.reconfig_epoch,
    })
}

fn validate_audio_fields(flags: u8, payload_len: usize) -> Result<(), IpcError> {
    if (flags & !AUDIO_FLAGS_VALID_MASK) != 0 {
        return Err(IpcError::ProtocolViolation(format!(
            "unknown audio frame flags: 0x{flags:02x}"
        )));
    }
    if payload_len > MAX_AGENT_AUDIO_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: payload_len,
            limit: MAX_AGENT_AUDIO_FRAME_BYTES,
        });
    }
    let is_silence = (flags & AUDIO_FLAG_SILENCE_HEARTBEAT) != 0;
    if is_silence && payload_len != 0 {
        return Err(IpcError::ProtocolViolation(format!(
            "audio silence heartbeat must carry empty payload, got {payload_len} bytes"
        )));
    }
    if !is_silence && payload_len == 0 {
        return Err(IpcError::ProtocolViolation(
            "non-silence audio frame must carry non-empty Opus payload".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub fn encode_audio_frame(msg: &AgentAudioFrame) -> Result<IpcFrame, IpcError> {
    validate_audio_fields(msg.frame.flags, msg.frame.payload.len())?;
    Ok(encode_audio_wire(msg.stream_id, &msg.frame))
}

fn encode_audio_wire(leading_id: u64, frame: &AudioFrame) -> IpcFrame {
    let total = AUDIO_HEADER_LEN.saturating_add(frame.payload.len());
    let mut payload = Vec::with_capacity(total);
    payload.extend_from_slice(&leading_id.to_le_bytes());
    payload.extend_from_slice(&frame.seq.to_le_bytes());
    payload.extend_from_slice(&frame.timestamp_us.to_le_bytes());
    payload.push(frame.flags);
    payload.extend_from_slice(&frame.payload);
    IpcFrame::Binary(BinaryFrame {
        channel: BinaryChannelKind::AudioFrame,
        payload,
    })
}

#[cfg(test)]
pub fn decode_audio_frame(payload: &[u8]) -> Result<AgentAudioFrame, IpcError> {
    let (stream_id, frame) = decode_audio_wire(payload)?;
    Ok(AgentAudioFrame { stream_id, frame })
}

fn decode_audio_wire(payload: &[u8]) -> Result<(u64, AudioFrame), IpcError> {
    if payload.len() < AUDIO_HEADER_LEN {
        return Err(IpcError::ProtocolViolation(format!(
            "truncated audio binary frame: {} bytes",
            payload.len()
        )));
    }
    let leading_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let seq = u32::from_le_bytes(payload[8..12].try_into().unwrap());
    let timestamp_us = u64::from_le_bytes(payload[12..20].try_into().unwrap());
    let flags = payload[20];
    let body = &payload[AUDIO_HEADER_LEN..];
    // Validate BEFORE copying payload into a new Vec.
    validate_audio_fields(flags, body.len())?;
    Ok((
        leading_id,
        AudioFrame {
            seq,
            timestamp_us,
            flags,
            payload: body.to_vec(),
        },
    ))
}

const MAX_IN_FLIGHT_VIDEO: usize = 4;
const PARTIAL_FRAME_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Eq, PartialEq)]
struct VideoMetadata {
    capture_us: u64,
    random_access: bool,
    reconfigured: bool,
    total_len: usize,
}

struct PartialVideo {
    scope: TrackScope,
    sequence: u64,
    meta: VideoMetadata,
    first_arrival: Instant,
    // Append the in-order prefix directly. Only holes need sparse storage.
    data: Vec<u8>,
    chunks: Vec<Option<Vec<u8>>>,
    missing: usize,
}

#[derive(Default)]
struct VideoAssemblies {
    partial: VecDeque<PartialVideo>,
    sweep_running: bool,
}

impl VideoAssemblies {
    fn expire(&mut self, now: Instant) {
        while self
            .partial
            .front()
            .is_some_and(|part| now.duration_since(part.first_arrival) >= PARTIAL_FRAME_TTL)
        {
            self.partial.pop_front();
        }
    }

    fn push(
        &mut self,
        scope: TrackScope,
        frag: VideoFragment<'_>,
        now: Instant,
    ) -> Result<Option<VideoPacket>, IpcError> {
        self.expire(now);
        let meta = VideoMetadata {
            capture_us: frag.capture_us,
            random_access: frag.random_access,
            reconfigured: frag.reconfigured,
            total_len: frag.total_len,
        };
        let existing = self
            .partial
            .iter()
            .position(|part| part.scope == scope && part.sequence == frag.sequence);
        if let Some(i) = existing
            && self.partial[i].meta != meta
        {
            self.partial.remove(i);
            return Err(IpcError::ProtocolViolation(
                "inconsistent metadata across video fragments".to_owned(),
            ));
        }
        let data = if frag.frag_count == 1 {
            frag.chunk.to_vec()
        } else {
            let i = match existing {
                Some(i) => i,
                None => {
                    if self.partial.len() == MAX_IN_FLIGHT_VIDEO {
                        self.partial.pop_front();
                    }
                    // Store only received bytes. The validated frame length caps
                    // each entry at 4 MiB and the fragment table at 64 slots.
                    let count = usize::from(frag.frag_count);
                    self.partial.push_back(PartialVideo {
                        scope,
                        sequence: frag.sequence,
                        meta,
                        first_arrival: now,
                        data: Vec::new(),
                        chunks: vec![None; count],
                        missing: count,
                    });
                    self.partial.len() - 1
                }
            };
            let part = &mut self.partial[i];
            let index = usize::from(frag.frag_index);
            let start = index * VIDEO_FRAGMENT_BYTES;
            let previous = if start < part.data.len() {
                Some(&part.data[start..start + frag.chunk.len()])
            } else {
                part.chunks[index].as_deref()
            };
            if let Some(previous) = previous {
                if previous != frag.chunk {
                    self.partial.remove(i);
                    return Err(IpcError::ProtocolViolation(
                        "conflicting duplicate video fragment".to_owned(),
                    ));
                }
                return Ok(None);
            }
            if start == part.data.len() {
                part.data.extend_from_slice(frag.chunk);
                for slot in &mut part.chunks[index + 1..] {
                    let Some(chunk) = slot.take() else { break };
                    part.data.extend_from_slice(&chunk);
                }
            } else {
                part.chunks[index] = Some(frag.chunk.to_vec());
            }
            part.missing -= 1;
            if part.missing != 0 {
                return Ok(None);
            }
            self.partial
                .remove(i)
                .expect("completed video assembly")
                .data
        };
        Ok(Some(VideoPacket {
            media: ScopedFrame {
                scope,
                frame: Frame {
                    sequence: frag.sequence,
                    capture_us: meta.capture_us,
                    random_access: meta.random_access,
                    data,
                },
            },
            reconfigured: meta.reconfigured,
        }))
    }
}

// One timer per receiver with incomplete frames. The timer never owns the
// buffer across a wait, so dropping the receiver releases all payloads.
async fn sweep_partial_video(video: Weak<Mutex<VideoAssemblies>>, mut deadline: Instant) {
    loop {
        tokio::time::sleep_until(deadline.into()).await;
        let Some(video) = video.upgrade() else { return };
        let mut video = video.lock().unwrap();
        video.expire(Instant::now());
        match video.partial.front() {
            Some(part) => deadline = part.first_arrival + PARTIAL_FRAME_TTL,
            None => {
                video.sweep_running = false;
                return;
            }
        }
    }
}

/// A reader belongs to exactly one live session. Only an ordered control
/// barrier can change the epoch of either track.
#[derive(Clone)]
pub(super) struct MediaReceiver {
    wire: MediaWire,
    session: SessionScope,
    epochs: EpochScope,
    video: Arc<Mutex<VideoAssemblies>>,
}

impl MediaReceiver {
    pub fn new(wire: MediaWire, session: SessionScope, epochs: EpochScope) -> Self {
        Self {
            wire,
            session,
            epochs,
            video: Arc::default(),
        }
    }

    pub fn reset_video(&mut self, epoch: u64) -> bool {
        if epoch < self.epochs.media_epoch {
            return false;
        }
        self.epochs.advance(TrackKind::Video, epoch);
        self.video.lock().unwrap().partial.clear();
        true
    }

    pub fn reset_audio(&mut self, epoch: u64) -> bool {
        self.epochs.advance(TrackKind::Audio, epoch)
    }

    pub fn next_audio_epoch(&self) -> u64 {
        self.epochs.audio_epoch.saturating_add(1)
    }

    pub(super) fn same_video(&self, other: &Self) -> bool {
        self.epochs.media_epoch == other.epochs.media_epoch
            && Arc::ptr_eq(&self.video, &other.video)
    }

    pub(super) fn video_owned(
        &mut self,
        mut body: Vec<u8>,
    ) -> Result<Option<VideoPacket>, IpcError> {
        let frag = decode_video_fragment(&body)?;
        let scope = self
            .wire
            .track_scope(self.session, frag.leading_id, frag.reconfig_epoch);
        if scope.session != self.session || scope.epoch != self.epochs.media_epoch {
            return Ok(None);
        }
        if frag.frag_count != 1 {
            return self.assemble(scope, frag);
        }
        let mut video = self.video.lock().unwrap();
        video.expire(Instant::now());
        if let Some(i) = video
            .partial
            .iter()
            .position(|part| part.scope == scope && part.sequence == frag.sequence)
        {
            video.partial.remove(i);
            return Err(IpcError::ProtocolViolation(
                "inconsistent metadata across video fragments".to_owned(),
            ));
        }
        drop(video);
        let mut frame = Frame {
            sequence: frag.sequence,
            capture_us: frag.capture_us,
            random_access: frag.random_access,
            data: Vec::new(),
        };
        let reconfigured = frag.reconfigured;
        body.drain(..VIDEO_HEADER_LEN);
        frame.data = body;
        Ok(Some(VideoPacket {
            media: ScopedFrame { scope, frame },
            reconfigured,
        }))
    }

    pub fn video(&mut self, body: &[u8]) -> Result<Option<VideoPacket>, IpcError> {
        let frag = decode_video_fragment(body)?;
        let scope = self
            .wire
            .track_scope(self.session, frag.leading_id, frag.reconfig_epoch);
        if scope.session != self.session || scope.epoch != self.epochs.media_epoch {
            return Ok(None);
        }
        self.assemble(scope, frag)
    }

    fn assemble(
        &self,
        scope: TrackScope,
        frag: VideoFragment<'_>,
    ) -> Result<Option<VideoPacket>, IpcError> {
        let mut video = self.video.lock().unwrap();
        let packet = video.push(scope, frag, Instant::now());
        if !video.sweep_running
            && let Some(part) = video.partial.front()
            // Both pipe readers have a runtime; synchronous codec tests can
            // also use the ingress sweep in VideoAssemblies::push.
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let deadline = part.first_arrival + PARTIAL_FRAME_TTL;
            video.sweep_running = true;
            runtime.spawn(sweep_partial_video(Arc::downgrade(&self.video), deadline));
        }
        packet
    }

    pub fn audio(&mut self, body: &[u8]) -> Result<Option<ScopedFrame<AudioFrame>>, IpcError> {
        let (leading_id, frame) = decode_audio_wire(body)?;
        let scope = self
            .wire
            .track_scope(self.session, leading_id, self.epochs.audio_epoch);
        if scope.session != self.session || scope.epoch != self.epochs.audio_epoch {
            return Ok(None);
        }
        Ok(Some(ScopedFrame { scope, frame }))
    }
}

/// Reliable FIFO with an optional independent reserve for release/lifecycle.
/// Overflow is explicit: the adapter must fail the connection or generation.
pub(super) struct ControlQueue<T> {
    entries: VecDeque<(T, bool)>,
    ordinary_capacity: usize,
    reserved_capacity: usize,
}

impl<T> ControlQueue<T> {
    pub fn new(ordinary_capacity: usize, reserved_capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            ordinary_capacity,
            reserved_capacity,
        }
    }

    pub fn push(&mut self, value: T, reserved: bool) -> bool {
        let capacity = if reserved {
            self.reserved_capacity
        } else {
            self.ordinary_capacity
        };
        if self
            .entries
            .iter()
            .filter(|(_, reserve)| *reserve == reserved)
            .count()
            >= capacity
        {
            return false;
        }
        self.entries.push_back((value, reserved));
        true
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.entries.retain(|(value, _)| keep(value));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn pop(&mut self) -> Option<T> {
        self.entries.pop_front().map(|(value, _)| value)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

struct AudioQueue {
    session: SessionScope,
    epoch: u64,
    capacity: usize,
    frames: VecDeque<(Instant, ScopedFrame<AudioFrame>)>,
    discontinuity: bool,
}

impl AudioQueue {
    fn new(session: SessionScope, epoch: u64, capacity: usize) -> Self {
        Self {
            session,
            epoch,
            capacity: capacity.max(1),
            discontinuity: false,
            frames: VecDeque::new(),
        }
    }

    fn reset(&mut self, epoch: u64) -> bool {
        if epoch <= self.epoch {
            return false;
        }
        self.epoch = epoch;
        self.discontinuity = false;
        self.frames.clear();
        true
    }

    /// Returns whether an old queued frame was evicted by capacity pressure.
    fn push(&mut self, packet: ScopedFrame<AudioFrame>) -> bool {
        if packet.scope.session != self.session || packet.scope.epoch != self.epoch {
            return false;
        }
        let full = self.frames.len() == self.capacity;
        if full {
            self.frames.pop_front();
        }
        self.discontinuity |= full;
        self.frames.push_back((Instant::now(), packet));
        full
    }

    fn pop_fresh(&mut self) -> Option<(Instant, ScopedFrame<AudioFrame>)> {
        while let Some((at, mut packet)) = self.frames.pop_front() {
            if at.elapsed() >= crate::desktop_stream::DEFAULT_AUDIO_BACKLOG_BUDGET {
                self.discontinuity = true;
                continue;
            }
            if std::mem::take(&mut self.discontinuity) {
                packet.frame.flags |= AUDIO_FLAG_DISCONTINUITY;
            }
            return Some((at, packet));
        }
        None
    }
}

#[derive(Default)]
pub(super) struct VideoPush {
    pub dropped: usize,
    pub request_keyframe: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum VideoChain {
    Ready,
    AwaitingIdr,
    RecoveryRequested,
}

pub(super) struct VideoQueue {
    session: SessionScope,
    epoch: u64,
    capacity: usize,
    chain: VideoChain,
    frames: VecDeque<VideoPacket>,
}

impl VideoQueue {
    pub fn new(session: SessionScope, epoch: u64, capacity: usize) -> Self {
        Self {
            session,
            epoch,
            capacity: capacity.max(1),
            chain: VideoChain::Ready,
            frames: VecDeque::new(),
        }
    }

    pub fn reset(&mut self, epoch: u64) -> bool {
        if epoch < self.epoch {
            return false;
        }
        self.epoch = epoch;
        self.chain = VideoChain::AwaitingIdr;
        self.frames.clear();
        true
    }

    pub fn push(&mut self, mut packet: VideoPacket) -> VideoPush {
        if packet.media.scope.session != self.session || packet.media.scope.epoch != self.epoch {
            return VideoPush::default();
        }
        if packet.media.frame.random_access {
            // A fresh IDR supersedes the older GOP, including any queued delta
            // that would otherwise be transmitted after its decoder state.
            packet.reconfigured |= self.frames.iter().any(|frame| frame.reconfigured);
            self.frames.clear();
            self.chain = VideoChain::Ready;
        } else if self.chain != VideoChain::Ready || self.frames.len() == self.capacity {
            // Drop-tail preserves the valid queued prefix (especially the IDR).
            // No later delta can be decoded until we receive another keyframe.
            let request_keyframe = self.chain != VideoChain::RecoveryRequested;
            self.chain = VideoChain::RecoveryRequested;
            return VideoPush {
                dropped: 1,
                request_keyframe,
            };
        }
        self.frames.push_back(packet);
        VideoPush::default()
    }

    pub fn pop(&mut self) -> Option<VideoPacket> {
        self.frames.pop_front()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

pub(super) enum PendingMedia {
    Video(VideoFragments),
    Audio(IpcFrame),
}

impl PendingMedia {
    pub(super) fn encode(self) -> MediaOut {
        match self {
            Self::Video(fragment) => MediaOut::Video(fragment.encode()),
            Self::Audio(frame) => MediaOut::Audio(frame),
        }
    }
}

pub(super) enum MediaOut {
    Audio(IpcFrame),
    Video(IpcFrame),
}

/// A single-session egress. The adapters send their reliable control and
/// coalesced state before asking for the next audio packet/video fragment.
pub(super) struct MediaEgress {
    wire: MediaWire,
    audio: AudioQueue,
    video: VideoQueue,
    fragments: Option<VideoFragments>,
}

impl MediaEgress {
    pub fn new(
        wire: MediaWire,
        session: SessionScope,
        epochs: EpochScope,
        audio_cap: usize,
        video_cap: usize,
    ) -> Self {
        Self {
            wire,
            audio: AudioQueue::new(session, epochs.audio_epoch, audio_cap),
            video: VideoQueue::new(session, epochs.media_epoch, video_cap),
            fragments: None,
        }
    }

    pub fn session(&self) -> SessionScope {
        self.video.session
    }

    pub fn media_epoch(&self) -> u64 {
        self.video.epoch
    }

    pub fn audio_epoch(&self) -> u64 {
        self.audio.epoch
    }

    pub fn reset_video(&mut self, epoch: u64) -> bool {
        if !self.video.reset(epoch) {
            return false;
        }
        self.fragments = None;
        true
    }

    pub fn reset_audio(&mut self, epoch: u64) -> bool {
        self.audio.reset(epoch)
    }

    pub fn push_audio(&mut self, packet: ScopedFrame<AudioFrame>) -> Result<bool, IpcError> {
        validate_audio_fields(packet.frame.flags, packet.frame.payload.len())?;
        Ok(self.audio.push(packet))
    }

    pub fn push_video(&mut self, packet: VideoPacket) -> Result<VideoPush, IpcError> {
        validate_video_frame(&packet.media.frame, packet.reconfigured)?;
        let scope = packet.media.scope;
        if scope.session != self.session() || scope.epoch != self.media_epoch() {
            return Ok(VideoPush::default());
        }
        if packet.media.frame.random_access
            && self
                .fragments
                .as_ref()
                .is_some_and(|frags| !frags.packet.media.frame.random_access)
        {
            self.fragments = None;
        }
        Ok(self.video.push(packet))
    }

    pub fn discard_pending(&mut self) {
        self.audio.frames.clear();
        self.video.clear();
        self.fragments = None;
    }

    pub fn pop(&mut self) -> Option<MediaOut> {
        self.take_next().map(PendingMedia::encode)
    }

    pub(super) fn take_next(&mut self) -> Option<PendingMedia> {
        if let Some((_, packet)) = self.audio.pop_fresh() {
            return Some(PendingMedia::Audio(encode_audio_wire(
                self.wire.leading_id(packet.scope),
                &packet.frame,
            )));
        }
        if let Some(frag) = self.fragments.as_mut().and_then(VideoFragments::take_one) {
            return Some(PendingMedia::Video(frag));
        }
        self.fragments = self.video.pop().map(|packet| VideoFragments {
            wire: self.wire,
            packet: Arc::new(packet),
            next_index: 0,
        });
        self.fragments.as_mut()?.take_one().map(PendingMedia::Video)
    }
}

pub(super) enum AudioIn<C> {
    Control(C),
    Frame(ScopedFrame<AudioFrame>),
}

struct AudioInboxState<C> {
    control: ControlQueue<C>,
    audio: AudioQueue,
    closed: bool,
}

/// Audio event handoff from a pipe reader. Reset barriers have their own
/// capacity in the same FIFO and replace the old audio backlog only once queued.
pub(super) struct AudioInbox<C> {
    state: std::sync::Mutex<AudioInboxState<C>>,
    ready: tokio::sync::Notify,
}

impl<C> AudioInbox<C> {
    pub fn new(session: SessionScope, epoch: u64, audio_cap: usize, control_cap: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(AudioInboxState {
                control: ControlQueue::new(control_cap, control_cap),
                audio: AudioQueue::new(session, epoch, audio_cap),
                closed: false,
            }),
            ready: tokio::sync::Notify::new(),
        }
    }

    pub fn push_control(&self, control: C, reset: Option<u64>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return false;
        }
        if let Some(epoch) = reset
            && epoch <= state.audio.epoch
        {
            return true;
        }
        if !state.control.push(control, reset.is_some()) {
            return false;
        }
        if let Some(epoch) = reset {
            state.audio.reset(epoch);
        }
        drop(state);
        self.ready.notify_one();
        true
    }

    pub fn push(&self, packet: ScopedFrame<AudioFrame>) {
        let mut state = self.state.lock().unwrap();
        if !state.closed {
            state.audio.push(packet);
            drop(state);
            self.ready.notify_one();
        }
    }

    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_one();
    }

    pub async fn next(&self) -> Option<AudioIn<C>> {
        self.next_timed().await.map(|(_, item)| item)
    }

    pub(super) async fn next_timed(&self) -> Option<(Instant, AudioIn<C>)> {
        loop {
            let notified = self.ready.notified();
            {
                let mut state = self.state.lock().unwrap();
                if let Some(control) = state.control.pop() {
                    return Some((Instant::now(), AudioIn::Control(control)));
                }
                if let Some((at, frame)) = state.audio.pop_fresh() {
                    return Some((at, AudioIn::Frame(frame)));
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_stream_wire::AudioResetReason;
    use crate::windows_service::ipc::ControlMessage;

    const SESSION: SessionScope = SessionScope { stream_id: 47 };

    fn video(epoch: u64, seq: u64, keyframe: bool, len: usize) -> VideoPacket {
        VideoPacket {
            media: ScopedFrame {
                scope: TrackScope {
                    session: SESSION,
                    epoch,
                },
                frame: Frame {
                    sequence: seq,
                    capture_us: 123,
                    random_access: keyframe,
                    data: vec![0xA5; len],
                },
            },
            reconfigured: false,
        }
    }

    fn audio(epoch: u64, seq: u32) -> ScopedFrame<AudioFrame> {
        ScopedFrame {
            scope: TrackScope {
                session: SESSION,
                epoch,
            },
            frame: AudioFrame::opus(seq, 456, vec![0xf8, 0xff, 0xfe]),
        }
    }

    fn fragments(wire: MediaWire, packet: VideoPacket) -> Vec<Vec<u8>> {
        VideoFragments {
            wire,
            packet: Arc::new(packet),
            next_index: 0,
        }
        .map(|wire| match wire {
            IpcFrame::Binary(frame) => frame.payload,
            _ => panic!("expected binary video fragment"),
        })
        .collect()
    }

    fn binary(frame: IpcFrame) -> BinaryFrame {
        let IpcFrame::Binary(frame) = frame else {
            panic!("expected binary media frame");
        };
        frame
    }

    #[test]
    fn track_resets_leave_the_other_track_and_session_intact() {
        let epochs = EpochScope {
            media_epoch: 4,
            audio_epoch: 9,
        };
        let mut out = MediaEgress::new(MediaWire::ViewerProxy, SESSION, epochs, 2, 2);
        let mut input = MediaReceiver::new(MediaWire::ViewerProxy, SESSION, epochs);
        out.push_video(video(4, 1, true, VIDEO_FRAGMENT_BYTES + 1))
            .unwrap();
        let Some(MediaOut::Video(first)) = out.pop() else {
            panic!("expected first fragment")
        };
        assert!(input.video(&binary(first).payload).unwrap().is_none());
        let stale_video = fragments(
            MediaWire::ViewerProxy,
            video(4, 1, true, VIDEO_FRAGMENT_BYTES + 1),
        );
        out.push_audio(audio(9, 1)).unwrap();

        // Video reset aborts old queued/sending fragments, without touching audio.
        assert!(out.reset_video(5));
        assert!(input.reset_video(5));
        assert!(input.video(&stale_video[1]).unwrap().is_none());
        assert!(input.video.lock().unwrap().partial.is_empty());
        out.push_video(video(4, 2, true, 1)).unwrap();
        let Some(MediaOut::Audio(frame)) = out.pop() else {
            panic!("video reset dropped audio")
        };
        assert_eq!(
            input.audio(&binary(frame).payload).unwrap(),
            Some(audio(9, 1))
        );
        assert!(out.pop().is_none());

        out.push_video(video(5, 3, true, VIDEO_FRAGMENT_BYTES + 1))
            .unwrap();
        let Some(MediaOut::Video(first)) = out.pop() else {
            panic!("expected new video")
        };
        assert!(input.video(&binary(first).payload).unwrap().is_none());
        out.push_audio(audio(9, 2)).unwrap();

        // Audio reset preserves even partially transmitted/reassembled video.
        assert!(out.reset_audio(10));
        assert!(input.reset_audio(10));
        assert!(!out.reset_audio(9));
        assert!(!input.reset_audio(9));
        assert!(!out.reset_video(4));
        assert!(!input.reset_video(4));
        out.push_audio(audio(9, 99)).unwrap();
        let stale_audio = encode_audio_wire(9, &audio(9, 99).frame);
        assert!(input.audio(&binary(stale_audio).payload).unwrap().is_none());
        let Some(MediaOut::Video(last)) = out.pop() else {
            panic!("audio reset dropped video")
        };
        assert_eq!(
            input.video(&binary(last).payload).unwrap(),
            Some(video(5, 3, true, VIDEO_FRAGMENT_BYTES + 1)),
        );
        assert!(out.pop().is_none());
        out.push_audio(audio(10, 3)).unwrap();
        let Some(MediaOut::Audio(fresh)) = out.pop() else {
            panic!("expected new audio")
        };
        assert_eq!(
            input.audio(&binary(fresh).payload).unwrap(),
            Some(audio(10, 3))
        );
        assert_eq!(input.session, SESSION);
        assert_eq!(out.session(), SESSION);
        assert_eq!(
            input.epochs,
            EpochScope {
                media_epoch: 5,
                audio_epoch: 10
            }
        );
    }

    #[test]
    fn agent_wire_rejects_another_session_without_advancing_or_allocating() {
        let mut input = MediaReceiver::new(MediaWire::Agent, SESSION, EpochScope::default());
        let mut foreign = video(900, 1, true, VIDEO_FRAGMENT_BYTES + 1);
        foreign.media.scope.session.stream_id += 1;
        let foreign_wire = fragments(MediaWire::Agent, foreign);
        assert!(input.video(&foreign_wire[0]).unwrap().is_none());
        assert!(input.video.lock().unwrap().partial.is_empty());
        assert_eq!(input.epochs, EpochScope::default());

        let foreign_audio = encode_audio_wire(SESSION.stream_id + 1, &audio(0, 1).frame);
        assert!(
            input
                .audio(&binary(foreign_audio).payload)
                .unwrap()
                .is_none()
        );

        let same_session = fragments(MediaWire::Agent, video(1, 1, true, 1));
        assert!(input.video(&same_session[0]).unwrap().is_none());
        assert!(input.reset_video(1));
        assert_eq!(
            input.video(&same_session[0]).unwrap(),
            Some(video(1, 1, true, 1))
        );
    }

    #[test]
    fn fragments_reassemble_out_of_order_with_interleaved_frames_and_duplicates() {
        let mut input = MediaReceiver::new(MediaWire::Agent, SESSION, EpochScope::default());
        assert!(input.reset_video(4));
        let size = VIDEO_FRAGMENT_BYTES * 2 + 19;
        let a = fragments(MediaWire::Agent, video(4, 10, true, size));
        let b = fragments(MediaWire::Agent, video(4, 11, false, size));
        for part in [&a[2], &b[1], &a[2], &b[2], &a[0]] {
            assert!(input.video(part).unwrap().is_none());
        }
        assert_eq!(input.video(&a[1]).unwrap(), Some(video(4, 10, true, size)));
        assert_eq!(input.video(&b[0]).unwrap(), Some(video(4, 11, false, size)));
        assert!(input.video.lock().unwrap().partial.is_empty());
    }

    #[test]
    fn partial_frames_respect_wire_limits_capacity_and_expiry() {
        let mut max = fragments(MediaWire::Agent, video(1, 1, true, MAX_VIDEO_FRAME_BYTES));
        assert_eq!(
            max.len(),
            MAX_VIDEO_FRAME_BYTES.div_ceil(VIDEO_FRAGMENT_BYTES)
        );
        max[0][27..29].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_video_fragment(&max[0]).is_err());
        let mut bad_last = max.pop().unwrap();
        bad_last.pop();
        assert!(decode_video_fragment(&bad_last).is_err());

        let now = Instant::now();
        let scope = TrackScope {
            session: SESSION,
            epoch: 1,
        };
        let mut inbox = VideoAssemblies::default();
        for seq in 0..=MAX_IN_FLIGHT_VIDEO as u64 {
            let parts = fragments(
                MediaWire::Agent,
                video(1, seq, false, VIDEO_FRAGMENT_BYTES + 1),
            );
            // Each entry initially retains one payload byte, regardless of advertised length.
            let fragment = decode_video_fragment(&parts[1]).unwrap();
            assert!(inbox.push(scope, fragment, now).unwrap().is_none());
        }
        assert_eq!(inbox.partial.len(), MAX_IN_FLIGHT_VIDEO);
        assert_eq!(inbox.partial[0].sequence, 1);
        assert!(
            inbox.partial.iter().all(|partial| {
                partial.chunks.iter().flatten().map(Vec::len).sum::<usize>() == 1
            })
        );

        let fresh = fragments(
            MediaWire::Agent,
            video(1, 1, false, VIDEO_FRAGMENT_BYTES + 1),
        );
        assert!(
            inbox
                .push(
                    scope,
                    decode_video_fragment(&fresh[0]).unwrap(),
                    now + PARTIAL_FRAME_TTL
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(inbox.partial.len(), 1);
        assert_eq!(
            inbox
                .push(
                    scope,
                    decode_video_fragment(&fresh[1]).unwrap(),
                    now + PARTIAL_FRAME_TTL
                )
                .unwrap(),
            Some(video(1, 1, false, VIDEO_FRAGMENT_BYTES + 1)),
        );
    }

    #[test]
    fn inconsistent_fragment_metadata_releases_the_partial_frame() {
        let size = VIDEO_FRAGMENT_BYTES + 128;
        let mut parts = fragments(MediaWire::Agent, video(1, 1, true, size));
        parts[1][16..24].copy_from_slice(&2_000u64.to_le_bytes());
        let mut input = MediaReceiver::new(MediaWire::Agent, SESSION, EpochScope::default());
        assert!(input.reset_video(1));
        assert!(input.video(&parts[0]).unwrap().is_none());
        assert!(matches!(
            input.video(&parts[1]),
            Err(IpcError::ProtocolViolation(_))
        ));
        assert!(input.video.lock().unwrap().partial.is_empty());
    }

    #[tokio::test]
    async fn incomplete_frame_expires_while_pipe_is_idle() {
        let mut input = MediaReceiver::new(MediaWire::Agent, SESSION, EpochScope::default());
        let parts = fragments(
            MediaWire::Agent,
            video(0, 1, true, VIDEO_FRAGMENT_BYTES + 1),
        );
        assert!(input.video(&parts[0]).unwrap().is_none());
        assert_eq!(input.video.lock().unwrap().partial.len(), 1);

        tokio::time::timeout(PARTIAL_FRAME_TTL + Duration::from_secs(1), async {
            loop {
                if input.video.lock().unwrap().partial.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("idle fragment sweep");
        assert!(input.video(&parts[1]).unwrap().is_none());
    }

    #[test]
    fn out_of_epoch_media_cannot_advance_tracks_or_evict_current_video() {
        for wire in [MediaWire::Agent, MediaWire::ViewerProxy] {
            let epochs = EpochScope {
                media_epoch: 2,
                audio_epoch: 2,
            };
            let mut input = MediaReceiver::new(wire, SESSION, epochs);
            let mut egress = MediaEgress::new(wire, SESSION, epochs, 2, 2);
            let size = VIDEO_FRAGMENT_BYTES + 1;
            let current = fragments(wire, video(2, 1, true, size));
            assert!(input.video(&current[0]).unwrap().is_none());
            for epoch in [1, 3] {
                let stray = fragments(wire, video(epoch, 2, true, 1));
                assert!(input.video(&stray[0]).unwrap().is_none());
                egress.push_video(video(epoch, 2, true, 1)).unwrap();
                assert!(!egress.push_audio(audio(epoch, 2)).unwrap());
            }
            assert_eq!(
                input.video(&current[1]).unwrap(),
                Some(video(2, 1, true, size))
            );
            assert_eq!(input.epochs, epochs);
            assert_eq!(egress.media_epoch(), 2);
            assert_eq!(egress.audio_epoch(), 2);
            assert!(egress.pop().is_none());
        }

        let mut input = MediaReceiver::new(MediaWire::ViewerProxy, SESSION, EpochScope::default());
        let current = binary(encode_audio_wire(0, &audio(0, 1).frame));
        let future = binary(encode_audio_wire(1, &audio(1, 2).frame));
        assert!(input.audio(&future.payload).unwrap().is_none());
        assert_eq!(input.audio(&current.payload).unwrap(), Some(audio(0, 1)));
        assert!(input.reset_audio(1));
        assert!(input.audio(&current.payload).unwrap().is_none());
        assert_eq!(input.audio(&future.payload).unwrap(), Some(audio(1, 2)));
    }

    #[test]
    fn controls_audio_and_idr_preempt_video_deltas_with_bounded_backlog() {
        let mut controls = ControlQueue::new(1, 1);
        assert!(controls.push("ready", false));
        assert!(!controls.push("overflow", false));
        assert!(controls.push("close", true));

        let mut out = MediaEgress::new(MediaWire::Agent, SESSION, EpochScope::default(), 2, 2);
        out.push_video(video(0, 3, false, VIDEO_FRAGMENT_BYTES * 2))
            .unwrap();
        let Some(MediaOut::Video(delta)) = out.pop() else {
            panic!("expected delta fragment")
        };
        assert_eq!(
            decode_video_fragment(&binary(delta).payload)
                .unwrap()
                .sequence,
            3
        );

        out.push_video(video(0, 4, false, 1)).unwrap();
        out.push_video(video(0, 5, false, 1)).unwrap();
        let drop = out.push_video(video(0, 6, false, 1)).unwrap();
        assert_eq!(drop.dropped, 1);
        assert!(drop.request_keyframe);
        assert!(
            !out.push_video(video(0, 7, false, 1))
                .unwrap()
                .request_keyframe
        );
        assert_eq!(out.video.frames.len(), 2);
        out.push_video(video(0, 8, true, 1)).unwrap();

        assert!(!out.push_audio(audio(0, 1)).unwrap());
        assert!(!out.push_audio(audio(0, 2)).unwrap());
        assert!(out.push_audio(audio(0, 3)).unwrap());
        assert_eq!(controls.pop(), Some("ready"));
        assert_eq!(controls.pop(), Some("close"));
        for seq in [2, 3] {
            let Some(MediaOut::Audio(frame)) = out.pop() else {
                panic!("audio must preempt video")
            };
            assert_eq!(
                decode_audio_wire(&binary(frame).payload).unwrap().1.seq,
                seq
            );
        }
        let Some(MediaOut::Video(key)) = out.pop() else {
            panic!("expected recovery keyframe")
        };
        let key = binary(key);
        let frag = decode_video_fragment(&key.payload).unwrap();
        assert!(frag.random_access);
        assert_eq!(frag.sequence, 8);
        assert!(
            out.pop().is_none(),
            "stale delta fragments must not follow the IDR"
        );
    }

    #[test]
    fn both_mcip_v1_payload_variants_round_trip_at_their_existing_offsets() {
        for (wire, video_id, video_wire_epoch, audio_id) in [
            (MediaWire::Agent, SESSION.stream_id, 3u64, SESSION.stream_id),
            (MediaWire::ViewerProxy, 3u64, 0u64, 2u64),
        ] {
            let epochs = EpochScope {
                media_epoch: 3,
                audio_epoch: 2,
            };
            let mut input = MediaReceiver::new(wire, SESSION, epochs);
            let video_wire = &fragments(wire, video(3, 10, true, 1))[0];
            assert_eq!(&video_wire[..8], &video_id.to_le_bytes());
            assert_eq!(&video_wire[33..41], &video_wire_epoch.to_le_bytes());
            assert_eq!(
                input.video(video_wire).unwrap(),
                Some(video(3, 10, true, 1))
            );
            let voice = audio(2, 7);
            let frame = binary(encode_audio_wire(
                wire.leading_id(voice.scope),
                &voice.frame,
            ));
            assert_eq!(&frame.payload[..8], &audio_id.to_le_bytes());
            assert_eq!(input.audio(&frame.payload).unwrap(), Some(voice));
        }
    }

    #[test]
    fn expired_audio_marks_the_next_live_packet_even_if_the_queue_drains() {
        let mut queue = AudioQueue::new(SESSION, 1, 8);
        queue.push(audio(1, 1));
        queue.frames.front_mut().unwrap().0 -= Duration::from_millis(200);
        assert!(queue.pop_fresh().is_none());
        queue.push(audio(1, 2));
        let (_, packet) = queue.pop_fresh().unwrap();
        assert_eq!(packet.frame.seq, 2);
        assert!(packet.frame.is_discontinuity());
        queue.push(audio(1, 3));
        assert_eq!(queue.pop_fresh().unwrap().1, audio(1, 3));
    }

    #[tokio::test]
    async fn audio_reset_uses_reserved_capacity_and_overflow_does_not_change_epoch() {
        let inbox = AudioInbox::new(SESSION, 0, 2, 1);
        assert!(inbox.push_control("state", None));
        inbox.push(audio(0, 1));

        assert!(inbox.push_control("reset", Some(1)));
        inbox.push(audio(1, 2));
        assert!(!inbox.push_control("overflow", Some(2)));
        inbox.push(audio(2, 3));
        {
            let state = inbox.state.lock().unwrap();
            assert_eq!(state.audio.epoch, 1);
            assert!(!state.closed);
            assert_eq!(state.audio.frames.len(), 1);
        }

        assert!(matches!(
            inbox.next().await,
            Some(AudioIn::Control("state"))
        ));
        assert!(matches!(
            inbox.next().await,
            Some(AudioIn::Control("reset"))
        ));
        assert!(matches!(inbox.next().await, Some(AudioIn::Frame(frame)) if frame == audio(1, 2)));
    }

    #[tokio::test]
    async fn agent_audio_reset_barrier_purges_old_audio_before_and_after_the_pipe() {
        use super::super::agent_protocol::priority_egress_channel;

        let (tx, mut rx) = priority_egress_channel();
        tx.open_media_session(SESSION);
        for seq in [1, 2] {
            assert!(tx.send_p2_audio(AgentAudioFrame {
                stream_id: SESSION.stream_id,
                frame: audio(0, seq).frame
            }));
        }
        // One old audio frame arrived at the service; another waits at the agent.
        let mut input = MediaReceiver::new(MediaWire::Agent, SESSION, EpochScope::default());
        let inbox = AudioInbox::new(SESSION, 0, 2, 2);
        let old = binary(rx.recv().await.unwrap());
        inbox.push(input.audio(&old.payload).unwrap().unwrap());
        let reason = AudioResetReason::DeviceChanged;
        assert!(tx.send_p0_control(ControlMessage::StreamAudioReset {
            stream_id: SESSION.stream_id,
            reason
        }));
        assert!(tx.send_p2_audio(AgentAudioFrame {
            stream_id: SESSION.stream_id,
            frame: audio(1, 3).frame
        }));
        assert!(matches!(
            rx.recv().await,
            Some(IpcFrame::Control(ControlMessage::StreamAudioReset { .. }))
        ));
        assert!(inbox.push_control(reason, Some(1)));
        assert!(input.reset_audio(input.next_audio_epoch()));

        let fresh = binary(rx.recv().await.unwrap());
        inbox.push(input.audio(&fresh.payload).unwrap().unwrap());
        assert!(matches!(
            inbox.next().await,
            Some(AudioIn::Control(AudioResetReason::DeviceChanged))
        ));
        let Some(AudioIn::Frame(fresh)) = inbox.next().await else {
            panic!("expected fresh audio")
        };
        assert_eq!(fresh, audio(1, 3));

        tx.close_media_session(SESSION);
        assert!(!tx.send_p2_audio(AgentAudioFrame {
            stream_id: SESSION.stream_id,
            frame: audio(1, 4).frame
        }));
        tx.close();
        assert!(rx.recv().await.is_none());
    }
}
