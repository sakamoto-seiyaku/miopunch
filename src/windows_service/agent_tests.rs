//! Cross-platform `tokio::io::duplex` integration and unit tests for
//! MIOPUNCH-291 (Background Service <-> Desktop Agent unattended remote control).

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use p2panda_core::SigningKey;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    desktop_input::{Button, Input, PhysicalKey, Point, Rect},
    desktop_stream::{
        AudioFrame, AudioHostState, AudioResetReason, Codec, CtrlAltDelOutcome, DesktopStreamHost,
        DisplayDescriptor, DisplayTopology, EncodeResolutionCap, Frame, HostControlItem,
        HostDisplayMode, HostStreamItem, MaxBitrate, MouseButton, StreamSettings, TargetFps,
        TransportSample, VerifiedCapture, ViewerEvent,
        cursor_sync::{CursorShape, CursorShapeKind, CursorUpdate},
    },
    desktop_stream_wire::KeyframeReason,
    native_desktop_input::{
        DesktopHost, DesktopInputEndReason, FocusStop, HeldInput, NativeDesktopInput,
    },
    path_selection::MemberPathKind,
};

use super::{
    agent_bridge::{
        AgentBridgeHub, AgentCapturedEvent, ServiceSasDispatcher, TestAudioEvent,
        run_companion_pid_sync, run_stream_suspension_coordinator,
    },
    agent_protocol::{
        AgentCursorUpdate, AgentInputFeedback, AgentInputPacket, P2_AUDIO_CAPACITY,
        P3_VIDEO_CAPACITY, StreamInputWireEvent, decode_cursor_update, decode_input_feedback,
        decode_input_packet, decode_release_input, encode_cursor_update, encode_input_packet,
        encode_release_input, priority_egress_channel,
    },
    agent_worker::{
        AgentBackend, AgentBridgeConfig, AgentDesktopEvents, AgentDesktopSnapshot,
        AgentStreamHandle, AgentStreamStartRequest, CaptureDone, CaptureLease,
        MAX_QUEUED_DESKTOP_P1_OPS, await_capture_ready, run_agent_bridge_session,
        wait_for_capture_retirement, wait_for_capture_worker,
    },
    ipc::{
        BinaryChannelKind, ConnectionServeConfig, ControlMessage, FrameReader, HANDSHAKE_TIMEOUT,
        IPC_VERSION, IpcFrame, PipeRole, ValidatedPipeClient, WRITE_TIMEOUT,
        complete_agent_server_handshake, serve_ipc_connection, write_control_with_timeout,
        write_frame_with_timeout,
    },
    leases::{LeaseKind, LeaseRegistry, MAX_LEASES_PER_CONNECTION},
    media_mux::{
        AgentAudioFrame, AgentVideoFrame, EpochScope, MAX_VIDEO_FRAME_BYTES, MediaReceiver,
        MediaWire, SessionScope, VIDEO_FRAGMENT_BYTES, decode_audio_frame, decode_video_fragment,
        decode_video_frame, encode_audio_frame, encode_video_frame, encode_video_frame_fragments,
    },
};

#[test]
fn onboarding_manifest_enables_per_monitor_v2() {
    let manifest = include_str!("../../platform/nsh-onboarding/windows/app.manifest");
    assert!(manifest.contains(concat!(
        r#"<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">"#,
        "PerMonitorV2, PerMonitor</dpiAwareness>",
    )));
}

fn sample_topology() -> DisplayTopology {
    DisplayTopology {
        displays: vec![DisplayDescriptor {
            id: 1,
            name: "Primary".to_owned(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            origin_x: 0,
            origin_y: 0,
            primary: true,
            device_name: r"\\.\DISPLAY1".to_owned(),
        }],
        active_display_id: Some(1),
        mode_notice: None,
    }
}

fn hid_key(usage: u16) -> PhysicalKey {
    PhysicalKey { page: 0x07, usage }
}

async fn wait_until<F>(timeout: Duration, mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        predicate(),
        "condition did not become true within {timeout:?}"
    );
}

struct MockStreamState {
    stream_id: u64,
    codec: Codec,
    settings_rx: watch::Receiver<StreamSettings>,
    keyframe_requested: Arc<AtomicBool>,
    telemetry_rx: watch::Receiver<TransportSample>,
    audio_enabled: Arc<AtomicBool>,
    host_mute_rx: watch::Receiver<bool>,
    exclude_pid_rx: watch::Receiver<Option<u32>>,
    events: AgentDesktopEvents,
    received_viewer_events: Arc<Mutex<Vec<ViewerEvent>>>,
    release_count: Arc<AtomicUsize>,
    commits: Arc<Mutex<Vec<u64>>>,
    stopped: Arc<AtomicBool>,
}

#[derive(Default)]
struct MockStreamHandle {
    done: Option<CaptureDone>,
    watching_capture: Arc<AtomicBool>,
    received_viewer_events: Arc<Mutex<Vec<ViewerEvent>>>,
    release_count: Arc<AtomicUsize>,
    commits: Arc<Mutex<Vec<u64>>>,
    stopped: Arc<AtomicBool>,
}

impl AgentStreamHandle for MockStreamHandle {
    fn apply_viewer_event(&mut self, event: ViewerEvent) -> io::Result<()> {
        self.received_viewer_events.lock().unwrap().push(event);
        Ok(())
    }

    fn release_inputs(&mut self, epoch: Option<u64>) -> io::Result<()> {
        if let Some(epoch) = epoch {
            self.commits.lock().unwrap().push(epoch);
        }
        self.release_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn wait_for_capture_exit(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        self.watching_capture.store(true, Ordering::Release);
        if self.done.is_some() {
            Box::pin(wait_for_capture_worker(&mut self.done))
        } else {
            Box::pin(std::future::pending())
        }
    }

    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> {
        Box::pin(async move {
            if let Some(done) = self.done {
                wait_for_capture_retirement(done).await?;
            }
            self.stopped.store(true, Ordering::Release);
            Ok(())
        })
    }
}

struct MockAgentBackend {
    snapshot: Mutex<AgentDesktopSnapshot>,
    capture_enabled: AtomicBool,
    active_route_gen: Mutex<Option<u64>>,
    injected: Mutex<Vec<Input>>,
    released: Mutex<Vec<Input>>,
    release_all_count: AtomicUsize,
    held: Mutex<HeldInput>,
    desktop_events: Mutex<Option<AgentDesktopEvents>>,
    active_stream: Mutex<Option<Arc<MockStreamState>>>,
    last_exclude_pid: Mutex<Option<u32>>,
    reject_route: AtomicBool,
    placement_fails: AtomicBool,
    motion_fails: AtomicBool,
    bind_fails: AtomicBool,
    desktop_name: Mutex<&'static str>,
    release_fails: AtomicBool,
    motion_gate: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    recovery_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl MockAgentBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(AgentDesktopSnapshot {
                interactive: true,
                monitors: vec![Rect::new(0, 0, 1920, 1080)],
                cursor: Point::new(100, 100),
                refresh_hz: Vec::new(),
            }),
            capture_enabled: AtomicBool::new(false),
            active_route_gen: Mutex::new(None),
            injected: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            release_all_count: AtomicUsize::new(0),
            held: Mutex::new(HeldInput::default()),
            desktop_events: Mutex::new(None),
            active_stream: Mutex::new(None),
            last_exclude_pid: Mutex::new(None),
            reject_route: AtomicBool::new(false),
            placement_fails: AtomicBool::new(false),
            motion_fails: AtomicBool::new(false),
            bind_fails: AtomicBool::new(false),
            desktop_name: Mutex::new("Default"),
            release_fails: AtomicBool::new(false),
            motion_gate: Mutex::new(None),
            recovery_gate: Mutex::new(None),
        })
    }

    fn take_stream(&self) -> Option<Arc<MockStreamState>> {
        self.active_stream.lock().unwrap().clone()
    }

    fn events(&self) -> Option<AgentDesktopEvents> {
        self.desktop_events.lock().unwrap().clone()
    }
}

impl AgentBackend for MockAgentBackend {
    fn snapshot(&self) -> AgentDesktopSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    fn start_stream(
        &self,
        req: AgentStreamStartRequest,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>> {
        Box::pin(async move {
            let received_viewer_events = Arc::new(Mutex::new(Vec::new()));
            let release_count = Arc::new(AtomicUsize::new(0));
            let commits = Arc::new(Mutex::new(Vec::new()));
            let stopped = Arc::new(AtomicBool::new(false));
            let events = AgentDesktopEvents::new(req.egress.clone());

            events.send_stream_ready(
                req.stream_id,
                VerifiedCapture::fixture(req.settings.codec, 1920, 1080, Some("mediacodec-h264")),
                sample_topology(),
            );

            let state = Arc::new(MockStreamState {
                stream_id: req.stream_id,
                codec: req.settings.codec,
                settings_rx: req.settings_rx,
                keyframe_requested: req.keyframe_requested,
                telemetry_rx: req.telemetry_rx,
                audio_enabled: req.audio_enabled,
                host_mute_rx: req.host_mute_rx,
                exclude_pid_rx: req.exclude_pid_rx,
                events,
                received_viewer_events: Arc::clone(&received_viewer_events),
                release_count: Arc::clone(&release_count),
                commits: commits.clone(),
                stopped: Arc::clone(&stopped),
            });
            *self.active_stream.lock().unwrap() = Some(state);

            Ok(Box::new(MockStreamHandle {
                done: None,
                watching_capture: Arc::default(),
                received_viewer_events,
                release_count,
                commits,
                stopped,
            }) as Box<dyn AgentStreamHandle>)
        })
    }

    fn set_capture(&self, enabled: bool) {
        self.capture_enabled.store(enabled, Ordering::Release);
    }

    fn route(&self, generation: u64, _dragging: bool, events: AgentDesktopEvents) -> bool {
        if self.reject_route.load(Ordering::Acquire) {
            return false;
        }
        *self.desktop_events.lock().unwrap() = Some(events);
        *self.active_route_gen.lock().unwrap() = Some(generation);
        true
    }

    fn receive_route(&self, generation: u64, events: AgentDesktopEvents) -> bool {
        if self.reject_route.load(Ordering::Acquire) {
            return false;
        }
        *self.desktop_events.lock().unwrap() = Some(events);
        *self.active_route_gen.lock().unwrap() = Some(generation);
        true
    }

    fn resume_local(&self, generation: u64) {
        let mut route = self.active_route_gen.lock().unwrap();
        if *route == Some(generation) {
            *route = None;
        }
    }

    fn place(&self, point: Point) -> io::Result<Point> {
        if self.placement_fails.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(5));
        }
        let mut snap = self.snapshot.lock().unwrap();
        let clamped = Point::new(point.x.clamp(0, 1919), point.y.clamp(0, 1079));
        snap.cursor = clamped;
        Ok(clamped)
    }

    fn inject(&self, input: Input) -> io::Result<Option<Point>> {
        self.injected.lock().unwrap().push(input);
        match input {
            Input::Motion(delta) => {
                if let Some((entered, proceed)) = self.motion_gate.lock().unwrap().take() {
                    let _ = entered.send(());
                    proceed.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                if self.motion_fails.load(Ordering::Acquire) {
                    return Err(io::Error::other("SendInput rejected motion"));
                }
                let mut snap = self.snapshot.lock().unwrap();
                let next = Point::new(
                    (snap.cursor.x + delta.x * 2).clamp(0, 1919),
                    (snap.cursor.y + delta.y * 2).clamp(0, 1079),
                );
                snap.cursor = next;
                Ok(Some(next))
            }
            Input::Key { key, down } => {
                let mut held = self.held.lock().unwrap();
                if down {
                    held.keys.insert(key);
                } else {
                    held.keys.remove(&key);
                }
                Ok(None)
            }
            Input::Button { button, down } => {
                let mut held = self.held.lock().unwrap();
                if down {
                    held.buttons.insert(button);
                } else {
                    held.buttons.remove(&button);
                }
                Ok(None)
            }
            Input::Wheel { .. } => Ok(None),
        }
    }

    fn release(&self, input: Input) -> io::Result<()> {
        self.released.lock().unwrap().push(input);
        if self.release_fails.load(Ordering::Acquire) {
            return Err(io::Error::other("SendInput rejected release"));
        }
        match input {
            Input::Key { key, .. } => {
                self.held.lock().unwrap().keys.remove(&key);
            }
            Input::Button { button, .. } => {
                self.held.lock().unwrap().buttons.remove(&button);
            }
            _ => {}
        }
        Ok(())
    }

    fn release_all_inputs(&self) -> io::Result<()> {
        let mut held = self.held.lock().unwrap();
        held.keys.clear();
        held.buttons.clear();
        self.release_all_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn reconcile_inputs(&self) -> io::Result<()> {
        if let Some(proceed) = self.recovery_gate.lock().unwrap().take() {
            proceed.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        self.release_all_inputs()
    }

    fn input_desktop(&self) -> io::Result<Option<String>> {
        if self.bind_fails.load(Ordering::Acquire) {
            return Err(io::Error::other("SetThreadDesktop denied"));
        }
        Ok(Some((*self.desktop_name.lock().unwrap()).to_owned()))
    }

    fn held_input(&self) -> HeldInput {
        self.held.lock().unwrap().clone()
    }

    fn start_desktop_input_forwarding(
        &self,
        events: AgentDesktopEvents,
        _cancel: CancellationToken,
    ) {
        *self.desktop_events.lock().unwrap() = Some(events);
    }

    fn on_exclude_pid_changed(&self, pid: Option<u32>) {
        *self.last_exclude_pid.lock().unwrap() = pid;
    }
}

/// Helper that connects a `MockAgentBackend` to `hub` over a real
/// `tokio::io::duplex` pair using the full Agent handshake + reader preservation.
fn spawn_duplex_agent_pair<B: AgentBackend>(
    hub: Arc<AgentBridgeHub>,
    backend: Arc<B>,
    generation: u64,
    session_id: u32,
    recovery_report: Option<ControlMessage>,
    service_shutdown: CancellationToken,
    agent_cancel: CancellationToken,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let (mut service_io, agent_io) = tokio::io::duplex(64 * 1024);

    let service_task = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        let client = ValidatedPipeClient {
            pid: 5000 + generation as u32,
            session_id,
        };
        let ok = complete_agent_server_handshake(
            &mut service_io,
            &mut reader,
            client,
            "MioCubeHostTest",
            &service_shutdown,
            WRITE_TIMEOUT,
            HANDSHAKE_TIMEOUT,
            || Some(session_id),
        )
        .await
        .expect("agent server handshake");
        assert!(ok);
        let _ = hub
            .serve_agent_transport_with_reader(
                service_io,
                reader,
                generation,
                session_id,
                service_shutdown,
            )
            .await;
    });

    let agent_task = tokio::spawn(async move {
        run_agent_bridge_session(
            agent_io,
            AgentBridgeConfig {
                session_id,
                pid: 5000 + generation as u32,
            },
            backend,
            recovery_report,
            agent_cancel,
        )
        .await
        .map_err(|err| io::Error::other(err.to_string()))
    });

    (service_task, agent_task)
}

