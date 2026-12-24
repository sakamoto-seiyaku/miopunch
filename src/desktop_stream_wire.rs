//! Native stream I/O and cursor adapter for the shared v3 protocol.
use crate::{
    data_stream::{DataReader, DataWriter},
    desktop_stream::cursor_sync::{CursorShape, CursorUpdate},
};
pub use miocube_core::desktop_stream_wire::*;
use std::io;
pub type HostControl = miocube_core::desktop_stream_wire::HostControl<CursorShape>;

pub(crate) fn cursor(update: CursorUpdate) -> HostControl {
    HostControl::CursorUpdate {
        visible: update.visible,
        shape: update.shape,
        clear_shape: update.clear_shape,
    }
}

pub(crate) async fn write_media_header(
    out: &mut DataWriter,
    header: &MediaHeader,
) -> io::Result<()> {
    let bytes = header.encode()?;
    out.write_raw(&bytes).await
}

pub(crate) async fn read_media_header(input: &mut DataReader) -> io::Result<MediaHeader> {
    let mut bytes = [0u8; MEDIA_HEADER_BYTES];
    input.read_raw_exact(&mut bytes).await?;
    MediaHeader::decode(&bytes)
}

pub(crate) async fn write_media_frame(out: &mut DataWriter, frame: &Frame) -> io::Result<()> {
    let header = frame.encode_header()?;
    out.write_raw_pair(&header, &frame.data).await
}

#[cfg(test)]
pub(crate) async fn read_media_frame(input: &mut DataReader) -> io::Result<Option<Frame>> {
    let mut header = [0u8; MEDIA_FRAME_HEADER_BYTES];
    if !input.read_raw_or_eof(&mut header).await? {
        return Ok(None);
    }
    let (sequence, capture_us, random_access, length) = Frame::decode_header(&header)?;
    let mut data = vec![0; length];
    input.read_raw_exact(&mut data).await?;
    Ok(Some(Frame {
        sequence,
        capture_us,
        random_access,
        data,
    }))
}

pub(crate) async fn write_audio_header(
    out: &mut DataWriter,
    header: &AudioStreamHeader,
) -> io::Result<()> {
    let bytes = header.encode()?;
    out.write_raw(&bytes).await
}

pub(crate) async fn read_audio_header(input: &mut DataReader) -> io::Result<AudioStreamHeader> {
    let mut bytes = [0u8; AUDIO_HEADER_BYTES];
    input.read_raw_exact(&mut bytes).await?;
    AudioStreamHeader::decode(&bytes)
}

pub(crate) async fn write_audio_frame(out: &mut DataWriter, frame: &AudioFrame) -> io::Result<()> {
    let header = frame.encode_header()?;
    out.write_raw_pair(&header, &frame.payload).await
}

