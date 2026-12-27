//! Bounded framing on an already authenticated private QUIC control stream,
//! including incremental Trickle ICE candidate & end-of-candidates frames.
use iroh::endpoint::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, io};

pub const MAX_CONTROL_FRAME: usize = 65536;
pub const MAX_TRICKLE_CANDIDATE_BYTES: usize = 2048;
pub const MAX_BUFFERED_TRICKLE_CANDIDATES: usize = 32;

pub const KIND_TRICKLE_CANDIDATE: &str = "trickleCandidate";
pub const KIND_END_OF_CANDIDATES: &str = "endOfCandidates";

/// Incremental Trickle ICE signaling frames carried over the admitted control stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum RtcTrickleFrame {
    #[serde(rename = "trickleCandidate")]
    TrickleCandidate {
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sdpMid")]
        sdp_mid: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "sdpMLineIndex"
        )]
        sdp_mline_index: Option<u16>,
    },
    #[serde(rename = "endOfCandidates")]
    EndOfCandidates,
}

/// Bounded buffer for remote Trickle ICE candidates arriving before
/// `set_remote_description` completes.
#[derive(Clone, Debug, Default)]
pub struct TrickleCandidateBuffer {
    candidates: VecDeque<(String, Option<String>, Option<u16>)>,
    end_of_candidates: bool,
}

impl TrickleCandidateBuffer {
    pub fn push_frame(&mut self, frame: RtcTrickleFrame) -> io::Result<()> {
        match frame {
            RtcTrickleFrame::TrickleCandidate {
                candidate,
                sdp_mid,
                sdp_mline_index,
            } => {
                if candidate.len() > MAX_TRICKLE_CANDIDATE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RTC trickle candidate exceeds bound",
                    ));
                }
                if self.candidates.len() >= MAX_BUFFERED_TRICKLE_CANDIDATES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RTC trickle candidate buffer full",
                    ));
                }
                self.candidates
                    .push_back((candidate, sdp_mid, sdp_mline_index));
            }
            RtcTrickleFrame::EndOfCandidates => {
                self.end_of_candidates = true;
            }
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Vec<(String, Option<String>, Option<u16>)> {
        self.candidates.drain(..).collect()
    }

    pub fn is_end_of_candidates(&self) -> bool {
        self.end_of_candidates
    }

    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

pub fn trickle_candidate_value(
    attempt: &str,
    binding: &str,
    candidate: String,
    sdp_mid: Option<String>,
    sdp_mline_index: Option<u16>,
) -> Value {
    json!({
        "kind": KIND_TRICKLE_CANDIDATE,
        "attempt": attempt,
        "binding": binding,
        "candidate": candidate,
        "sdpMid": sdp_mid,
        "sdpMLineIndex": sdp_mline_index,
    })
}

pub fn end_of_candidates_value(attempt: &str, binding: &str) -> Value {
    json!({
        "kind": KIND_END_OF_CANDIDATES,
        "attempt": attempt,
        "binding": binding,
    })
}

/// Inspect a received control JSON value. Returns `Ok(None)` if it is not a
/// Trickle ICE frame, `Ok(Some(frame))` if it is a valid frame matching
/// `(expected_attempt, expected_binding)`, or `Err(InvalidData)` on tampering
/// or malformed payload.
pub fn parse_trickle_frame(
    value: &Value,
    expected_attempt: &str,
    expected_binding: &str,
) -> io::Result<Option<RtcTrickleFrame>> {
    let Some(kind) = value.get("kind").and_then(Value::as_str) else {
        return Ok(None);
    };
    if kind != KIND_TRICKLE_CANDIDATE && kind != KIND_END_OF_CANDIDATES {
        return Ok(None);
    }
    if value.get("attempt").and_then(Value::as_str) != Some(expected_attempt)
        || value.get("binding").and_then(Value::as_str) != Some(expected_binding)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RTC trickle frame binding mismatch",
        ));
    }
    if kind == KIND_END_OF_CANDIDATES {
        return Ok(Some(RtcTrickleFrame::EndOfCandidates));
    }
    let candidate = value
        .get("candidate")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "RTC trickle candidate string missing",
            )
        })?;
    if candidate.is_empty() || candidate.len() > MAX_TRICKLE_CANDIDATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTC trickle candidate length invalid",
        ));
    }
    let sdp_mid = match value.get("sdpMid") {
        None | Some(Value::Null) => None,
        Some(Value::String(mid)) if mid.len() <= 64 => Some(mid.clone()),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTC trickle sdpMid invalid",
            ));
        }
    };
    let sdp_mline_index = match value.get("sdpMLineIndex") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            let idx = num.as_u64().and_then(|v| u16::try_from(v).ok()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RTC trickle sdpMLineIndex invalid",
                )
            })?;
            Some(idx)
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RTC trickle sdpMLineIndex invalid",
            ));
        }
    };
    Ok(Some(RtcTrickleFrame::TrickleCandidate {
        candidate: candidate.to_owned(),
        sdp_mid,
        sdp_mline_index,
    }))
}

pub async fn write_frame(send: &mut SendStream, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_CONTROL_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RTC control frame too large",
        ));
    }
    send.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