#[test]
fn protocol_binary_codecs_roundtrip() {
    let video = AgentVideoFrame {
        stream_id: 7,
        frame: Frame {
            sequence: 42,
            capture_us: 123_456,
            random_access: true,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42],
        },
        reconfigured: true,
        reconfig_epoch: 3,
    };
    let IpcFrame::Binary(bin) = encode_video_frame(&video).expect("encode video") else {
        panic!("expected binary frame");
    };
    assert_eq!(bin.channel, BinaryChannelKind::VideoFrame);
    assert_eq!(
        decode_video_frame(&bin.payload).expect("decode video"),
        video
    );

    // Multi-fragment (>64 KiB) video roundtrip through the scoped media receiver.
    let big_video = AgentVideoFrame {
        stream_id: 7,
        frame: Frame {
            sequence: 43,
            capture_us: 200_000,
            random_access: true,
            data: vec![0x5A; VIDEO_FRAGMENT_BYTES * 3 + 1234],
        },
        reconfigured: true,
        reconfig_epoch: 4,
    };
    let fragments = encode_video_frame_fragments(&big_video).expect("encode big video");
    assert_eq!(fragments.len(), 4);
    let scope = SessionScope {
        stream_id: big_video.stream_id,
    };
    let mut receiver = MediaReceiver::new(MediaWire::Agent, scope, EpochScope::default());
    // Apply the StreamReconfigured control barrier before its video fragments.
    assert!(receiver.reset_video(big_video.reconfig_epoch));
    let mut assembled = None;
    for frag in fragments {
        let IpcFrame::Binary(bin) = frag else {
            panic!("expected binary fragment");
        };
        if let Some(done) = receiver.video(&bin.payload).expect("push fragment") {
            assembled = Some(done);
        }
    }
    assert_eq!(assembled, Some(big_video.into()));

    let audio = AgentAudioFrame {
        stream_id: 7,
        frame: AudioFrame {
            seq: 99,
            timestamp_us: 980_000,
            flags: 0x00,
            payload: vec![0xF8, 0xFF, 0xFE, 0x01],
        },
    };
    let IpcFrame::Binary(bin) = encode_audio_frame(&audio).expect("encode audio") else {
        panic!("expected binary frame");
    };
    assert_eq!(bin.channel, BinaryChannelKind::AudioFrame);
    assert_eq!(
        decode_audio_frame(&bin.payload).expect("decode audio"),
        audio
    );

    let silence = AgentAudioFrame {
        stream_id: 7,
        frame: AudioFrame {
            seq: 100,
            timestamp_us: 1_000_000,
            flags: 0x01,
            payload: Vec::new(),
        },
    };
    let IpcFrame::Binary(bin) = encode_audio_frame(&silence).expect("encode silence") else {
        panic!("expected binary frame");
    };
    assert_eq!(
        decode_audio_frame(&bin.payload).expect("decode silence"),
        silence
    );

    let cursor = AgentCursorUpdate {
        stream_id: 7,
        update: CursorUpdate {
            visible: true,
            shape: Some(CursorShape {
                kind: CursorShapeKind::Color,
                width: 2,
                height: 2,
                pitch: 8,
                hotspot_x: 1,
                hotspot_y: 0,
                data: vec![0xFF; 16],
            }),
            clear_shape: false,
        },
    };
    let IpcFrame::Binary(bin) = encode_cursor_update(&cursor).expect("encode cursor") else {
        panic!("expected binary frame");
    };
    assert_eq!(bin.channel, BinaryChannelKind::CursorUpdate);
    assert_eq!(
        decode_cursor_update(&bin.payload).expect("decode cursor"),
        cursor
    );

    let packets = vec![
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::Pointer { x: 1000, y: 2000 },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::Button {
                button: MouseButton::Right,
                down: true,
            },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::Key {
                usage: 0x04,
                down: false,
            },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::Wheel {
                delta_x: 65536,
                delta_y: -65536,
            },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::RelativePointer { dx: 3, dy: -4 },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::Button {
                button: MouseButton::X2,
                down: true,
            },
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::TextCommit(crate::desktop_stream::TextCommit {
                geometry_generation: 2,
                tx: 1,
                text: "输入".into(),
            }),
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::TouchFrame(crate::desktop_stream::TouchFrame {
                geometry_generation: 2,
                gesture_id: 1,
                seq: 4,
                sample_us: 0,
                contacts: vec![crate::desktop_stream::TouchContact {
                    pointer_id: 7,
                    x: 1,
                    y: 2,
                    tool: crate::desktop_stream::TouchTool::Finger,
                    phase: crate::desktop_stream::TouchPhase::Down,
                    pressure: None,
                }],
            }),
        },
        AgentInputPacket::StreamViewer {
            stream_id: 7,
            input_generation: 3,
            event: StreamInputWireEvent::ReleaseInput,
        },
        AgentInputPacket::DesktopInject {
            focus_generation: 11,
            motion_seq: 19,
            input: Input::Motion(Point::new(-12, 34)),
        },
        AgentInputPacket::DesktopInject {
            focus_generation: 11,
            motion_seq: 0,
            input: Input::Key {
                key: hid_key(0x04),
                down: true,
            },
        },
        AgentInputPacket::DesktopInject {
            focus_generation: 11,
            motion_seq: 0,
            input: Input::Button {
                button: Button::Forward,
                down: false,
            },
        },
        AgentInputPacket::DesktopInject {
            focus_generation: 11,
            motion_seq: 0,
            input: Input::Wheel {
                horizontal: true,
                delta: -120,
            },
        },
        AgentInputPacket::DesktopCapturedMotion {
            cursor: Point::new(1919, 540),
            delta: Point::new(8, 0),
            left_held: true,
        },
        AgentInputPacket::DesktopCapturedEvent {
            generation: 5,
            input: Input::Key {
                key: hid_key(0x05),
                down: true,
            },
        },
    ];
    for pkt in packets {
        let IpcFrame::Binary(bin) = encode_input_packet(&pkt) else {
            panic!("expected binary frame");
        };
        assert_eq!(bin.channel, BinaryChannelKind::DesktopInputEvent);
        assert_eq!(
            decode_input_packet(&bin.payload).expect("decode input"),
            pkt
        );
    }

    let key = hid_key(0x28);
    let kind = encode_release_input(Input::Key { key, down: false }).unwrap();
    assert_eq!(
        decode_release_input(kind).unwrap(),
        Input::Key { key, down: false }
    );
    let bkind = encode_release_input(Input::Button {
        button: Button::Left,
        down: false,
    })
    .unwrap();
    assert_eq!(
        decode_release_input(bkind).unwrap(),
        Input::Button {
            button: Button::Left,
            down: false,
        }
    );
}

#[tokio::test]
async fn priority_scheduler_p0_overtakes_saturated_p3_video_without_hol_blocking() {
    let (tx, rx) = priority_egress_channel();
    tx.open_media_session(SessionScope { stream_id: 1 });
    let idr_flag = Arc::new(AtomicBool::new(false));
    tx.bind_idr_rearm_flag(Some(Arc::clone(&idr_flag)));

    // Saturate video: drop-tail keeps the IDR and valid prefix, then arms recovery.
    for seq in 0..20u64 {
        assert!(
            tx.send_p3_video_frame(AgentVideoFrame {
                stream_id: 1,
                frame: Frame {
                    sequence: seq,
                    capture_us: seq * 16_666,
                    random_access: seq == 0,
                    data: vec![0xAA; 2048],
                },
                reconfigured: false,
                reconfig_epoch: 0,
            })
            .unwrap()
        );
    }
    assert!(
        idr_flag.load(Ordering::Acquire),
        "dropping P3 video frames must immediately arm IDR keyframe recovery"
    );
    assert!(tx.take_idr_rearm());

    // Saturate P2 audio beyond P2_AUDIO_CAPACITY: must keep latest ring.
    for seq in 0..15u32 {
        let frame = AgentAudioFrame {
            stream_id: 1,
            frame: AudioFrame {
                seq,
                timestamp_us: u64::from(seq) * 20_000,
                flags: 0,
                payload: vec![seq as u8; 160],
            },
        };
        assert!(tx.send_p2_audio(frame));
    }

    // Queue P1 cursor update.
    assert!(tx.send_p1_cursor_update(AgentCursorUpdate {
        stream_id: 1,
        update: CursorUpdate {
            visible: true,
            shape: None,
            clear_shape: false,
        },
    }));

    // Queue P0 release & stop LAST — they must overtake P1, P2, and P3!
    assert!(tx.send_p0_control(ControlMessage::StreamInputRelease {
        stream_id: 1,
        input_generation: 2,
    }));
    assert!(tx.send_p0_control(ControlMessage::StreamStop { stream_id: 1 }));

    let metrics = tx.metrics();
    assert_eq!(metrics.p3_video_dropped, (20 - P3_VIDEO_CAPACITY) as u64);
    assert_eq!(metrics.p2_audio_dropped, (15 - P2_AUDIO_CAPACITY) as u64);

    let (writer_io, mut reader_io) = tokio::io::duplex(256 * 1024);
    let cancel = CancellationToken::new();
    tx.close();
    let writer_task = tokio::spawn(rx.run_writer(writer_io, WRITE_TIMEOUT, cancel));

    let mut frame_reader = FrameReader::new();
    let mut observed = Vec::new();
    while let Ok(frame) = frame_reader.read_frame(&mut reader_io).await {
        observed.push(frame);
    }
    writer_task.await.unwrap().expect("writer finished cleanly");

    // Expected order: 2 P0 -> 1 P1 -> 8 P2 (latest audio) -> 2 P3 (valid video prefix).
    assert_eq!(
        observed.len(),
        2 + 1 + P2_AUDIO_CAPACITY + P3_VIDEO_CAPACITY
    );
    assert!(matches!(
        observed[0],
        IpcFrame::Control(ControlMessage::StreamInputRelease {
            stream_id: 1,
            input_generation: 2,
        })
    ));
    assert!(matches!(
        observed[1],
        IpcFrame::Control(ControlMessage::StreamStop { stream_id: 1 })
    ));
    assert!(matches!(
        observed[2],
        IpcFrame::Binary(ref b) if b.channel == BinaryChannelKind::CursorUpdate
    ));

    for (i, frame) in observed[3..3 + P2_AUDIO_CAPACITY].iter().enumerate() {
        let IpcFrame::Binary(bin) = frame else {
            panic!("expected audio binary frame at index {}", 3 + i);
        };
        assert_eq!(bin.channel, BinaryChannelKind::AudioFrame);
        let decoded = decode_audio_frame(&bin.payload).unwrap();
        assert_eq!(decoded.frame.seq, (15 - P2_AUDIO_CAPACITY + i) as u32);
    }

    for (i, frame) in observed[3 + P2_AUDIO_CAPACITY..].iter().enumerate() {
        let IpcFrame::Binary(bin) = frame else {
            panic!(
                "expected video binary frame at index {}",
                3 + P2_AUDIO_CAPACITY + i
            );
        };
        assert_eq!(bin.channel, BinaryChannelKind::VideoFrame);
        let decoded = decode_video_frame(&bin.payload).unwrap();
        assert_eq!(decoded.frame.sequence, i as u64);
    }
}