#[cfg(test)]
pub(crate) async fn read_audio_frame(input: &mut DataReader) -> io::Result<Option<AudioFrame>> {
    let mut header = [0u8; AUDIO_FRAME_HEADER_BYTES];
    if !input.read_raw_or_eof(&mut header).await? {
        return Ok(None);
    }
    let (seq, timestamp_us, flags, length) = AudioFrame::decode_header(&header)?;
    let mut payload = vec![0u8; length];
    if length > 0 {
        input.read_raw_exact(&mut payload).await?;
    }
    Ok(Some(AudioFrame {
        seq,
        timestamp_us,
        flags,
        payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_stream::DataStream;

    #[test]
    fn readiness_accepts_media_with_or_without_encoder_diagnostics() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            for name in [Some("custom-hardware"), None] {
                let ready = HostReady {
                    geometry_generation: 1,
                    rotation: Rotation::R0,
                    video_capture: VideoCaptureKind::Dxgi,
                    audio_capture: AudioCaptureKind::WindowsLoopback,
                    inputs: InputCapabilities::WINDOWS,
                    datagrams: true,
                    version: PROTOCOL_VERSION,
                    session_id: 42,
                    media_epoch: 1,
                    codec,
                    resolution_cap: EncodeResolutionCap::P1440,
                    target_fps: TargetFps::Fps60,
                    encoder_name: name.map(str::to_owned),
                    width: 2560,
                    height: 1440,
                    displays: Vec::new(),
                    active_display_id: None,
                    mode_notice: None,
                    audio_state: AudioHostState::ProcessLoopback,
                    audio_epoch: 1,
                    host_muted: true,
                    supported_codecs: Vec::new(),
                };
                let json = serde_json::to_value(&ready).unwrap();
                assert!(json.get("backend").is_none());
                assert_eq!(json.get("encoder_name").is_some(), name.is_some());
                let decoded: HostReady = serde_json::from_value(json).unwrap();
                validate_host_ready(42, codec, &decoded).unwrap();
                assert_eq!(decoded, ready);

                let reset = HostControl::MediaReset {
                    geometry_generation: 2,
                    rotation: Rotation::R0,
                    media_epoch: 2,
                    reason: MediaResetReason::SettingsChanged,
                    codec,
                    width: 1920,
                    height: 1080,
                    encoder_name: ready.encoder_name,
                };
                let mut json = serde_json::to_value(&reset).unwrap();
                assert!(json.get("backend").is_none());
                assert_eq!(json.get("encoder_name").is_some(), name.is_some());
                assert_eq!(
                    serde_json::from_value::<HostControl>(json.clone()).unwrap(),
                    reset
                );
                json.as_object_mut().unwrap().remove("codec");
                assert!(serde_json::from_value::<HostControl>(json).is_err());
            }
        }
    }

    #[test]
    fn desktop_stream_validates_format_and_first_random_access_unit() {
        assert_eq!(encode_dimensions(1920, 1080).unwrap(), (1920, 1080));
        assert_eq!(encode_dimensions(2560, 1440).unwrap(), (2560, 1440));
        assert_eq!(encode_dimensions(3072, 1920).unwrap(), (3072, 1920));
        assert_eq!(encode_dimensions(3840, 2160).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(5120, 2880).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(1365, 767).unwrap(), (1364, 766));
        assert!(encode_dimensions(0, 1080).is_err());

        // EncodeResolutionCap downscales proportionally and never upscales.
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::Original).unwrap(),
            (3840, 2160)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P1440).unwrap(),
            (2560, 1440)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P1080).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(3840, 2160, EncodeResolutionCap::P720).unwrap(),
            (1280, 720)
        );
        assert_eq!(
            encode_dimensions_for_cap(3072, 1920, EncodeResolutionCap::P1080).unwrap(),
            (1728, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(2560, 1080, EncodeResolutionCap::P1080).unwrap(),
            (1920, 810)
        );
        // Never upscale smaller physical displays.
        assert_eq!(
            encode_dimensions_for_cap(1920, 1080, EncodeResolutionCap::P1440).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            encode_dimensions_for_cap(1280, 720, EncodeResolutionCap::P1080).unwrap(),
            (1280, 720)
        );

        let defaults = StreamSettings::with_codec(Codec::Av1);
        assert_eq!(defaults.resolution_cap, EncodeResolutionCap::Original);
        assert_eq!(defaults.target_fps, TargetFps::Fps60);
        assert_eq!(defaults.max_bitrate, MaxBitrate::Mbps10);
        assert_eq!(TargetFps::Fps120.step_down(), Some(TargetFps::Fps60));
        assert_eq!(TargetFps::Fps60.step_down(), Some(TargetFps::Fps30));
        assert_eq!(TargetFps::Fps30.step_down(), None);
        assert_eq!(TargetFps::Fps30.step_up(), Some(TargetFps::Fps60));
        assert_eq!(TargetFps::Fps60.step_up(), Some(TargetFps::Fps120));
        assert_eq!(TargetFps::Fps120.step_up(), None);
        assert_eq!(MaxBitrate::Auto.cap_kbps(), None);
        assert_eq!(MaxBitrate::Mbps10.cap_kbps(), Some(10_000));
        assert_eq!(MaxBitrate::Mbps50.cap_kbps(), Some(50_000));

        let ready = HostReady {
            geometry_generation: 1,
            rotation: Rotation::R0,
            video_capture: VideoCaptureKind::Dxgi,
            audio_capture: AudioCaptureKind::WindowsLoopback,
            inputs: InputCapabilities::WINDOWS,
            datagrams: true,
            version: PROTOCOL_VERSION,
            session_id: 7,
            media_epoch: 1,
            codec: Codec::Av1,
            resolution_cap: defaults.resolution_cap,
            target_fps: defaults.target_fps,
            encoder_name: None,
            width: 3072,
            height: 1920,
            displays: Vec::new(),
            active_display_id: None,
            mode_notice: None,
            audio_state: AudioHostState::Unavailable,
            audio_epoch: 0,
            host_muted: false,
            supported_codecs: Vec::new(),
        };
        assert_eq!(PROTOCOL_VERSION, 3);
        assert!(validate_host_ready(7, Codec::Hevc, &ready).is_err());
        assert!(validate_host_ready(8, Codec::Av1, &ready).is_err());
        let v1_version = HostReady {
            version: 1,
            ..ready.clone()
        };
        assert!(validate_host_ready(7, Codec::Av1, &v1_version).is_err());
        let bad_version = HostReady {
            version: 99,
            ..ready.clone()
        };
        assert!(validate_host_ready(7, Codec::Av1, &bad_version).is_err());
        let bad_epoch = HostReady {
            media_epoch: 0,
            ..ready.clone()
        };
        assert!(validate_host_ready(7, Codec::Av1, &bad_epoch).is_err());
        let odd_width = HostReady {
            width: 1921,
            ..ready
        };
        assert!(validate_host_ready(7, Codec::Av1, &odd_width).is_err());

        let data = [
            (
                Codec::H264,
                &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1][..],
                &[0, 0, 1, 0x65, 1][..],
            ),
            (
                Codec::Hevc,
                &[
                    0, 0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1,
                    0x28, 1, 1,
                ][..],
                &[0, 0, 1, 0x28, 1, 1][..],
            ),
            (
                Codec::Av1,
                &[0x12, 0, 0x0a, 1, 4, 0x32, 1, 0x10][..],
                &[0x32, 1, 0x10][..],
            ),
        ];
        for (codec, valid, no_init) in data {
            let mut frame = Frame {
                sequence: 0,
                capture_us: 0,
                random_access: true,
                data: valid.to_vec(),
            };
            for (requested, ..) in data {
                assert_eq!(
                    validate_first(requested, &frame).is_ok(),
                    requested == codec
                );
            }
            frame.random_access = false;
            assert!(validate_first(codec, &frame).is_err());
            frame.random_access = true;
            frame.data = no_init.to_vec();
            assert!(validate_first(codec, &frame).is_err());
        }
        let false_key_flag = Frame {
            sequence: 0,
            capture_us: 0,
            random_access: true,
            data: vec![0x0a, 1, 0, 0x32, 1, 0x20],
        };
        assert!(validate_first(Codec::Av1, &false_key_flag).is_err());
    }

    #[tokio::test]
    async fn media_header_and_frames_round_trip_and_reject_invalid_data() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let (client, mut server_read, mut server_write) = DataStream::local(4096);
            let (mut writer, mut reader) = client.split();
            let header = MediaHeader {
                session_id: 99,
                media_epoch: 3,
                codec,
                width: 1920,
                height: 1080,
            };
            let mut bytes = header.encode().unwrap();
            assert_eq!(bytes.len(), 25);
            assert_eq!(&bytes[16..], &[codec as u8, 0, 0, 7, 128, 0, 0, 4, 56]);
            bytes[16] = 0;
            assert!(MediaHeader::decode(&bytes).is_err());
            bytes[16] = codec as u8;
            bytes[20] |= 1;
            assert!(MediaHeader::decode(&bytes).is_err());
            let frame = Frame {
                sequence: 35,
                capture_us: 82913,
                random_access: true,
                data: vec![1, 0, 0, 9],
            };
            write_media_header(&mut writer, &header).await.unwrap();
            write_media_frame(&mut writer, &frame).await.unwrap();
            writer.finish().unwrap();

            let mut wire = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
                .await
                .unwrap();
            assert_eq!(
                wire.len(),
                MEDIA_HEADER_BYTES + MEDIA_FRAME_HEADER_BYTES + frame.data.len()
            );
            assert_eq!(
                &wire[MEDIA_HEADER_BYTES..][..MEDIA_FRAME_HEADER_BYTES],
                &frame.encode_header().unwrap()
            );
            tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::shutdown(&mut server_write)
                .await
                .unwrap();

            assert_eq!(read_media_header(&mut reader).await.unwrap(), header);
            assert_eq!(read_media_frame(&mut reader).await.unwrap(), Some(frame));
            assert_eq!(read_media_frame(&mut reader).await.unwrap(), None);
        }

        // Oversized frame rejected
        let (client, _server_read, mut server_write) = DataStream::local(256);
        let (_, mut reader) = client.split();
        let mut bad = [0u8; MEDIA_FRAME_HEADER_BYTES];
        bad[..4].copy_from_slice(&((MAX_MEDIA_FRAME_BYTES + 1) as u32).to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &bad)
            .await
            .unwrap();
        assert_eq!(
            read_media_frame(&mut reader).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Truncated frame rejected
        let (client, _server_read, mut server_write) = DataStream::local(256);
        let (_, mut reader) = client.split();
        let mut truncated = [0u8; MEDIA_FRAME_HEADER_BYTES];
        truncated[..4].copy_from_slice(&4u32.to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &truncated)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        assert_eq!(
            read_media_frame(&mut reader).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn cursor_update_uses_the_bounded_control_budget() {
        use crate::desktop_stream::cursor_sync::CursorShapeKind;

        let shape = CursorShape {
            kind: CursorShapeKind::MaskedColor,
            width: 96,
            height: 96,
            pitch: 384,
            hotspot_x: 3,
            hotspot_y: 4,
            data: (0..96 * 96 * 4).map(|i| (i % 251) as u8).collect(),
        };
        assert!(CursorUpdate::fits_wire(&shape));
        let message = cursor(CursorUpdate::new(true, Some(shape.clone())));
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["type"], "cursor_update");
        assert_eq!(json["shape"]["format"], "masked_color");

        let (client, mut server_read, mut server_write) = DataStream::local(256 * 1024);
        let (mut writer, mut reader) = client.split();
        assert!(writer.write_control(&message).await.is_err());
        writer
            .write_control_limited(&message, HOST_CONTROL_BYTES)
            .await
            .unwrap();
        writer.finish().unwrap();
        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        assert!(reader.read_control::<HostControl>().await.is_err());
        let (client, mut server_read, mut server_write) = DataStream::local(256 * 1024);
        let (mut writer, mut reader) = client.split();
        writer
            .write_control_limited(&message, HOST_CONTROL_BYTES)
            .await
            .unwrap();
        writer.finish().unwrap();
        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        let back: HostControl = reader
            .read_control_limited(HOST_CONTROL_BYTES)
            .await
            .unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn ctrl_alt_del_control_messages_roundtrip_json() {
        let req = ViewerControl::Input(InputPacket {
            stamp: InputStamp::new(1, 1, 1),
            seq: 1,
            barrier: 0,
            event: ViewerEvent::SendCtrlAltDel,
        });
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["event"]["type"], "send_ctrl_alt_del");
        assert_eq!(
            serde_json::from_value::<ViewerControl>(req_json).unwrap(),
            req
        );

        for (outcome, expected_outcome, detail) in [
            (CtrlAltDelOutcome::Sent, "sent", None),
            (
                CtrlAltDelOutcome::PolicyBlocked,
                "policy_blocked",
                Some("SoftwareSASGeneration disabled".to_owned()),
            ),
            (
                CtrlAltDelOutcome::Unavailable,
                "unavailable",
                Some("non-windows host".to_owned()),
            ),
        ] {
            let msg = HostControl::CtrlAltDelResult {
                outcome,
                detail: detail.clone(),
            };
            let value = serde_json::to_value(&msg).unwrap();
            assert_eq!(value["type"], "ctrl_alt_del_result");
            assert_eq!(value["outcome"], expected_outcome);
            if detail.is_none() {
                assert!(value.get("detail").is_none());
            } else {
                assert_eq!(value["detail"].as_str(), detail.as_deref());
            }
            let decoded: HostControl = serde_json::from_value(value).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[tokio::test]
    async fn media_frame_coalesced_write_round_trips_small_and_normal_payloads() {
        let (client, mut server_read, mut server_write) = DataStream::local(16 * 1024);
        let (mut writer, mut reader) = client.split();

        let empty = Frame {
            sequence: 0,
            capture_us: 0,
            random_access: false,
            data: Vec::new(),
        };
        assert_eq!(
            write_media_frame(&mut writer, &empty)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let small = Frame {
            sequence: 1,
            capture_us: 1_000,
            random_access: false,
            data: vec![0x42],
        };
        let normal = Frame {
            sequence: 2,
            capture_us: 17_667,
            random_access: true,
            data: (0..4096).map(|i| (i % 251) as u8).collect(),
        };

        write_media_frame(&mut writer, &small).await.unwrap();
        write_media_frame(&mut writer, &normal).await.unwrap();
        writer.finish().unwrap();

        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        assert_eq!(
            wire.len(),
            2 * MEDIA_FRAME_HEADER_BYTES + small.data.len() + normal.data.len()
        );
        assert_eq!(
            &wire[..MEDIA_FRAME_HEADER_BYTES],
            &small.encode_header().unwrap()
        );
        assert_eq!(
            &wire[MEDIA_FRAME_HEADER_BYTES..MEDIA_FRAME_HEADER_BYTES + small.data.len()],
            &small.data[..]
        );

        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();

        assert_eq!(read_media_frame(&mut reader).await.unwrap(), Some(small));
        assert_eq!(read_media_frame(&mut reader).await.unwrap(), Some(normal));
        assert_eq!(read_media_frame(&mut reader).await.unwrap(), None);
    }

    #[tokio::test]
    async fn audio_frame_coalesced_write_round_trips_non_empty_and_empty_payloads() {
        let (client, mut server_read, mut server_write) = DataStream::local(16 * 1024);
        let (mut writer, mut reader) = client.split();

        let header = AudioStreamHeader {
            session_id: 77,
            audio_epoch: 2,
        };
        let opus = AudioFrame::opus(10, 20_000, vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
        let silence = AudioFrame::silence_heartbeat(11, 40_000);
        let discontinuity = AudioFrame {
            seq: 12,
            timestamp_us: 60_000,
            flags: AUDIO_FLAG_DISCONTINUITY,
            payload: vec![0x11; 160],
        };

        write_audio_header(&mut writer, &header).await.unwrap();
        write_audio_frame(&mut writer, &opus).await.unwrap();
        write_audio_frame(&mut writer, &silence).await.unwrap();
        write_audio_frame(&mut writer, &discontinuity)
            .await
            .unwrap();
        writer.finish().unwrap();

        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
            .await
            .unwrap();
        assert_eq!(
            wire.len(),
            AUDIO_HEADER_BYTES
                + 3 * AUDIO_FRAME_HEADER_BYTES
                + opus.payload.len()
                + discontinuity.payload.len()
        );

        tokio::io::AsyncWriteExt::write_all(&mut server_write, &wire)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();

        assert_eq!(read_audio_header(&mut reader).await.unwrap(), header);
        assert_eq!(read_audio_frame(&mut reader).await.unwrap(), Some(opus));
        assert_eq!(read_audio_frame(&mut reader).await.unwrap(), Some(silence));
        assert_eq!(
            read_audio_frame(&mut reader).await.unwrap(),
            Some(discontinuity)
        );
        assert_eq!(read_audio_frame(&mut reader).await.unwrap(), None);
    }

    #[tokio::test]
    async fn write_raw_pair_writes_cleanly_and_shrinks_oversized_scratch() {
        const TWO_MIB: usize = 2 * 1024 * 1024;
        let (client, mut server_read, _server_write) = DataStream::local(64 * 1024);
        let (mut writer, _reader) = client.split();

        let giant_head = [0x99u8; MEDIA_FRAME_HEADER_BYTES];
        let giant_body = vec![0x7au8; TWO_MIB + 128];
        let normal_head = [0x33u8; MEDIA_FRAME_HEADER_BYTES];
        let normal_body = vec![0x44u8; 1024];

        let expected: Vec<u8> = [
            &normal_head[..],
            &normal_body[..],
            &b"HEADER_ONLY"[..],
            &giant_head[..],
            &giant_body[..],
            &b"POST"[..],
            &b"shrink"[..],
        ]
        .concat();

        let send = async {
            writer
                .write_raw_pair(&normal_head, &normal_body)
                .await
                .unwrap();
            let reused_cap = writer.raw_scratch_capacity();
            assert!(reused_cap >= normal_head.len() + normal_body.len() && reused_cap <= TWO_MIB);

            writer.write_raw_pair(b"HEADER_ONLY", &[]).await.unwrap();
            assert_eq!(writer.raw_scratch_capacity(), reused_cap);

            writer
                .write_raw_pair(&giant_head, &giant_body)
                .await
                .unwrap();
            assert_eq!(writer.raw_scratch_capacity(), 0);

            writer.write_raw_pair(b"POST", b"shrink").await.unwrap();
            let post_cap = writer.raw_scratch_capacity();
            assert!(post_cap >= 10 && post_cap <= TWO_MIB);

            writer.finish().unwrap();
            assert_eq!(
                writer.write_raw_pair(b"a", b"b").await.unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        };
        let drain = async {
            let mut wire = Vec::with_capacity(expected.len());
            tokio::io::AsyncReadExt::read_to_end(&mut server_read, &mut wire)
                .await
                .unwrap();
            wire
        };

        let ((), wire) = tokio::join!(send, drain);
        assert_eq!(wire, expected);
    }
}