pub async fn read_optional_frame(
    recv: &mut RecvStream,
    maximum: usize,
) -> io::Result<Option<Value>> {
    let mut header = [0; 4];
    let mut position = 0;
    while position < header.len() {
        match recv
            .read(&mut header[position..])
            .await
            .map_err(io::Error::other)?
        {
            None if position == 0 => return Ok(None),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RTC control header incomplete",
                ));
            }
            Some(length) => position += length,
        }
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > maximum.min(MAX_CONTROL_FRAME) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTC control frame exceeds bound",
        ));
    }
    let mut body = vec![0; length];
    recv.read_exact(&mut body).await.map_err(io::Error::other)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(io::Error::other)
}

/// Cancel-safe incremental reader for length-prefixed JSON control frames on
/// a QUIC [`RecvStream`]. Dropping a pending future mid-read preserves all
/// partially read header/body bytes so subsequent reads never desynchronize.
#[derive(Debug, Default)]
pub struct CancelSafeFrameReader {
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
    reading_body: bool,
}

impl CancelSafeFrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn read_optional(
        &mut self,
        recv: &mut RecvStream,
        maximum: usize,
    ) -> io::Result<Option<Value>> {
        if !self.reading_body {
            while self.header_pos < self.header.len() {
                match recv
                    .read(&mut self.header[self.header_pos..])
                    .await
                    .map_err(io::Error::other)?
                {
                    None if self.header_pos == 0 => return Ok(None),
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "RTC control header incomplete",
                        ));
                    }
                    Some(n) => self.header_pos += n,
                }
            }
            let length = u32::from_be_bytes(self.header) as usize;
            if length > maximum.min(MAX_CONTROL_FRAME) {
                self.header_pos = 0;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RTC control frame exceeds bound",
                ));
            }
            self.body.resize(length, 0);
            self.body_pos = 0;
            self.reading_body = true;
        }
        while self.body_pos < self.body.len() {
            match recv
                .read(&mut self.body[self.body_pos..])
                .await
                .map_err(io::Error::other)?
            {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "RTC control body incomplete",
                    ));
                }
                Some(n) => self.body_pos += n,
            }
        }
        let parsed = serde_json::from_slice(&self.body)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
        self.header_pos = 0;
        self.body.clear();
        self.body_pos = 0;
        self.reading_body = false;
        parsed
    }

    pub async fn read_frame(&mut self, recv: &mut RecvStream) -> io::Result<Value> {
        self.read_optional(recv, MAX_CONTROL_FRAME)
            .await?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RTC private control stream ended",
                )
            })
    }
}

pub async fn read_frame(recv: &mut RecvStream) -> io::Result<Value> {
    read_optional_frame(recv, MAX_CONTROL_FRAME)
        .await?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "RTC private control stream ended",
            )
        })
}

/// The same 32-bit JSON frame on the constrained application-control channel.
pub async fn write_control(
    exchange: &iroh::endpoint::ControlExchange,
    value: &Value,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    exchange
        .send_message(
            iroh::endpoint::ControlMessageFormat::LengthPrefixed32 {
                maximum: MAX_CONTROL_FRAME,
            },
            &bytes,
        )
        .await
}
pub async fn read_control(exchange: &iroh::endpoint::ControlExchange) -> io::Result<Value> {
    let bytes = exchange
        .recv_message(iroh::endpoint::ControlMessageFormat::LengthPrefixed32 {
            maximum: MAX_CONTROL_FRAME,
        })
        .await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

#[cfg(test)]
mod trickle_wire_tests {
    use super::*;

    #[test]
    fn trickle_frames_roundtrip_and_reject_mismatched_binding() {
        let value = trickle_candidate_value(
            "attempt-1",
            "binding-1",
            "candidate:1 1 udp 2122260223 2001:db8::1 5000 typ host".into(),
            Some("0".into()),
            Some(0),
        );
        let parsed = parse_trickle_frame(&value, "attempt-1", "binding-1")
            .unwrap()
            .expect("trickle candidate");
        assert_eq!(
            parsed,
            RtcTrickleFrame::TrickleCandidate {
                candidate: "candidate:1 1 udp 2122260223 2001:db8::1 5000 typ host".into(),
                sdp_mid: Some("0".into()),
                sdp_mline_index: Some(0),
            }
        );
        assert!(parse_trickle_frame(&value, "attempt-1", "wrong-binding").is_err());

        let eoc = end_of_candidates_value("attempt-1", "binding-1");
        assert_eq!(
            parse_trickle_frame(&eoc, "attempt-1", "binding-1").unwrap(),
            Some(RtcTrickleFrame::EndOfCandidates)
        );
        assert_eq!(
            parse_trickle_frame(&json!({"kind": "answer"}), "attempt-1", "binding-1").unwrap(),
            None
        );

        let mut buffer = TrickleCandidateBuffer::default();
        buffer.push_frame(parsed).unwrap();
        buffer.push_frame(RtcTrickleFrame::EndOfCandidates).unwrap();
        assert!(buffer.is_end_of_candidates());
        assert_eq!(buffer.len(), 1);
        let drained = buffer.drain();
        assert_eq!(drained.len(), 1);
        assert!(buffer.is_empty());
    }
}