#[tokio::test]
async fn service_agent_duplex_roundtrip_video_audio_cursor_controls_and_sas() {
    let sas_calls = Arc::new(AtomicUsize::new(0));
    let sas_calls_ref = Arc::clone(&sas_calls);
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(move || {
        sas_calls_ref.fetch_add(1, Ordering::AcqRel);
        (CtrlAltDelOutcome::Sent, None)
    })));
    let backend = MockAgentBackend::new();
    let service_shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();

    let recovery = ControlMessage::StartupRecoveryReport {
        interactive_available: true,
        display_modes_restored: 2,
        display_error: None,
        audio_mute_restored: true,
        audio_error: None,
    };

    let (service_task, agent_task) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend),
        1,
        1,
        Some(recovery),
        service_shutdown.clone(),
        agent_cancel.clone(),
    );

    wait_until(Duration::from_secs(3), || {
        hub.active_agent_info() == Some((1, 1)) && hub.last_recovery_report().is_some()
    })
    .await;

    let report = hub.last_recovery_report().unwrap();
    assert!(report.interactive_available);
    assert_eq!(report.display_modes_restored, 2);
    assert!(report.audio_mute_restored);

    // SendCtrlAltDel executes locally in Session 0 Service (never over IPC to Agent).
    let stream_host = hub.desktop_stream_host();
    let (outcome, detail) = stream_host.send_ctrl_alt_del();
    assert_eq!(outcome, CtrlAltDelOutcome::Sent);
    assert_eq!(detail, None);
    assert_eq!(sas_calls.load(Ordering::Acquire), 1);

    // Push Service-level host mute & audio exclude PID before stream starts.
    hub.set_host_mute_enabled(true);
    hub.set_audio_exclude_pid(Some(7777));
    wait_until(Duration::from_secs(2), || {
        *backend.last_exclude_pid.lock().unwrap() == Some(7777)
    })
    .await;

    // Start DesktopStream over the real duplex IPC link.
    let initial_settings = StreamSettings::default();
    let mut stream = hub
        .open_test_stream(Codec::H264, initial_settings)
        .await
        .expect("open_test_stream");
    assert_eq!(
        stream.capture,
        VerifiedCapture::fixture(Codec::H264, 1920, 1080, Some("mediacodec-h264"))
    );
    assert_eq!(stream.topology.active_display_id, Some(1));

    let agent_stream = backend.take_stream().expect("agent started stream");
    assert_eq!(agent_stream.stream_id, stream.stream_id);
    assert_eq!(agent_stream.codec, Codec::H264);
    assert!(*agent_stream.host_mute_rx.borrow());
    assert_eq!(*agent_stream.exclude_pid_rx.borrow(), Some(7777));

    // Agent -> Service: video frame, reconfigured video frame, audio state/frame/reset, cursor, displays.
    let f1 = Frame {
        sequence: 1,
        capture_us: 1000,
        random_access: true,
        data: vec![1, 2, 3, 4],
    };
    assert!(
        agent_stream
            .events
            .send_video_frame(stream.stream_id, &f1, false, 0)
    );
    let item1 = tokio::time::timeout(Duration::from_secs(2), stream.video_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(item1, HostStreamItem::Frame(ref f) if f == &f1));

    let reconfig_topology = DisplayTopology {
        displays: vec![DisplayDescriptor {
            id: 2,
            name: "Secondary".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 120,
            origin_x: 1920,
            origin_y: 0,
            primary: false,
            device_name: r"\\.\DISPLAY2".to_owned(),
        }],
        active_display_id: Some(2),
        mode_notice: None,
    };
    assert!(agent_stream.events.send_stream_reconfigured(
        stream.stream_id,
        1,
        VerifiedCapture::fixture(Codec::Hevc, 2560, 1440, None),
        Some(reconfig_topology.clone()),
    ));
    let f2 = Frame {
        sequence: 2,
        capture_us: 2000,
        random_access: true,
        data: vec![9, 8, 7],
    };
    assert!(
        agent_stream
            .events
            .send_video_frame(stream.stream_id, &f2, true, 1)
    );
    let item2 = tokio::time::timeout(Duration::from_secs(2), stream.video_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let commit_b = match item2 {
        HostStreamItem::Reconfigured {
            capture,
            first_frame,
            topology,
            on_epoch_switch,
        } => {
            assert_eq!(
                capture,
                VerifiedCapture::fixture(Codec::Hevc, 2560, 1440, None)
            );
            assert_eq!(first_frame, f2);
            assert_eq!(topology, Some(reconfig_topology.clone()));
            on_epoch_switch.expect("priority target commit")
        }
        HostStreamItem::Frame(_) => panic!("expected Reconfigured, got Frame"),
    };
    // Delay Session 0's B callback until C has superseded its IDR.
    assert!(stream.release_input());
    wait_until(Duration::from_secs(2), || {
        agent_stream.release_count.load(Ordering::Acquire) == 1
    })
    .await;
    assert!(agent_stream.commits.lock().unwrap().is_empty());
    assert!(agent_stream.events.send_stream_reconfigured(
        stream.stream_id,
        2,
        VerifiedCapture::fixture(Codec::Hevc, 1920, 1080, None),
        Some(sample_topology()),
    ));
    let f3 = Frame {
        sequence: 3,
        ..f2.clone()
    };
    assert!(
        agent_stream
            .events
            .send_video_frame(stream.stream_id, &f3, true, 2)
    );
    let item3 = tokio::time::timeout(Duration::from_secs(2), stream.video_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let HostStreamItem::Reconfigured {
        on_epoch_switch: Some(commit_c),
        first_frame,
        ..
    } = item3
    else {
        panic!("missing C IDR callback");
    };
    assert_eq!(first_frame, f3);
    commit_b();
    commit_c();
    wait_until(Duration::from_secs(2), || {
        agent_stream.release_count.load(Ordering::Acquire) == 2
    })
    .await;
    assert_eq!(*agent_stream.commits.lock().unwrap(), [2]);

    assert!(agent_stream.events.send_stream_audio_state(
        stream.stream_id,
        AudioHostState::ProcessLoopback,
        true,
    ));
    let af = AudioFrame {
        seq: 11,
        timestamp_us: 220_000,
        flags: 0,
        payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
    };
    assert!(agent_stream.events.send_audio_frame(stream.stream_id, &af));

    let a1 = tokio::time::timeout(Duration::from_secs(2), stream.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        a1,
        TestAudioEvent::State {
            state: AudioHostState::ProcessLoopback,
            host_muted: true
        }
    ));
    let a2 = tokio::time::timeout(Duration::from_secs(2), stream.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(a2, TestAudioEvent::Frame(ref f) if f == &af));

    // Send P0 AudioReset after the frame is delivered so ordering is deterministic.
    assert!(
        agent_stream
            .events
            .send_stream_audio_reset(stream.stream_id, AudioResetReason::DeviceChanged)
    );
    let a3 = tokio::time::timeout(Duration::from_secs(2), stream.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        a3,
        TestAudioEvent::Reset(AudioResetReason::DeviceChanged)
    ));

    let cursor = CursorUpdate {
        visible: true,
        shape: Some(CursorShape {
            kind: CursorShapeKind::Color,
            width: 2,
            height: 2,
            pitch: 8,
            hotspot_x: 0,
            hotspot_y: 0,
            data: vec![0x77; 16],
        }),
        clear_shape: false,
    };
    assert!(
        agent_stream
            .events
            .send_cursor_update(stream.stream_id, &cursor)
    );
    assert!(
        agent_stream
            .events
            .send_stream_displays(stream.stream_id, reconfig_topology.clone())
    );
    assert!(
        agent_stream
            .events
            .send_stream_host_telemetry(stream.stream_id, 2_150)
    );
    let mut saw_cursor = false;
    let mut saw_displays = false;
    let mut saw_telemetry = false;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(2), stream.control_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            HostControlItem::Cursor(c) => {
                assert_eq!(c, cursor);
                saw_cursor = true;
            }
            HostControlItem::Displays(d) => {
                assert_eq!(d, reconfig_topology);
                saw_displays = true;
            }
            HostControlItem::Telemetry { encode_us } => {
                assert_eq!(encode_us, 2_150);
                saw_telemetry = true;
            }
        }
    }
    assert!(saw_cursor && saw_displays && saw_telemetry);

    // Service -> Agent: UpdateSettings, RequestKeyframe, Telemetry, AudioEnabled, ViewerEvent, ReleaseInput, Stop.
    let mut updated = initial_settings;
    updated.target_fps = TargetFps::Fps120;
    updated.resolution_cap = EncodeResolutionCap::P1080;
    updated.max_bitrate = MaxBitrate::Mbps20;
    updated.host_display_mode = HostDisplayMode::UseClient;
    assert!(stream.update_settings(updated));
    assert!(stream.request_keyframe(KeyframeReason::Explicit));
    assert!(stream.send_telemetry(Some(14), 3, Some(MemberPathKind::Direct), Some(9), 2));
    assert!(stream.set_audio_enabled(false));
    assert!(stream.send_viewer_event(ViewerEvent::Pointer { x: 500, y: 600 }));
    assert!(stream.send_viewer_event(ViewerEvent::Button {
        button: MouseButton::Left,
        down: true,
    }));

    wait_until(Duration::from_secs(2), || {
        *agent_stream.settings_rx.borrow() == updated
            && agent_stream.keyframe_requested.load(Ordering::Acquire)
            && agent_stream.telemetry_rx.borrow().rtt_ms == Some(14)
            && agent_stream.telemetry_rx.borrow().path_id == Some(9)
            && !agent_stream.audio_enabled.load(Ordering::Acquire)
            && agent_stream.received_viewer_events.lock().unwrap().len() == 2
    })
    .await;

    // The C commit already released generation 2; focus loss retires generation 3.
    assert!(stream.release_input());
    wait_until(Duration::from_secs(2), || {
        agent_stream.release_count.load(Ordering::Acquire) == 3
    })
    .await;

    stream.stop();
    wait_until(Duration::from_secs(2), || {
        agent_stream.stopped.load(Ordering::Acquire)
    })
    .await;

    agent_cancel.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), service_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn service_agent_duplex_roundtrip_desktop_input_and_fenced_physical_cursor() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let backend = MockAgentBackend::new();
    let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
    hub.set_captured_event_observer(obs_tx);

    let service_shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();
    let (service_task, agent_task) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend),
        1,
        1,
        None,
        service_shutdown.clone(),
        agent_cancel.clone(),
    );

    let host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || {
        host.interactive() && host.monitors().is_ok_and(|m| m.len() == 1)
    })
    .await;

    // Place + CursorEcho reconciliation.
    host.place(Point::new(500, 400)).expect("place");
    assert_eq!(host.cursor().unwrap(), Point::new(500, 400));

    // Hold the Win32 operation in flight. Its physical position differs
    // from the unaccelerated delta that the service could have predicted.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    *backend.motion_gate.lock().unwrap() = Some((entered_tx, proceed_rx));
    host.inject(Input::Motion(Point::new(30, -20)))
        .expect("inject motion");
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    // Try the same synchronous API that DragRelease uses, off the pipe task.
    let mut fence = tokio::task::spawn_blocking({
        let host = Arc::clone(&host);
        move || host.cursor()
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fence)
            .await
            .is_err(),
        "cursor must not return an optimistic position",
    );
    proceed_tx.send(()).unwrap();
    assert_eq!(fence.await.unwrap().unwrap(), Point::new(560, 360));

    // Inject Key + P0 Release Key.
    let key_a = hid_key(0x04);
    host.inject(Input::Key {
        key: key_a,
        down: true,
    })
    .expect("inject key");
    wait_until(Duration::from_secs(2), || {
        backend.held_input().keys.contains(&key_a)
    })
    .await;
    host.release(Input::Key {
        key: key_a,
        down: false,
    });
    wait_until(Duration::from_secs(2), || {
        !backend.held_input().keys.contains(&key_a) && !backend.released.lock().unwrap().is_empty()
    })
    .await;

    // Capture + Route + CapturedMotion / CapturedEvent Agent -> Service roundtrip.
    host.capture(true);
    wait_until(Duration::from_secs(2), || {
        backend.capture_enabled.load(Ordering::Acquire)
    })
    .await;

    let stop = FocusStop::new_for_agent();
    assert!(host.route_focus(99, stop.clone(), false));
    wait_until(Duration::from_secs(2), || {
        *backend.active_route_gen.lock().unwrap() == Some(99)
    })
    .await;

    let agent_events = backend.events().expect("agent desktop events");
    assert!(agent_events.send_captured_motion(Point::new(1919, 500), Point::new(5, 0), true));
    let ev1 = tokio::time::timeout(Duration::from_secs(2), obs_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ev1,
        AgentCapturedEvent::Motion {
            cursor: Point::new(1919, 500),
            delta: Point::new(5, 0),
            left_held: true,
        }
    );

    assert!(agent_events.send_captured_event(
        99,
        Input::Key {
            key: key_a,
            down: true,
        },
    ));
    let ev2 = tokio::time::timeout(Duration::from_secs(2), obs_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ev2,
        AgentCapturedEvent::Routed {
            generation: 99,
            input: Input::Key {
                key: key_a,
                down: true,
            },
        }
    );

    // Resume local -> Agent replies with held state.
    host.resume_local(99);
    wait_until(Duration::from_secs(2), || {
        backend.active_route_gen.lock().unwrap().is_none()
    })
    .await;

    agent_cancel.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), service_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn route_and_landing_require_successful_agent_acknowledgments() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let backend = MockAgentBackend::new();
    let service_cancel = CancellationToken::new();
    let (service, agent) = spawn_duplex_agent_pair(
        hub.clone(),
        backend.clone(),
        1,
        1,
        None,
        service_cancel.clone(),
        CancellationToken::new(),
    );
    let host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || host.interactive()).await;

    backend.reject_route.store(true, Ordering::Release);
    assert!(!host.route(1, FocusStop::new_for_agent(), true));
    assert!(!host.receive_route(2, FocusStop::new_for_agent()));
    assert_eq!(*backend.active_route_gen.lock().unwrap(), None);

    backend.reject_route.store(false, Ordering::Release);
    let focus = FocusStop::new_for_agent();
    assert!(host.receive_route(3, focus.clone()));
    assert_eq!(*backend.active_route_gen.lock().unwrap(), Some(3));

    backend.placement_fails.store(true, Ordering::Release);
    let error = host.place(Point::new(300, 240)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(5));
    assert_eq!(backend.snapshot().cursor, Point::new(100, 100));

    backend.placement_fails.store(false, Ordering::Release);
    assert!(host.receive_route(4, FocusStop::new_for_agent()));
    host.place(Point::new(3000, 240)).unwrap();
    assert_eq!(host.cursor().unwrap(), Point::new(1919, 240));

    service_cancel.cancel();
    service.await.unwrap();
    agent.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_and_landing_fail_on_disconnect_without_waiting_for_a_late_ack() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let (service_io, mut agent_io) = tokio::io::duplex(64 * 1024);
    let service = tokio::spawn({
        let hub = hub.clone();
        async move {
            hub.serve_agent_transport(service_io, 1, 1, CancellationToken::new())
                .await
        }
    });
    write_control_with_timeout(
        &mut agent_io,
        &ControlMessage::DesktopInputSnapshot {
            interactive: true,
            monitors: vec![Rect::new(0, 0, 800, 600)],
            cursor: Point::new(20, 20),
            refresh_hz: Vec::new(),
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || host.interactive()).await;
    let place = tokio::task::spawn_blocking({
        let host = host.clone();
        move || host.place(Point::new(40, 40))
    });
    let mut reader = FrameReader::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                reader.read_frame(&mut agent_io).await.unwrap(),
                IpcFrame::Control(ControlMessage::DesktopInputPlace { .. })
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let mut cursor = tokio::task::spawn_blocking(move || host.cursor());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut cursor)
            .await
            .is_err()
    );
    drop(agent_io);
    assert_eq!(
        place.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert_eq!(
        cursor.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    let _ = service.await.unwrap();
}

#[tokio::test]
async fn stream_ready_timeout_sends_stop_and_disconnect_fails_the_next_handshake() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let (service_io, mut agent_io) = tokio::io::duplex(64 * 1024);
    let service = tokio::spawn({
        let hub = Arc::clone(&hub);
        async move {
            hub.serve_agent_transport(service_io, 1, 1, CancellationToken::new())
                .await
        }
    });
    wait_until(Duration::from_secs(2), || hub.active_agent_info().is_some()).await;
    let mut reader = FrameReader::new();
    let open = || hub.open_test_stream(Codec::H264, StreamSettings::default());

    // Withhold Ready on a live pipe; Stop must name the stream that timed out.
    let (result, first_id) = tokio::join!(open(), async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let IpcFrame::Control(ControlMessage::StreamStart { stream_id, .. }) =
                    reader.read_frame(&mut agent_io).await.unwrap()
                {
                    break stream_id;
                }
            }
        })
        .await
        .expect("first StreamStart")
    });
    assert_eq!(
        result.err().expect("no Ready").kind(),
        io::ErrorKind::TimedOut
    );
    wait_for_agent_frame(&mut reader, &mut agent_io, |frame| {
        matches!(frame, IpcFrame::Control(ControlMessage::StreamStop { stream_id }) if stream_id == first_id)
    })
    .await;

    // Reuse the same pipe, then disconnect between StreamStart and StreamReady.
    let (result, ()) = tokio::join!(open(), async {
        wait_for_agent_frame(&mut reader, &mut agent_io, |frame| {
            matches!(frame, IpcFrame::Control(ControlMessage::StreamStart { stream_id, .. }) if stream_id != first_id)
        })
        .await;
        drop(agent_io);
    });
    assert_eq!(
        result.err().expect("peer disconnected").kind(),
        io::ErrorKind::BrokenPipe
    );
    let _ = service.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_sudden_disconnect_cleans_up_stream_and_input_and_accepts_next_generation() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Sent, None)
    })));
    let disconnect_callbacks = Arc::new(AtomicUsize::new(0));
    let cb_ref = Arc::clone(&disconnect_callbacks);
    hub.set_on_agent_disconnect(Arc::new(move || {
        cb_ref.fetch_add(1, Ordering::AcqRel);
    }));
    hub.set_host_mute_enabled(true);
    hub.set_audio_exclude_pid(Some(1234));

    let service_shutdown = CancellationToken::new();

    // Generation 1 connects.
    let backend1 = MockAgentBackend::new();
    let cancel1 = CancellationToken::new();
    let (svc1, ag1) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend1),
        1,
        1,
        None,
        service_shutdown.clone(),
        cancel1.clone(),
    );

    let input_host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || {
        hub.active_agent_info() == Some((1, 1)) && input_host.interactive()
    })
    .await;

    // Open an active stream + an active DesktopInput focus route + held key.
    let mut stream1 = hub
        .open_test_stream(Codec::H264, StreamSettings::default())
        .await
        .expect("gen1 stream");
    let stop1 = FocusStop::new_for_agent();
    assert!(input_host.route_focus(7, stop1.clone(), false));

    let key = hid_key(0x04);
    let held_state = HeldInput {
        keys: [key].into_iter().collect(),
        buttons: Default::default(),
        dragging: false,
    };
    backend1.events().unwrap().send_held_state(&held_state);
    wait_until(Duration::from_secs(2), || {
        input_host.held_input_snapshot().1.keys.contains(&key)
    })
    .await;

    // Suddenly crash/disconnect Generation 1!
    cancel1.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), ag1).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), svc1).await;

    // Service must immediately fail active stream, release held/focus state, and stay alive!
    let next_video = tokio::time::timeout(Duration::from_secs(2), stream1.video_rx.recv())
        .await
        .expect("stream1 must not hang on agent disconnect");
    assert!(
        matches!(next_video, Some(Err(_)) | None),
        "expected stream error or EOF on agent disconnect"
    );
    assert!(
        stop1.recorded_reason() == Some(DesktopInputEndReason::Disconnected),
        "FocusStop must be cancelled with Disconnected on agent drop"
    );
    assert!(!input_host.interactive());
    assert!(input_host.held_input_snapshot().1.keys.is_empty());
    assert_eq!(disconnect_callbacks.load(Ordering::Acquire), 1);
    assert_eq!(hub.active_agent_info(), None);
    assert!(!service_shutdown.is_cancelled());

    // Generation 2 reconnects to the same Windows session — Service seamlessly reattaches and replays state!
    let backend2 = MockAgentBackend::new();
    *backend2.held.lock().unwrap() = held_state;
    backend2.held.lock().unwrap().buttons.insert(Button::Left);
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    *backend2.recovery_gate.lock().unwrap() = Some(proceed_rx);
    input_host.capture(true);
    let cancel2 = CancellationToken::new();
    let (svc2, ag2) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend2),
        2,
        1,
        None,
        service_shutdown.clone(),
        cancel2.clone(),
    );

    wait_until(Duration::from_secs(2), || {
        hub.active_agent_info() == Some((2, 1))
    })
    .await;
    assert!(!input_host.interactive());
    assert!(input_host.inject(Input::Key { key, down: true }).is_err());
    proceed_tx.send(()).unwrap();

    wait_until(Duration::from_secs(2), || {
        hub.active_agent_info() == Some((2, 1))
            && input_host.interactive()
            && backend2.capture_enabled.load(Ordering::Acquire)
            && *backend2.last_exclude_pid.lock().unwrap() == Some(1234)
    })
    .await;

    assert_eq!(backend2.release_all_count.load(Ordering::Acquire), 1);
    let recovered = backend2.held_input();
    assert!(recovered.keys.is_empty() && recovered.buttons.is_empty());

    let mut stream2 = hub
        .open_test_stream(Codec::H264, StreamSettings::default())
        .await
        .expect("gen2 stream after reconnect");
    let ag2_stream = backend2.take_stream().expect("gen2 stream active");
    assert!(*ag2_stream.host_mute_rx.borrow());

    // A late viewer exit from generation 1 must not unregister generation 2.
    stream1.stop();
    let frame = Frame {
        sequence: 1,
        capture_us: 500,
        random_access: true,
        data: vec![0x00, 0x00, 0x01, 0x65],
    };
    assert!(
        ag2_stream
            .events
            .send_video_frame(stream2.stream_id, &frame, false, 0)
    );
    let received = tokio::time::timeout(Duration::from_secs(2), stream2.video_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(received, HostStreamItem::Frame(ref f) if f == &frame));

    cancel2.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), svc2).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ag2).await;
}

