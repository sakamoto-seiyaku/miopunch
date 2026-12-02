// SPDX-License-Identifier: MIT
// Packet mapping extracted from the MIT-declared RustDesk scrap package:
// libs/scrap/src/common/hwcodec.rs, HwRamEncoder::encode_to_message, at
// e78e6ab0eeff817f3d429bb238ca72c8975c8210. Original scrap author:
// Ram <quadrupleslap@gmail.com>; RustDesk contributors. See ../UPSTREAM.md.

use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Codec {
    H264,
    Hevc,
    /// Extension of the extracted hardware adapter; the original RAM adapter
    /// maps only H.264 and HEVC. This tag alone does not supply an AV1 backend.
    Av1,
}

/// One backend packet. `key == 1` is the original RustDesk adapter's random
/// access marker; a backend using bit flags must normalize those flags here.
#[derive(Debug)]
pub struct BackendPacket {
    pub data: Vec<u8>,
    pub pts_ms: i64,
    pub key: i32,
}

#[derive(Debug)]
pub struct EncodedAccessUnit {
    pub data: Vec<u8>,
    pub pts_ms: i64,
    pub random_access: bool,
}

#[derive(Debug)]
pub struct EncodedVideo {
    pub codec: Codec,
    pub frames: Vec<EncodedAccessUnit>,
}

/// Decoupled form of RustDesk's encode-to-protobuf mapping. Retain packet order,
/// presentation timestamps, and key markers without its VideoFrame/Bytes types.
///
/// The backend owns codec framing: H.264/HEVC access units use Annex B, and AV1
/// temporal units use low-overhead OBU framing. A recovery unit must include its
/// parameter sets/sequence header before it is sent through a new media epoch.
pub fn map_encoded_video(codec: Codec, packets: Vec<BackendPacket>) -> io::Result<EncodedVideo> {
    let frames: Vec<_> = packets
        .into_iter()
        .map(|frame| EncodedAccessUnit {
            data: frame.data,
            pts_ms: frame.pts_ms,
            random_access: frame.key == 1,
        })
        .collect();
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "no valid encoded frame",
        ));
    }
    Ok(EncodedVideo { codec, frames })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_retains_packet_order_pts_and_exact_key_marker() {
        let output = map_encoded_video(
            Codec::Hevc,
            vec![
                BackendPacket {
                    data: vec![1, 2],
                    pts_ms: -3,
                    key: 1,
                },
                BackendPacket {
                    data: vec![3],
                    pts_ms: 17,
                    key: 0,
                },
                BackendPacket {
                    data: vec![4],
                    pts_ms: 34,
                    key: 2,
                },
            ],
        )
        .unwrap();
        assert_eq!(output.codec, Codec::Hevc);
        assert_eq!(
            output
                .frames
                .iter()
                .map(|frame| frame.pts_ms)
                .collect::<Vec<_>>(),
            [-3, 17, 34]
        );
        assert_eq!(
            output
                .frames
                .iter()
                .map(|frame| frame.random_access)
                .collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(output.frames[0].data, [1, 2]);
        assert_eq!(output.frames[2].data, [4]);
    }

    #[test]
    fn no_backend_output_does_not_create_an_empty_video_message() {
        assert_eq!(
            map_encoded_video(Codec::H264, vec![]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn av1_extension_uses_the_same_packet_contract() {
        let output = map_encoded_video(
            Codec::Av1,
            vec![BackendPacket {
                data: vec![0x12, 0],
                pts_ms: 50,
                key: 1,
            }],
        )
        .unwrap();
        assert_eq!(output.codec, Codec::Av1);
        assert!(output.frames[0].random_access);
        assert_eq!(output.frames[0].pts_ms, 50);
    }
}
