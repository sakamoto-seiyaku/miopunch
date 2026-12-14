//! Public v3 vectors plus the real admitted member control/media path.
use std::{future::Future, io, pin::Pin, sync::Arc, time::Duration};

use miocube_core::desktop_stream_wire::*;
use miocube_native::desktop_stream::{
    DesktopStreamHost, HostSession, VerifiedCapture, ViewerCapabilities, ViewerInputIntent,
};
use tokio::sync::mpsc;

use super::desktop_stream_audio_transport::setup_admitted_pair;

const H264_FALLBACK: VideoProfile = VideoProfile {
    codec: Codec::H264,
    resolution_cap: EncodeResolutionCap::P1080,
    target_fps: TargetFps::Fps30,
};

fn offer() -> ClientHello {
    let settings = StreamSettings::with_codec(Codec::Hevc);
    ClientHello {
        version: 3,
        session_id: u64::MAX,
        codecs: vec![Codec::Hevc, Codec::H264],
        profiles: vec![settings.into(), H264_FALLBACK],
        strict_codec: false,
        settings,
        inputs: InputCapabilities {
            max_contacts: 5,
            sas: false,
            ..InputCapabilities::WINDOWS
        },
        opus_48k_stereo: true,
        datagrams: true,
    }
}

#[test]
fn offer_intersection_and_record_boundaries() {
    let mut hello = offer();
    let bytes = serde_json::to_vec(&hello).unwrap();
    assert_eq!(ClientHello::decode(&bytes).unwrap(), hello);
    assert_eq!(
        serde_json::to_value(&hello).unwrap()["session_id"],
        u64::MAX.to_string()
    );
    let only_h264 = |p: VideoProfile| p.codec == Codec::H264;
    assert_eq!(hello.select_profile(|_| true).unwrap(), hello.settings);
    assert_eq!(
        VideoProfile::from(hello.select_profile(only_h264).unwrap()),
        H264_FALLBACK
    );
    assert!(hello.select_profile(|p| p.codec == Codec::Av1).is_err());
    let caps = hello.inputs.intersection(InputCapabilities::WINDOWS);
    assert_eq!(caps.max_contacts, 5);
    assert!(!caps.allows(&ViewerEvent::SendCtrlAltDel));
    assert!(!InputCapabilities::default().allows(&ViewerEvent::Key {
        usage: 4,
        down: true
    }));
    assert!(!caps.allows(&touch(
        1,
        (0..6).map(|id| contact(id, TouchPhase::Move)).collect()
    )));
    hello.strict_codec = true;
    assert!(hello.select_profile(only_h264).is_err());
    for version in [0, 1, 2, 4, u16::MAX] {
        hello.version = version;
        assert!(ClientHello::decode(&serde_json::to_vec(&hello).unwrap()).is_err());
    }
    assert!(ClientHello::decode(br#"{"version":2,"codec":"h264","session_id":1}"#).is_err());
    let mut padded = bytes;
    padded.resize(HELLO_BYTES, b' ');
    assert!(ClientHello::decode(&padded).is_ok());
    padded.push(b' ');
    assert!(ClientHello::decode(&padded).is_err());
    assert_eq!(encode_dimensions(2160, 3840).unwrap(), (2160, 3840));
    assert_eq!(
        encode_dimensions_for_cap(1080, 2400, EncodeResolutionCap::P1080).unwrap(),
        (864, 1920)
    );
    let header = MediaHeader {
        session_id: 1,
        media_epoch: 2,
        codec: Codec::H264,
        width: 1080,
        height: 2400,
    };
    let encoded = header.encode().unwrap();
    assert_eq!(encoded.len(), 25);
    assert_eq!(MediaHeader::decode(&encoded).unwrap(), header);
    let mut hevc = Frame {
        sequence: 1,
        capture_us: 0,
        random_access: true,
        data: vec![
            0, 0, 1, 64, 1, 1, 0, 0, 1, 66, 1, 1, 0, 0, 1, 68, 1, 1, 0, 0, 1, 38, 1, 1,
        ],
    };
    validate_first(Codec::Hevc, &hevc).unwrap();
    hevc.data[21] = 42; // CRA is not a closed IDR
    assert!(validate_first(Codec::Hevc, &hevc).is_err());
}

#[test]
fn audio_header_has_an_independent_epoch_and_bounded_opus_frames() {
    let audio = AudioStreamHeader {
        session_id: 7,
        audio_epoch: 19,
    };
    let bytes = audio.encode().unwrap();
    assert_eq!(bytes.len(), 16);
    for media_epoch in [1, 2, 3] {
        let header = MediaHeader {
            session_id: 7,
            media_epoch,
            codec: Codec::H264,
            width: 864,
            height: 1920,
        };
        assert_eq!(
            MediaHeader::decode(&header.encode().unwrap()).unwrap(),
            header
        );
        assert_eq!(AudioStreamHeader::decode(&bytes).unwrap(), audio);
    }
    let frame = AudioFrame::opus(u32::MAX, 1234, vec![1; MAX_AUDIO_FRAME_BYTES]);
    let header = frame.encode_header().unwrap();
    assert_eq!(header.len(), 15);
    assert_eq!(
        AudioFrame::decode_header(&header).unwrap(),
        (u32::MAX, 1234, 0, 4096)
    );
    assert!(
        AudioFrame::opus(1, 0, vec![1; MAX_AUDIO_FRAME_BYTES + 1])
            .encode_header()
            .is_err()
    );
    assert!(
        AudioStreamHeader {
            audio_epoch: 0,
            ..audio
        }
        .encode()
        .is_err()
    );
}

fn contact(pointer_id: u8, phase: TouchPhase) -> TouchContact {
    TouchContact {
        pointer_id,
        phase,
        x: 1234,
        y: 65535,
        pressure: Some(32768),
        tool: TouchTool::Finger,
    }
}

fn touch(seq: u64, contacts: Vec<TouchContact>) -> ViewerEvent {
    ViewerEvent::TouchFrame(TouchFrame {
        geometry_generation: 1,
        seq,
        gesture_id: 3,
        sample_us: seq * 100,
        contacts,
    })
}

fn packet(seq: u64, barrier: u64, event: ViewerEvent) -> InputPacket {
    InputPacket {
        stamp: InputStamp::new(1, 1, 1),
        seq,
        barrier,
        event,
    }
}

#[test]
fn full_snapshot_cannot_resurrect_a_lifted_finger() {
    use TouchPhase::*;
    let caps = InputCapabilities::WINDOWS;
    let stamp = InputStamp::new(1, 1, 1);
    let mut state = InputSequence::default();
    let down = packet(1, 0, touch(1, vec![contact(7, Down)]));
    assert!(down.encode_datagram().is_none());
    assert!(!state.accept(stamp, caps, &down, false).unwrap());
    assert!(state.accept(stamp, caps, &down, true).unwrap());
    let second = packet(2, 1, touch(2, vec![contact(7, Move), contact(2, Down)]));
    let motion = packet(3, 2, touch(3, vec![contact(7, Move), contact(2, Move)]));
    assert!(!state.accept(stamp, caps, &motion, false).unwrap());
    assert!(state.accept(stamp, caps, &second, true).unwrap());
    let bytes = motion.encode_datagram().unwrap();
    assert_eq!(InputPacket::decode_datagram(&bytes), Some(motion.clone()));
    assert!(state.accept(stamp, caps, &motion, false).unwrap());
    let up = packet(5, 2, touch(5, vec![contact(7, Up), contact(2, Move)]));
    assert!(up.encode_datagram().is_none());
    assert!(state.accept(stamp, caps, &up, true).unwrap());
    assert!(!state.accept(stamp, caps, &motion, false).unwrap());
    assert_eq!(state.contacts(), &[contact(2, Move)]);
    let reused = packet(6, 5, touch(6, vec![contact(2, Move), contact(7, Down)]));
    assert!(state.accept(stamp, caps, &reused, true).is_err());
    let cancel = packet(6, 5, touch(6, vec![contact(2, Cancel)]));
    assert!(cancel.encode_datagram().is_none());
    assert!(state.accept(stamp, caps, &cancel, true).unwrap());
    assert!(state.contacts().is_empty());
    assert!(
        !state
            .accept(InputStamp::new(1, 2, 2), caps, &down, true)
            .unwrap()
    );
}

#[test]
fn datagram_lengths_and_reliable_only_inputs() {
    for (event, size) in [
        (ViewerEvent::Pointer { x: 1, y: 2 }, 56),
        (touch(3, vec![contact(2, TouchPhase::Move)]), 77),
        (
            touch(3, (0..10).map(|id| contact(id, TouchPhase::Move)).collect()),
            149,
        ),
    ] {
        let p = packet(3, 2, event);
        let mut bytes = p.encode_datagram().unwrap();
        assert_eq!(bytes.len(), size);
        assert_eq!(InputPacket::decode_datagram(&bytes), Some(p));
        assert!(InputPacket::decode_datagram(&bytes[..size - 1]).is_none());
        bytes[2] = 2;
        assert!(InputPacket::decode_datagram(&bytes).is_none());
        bytes[2] = 3;
        bytes.push(0);
        assert!(InputPacket::decode_datagram(&bytes).is_none());
    }
    let mut old = [0; 18];
    old[..2].copy_from_slice(b"DS");
    assert!(InputPacket::decode_datagram(&old).is_none());
    let text = TextCommit {
        geometry_generation: 1,
        tx: 1,
        text: "中文输入法🎧".into(),
    };
    assert!(
        !TextCommit {
            text: "a".repeat(MAX_TEXT_BYTES + 1),
            ..text.clone()
        }
        .is_valid()
    );
    let mut state = InputSequence::default();
    let mut seq = 0;
    for event in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::X1,
        MouseButton::X2,
    ]
    .into_iter()
    .flat_map(|button| [true, false].map(|down| ViewerEvent::Button { button, down }))
    .chain([
        ViewerEvent::wheel_units(120, -30),
        ViewerEvent::RelativePointer {
            dx: 65536,
            dy: -32768,
        },
        ViewerEvent::TextCommit(text.clone()),
    ]) {
        seq += 1;
        let p = packet(seq, seq - 1, event);
        assert!(p.encode_datagram().is_none());
        assert!(
            state
                .accept(p.stamp, InputCapabilities::WINDOWS, &p, true)
                .unwrap()
        );
        let msg = ViewerControl::Input(p);
        let bytes = serde_json::to_vec(&msg).unwrap();
        assert_eq!(
            serde_json::from_slice::<ViewerControl>(&bytes).unwrap(),
            msg
        );
    }
    assert_eq!(
        ViewerEvent::wheel_units(120, -30),
        ViewerEvent::Wheel {
            delta_x: 65536,
            delta_y: -16384
        }
    );
    let replay = packet(seq + 1, seq, ViewerEvent::TextCommit(text));
    assert!(
        state
            .accept(replay.stamp, InputCapabilities::WINDOWS, &replay, true)
            .is_err()
    );
}

struct RecordingHost(mpsc::UnboundedSender<ViewerEvent>);
impl DesktopStreamHost for RecordingHost {
    fn serve(
        &self,
        mut session: HostSession,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async move {
            let settings = session.select_profile(|p| p == H264_FALLBACK)?;
            let capture = VerifiedCapture::fixture(settings.codec, 1920, 1080, None);
            session.set_input_capabilities(InputCapabilities::WINDOWS);
            let (tx, rx) = mpsc::channel(2);
            let keyframe = session.keyframe_request();
            let producer = async move {
                for sequence in 1..=2 {
                    if sequence == 2 {
                        while !keyframe.load(std::sync::atomic::Ordering::Acquire) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                    tx.send(Ok(Frame {
                        sequence,
                        capture_us: 0,
                        random_access: true,
                        data: vec![0, 0, 1, 103, 1, 0, 0, 1, 104, 1, 0, 0, 1, 101, 1],
                    }))
                    .await
                    .unwrap();
                }
                tx.closed().await;
            };
            tokio::select! {
                _ = producer => Ok(()),
                result = session.serve_capture(capture, rx, None, |ev| {
                    self.0.send(ev).map_err(io::Error::other)
                }) => result,
            }
        })
    }
}

#[tokio::test]
async fn view_only_keeps_media_without_an_input_grant_across_media_epochs() {
    let (_root, host, viewer, _, _) = setup_admitted_pair().await;
    let settings = StreamSettings {
        resolution_cap: H264_FALLBACK.resolution_cap,
        target_fps: H264_FALLBACK.target_fps,
        ..StreamSettings::with_codec(Codec::H264)
    };
    for intent in [ViewerInputIntent::ViewOnly, ViewerInputIntent::Interactive] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        host.set_desktop_stream_host_enabled(true, Some(Arc::new(RecordingHost(tx))))
            .await
            .unwrap();
        let mut live = viewer
            .open_desktop_stream_with_input_intent_at(host.address(), settings, intent)
            .await
            .unwrap();
        let view_only = intent == ViewerInputIntent::ViewOnly;
        assert_eq!(
            live.ready().inputs == InputCapabilities::default(),
            view_only
        );
        let (video, input) = live.parts();
        for epoch in 1..=2 {
            let frame = tokio::time::timeout(Duration::from_secs(5), video.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(frame.sequence, epoch);
            input
                .send(ViewerEvent::Presented {
                    media_epoch: epoch,
                    sequence: frame.sequence,
                })
                .await
                .unwrap();
            for down in [true, false] {
                let key = ViewerEvent::Key { usage: 4, down };
                input.send(key.clone()).await.unwrap();
                if !view_only {
                    assert_eq!(
                        tokio::time::timeout(Duration::from_secs(3), rx.recv())
                            .await
                            .unwrap(),
                        Some(key)
                    );
                }
            }
            assert_eq!(input.input_stamp().is_none(), view_only);
            if epoch == 1 {
                input
                    .request_keyframe(epoch, KeyframeReason::Explicit)
                    .await
                    .unwrap();
                if !view_only {
                    assert_eq!(
                        tokio::time::timeout(Duration::from_secs(3), rx.recv())
                            .await
                            .unwrap(),
                        Some(ViewerEvent::ReleaseInput)
                    );
                }
            }
        }
        if view_only {
            assert!(
                tokio::time::timeout(Duration::from_millis(450), async {
                    while let Some(event) = rx.recv().await {
                        assert_eq!(
                            event,
                            ViewerEvent::ReleaseInput,
                            "view-only input reached the host"
                        );
                    }
                })
                .await
                .is_err(),
                "mere presentation must not grant control or send a key"
            );
        }
        drop(live);
    }
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}

#[tokio::test]
async fn lease_timeout_reset_and_revocation_release_the_local_owner() {
    let (_root, host, viewer, mut rule, revision) = setup_admitted_pair().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    host.set_desktop_stream_host_enabled(true, Some(Arc::new(RecordingHost(tx))))
        .await
        .unwrap();
    let hello = offer();
    let caps = ViewerCapabilities {
        codecs: hello.codecs,
        profiles: hello.profiles,
        strict_codec: false,
        inputs: hello.inputs,
        opus_48k_stereo: true,
        datagrams: false,
    };
    let mut live = viewer
        .open_desktop_stream_with_capabilities_at(host.address(), hello.settings, caps)
        .await
        .unwrap();
    assert_eq!(live.codec(), Codec::H264);
    assert_eq!(live.ready().resolution_cap, H264_FALLBACK.resolution_cap);
    assert_eq!(live.ready().target_fps, H264_FALLBACK.target_fps);
    assert_eq!(live.ready().inputs.max_contacts, 5);
    let (video, input) = live.parts();
    let frame = video.next().await.unwrap();
    let key = ViewerEvent::Key {
        usage: 4,
        down: true,
    };
    input.send(key.clone()).await.unwrap();
    assert!(input.input_stamp().is_none());
    let mut last_epoch = 0;
    for round in 0..3 {
        let epoch = if round < 2 { 1 } else { 2 };
        let sequence = if round < 2 {
            frame.sequence
        } else {
            tokio::time::timeout(Duration::from_secs(5), video.next())
                .await
                .unwrap()
                .unwrap()
                .sequence
        };
        input
            .send(ViewerEvent::Presented {
                media_epoch: epoch,
                sequence,
            })
            .await
            .unwrap();
        let stamp = input.input_stamp().unwrap();
        assert!(stamp.input_epoch > last_epoch);
        last_epoch = stamp.input_epoch;
        for mut event in [
            touch(1, vec![contact(7, TouchPhase::Down)]),
            touch(
                2,
                vec![contact(7, TouchPhase::Move), contact(2, TouchPhase::Down)],
            ),
            key.clone(),
            ViewerEvent::Button {
                button: MouseButton::X2,
                down: true,
            },
        ] {
            if let ViewerEvent::TouchFrame(f) = &mut event {
                f.geometry_generation = epoch;
            }
            input.send(event.clone()).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .unwrap(),
                Some(event)
            );
        }
        match round {
            0 => {} // No lease pulse: host must clean up before the 6 s control timeout.
            1 => input
                .request_keyframe(1, KeyframeReason::Explicit)
                .await
                .unwrap(),
            _ => {
                rule.allowed.clear();
                let provider =
                    p2panda_core::VerifyingKey::from_bytes(host.address().id.as_bytes()).unwrap();
                host.set_service_rule(
                    provider,
                    miocube_native::service_policy::Service::DesktopStream,
                    Some(revision),
                    rule.clone(),
                )
                .await
                .unwrap();
            }
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap(),
            Some(ViewerEvent::ReleaseInput)
        );
        if round == 0 {
            tokio::time::timeout(Duration::from_secs(2), async {
                while input.input_stamp().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }
    assert_eq!(viewer.ping(host.address()).await.unwrap()["reply"], "PONG");
    drop(live);
    viewer.close().await.unwrap();
    host.close().await.unwrap();
}