#[tokio::test]
async fn stream_input_suspension_connection_lease_auto_restores_on_viewer_pipe_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let desktop_input = NativeDesktopInput::open(temp.path().join("desktop-input.json"))
        .expect("open NativeDesktopInput");

    let leases = LeaseRegistry::new();
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let backend = MockAgentBackend::new();
    let shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();

    // Start live Agent + Service bridge + companion PID sync + StreamInputSuspension coordinator.
    let (svc_agent_task, agent_task) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend),
        1,
        2,
        None,
        shutdown.clone(),
        agent_cancel.clone(),
    );
    let susp_task = tokio::spawn(run_stream_suspension_coordinator(
        leases.clone(),
        Arc::clone(&desktop_input),
        shutdown.child_token(),
    ));
    let pid_task = tokio::spawn(run_companion_pid_sync(
        leases.clone(),
        Arc::clone(&hub),
        shutdown.child_token(),
    ));

    wait_until(Duration::from_secs(2), || {
        hub.active_agent_info() == Some((1, 2))
    })
    .await;

    // Simulate a UserCompanion viewer connecting over a real duplex IPC pipe.
    let (server_io, mut viewer_io) = tokio::io::duplex(16 * 1024);
    let viewer_pid = 4242u32;
    let viewer_session = 2u32;
    let peer_vk = SigningKey::from_bytes(&[0x42; 32]).verifying_key();
    let peer_bytes = *peer_vk.as_bytes();
    let (_active_session_tx, active_session_rx) = watch::channel(Some(viewer_session));

    let server_leases = leases.clone();
    let server_shutdown = shutdown.clone();
    let session_cancel = CancellationToken::new();
    let ipc_server_task = tokio::spawn(async move {
        let _ = serve_ipc_connection(
            server_io,
            ConnectionServeConfig {
                role: PipeRole::UserCompanion,
                client: ValidatedPipeClient {
                    pid: viewer_pid,
                    session_id: viewer_session,
                },
                service_name: "MioCubeHostTest".to_owned(),
                leases: server_leases,
                active_session_rx,
                shutdown: server_shutdown,
                session_cancel,
                write_timeout: WRITE_TIMEOUT,
                handshake_timeout: HANDSHAKE_TIMEOUT,
            },
            move || Some(viewer_session),
        )
        .await;
    });

    let mut viewer_reader = FrameReader::new();
    write_control_with_timeout(
        &mut viewer_io,
        &ControlMessage::Hello {
            role: PipeRole::UserCompanion,
            pid: viewer_pid,
            session_id: viewer_session,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let welcome = viewer_reader.read_frame(&mut viewer_io).await.unwrap();
    assert!(matches!(
        welcome,
        IpcFrame::Control(ControlMessage::Welcome { .. })
    ));

    // Acquire connection-bound StreamInputSuspension lease for `peer_vk`.
    write_control_with_timeout(
        &mut viewer_io,
        &ControlMessage::AcquireLease {
            lease: LeaseKind::StreamInputSuspension { peer: peer_bytes },
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let ack = viewer_reader.read_frame(&mut viewer_io).await.unwrap();
    assert!(matches!(
        ack,
        IpcFrame::Control(ControlMessage::LeaseAck { acquired: true, .. })
    ));

    // Verify same-peer DesktopInput is now suspended AND Agent received companion PID for loopback exclusion.
    wait_until(Duration::from_secs(2), || {
        leases.is_input_suspended_for(&peer_bytes)
            && desktop_input
                .status()
                .suspended_for_stream
                .contains(&peer_vk)
            && *backend.last_exclude_pid.lock().unwrap() == Some(viewer_pid)
    })
    .await;

    // Abruptly drop the simulated viewer pipe without sending ReleaseLease!
    drop(viewer_io);
    let _ = tokio::time::timeout(Duration::from_secs(2), ipc_server_task).await;

    // Same-peer DesktopInput MUST automatically restore and exclude PID MUST clear to None!
    wait_until(Duration::from_secs(2), || {
        !leases.is_input_suspended_for(&peer_bytes)
            && desktop_input.status().suspended_for_stream.is_empty()
            && backend.last_exclude_pid.lock().unwrap().is_none()
    })
    .await;

    agent_cancel.cancel();
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), svc_agent_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), susp_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), pid_task).await;
}

