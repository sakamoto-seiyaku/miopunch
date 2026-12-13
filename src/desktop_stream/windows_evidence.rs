use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use miocube_windows_media::HardwareSessionInfo;
use serde::Serialize;
use serde_json::{Value, json};

use super::{Codec, Frame};

const MAX_TIMELINE_ENTRIES: usize = 100_000;
const MAX_SAMPLE_UNITS: usize = 90;
const MAX_SAMPLE_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn attempt_directory(root: &Path, generation: u64) -> io::Result<PathBuf> {
    let path = root.join(format!("attempt-{generation:04}"));
    fs::create_dir(&path)?;
    Ok(path)
}

pub(super) fn hardware_session(info: &HardwareSessionInfo) -> Value {
    json!({
        "codec": format!("{:?}", info.codec),
        "implementation": info.implementation,
        "ffmpeg_version": info.ffmpeg_version,
        "hardware_frame_format": info.hardware_frame_format,
        "adapter": {
            "name": info.adapter.name,
            "luid": info.adapter.luid.to_string(),
            "vendor_id": info.adapter.vendor_id,
            "device_id": info.adapter.device_id,
        },
        "visible_size": [info.visible_width, info.visible_height],
        "coded_size": [info.coded_width, info.coded_height],
        "alignment": info.alignment,
    })
}

#[derive(Serialize)]
pub(super) struct DecodePoint {
    pub sequence: u64,
    /// Originates on the sender; never subtract it from viewer timestamps.
    pub sender_capture_us: u64,
    pub viewer_received_us: u64,
    pub decode_us: u64,
    pub encoded_bytes: usize,
    pub output_pictures: usize,
}

#[derive(Serialize)]
pub(super) struct PaintPoint {
    pub sequence: u64,
    /// Same viewer clock and viewing run origin as `viewer_received_us`.
    pub viewer_paint_us: u64,
}

#[derive(Serialize)]
pub(super) struct CapturePoint {
    pub sender_capture_us: u64,
    pub acquire_wait_us: u64,
    pub encode_call_us: u64,
    pub output_packets: usize,
}

#[derive(Serialize)]
pub(super) struct QueuePoint {
    pub video_sequence: u64,
    pub sender_capture_us: u64,
    pub encoded_bytes: usize,
    pub occupied_slots_before: usize,
    pub enqueue_wait_us: u64,
    pub enqueued: bool,
}

pub(super) fn micros(elapsed: Duration) -> u64 {
    elapsed.as_micros().try_into().unwrap_or(u64::MAX)
}

/// Keep recording off the foreground disk path. A long run can continue
/// after the cap, but the written report says the timeline is incomplete.
pub(super) struct Timeline<T> {
    points: Vec<T>,
    truncated: bool,
}

impl<T: Serialize> Timeline<T> {
    pub fn new() -> Self {
        Self {
            points: Vec::new(),
            truncated: false,
        }
    }

    pub fn record(&mut self, point: T) {
        if self.points.len() < MAX_TIMELINE_ENTRIES {
            self.points.push(point);
        } else {
            self.truncated = true;
        }
    }

    pub fn write(self, path: &Path) -> io::Result<()> {
        #[derive(Serialize)]
        struct Record<T> {
            truncated: bool,
            points: Vec<T>,
        }
        write_json(
            path,
            &Record {
                truncated: self.truncated,
                points: self.points,
            },
        )
    }
}

impl Timeline<QueuePoint> {
    /// Each point is one encoded access unit offered to the handoff, including
    /// rejected units. The receiver window and experiment limit are external.
    pub(super) fn write_attempt(self, path: &Path, capacity: usize) -> io::Result<()> {
        #[derive(Serialize)]
        struct Attempt {
            scope: &'static str,
            handoff_capacity: usize,
            truncated: bool,
            points: Vec<QueuePoint>,
        }
        write_json(
            path,
            &Attempt {
                scope: "entire sender attempt",
                handoff_capacity: capacity,
                truncated: self.truncated,
                points: self.points,
            },
        )
    }
}

pub(super) struct Sample {
    bytes: Vec<u8>,
    packet_lengths: Vec<usize>,
    full: bool,
}

impl Sample {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            packet_lengths: Vec::new(),
            full: false,
        }
    }

    /// Record the exact received access units, before decode or conversion.
    pub fn record(&mut self, frame: &Frame) {
        if self.full {
            return;
        }
        if self.packet_lengths.len() == MAX_SAMPLE_UNITS
            || self.bytes.len() + frame.data.len() > MAX_SAMPLE_BYTES
        {
            self.full = true;
            return;
        }
        self.bytes.extend_from_slice(&frame.data);
        self.packet_lengths.push(frame.data.len());
    }

    pub fn write(self, directory: &Path, codec: Codec) -> io::Result<()> {
        #[derive(Serialize)]
        struct Index {
            version: u8,
            codec: &'static str,
            packet_lengths: Vec<usize>,
        }
        File::create_new(directory.join("received.es"))?.write_all(&self.bytes)?;
        write_json(
            &directory.join("sample.json"),
            &Index {
                version: 1,
                codec: match codec {
                    Codec::H264 => "h264",
                    Codec::Hevc => "hevc",
                    Codec::Av1 => "av1",
                },
                packet_lengths: self.packet_lengths,
            },
        )
    }
}

pub(super) fn write_json(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let mut out = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer(&mut out, data).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}