#[tokio::test]
async fn priority_scheduler_preempts_fragmented_large_video_with_p0_release() {
    let (tx, rx) = priority_egress_channel();
    tx.open_media_session(SessionScope { stream_id: 1 });
    // 512 KiB IDR video frame => 8 fragments of 64 KiB each.
    let big_video = AgentVideoFrame {
        stream_id: 1,
        frame: Frame {
            sequence: 10,
            capture_us: 100_000,
            random_access: true,
            data: vec![0xCC; VIDEO_FRAGMENT_BYTES * 8],
        },
        reconfigured: false,
        reconfig_epoch: 0,
    };
    assert!(tx.send_p3_video_frame(big_video).unwrap());

    // Tiny 4 KiB duplex buffer forces writer backpressure after fragment 0 starts writing!
    let (writer_io, mut reader_io) = tokio::io::duplex(4 * 1024);
    let cancel = CancellationToken::new();
    let writer_task = tokio::spawn(rx.run_writer(writer_io, WRITE_TIMEOUT, cancel));

    let mut frame_reader = FrameReader::new();
    // Read first 64 KiB video fragment (writer is now blocked writing fragment 1).
    let first = tokio::time::timeout(
        Duration::from_secs(2),
        frame_reader.read_frame(&mut reader_io),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        first,
        IpcFrame::Binary(ref b) if b.channel == BinaryChannelKind::VideoFrame
    ));

    // Enqueue P0 StreamInputRelease WHILE the 512 KiB video frame is mid-flight!
    assert!(tx.send_p0_control(ControlMessage::StreamInputRelease {
        stream_id: 1,
        input_generation: 2,
    }));
    tx.close();

    // Read remaining frames and verify P0 preempted BEFORE the last video fragment!
    let mut observed = vec![first];
    while let Ok(frame) = frame_reader.read_frame(&mut reader_io).await {
        observed.push(frame);
    }
    writer_task.await.unwrap().expect("writer finished cleanly");

    let p0_pos = observed
        .iter()
        .position(|f| {
            matches!(
                f,
                IpcFrame::Control(ControlMessage::StreamInputRelease {
                    stream_id: 1,
                    input_generation: 2,
                })
            )
        })
        .expect("P0 release must be delivered");
    assert!(
        p0_pos < observed.len() - 1,
        "P0 release must preempt mid-flight 512 KiB video between 64 KiB fragments (p0_pos={p0_pos}, total={})",
        observed.len()
    );
}

async fn connect_raw_desktop_agent(
    backend: Arc<impl AgentBackend>,
) -> (
    tokio::io::DuplexStream,
    FrameReader,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let (mut service, agent) = tokio::io::duplex(128 * 1024);
    let task = tokio::spawn(run_agent_bridge_session(
        agent,
        AgentBridgeConfig {
            session_id: 1,
            pid: 2001,
        },
        backend,
        None,
        CancellationToken::new(),
    ));
    let mut reader = FrameReader::new();
    assert!(matches!(
        reader.read_frame(&mut service).await.unwrap(),
        IpcFrame::Control(ControlMessage::Hello { .. })
    ));
    write_control_with_timeout(
        &mut service,
        &ControlMessage::Welcome {
            service_name: "MioCubeHostTest".to_owned(),
            service_pid: std::process::id(),
            active_console_session: Some(1),
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    (service, reader, task)
}

async fn wait_for_agent_frame(
    reader: &mut FrameReader,
    service: &mut tokio::io::DuplexStream,
    matches: impl Fn(IpcFrame) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches(reader.read_frame(service).await.unwrap()) {
                break;
            }
        }
    })
    .await
    .expect("agent feedback");
}

#[cfg(windows)]
#[tokio::test]
async fn stream_ignores_both_unmapped_key_edges_and_keeps_injecting() {
    let backend = MockAgentBackend::new();
    let (mut service, mut reader, agent) = connect_raw_desktop_agent(backend.clone()).await;
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputSnapshot {
                interactive: true,
                ..
            })
        )
    })
    .await;
    write_control_with_timeout(
        &mut service,
        &ControlMessage::StreamStart {
            stream_id: 1,
            settings: StreamSettings::default(),
            host_mute_enabled: true,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            frame,
            IpcFrame::Control(ControlMessage::StreamReady { stream_id: 1, .. })
        )
    })
    .await;
    // StreamReady can precede promotion of the capture handle. Wait for the
    // active handle to acknowledge the input generation before sending keys.
    write_control_with_timeout(
        &mut service,
        &ControlMessage::StreamInputRelease {
            stream_id: 1,
            input_generation: 2,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let stream = backend.take_stream().unwrap();
    wait_until(Duration::from_secs(2), || {
        stream.release_count.load(Ordering::Acquire) > 0
    })
    .await;
    let releases = stream.release_count.load(Ordering::Acquire);

    for (usage, down) in [(0x87, true), (0x87, false), (0x04, true), (0x04, false)] {
        let frame = encode_input_packet(&AgentInputPacket::StreamViewer {
            stream_id: 1,
            input_generation: 2,
            event: StreamInputWireEvent::Key { usage, down },
        });
        write_frame_with_timeout(&mut service, &frame, WRITE_TIMEOUT)
            .await
            .unwrap();
    }

    wait_until(Duration::from_secs(2), || {
        matches!(
            stream.received_viewer_events.lock().unwrap().last(),
            Some(ViewerEvent::Key {
                usage: 0x04,
                down: false,
            })
        )
    })
    .await;
    assert!(matches!(
        stream.received_viewer_events.lock().unwrap().as_slice(),
        [
            ViewerEvent::Key {
                usage: 0x04,
                down: true,
            },
            ViewerEvent::Key {
                usage: 0x04,
                down: false,
            },
        ]
    ));
    assert!(!stream.stopped.load(Ordering::Acquire));
    assert_eq!(stream.release_count.load(Ordering::Acquire), releases);

    drop(service);
    agent.await.unwrap().unwrap();
}

#[tokio::test]
async fn p1_worker_overflow_releases_owned_input_without_disabling_capture() {
    let backend = MockAgentBackend::new();
    let (mut service, mut reader, agent) = connect_raw_desktop_agent(backend.clone()).await;
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputSnapshot {
                interactive: true,
                ..
            })
        )
    })
    .await;
    write_control_with_timeout(
        &mut service,
        &ControlMessage::DesktopInputCapture { enabled: true },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();

    let key = hid_key(0x04);
    let packet = |focus_generation, input| {
        encode_input_packet(&AgentInputPacket::DesktopInject {
            focus_generation,
            motion_seq: 0,
            input,
        })
    };
    let down = packet(0, Input::Key { key, down: true });
    write_frame_with_timeout(&mut service, &down, WRITE_TIMEOUT)
        .await
        .unwrap();
    wait_until(Duration::from_secs(2), || {
        backend.held_input().keys.contains(&key)
    })
    .await;

    // Block only the desktop worker; the pipe reader can fill its P1 queue.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    *backend.motion_gate.lock().unwrap() = Some((entered_tx, proceed_rx));
    let motion = packet(0, Input::Motion(Point::new(1, 0)));
    write_frame_with_timeout(&mut service, &motion, WRITE_TIMEOUT)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..=MAX_QUEUED_DESKTOP_P1_OPS {
        write_frame_with_timeout(&mut service, &down, WRITE_TIMEOUT)
            .await
            .unwrap();
    }
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputFocusEnded {
                generation: 0,
                reason: DesktopInputEndReason::InputQueueFull,
            })
        )
    })
    .await;
    proceed_tx.send(()).unwrap();
    wait_until(Duration::from_secs(2), || {
        backend.release_all_count.load(Ordering::Acquire) == 2
    })
    .await;
    assert!(backend.held_input().keys.is_empty());
    assert!(backend.capture_enabled.load(Ordering::Acquire));

    let next = packet(1, Input::Key { key, down: true });
    write_frame_with_timeout(&mut service, &next, WRITE_TIMEOUT)
        .await
        .unwrap();
    wait_until(Duration::from_secs(2), || {
        backend.held_input().keys.contains(&key)
    })
    .await;
    drop(service);
    agent.await.unwrap().unwrap();
}

#[tokio::test]
async fn desktop_worker_reports_apply_release_and_rebind_errors_over_ipc() {
    let backend = MockAgentBackend::new();
    let (mut service, mut reader, agent) = connect_raw_desktop_agent(backend.clone()).await;
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            frame,
            IpcFrame::Control(ControlMessage::DesktopInputSnapshot {
                interactive: true,
                ..
            })
        )
    })
    .await;

    let feedback = |frame| match frame {
        IpcFrame::Binary(bin) if bin.channel == BinaryChannelKind::DesktopInputEvent => {
            decode_input_feedback(&bin.payload).map(Result::unwrap)
        }
        _ => None,
    };
    backend.motion_fails.store(true, Ordering::Release);
    let move_packet = encode_input_packet(&AgentInputPacket::DesktopInject {
        focus_generation: 0,
        motion_seq: 17,
        input: Input::Motion(Point::new(10, 0)),
    });
    write_frame_with_timeout(&mut service, &move_packet, WRITE_TIMEOUT)
        .await
        .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::MotionFailed { motion_seq: 17, error })
                if error.message == "SendInput rejected motion"
        )
    })
    .await;

    backend.release_fails.store(true, Ordering::Release);
    let release = encode_input_packet(&AgentInputPacket::DesktopRelease {
        focus_generation: 1,
        input: Input::Key {
            key: hid_key(0x04),
            down: false,
        },
    });
    write_frame_with_timeout(&mut service, &release, WRITE_TIMEOUT)
        .await
        .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::Status { result: Err(error), .. })
                if error.message == "SendInput rejected release"
        )
    })
    .await;
    backend.release_fails.store(false, Ordering::Release);

    // Probe on the next snapshot, then a new route must fail without reaching
    // Win32's hook installation when SetThreadDesktop is denied.
    backend.bind_fails.store(true, Ordering::Release);
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::Status { result: Err(error), .. })
                if error.message == "SetThreadDesktop denied"
        )
    })
    .await;
    write_control_with_timeout(
        &mut service,
        &ControlMessage::DesktopInputReceiveRoute { generation: 2 },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::Route { generation: 2, result: Err(error) })
                if error.message == "SetThreadDesktop denied"
        )
    })
    .await;
    assert_eq!(*backend.active_route_gen.lock().unwrap(), None);
    backend.bind_fails.store(false, Ordering::Release);
    backend.motion_fails.store(false, Ordering::Release);
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::Status { desktop: Some(name), result: Ok(()), .. })
                if name == "Default"
        )
    })
    .await;
    write_control_with_timeout(
        &mut service,
        &ControlMessage::DesktopInputReceiveRoute { generation: 3 },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(
            feedback(frame),
            Some(AgentInputFeedback::Route {
                generation: 3,
                result: Ok(())
            })
        )
    })
    .await;
    *backend.desktop_name.lock().unwrap() = "Winlogon";
    let stale = Input::Motion(Point::new(1, 0));
    write_frame_with_timeout(
        &mut service,
        &encode_input_packet(&AgentInputPacket::DesktopInject {
            focus_generation: 3,
            motion_seq: 18,
            input: stale,
        }),
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_for_agent_frame(&mut reader, &mut service, |frame| {
        matches!(feedback(frame),
            Some(AgentInputFeedback::MotionFailed { motion_seq: 18, error })
                if error.message == "active input desktop changed"
        )
    })
    .await;
    assert!(!backend.injected.lock().unwrap().contains(&stale));
    drop(service);
    agent.await.unwrap().unwrap();
}

#[tokio::test]
async fn generation_fence_drops_stale_p1_key_down_after_p0_release() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let backend = MockAgentBackend::new();
    let service_shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();

    // Direct duplex so we can simulate a P0 release followed by an out-of-order
    // stale gen-1 P1 KeyDown packet arriving at the Agent.
    let (mut svc_io, ag_io) = tokio::io::duplex(128 * 1024);
    let ag_backend = Arc::clone(&backend);
    let ag_cancel = agent_cancel.clone();
    let agent_task = tokio::spawn(async move {
        run_agent_bridge_session(
            ag_io,
            AgentBridgeConfig {
                session_id: 1,
                pid: 2001,
            },
            ag_backend,
            None,
            ag_cancel,
        )
        .await
    });

    let mut reader = FrameReader::new();
    let hello = reader.read_frame(&mut svc_io).await.unwrap();
    assert!(matches!(
        hello,
        IpcFrame::Control(ControlMessage::Hello { .. })
    ));
    write_control_with_timeout(
        &mut svc_io,
        &ControlMessage::Welcome {
            service_name: "MioCubeHostTest".to_owned(),
            service_pid: std::process::id(),
            active_console_session: Some(1),
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();

    // Start stream_id=1.
    write_control_with_timeout(
        &mut svc_io,
        &ControlMessage::StreamStart {
            stream_id: 1,
            settings: StreamSettings::default(),
            host_mute_enabled: true,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_until(Duration::from_secs(2), || backend.take_stream().is_some()).await;
    let stream_state = backend.take_stream().unwrap();

    // 1. Send valid gen-1 KeyDown -> accepted.
    let gen1_down = encode_input_packet(&AgentInputPacket::StreamViewer {
        stream_id: 1,
        input_generation: 1,
        event: StreamInputWireEvent::Key {
            usage: 0x04,
            down: true,
        },
    });
    super::ipc::write_frame_with_timeout(&mut svc_io, &gen1_down, WRITE_TIMEOUT)
        .await
        .unwrap();
    wait_until(Duration::from_secs(2), || {
        stream_state.received_viewer_events.lock().unwrap().len() == 1
    })
    .await;

    // 2. Send P0 StreamInputRelease advancing fence to input_generation=2.
    write_control_with_timeout(
        &mut svc_io,
        &ControlMessage::StreamInputRelease {
            stream_id: 1,
            input_generation: 2,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    wait_until(Duration::from_secs(2), || {
        stream_state.release_count.load(Ordering::Acquire) >= 1
    })
    .await;

    // 3. Send a stale gen-1 KeyDown AFTER release + a fresh gen-2 KeyDown.
    let stale_gen1_down = encode_input_packet(&AgentInputPacket::StreamViewer {
        stream_id: 1,
        input_generation: 1,
        event: StreamInputWireEvent::Key {
            usage: 0x05,
            down: true,
        },
    });
    let fresh_gen2_down = encode_input_packet(&AgentInputPacket::StreamViewer {
        stream_id: 1,
        input_generation: 2,
        event: StreamInputWireEvent::Key {
            usage: 0x06,
            down: true,
        },
    });
    super::ipc::write_frame_with_timeout(&mut svc_io, &stale_gen1_down, WRITE_TIMEOUT)
        .await
        .unwrap();
    super::ipc::write_frame_with_timeout(&mut svc_io, &fresh_gen2_down, WRITE_TIMEOUT)
        .await
        .unwrap();

    wait_until(Duration::from_secs(2), || {
        stream_state.received_viewer_events.lock().unwrap().len() == 2
    })
    .await;

    let events = stream_state.received_viewer_events.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ViewerEvent::Key {
            usage: 0x04,
            down: true
        }
    ));
    assert!(matches!(
        events[1],
        ViewerEvent::Key {
            usage: 0x06,
            down: true
        }
    ));
    drop(hub);

    agent_cancel.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
}

#[tokio::test]
async fn reconfigure_remains_sticky_when_a_new_idr_replaces_the_queued_idr() {
    let (tx, rx) = priority_egress_channel();
    tx.open_media_session(SessionScope { stream_id: 1 });
    let idr_flag = Arc::new(AtomicBool::new(false));
    tx.bind_idr_rearm_flag(Some(Arc::clone(&idr_flag)));

    assert!(tx.send_p0_control(ControlMessage::StreamReconfigured {
        stream_id: 1,
        reconfigure_epoch: 1,
        codec: Codec::H264,
        encoder_implementation: "mock-encoder".to_owned(),
        width: 1920,
        height: 1080,
        topology: None,
    }));

    // Saturate the queue, then replace the queued reconfigure IDR with a
    // fresh, unmarked IDR in the same epoch before draining.
    assert!(
        tx.send_p3_video_frame(AgentVideoFrame {
            stream_id: 1,
            frame: Frame {
                sequence: 1,
                capture_us: 1000,
                random_access: true,
                data: vec![0x11; 128],
            },
            reconfigured: true,
            reconfig_epoch: 1,
        })
        .unwrap()
    );

    let replacement_seq = (crate::windows_service::agent_protocol::P3_VIDEO_CAPACITY + 2) as u64;
    for seq in 2..=replacement_seq {
        assert!(
            tx.send_p3_video_frame(AgentVideoFrame {
                stream_id: 1,
                frame: Frame {
                    sequence: seq,
                    capture_us: seq * 1000,
                    random_access: seq == replacement_seq,
                    data: vec![seq as u8; 128],
                },
                reconfigured: false,
                reconfig_epoch: 1,
            })
            .unwrap()
        );
    }

    // Pressure must rearm recovery; the replacement IDR must carry the
    // pending reconfigure marker instead of dropping a decoder transition.
    assert!(idr_flag.load(Ordering::Acquire));

    let (writer_io, mut reader_io) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    tx.close();
    let writer_task = tokio::spawn(rx.run_writer(writer_io, WRITE_TIMEOUT, cancel));

    let mut frame_reader = FrameReader::new();
    let mut receiver = MediaReceiver::new(
        MediaWire::Agent,
        SessionScope { stream_id: 1 },
        EpochScope::default(),
    );
    let IpcFrame::Control(ControlMessage::StreamReconfigured {
        stream_id: 1,
        reconfigure_epoch,
        ..
    }) = frame_reader.read_frame(&mut reader_io).await.unwrap()
    else {
        panic!("expected reconfigure control barrier");
    };
    assert!(receiver.reset_video(reconfigure_epoch));
    let mut frames = Vec::new();
    while let Ok(IpcFrame::Binary(bin)) = frame_reader.read_frame(&mut reader_io).await {
        if let Some(v) = receiver.video(&bin.payload).unwrap() {
            frames.push(v);
        }
    }
    writer_task.await.unwrap().expect("writer done");
    assert_eq!(frames.len(), 1);
    let idr = &frames[0];
    assert!(idr.reconfigured);
    assert!(idr.media.frame.random_access);
    assert_eq!(idr.media.frame.sequence, replacement_seq);
    assert_eq!(idr.media.scope.epoch, 1);
}

#[tokio::test]
async fn obsolete_agent_generation_rejected_and_cannot_clobber_active_generation() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let service_shutdown = CancellationToken::new();

    // Attach generation 2 first.
    let backend2 = MockAgentBackend::new();
    let cancel2 = CancellationToken::new();
    let (svc2, ag2) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend2),
        2,
        1,
        None,
        service_shutdown.clone(),
        cancel2.clone(),
    );
    wait_until(Duration::from_secs(2), || {
        hub.active_agent_info() == Some((2, 1))
    })
    .await;

    // Attempt to attach obsolete generation 1 — must be rejected without disturbing gen 2!
    let (svc_obsolete, _ag_obsolete) = tokio::io::duplex(64 * 1024);
    let err = hub
        .serve_agent_transport(svc_obsolete, 1, 1, service_shutdown.clone())
        .await
        .expect_err("obsolete generation 1 must be rejected");
    assert!(
        err.to_string().contains("obsolete"),
        "expected obsolete generation violation, got: {err}"
    );
    assert_eq!(
        hub.active_agent_info(),
        Some((2, 1)),
        "active generation 2 must remain intact after obsolete rejection"
    );

    cancel2.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), svc2).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ag2).await;
}

#[test]
fn strict_binary_validation_rejects_oversized_and_invalid_flags() {
    // Video: reconfigured=true with random_access=false must be rejected.
    let bad_reconf = AgentVideoFrame {
        stream_id: 1,
        frame: Frame {
            sequence: 1,
            capture_us: 100,
            random_access: false,
            data: vec![1, 2, 3],
        },
        reconfigured: true,
        reconfig_epoch: 1,
    };
    assert!(encode_video_frame_fragments(&bad_reconf).is_err());

    // Video: > MAX_VIDEO_FRAME_BYTES must be rejected on encode AND decode.
    let huge_video = AgentVideoFrame {
        stream_id: 1,
        frame: Frame {
            sequence: 1,
            capture_us: 100,
            random_access: true,
            data: vec![0u8; MAX_VIDEO_FRAME_BYTES + 1],
        },
        reconfigured: false,
        reconfig_epoch: 0,
    };
    assert!(encode_video_frame_fragments(&huge_video).is_err());

    // Craft raw fragment header with unknown flag bits (0x80).
    let mut bad_frag = vec![0u8; 41];
    bad_frag[24] = 0x80;
    assert!(decode_video_fragment(&bad_frag).is_err());

    // Audio: > MAX_AUDIO_FRAME_BYTES rejected.
    let huge_audio = AgentAudioFrame {
        stream_id: 1,
        frame: AudioFrame {
            seq: 1,
            timestamp_us: 0,
            flags: 0,
            payload: vec![0u8; crate::desktop_stream_wire::MAX_AUDIO_FRAME_BYTES + 1],
        },
    };
    assert!(encode_audio_frame(&huge_audio).is_err());

    // Audio: silence heartbeat flag (0x01) with non-empty payload rejected.
    let bad_silence = AgentAudioFrame {
        stream_id: 1,
        frame: AudioFrame {
            seq: 1,
            timestamp_us: 0,
            flags: 0x01,
            payload: vec![0xAA],
        },
    };
    assert!(encode_audio_frame(&bad_silence).is_err());

    // Audio: unknown flag bits (0x04) with non-empty payload rejected.
    let bad_audio_flags = AgentAudioFrame {
        stream_id: 1,
        frame: AudioFrame {
            seq: 1,
            timestamp_us: 0,
            flags: 0x04,
            payload: vec![0xAA],
        },
    };
    assert!(encode_audio_frame(&bad_audio_flags).is_err());
}

#[test]
fn host_mute_default_enabled_and_persisted_pref_honored() {
    let temp = tempfile::tempdir().expect("tempdir");
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    // Empty/unset data_dir must default to host_mute_enabled = true per stream spec.
    assert!(hub.load_host_mute_pref_from_data_dir(temp.path()));

    // Persisting host_mute_enabled = false via ViewerPrefsStore must be honored.
    let store = crate::desktop_stream::ViewerPrefsStore::open(temp.path().to_path_buf());
    store
        .set_host_mute_enabled(false)
        .expect("persist host mute false");
    assert!(!hub.load_host_mute_pref_from_data_dir(temp.path()));
}

#[tokio::test]
async fn user_companion_single_active_and_lease_bounds_enforced() {
    let leases = LeaseRegistry::new();
    let (_sess_tx, sess_rx) = watch::channel(Some(1u32));
    let shutdown = CancellationToken::new();
    let session_cancel = CancellationToken::new();

    // First UserCompanion connects and acquires the authoritative companion lease.
    let (srv1, mut cli1) = tokio::io::duplex(64 * 1024);
    let srv1_task = tokio::spawn(serve_ipc_connection(
        srv1,
        ConnectionServeConfig {
            role: PipeRole::UserCompanion,
            client: ValidatedPipeClient {
                pid: 4001,
                session_id: 1,
            },
            service_name: "MioCubeHostTest".to_owned(),
            leases: leases.clone(),
            active_session_rx: sess_rx.clone(),
            shutdown: shutdown.clone(),
            session_cancel: session_cancel.clone(),
            write_timeout: WRITE_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
        },
        || Some(1),
    ));
    let mut r1 = FrameReader::new();
    write_control_with_timeout(
        &mut cli1,
        &ControlMessage::Hello {
            role: PipeRole::UserCompanion,
            pid: 4001,
            session_id: 1,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    assert!(matches!(
        r1.read_frame(&mut cli1).await.unwrap(),
        IpcFrame::Control(ControlMessage::Welcome { .. })
    ));

    // Second concurrent UserCompanion in the same session MUST be rejected!
    let (srv2, mut cli2) = tokio::io::duplex(64 * 1024);
    let srv2_task = tokio::spawn(serve_ipc_connection(
        srv2,
        ConnectionServeConfig {
            role: PipeRole::UserCompanion,
            client: ValidatedPipeClient {
                pid: 4002,
                session_id: 1,
            },
            service_name: "MioCubeHostTest".to_owned(),
            leases: leases.clone(),
            active_session_rx: sess_rx.clone(),
            shutdown: shutdown.clone(),
            session_cancel: session_cancel.clone(),
            write_timeout: WRITE_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
        },
        || Some(1),
    ));
    write_control_with_timeout(
        &mut cli2,
        &ControlMessage::Hello {
            role: PipeRole::UserCompanion,
            pid: 4002,
            session_id: 1,
            protocol_version: IPC_VERSION,
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let srv2_res = tokio::time::timeout(Duration::from_secs(2), srv2_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        srv2_res.is_err(),
        "duplicate UserCompanion must be rejected"
    );

    // Zero peer key must be rejected on AcquireLease.
    write_control_with_timeout(
        &mut cli1,
        &ControlMessage::AcquireLease {
            lease: LeaseKind::StreamInputSuspension { peer: [0u8; 32] },
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let ack_zero = r1.read_frame(&mut cli1).await.unwrap();
    assert!(matches!(
        ack_zero,
        IpcFrame::Control(ControlMessage::LeaseAck {
            acquired: false,
            ..
        })
    ));

    // Fill up to MAX_LEASES_PER_CONNECTION (already holds 1 UserCompanion lease,
    // so MAX_LEASES_PER_CONNECTION - 1 StreamInputSuspension leases succeed, then next fails).
    for i in 0..(MAX_LEASES_PER_CONNECTION - 1) {
        let mut seed = [0u8; 32];
        seed[0] = (i as u8) + 1;
        let peer = *SigningKey::from_bytes(&seed).verifying_key().as_bytes();
        write_control_with_timeout(
            &mut cli1,
            &ControlMessage::AcquireLease {
                lease: LeaseKind::StreamInputSuspension { peer },
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let ack = r1.read_frame(&mut cli1).await.unwrap();
        assert!(matches!(
            ack,
            IpcFrame::Control(ControlMessage::LeaseAck { acquired: true, .. })
        ));
    }
    let overflow_peer = *SigningKey::from_bytes(&[99u8; 32])
        .verifying_key()
        .as_bytes();
    write_control_with_timeout(
        &mut cli1,
        &ControlMessage::AcquireLease {
            lease: LeaseKind::StreamInputSuspension {
                peer: overflow_peer,
            },
        },
        WRITE_TIMEOUT,
    )
    .await
    .unwrap();
    let ack_overflow = r1.read_frame(&mut cli1).await.unwrap();
    assert!(matches!(
        ack_overflow,
        IpcFrame::Control(ControlMessage::LeaseAck {
            acquired: false,
            ..
        })
    ));

    drop(cli1);
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv1_task).await;
}

// The encoder and restoration gates belong to a real OS thread, not to
// start_stream. Dropping every async observer must not pass either gate.
struct HeldCapture {
    open: std::sync::mpsc::Sender<bool>,
    restoring: oneshot::Receiver<()>,
    restore: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
    changed: Arc<AtomicBool>,
}

impl HeldCapture {
    fn spawn(
        slot: &Arc<Semaphore>,
        changed: Arc<AtomicBool>,
    ) -> io::Result<(Self, oneshot::Receiver<()>, CaptureDone)> {
        let (lease, done) = CaptureLease::acquire(slot)?;
        let (open, encoder) = std::sync::mpsc::channel();
        let (restore, resume) = std::sync::mpsc::channel();
        let (restoring_tx, restoring) = oneshot::channel();
        let (opened, ready) = oneshot::channel();
        let mode = changed.clone();
        let thread = std::thread::spawn(move || {
            lease.run(|| {
                assert!(
                    !mode.swap(true, Ordering::AcqRel),
                    "overlapping display owners"
                );
                let success = matches!(encoder.recv(), Ok(true));
                if success {
                    let _ = opened.send(());
                } else {
                    drop(opened);
                }
                let _ = restoring_tx.send(());
                let _ = resume.recv();
                assert!(mode.swap(false, Ordering::AcqRel));
                if success {
                    Ok(())
                } else {
                    Err(io::Error::other("encoder open failed"))
                }
            });
        });
        Ok((
            Self {
                open,
                restoring,
                restore,
                thread,
                changed,
            },
            ready,
            done,
        ))
    }

    fn finish(self) {
        self.restore.send(()).unwrap();
        self.thread.join().unwrap();
        assert!(!self.changed.load(Ordering::Acquire));
    }
}

struct PendingStart {
    req: AgentStreamStartRequest,
    worker: HeldCapture,
    cancel: CancellationToken,
    watching_capture: Arc<AtomicBool>,
    release_count: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq)]
enum RetirementCase {
    CancelStartup,
    AbortStartup,
    FailedReady,
    StopActive,
}

struct SlowStartBackend {
    starts: mpsc::UnboundedSender<PendingStart>,
    slot: Arc<Semaphore>,
    changed: Arc<AtomicBool>,
    case: RetirementCase,
}

impl AgentBackend for SlowStartBackend {
    fn snapshot(&self) -> AgentDesktopSnapshot {
        AgentDesktopSnapshot {
            interactive: true,
            monitors: vec![Rect::new(0, 0, 1920, 1080)],
            cursor: Point::new(0, 0),
            refresh_hz: Vec::new(),
        }
    }

    fn start_stream(
        &self,
        req: AgentStreamStartRequest,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>> {
        Box::pin(async move {
            let (worker, ready, done) = HeldCapture::spawn(&self.slot, self.changed.clone())?;
            let stream_id = req.stream_id;
            let codec = req.settings.codec;
            let events = AgentDesktopEvents::new(req.egress.clone());
            let cancel = req.cancel.child_token();
            let mut handle = MockStreamHandle::default();
            self.starts
                .send(PendingStart {
                    req,
                    worker,
                    cancel: cancel.clone(),
                    watching_capture: handle.watching_capture.clone(),
                    release_count: handle.release_count.clone(),
                    stopped: handle.stopped.clone(),
                })
                .map_err(|_| io::Error::other("test peer closed"))?;
            if stream_id == 41 && self.case == RetirementCase::AbortStartup {
                // A stuck adapter forces the outer five-second task abort.
                std::future::pending::<()>().await;
            }
            let ((), done) = await_capture_ready(&cancel, ready, done).await?;
            handle.done = Some(done);
            events.send_stream_ready(
                stream_id,
                VerifiedCapture::fixture(codec, 1920, 1080, Some("mediacodec-h264")),
                sample_topology(),
            );
            Ok(Box::new(handle) as Box<dyn AgentStreamHandle>)
        })
    }

    fn set_capture(&self, _enabled: bool) {}
    fn route(&self, _generation: u64, _dragging: bool, _events: AgentDesktopEvents) -> bool {
        false
    }
    fn receive_route(&self, _generation: u64, _events: AgentDesktopEvents) -> bool {
        false
    }
    fn resume_local(&self, _generation: u64) {}
    fn place(&self, point: Point) -> io::Result<Point> {
        Ok(point)
    }
    fn inject(&self, _input: Input) -> io::Result<Option<Point>> {
        Ok(None)
    }
    fn release(&self, _input: Input) -> io::Result<()> {
        Ok(())
    }
    fn release_all_inputs(&self) -> io::Result<()> {
        Ok(())
    }
    fn held_input(&self) -> HeldInput {
        HeldInput::default()
    }
    fn start_desktop_input_forwarding(
        &self,
        _events: AgentDesktopEvents,
        _cancel: CancellationToken,
    ) {
    }
}

struct SlowStartPeer {
    io: tokio::io::DuplexStream,
    reader: FrameReader,
    starts: mpsc::UnboundedReceiver<PendingStart>,
    agent: tokio::task::JoinHandle<io::Result<()>>,
}

impl SlowStartPeer {
    async fn connect(case: RetirementCase) -> Self {
        let (starts_tx, starts) = mpsc::unbounded_channel();
        let (io, reader, agent) = connect_raw_desktop_agent(Arc::new(SlowStartBackend {
            starts: starts_tx,
            slot: Arc::new(Semaphore::new(1)),
            changed: Arc::default(),
            case,
        }))
        .await;
        Self {
            io,
            reader,
            starts,
            agent,
        }
    }

    async fn expect_retiring(&mut self, expected: u64) {
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                match self.reader.read_frame(&mut self.io).await.unwrap() {
                    IpcFrame::Control(ControlMessage::StreamFailed { stream_id, message }) => {
                        assert_eq!(stream_id, expected);
                        assert!(message.contains("still retiring"), "{message}");
                        if stream_id == 41 {
                            assert!(message.contains("timed out"), "{message}");
                        }
                        break;
                    }
                    IpcFrame::Control(ControlMessage::StreamReady { stream_id, .. }) => {
                        panic!("stream {stream_id} became ready before restoration");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("retirement must not stall IPC");
    }

    async fn expect_ready(&mut self, expected: u64) {
        wait_for_agent_frame(&mut self.reader, &mut self.io, |frame| match frame {
            IpcFrame::Control(ControlMessage::StreamReady { stream_id, .. }) => {
                assert_eq!(stream_id, expected);
                true
            }
            IpcFrame::Control(ControlMessage::StreamFailed { message, .. }) => panic!("{message}"),
            _ => false,
        })
        .await;
    }

    async fn send(&mut self, msg: ControlMessage) {
        write_control_with_timeout(&mut self.io, &msg, WRITE_TIMEOUT)
            .await
            .unwrap();
    }

    async fn request_start(&mut self, stream_id: u64) {
        self.send(ControlMessage::StreamStart {
            stream_id,
            settings: StreamSettings::default(),
            host_mute_enabled: true,
        })
        .await;
    }

    async fn next_start(&mut self) -> PendingStart {
        tokio::time::timeout(Duration::from_secs(2), self.starts.recv())
            .await
            .expect("backend entered start_stream")
            .unwrap()
    }
}

fn accepts_test_video(req: &AgentStreamStartRequest) -> bool {
    AgentDesktopEvents::new(req.egress.clone()).send_video_frame(
        req.stream_id,
        &Frame {
            sequence: 1,
            capture_us: 0,
            random_access: true,
            data: vec![1],
        },
        false,
        0,
    )
}

#[tokio::test]
async fn standalone_stop_keeps_the_display_until_worker_restoration() {
    let slot = Arc::new(Semaphore::new(1));
    let (worker, ready, done) = HeldCapture::spawn(&slot, Arc::default()).unwrap();
    let cancel = CancellationToken::new();
    worker.open.send(true).unwrap();
    let ((), done) = await_capture_ready(&cancel, ready, done).await.unwrap();
    cancel.cancel();
    tokio::time::pause();
    let error = wait_for_capture_retirement(done).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("still retiring"));
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::resume();
    assert!(worker.changed.load(Ordering::Acquire));
    assert!(
        matches!(CaptureLease::acquire(&slot), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
    );
    let changed = worker.changed.clone();
    worker.finish();
    let (next, ready, done) = HeldCapture::spawn(&slot, changed).unwrap();
    next.open.send(true).unwrap();
    let ((), done) = await_capture_ready(&CancellationToken::new(), ready, done)
        .await
        .unwrap();
    next.finish();
    wait_for_capture_retirement(done).await.unwrap();
}

#[tokio::test]
async fn cancelled_encoder_open_fences_replacement() {
    check_delayed_retirement(RetirementCase::CancelStartup).await;
}

#[tokio::test]
async fn aborted_start_task_cannot_release_capture() {
    check_delayed_retirement(RetirementCase::AbortStartup).await;
}

#[tokio::test]
async fn failed_readiness_fences_replacement_during_restore() {
    check_delayed_retirement(RetirementCase::FailedReady).await;
}

#[tokio::test]
async fn active_stop_releases_input_before_delayed_capture_retirement() {
    check_delayed_retirement(RetirementCase::StopActive).await;
}

async fn check_delayed_retirement(case: RetirementCase) {
    let mut peer = SlowStartPeer::connect(case).await;
    peer.request_start(41).await;
    let mut old = peer.next_start().await;
    wait_until(Duration::from_secs(2), || {
        old.worker.changed.load(Ordering::Acquire)
    })
    .await;
    match case {
        RetirementCase::FailedReady => {
            old.worker.open.send(false).unwrap();
            tokio::time::timeout(Duration::from_secs(2), old.cancel.cancelled())
                .await
                .expect("failed readiness started retirement");
        }
        RetirementCase::StopActive => {
            old.worker.open.send(true).unwrap();
            peer.expect_ready(41).await;
            wait_until(Duration::from_secs(2), || {
                old.watching_capture.load(Ordering::Acquire)
            })
            .await;
        }
        _ => {}
    }

    // Only advance the async deadlines. The OS worker is still blocked in
    // encoder open or restore even after the startup task has disappeared.
    tokio::time::pause();
    if case == RetirementCase::FailedReady {
        peer.expect_retiring(41).await;
    } else {
        peer.send(ControlMessage::StreamStop { stream_id: 41 })
            .await;
    }
    if case != RetirementCase::FailedReady {
        peer.send(ControlMessage::Ping { seq: 988 }).await;
        tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                if matches!(
                    peer.reader.read_frame(&mut peer.io).await.unwrap(),
                    IpcFrame::Control(ControlMessage::Pong { seq: 988 })
                ) {
                    break;
                }
            }
        })
        .await
        .expect("Stop must not block unrelated commands");
    }
    peer.request_start(42).await;
    if case != RetirementCase::FailedReady {
        peer.expect_retiring(41).await;
    }
    peer.expect_retiring(42).await;
    assert!(old.req.cancel.is_cancelled());
    assert!(!accepts_test_video(&old.req));
    if case == RetirementCase::StopActive {
        assert_eq!(old.release_count.load(Ordering::Acquire), 1);
    }
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::resume();

    if matches!(
        case,
        RetirementCase::CancelStartup | RetirementCase::AbortStartup
    ) {
        old.worker.open.send(true).unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), &mut old.worker.restoring)
        .await
        .expect("encoder returned, restoration pending")
        .unwrap();
    peer.request_start(42).await;
    peer.expect_retiring(42).await;
    assert!(peer.starts.try_recv().is_err(), "B acquired the display");
    assert!(old.worker.changed.load(Ordering::Acquire));
    old.worker.finish();
    peer.request_start(42).await;
    let new = peer.next_start().await;
    assert_eq!(new.req.stream_id, 42);
    assert!(!accepts_test_video(&old.req));

    let settings = StreamSettings {
        target_fps: TargetFps::Fps120,
        ..StreamSettings::default()
    };
    let sample = TransportSample {
        rtt_ms: Some(19),
        packet_loss_delta: 2,
        route: Some(MemberPathKind::Direct),
        path_id: Some(8),
    };
    peer.send(ControlMessage::StreamUpdateSettings {
        stream_id: 42,
        settings,
    })
    .await;
    peer.send(ControlMessage::StreamRequestKeyframe {
        stream_id: 42,
        reason: KeyframeReason::Explicit,
    })
    .await;
    peer.send(ControlMessage::StreamTelemetry {
        stream_id: 42,
        rtt_ms: sample.rtt_ms,
        packet_loss_delta: sample.packet_loss_delta,
        route: sample.route,
        path_id: sample.path_id,
        backlog_resets: 3,
    })
    .await;
    peer.send(ControlMessage::StreamStop { stream_id: 41 })
        .await;
    peer.send(ControlMessage::StreamAudioEnabled {
        stream_id: 42,
        enabled: false,
    })
    .await;
    // The last write reached the still-starting backend before it returned its handle.
    wait_until(Duration::from_secs(2), || {
        !new.req.audio_enabled.load(Ordering::Acquire)
    })
    .await;
    new.worker.open.send(true).unwrap();
    peer.expect_ready(42).await;
    wait_until(Duration::from_secs(2), || {
        new.watching_capture.load(Ordering::Acquire)
    })
    .await;
    assert!(accepts_test_video(&new.req));
    wait_for_agent_frame(&mut peer.reader, &mut peer.io, |frame| {
        let IpcFrame::Binary(bin) = frame else {
            return false;
        };
        if bin.channel != BinaryChannelKind::VideoFrame {
            return false;
        }
        let video = decode_video_frame(&bin.payload).unwrap();
        assert_eq!(video.stream_id, 42);
        assert_eq!(video.frame.data, vec![1]);
        true
    })
    .await;
    // Stale control must not overwrite the audio setting after promotion.
    peer.send(ControlMessage::StreamAudioEnabled {
        stream_id: 41,
        enabled: true,
    })
    .await;
    peer.send(ControlMessage::StreamInputRelease {
        stream_id: 42,
        input_generation: 2,
    })
    .await;
    wait_until(Duration::from_secs(2), || {
        new.release_count.load(Ordering::Acquire) == 1
    })
    .await;
    assert_eq!(*new.req.settings_rx.borrow(), settings);
    assert!(new.req.keyframe_requested.load(Ordering::Acquire));
    assert_eq!(*new.req.telemetry_rx.borrow(), sample);
    assert_eq!(new.req.media_backlog_resets.load(Ordering::Acquire), 3);
    assert!(!new.req.audio_enabled.load(Ordering::Acquire));

    tokio::io::AsyncWriteExt::shutdown(&mut peer.io)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), new.cancel.cancelled())
        .await
        .expect("disconnect cancelled capture");
    new.worker.finish();
    tokio::time::timeout(Duration::from_secs(2), peer.agent)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(new.stopped.load(Ordering::Acquire));
    assert_eq!(new.release_count.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn desktop_release_escape_tap_preserves_down_true_and_allows_subsequent_inject() {
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let backend = MockAgentBackend::new();
    let service_shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();

    let (service_task, agent_task) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        Arc::clone(&backend),
        1,
        1,
        None,
        service_shutdown.clone(),
        agent_cancel.clone(),
    );

    let host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || host.interactive()).await;

    let esc_down = Input::Key {
        key: hid_key(0x29),
        down: true,
    };
    let esc_up = Input::Key {
        key: hid_key(0x29),
        down: false,
    };
    host.release(esc_down);
    host.release(esc_up);

    wait_until(Duration::from_secs(2), || {
        backend.released.lock().unwrap().len() >= 2
    })
    .await;
    assert_eq!(
        *backend.released.lock().unwrap(),
        vec![esc_down, esc_up],
        "DesktopRelease must preserve Escape down=true + down=false across IPC"
    );

    // Subsequent inject after release must still be accepted (focus_generation stays synced).
    let key_b = Input::Key {
        key: hid_key(0x05),
        down: true,
    };
    host.inject(key_b).expect("inject after release");
    wait_until(Duration::from_secs(2), || {
        backend.injected.lock().unwrap().contains(&key_b)
    })
    .await;

    agent_cancel.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), service_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_input_wouldblock_isolates_to_stream_without_disconnecting_agent_ipc() {
    struct WouldBlockStreamHandle {
        attempts: Arc<AtomicUsize>,
    }

    impl AgentStreamHandle for WouldBlockStreamHandle {
        fn apply_viewer_event(&mut self, _event: ViewerEvent) -> io::Result<()> {
            self.attempts.fetch_add(1, Ordering::AcqRel);
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stream input queue full",
            ))
        }

        fn release_inputs(&mut self, _: Option<u64>) -> io::Result<()> {
            Ok(())
        }

        fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct WouldBlockBackend {
        attempts: Arc<AtomicUsize>,
        placed: Arc<Mutex<Vec<Point>>>,
    }

    impl AgentBackend for WouldBlockBackend {
        fn snapshot(&self) -> AgentDesktopSnapshot {
            AgentDesktopSnapshot {
                interactive: true,
                monitors: vec![Rect::new(0, 0, 1920, 1080)],
                cursor: Point::new(0, 0),
                refresh_hz: Vec::new(),
            }
        }

        fn start_stream(
            &self,
            req: AgentStreamStartRequest,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn AgentStreamHandle>>> + Send + '_>>
        {
            let attempts = Arc::clone(&self.attempts);
            Box::pin(async move {
                let events = AgentDesktopEvents::new(req.egress);
                events.send_stream_ready(
                    req.stream_id,
                    VerifiedCapture::fixture(req.settings.codec, 1920, 1080, None),
                    sample_topology(),
                );
                Ok(Box::new(WouldBlockStreamHandle { attempts }) as Box<dyn AgentStreamHandle>)
            })
        }

        fn set_capture(&self, _enabled: bool) {}
        fn route(&self, _generation: u64, _dragging: bool, _events: AgentDesktopEvents) -> bool {
            false
        }
        fn receive_route(&self, _generation: u64, _events: AgentDesktopEvents) -> bool {
            false
        }
        fn resume_local(&self, _generation: u64) {}
        fn place(&self, point: Point) -> io::Result<Point> {
            self.placed.lock().unwrap().push(point);
            Ok(point)
        }
        fn inject(&self, _input: Input) -> io::Result<Option<Point>> {
            Ok(None)
        }
        fn release(&self, _input: Input) -> io::Result<()> {
            Ok(())
        }
        fn release_all_inputs(&self) -> io::Result<()> {
            Ok(())
        }
        fn held_input(&self) -> HeldInput {
            HeldInput::default()
        }
        fn start_desktop_input_forwarding(
            &self,
            _events: AgentDesktopEvents,
            _cancel: CancellationToken,
        ) {
        }
    }

    let attempts = Arc::new(AtomicUsize::new(0));
    let placed = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(WouldBlockBackend {
        attempts: Arc::clone(&attempts),
        placed: Arc::clone(&placed),
    });
    let hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let service_shutdown = CancellationToken::new();
    let agent_cancel = CancellationToken::new();

    let (service_task, agent_task) = spawn_duplex_agent_pair(
        Arc::clone(&hub),
        backend,
        1,
        1,
        None,
        service_shutdown.clone(),
        agent_cancel.clone(),
    );

    let host = hub.desktop_input_host();
    wait_until(Duration::from_secs(2), || host.interactive()).await;

    let stream = hub
        .open_test_stream(Codec::H264, StreamSettings::default())
        .await
        .expect("open test stream");
    assert!(stream.send_viewer_event(ViewerEvent::Key {
        usage: 0x04,
        down: true,
    }));
    wait_until(Duration::from_secs(2), || {
        attempts.load(Ordering::Acquire) >= 1
    })
    .await;

    // Agent IPC session and DesktopInput MUST remain connected and operational!
    let target = Point::new(320, 240);
    host.place(target)
        .expect("DesktopInput place after WouldBlock");
    wait_until(Duration::from_secs(2), || {
        placed.lock().unwrap().contains(&target)
    })
    .await;
    assert_eq!(hub.active_agent_info(), Some((1, 1)));

    drop(stream);
    agent_cancel.cancel();
    service_shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), service_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
}
