//! A projection belongs to one admitted connection, never to the node or a peer.
#[cfg(any(test, feature = "host-runtime"))]
use miocube_types::desktop_stream::InputCapabilities;

#[cfg(any(test, feature = "host-runtime"))]
const DENIED: &str = "本机用户已拒绝屏幕共享授权。";

#[cfg(any(test, feature = "host-runtime"))]
#[derive(Default)]
struct Lease<T> {
    generation: i64,
    approved: bool,
    active: Option<T>,
}

#[cfg(any(test, feature = "host-runtime"))]
impl<T> Lease<T> {
    fn replace(&mut self, value: T) -> (i64, Option<T>) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("projection generation");
        self.approved = false;
        (self.generation, self.active.replace(value))
    }

    fn current(&mut self, generation: i64) -> Option<&mut T> {
        (self.generation == generation)
            .then_some(&mut self.active)
            .and_then(Option::as_mut)
    }

    fn release(&mut self, generation: i64) -> Option<T> {
        self.current(generation)?;
        self.approved = false;
        self.active.take()
    }

    fn authorized(&mut self, generation: i64) -> Option<&mut T> {
        if !self.approved {
            return None;
        }
        self.current(generation)
    }

    fn consent(&mut self, generation: i64, granted: bool) -> Result<bool, (T, &'static str)> {
        if self.approved || self.current(generation).is_none() {
            return Ok(false);
        }
        if !granted {
            return Err((self.release(generation).unwrap(), DENIED));
        }
        self.approved = true;
        Ok(true)
    }
}

#[cfg(any(test, feature = "host-runtime"))]
fn capabilities(authorized: bool) -> InputCapabilities {
    if !authorized {
        // The frozen v3 type spells the empty capability set Default.
        return InputCapabilities::default();
    }
    InputCapabilities {
        absolute_pointer: true,
        keyboard: true,
        native_touch: true,
        max_contacts: 10,
        relative_pointer: true,
        extended_mouse_buttons: true,
        horizontal_scroll: true,
        text_commit: true,
        sas: false,
    }
}

#[cfg(all(target_os = "android", feature = "host-runtime"))]
pub(crate) use host::*;

#[cfg(all(target_os = "android", feature = "host-runtime"))]
mod host {
    use super::*;
    use crate::android_bridge as bridge;
    use miocube_native::desktop_stream::{
        AudioCaptureKind, AudioFrame, AudioHostState, Codec, DesktopStreamHost, Frame, HostSession,
        HostStreamItem, Rotation, StreamSettings, TargetFps, VerifiedCapture, VideoCaptureKind,
    };
    use std::{
        future::Future,
        io,
        pin::Pin,
        sync::{Mutex, MutexGuard, atomic::Ordering},
        time::Duration,
    };
    use tokio::sync::{mpsc, oneshot, watch};

    struct Capture {
        ready: Option<oneshot::Sender<VerifiedCapture>>,
        stopped: oneshot::Sender<String>,
        geometry: Option<VerifiedCapture>,
        video: mpsc::Sender<io::Result<HostStreamItem>>,
        audio: mpsc::Sender<AudioFrame>,
        audible: watch::Sender<bool>,
        control: InputCapabilities,
        input_lost: bool,
        pending_epoch: Option<u64>,
        sequence: u64,
    }

    static HOST: Mutex<Lease<Capture>> = Mutex::new(Lease {
        generation: 0,
        approved: false,
        active: None,
    });

    fn lease() -> MutexGuard<'static, Lease<Capture>> {
        HOST.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn status() -> (Option<i64>, &'static str) {
        let slot = lease();
        let detail = match slot.active.as_ref() {
            None => return (None, "未授权 · 每次共享都需本机确认"),
            Some(c) if c.ready.is_some() => "等待本机确认或开始采集…",
            Some(c) if c.control != InputCapabilities::default() => "共享中 · Shizuku 增强控制模式",
            Some(_) => "共享中 · 仅观看模式",
        };
        (Some(slot.generation), detail)
    }

    pub(crate) fn is_current(id: i64) -> bool {
        lease().current(id).is_some()
    }

    pub(crate) fn busy() -> bool {
        lease().active.is_some()
    }

    pub(crate) fn consent(id: i64, granted: bool) -> bool {
        match lease().consent(id, granted) {
            Ok(current) => current,
            Err((c, message)) => {
                let _ = c.stopped.send(message.into());
                false
            }
        }
    }

    pub(crate) fn stopped(id: i64, message: String) {
        if let Some(c) = lease().release(id) {
            let _ = c.stopped.send(message);
        }
    }

    pub(crate) fn stop_active() {
        let id = lease().generation;
        stop_session(id);
    }

    pub(crate) fn stop_session(id: i64) {
        if is_current(id) {
            stopped(id, "本机已停止共享。".into());
            bridge::stop_projection(id);
        }
    }

    pub(crate) fn input_lost(id: i64) {
        if let Some(c) = lease().current(id) {
            c.input_lost = true;
            c.control = InputCapabilities::default();
        }
    }

    pub(crate) fn audio_state(id: i64, active: bool) {
        if let Some(c) = lease().authorized(id) {
            c.audible.send_replace(active);
        }
    }

    pub(crate) fn audio(id: i64, seq: u32, pts: u64, data: Vec<u8>) -> bool {
        lease()
            .authorized(id)
            .is_some_and(|c| c.audio.try_send(AudioFrame::opus(seq, pts, data)).is_ok())
    }

    pub(crate) fn geometry(id: i64, format: [i32; 5], encoder: String) -> bool {
        let [codec, w, h, fps, rotation] = format;
        let codec = match codec {
            1 => Codec::H264,
            2 => Codec::Hevc,
            _ => return false,
        };
        let rotation = match rotation {
            0 => Rotation::R0,
            1 => Rotation::R90,
            2 => Rotation::R180,
            3 => Rotation::R270,
            _ => return false,
        };
        let Some(fps) = TargetFps::from_u16(fps as u16) else {
            return false;
        };
        let Ok(next) = VerifiedCapture::android(
            codec,
            w as u32,
            h as u32,
            fps,
            VideoCaptureKind::MediaProjection,
            rotation,
            Some(encoder),
        ) else {
            return false;
        };
        let mut slot = lease();
        let Some(c) = slot.authorized(id) else {
            return false;
        };
        c.geometry = Some(next);
        true
    }

    fn epoch_switched(id: i64, sequence: u64) {
        if let Some(c) = lease().current(id)
            && c.pending_epoch == Some(sequence)
        {
            c.pending_epoch = None;
        }
    }

    pub(crate) fn video(id: i64, pts: u64, key: bool, data: Vec<u8>) -> bool {
        let mut slot = lease();
        let Some(c) = slot.authorized(id) else {
            return false;
        };
        c.sequence += 1;
        if c.geometry.is_some() && !key {
            return false;
        }
        let Ok(permit) = c.video.try_reserve() else {
            return false;
        };
        let frame = Frame {
            sequence: c.sequence,
            capture_us: pts,
            random_access: key,
            data,
        };
        let item = match c.geometry.take() {
            Some(capture) => {
                let sequence = c.sequence;
                c.pending_epoch = Some(sequence);
                if let Some(ready) = c.ready.take() {
                    let _ = ready.send(capture.clone());
                }
                HostStreamItem::Reconfigured {
                    capture,
                    first_frame: frame,
                    topology: None,
                    on_epoch_switch: Some(Box::new(move || epoch_switched(id, sequence))),
                }
            }
            None if c.ready.is_none() => HostStreamItem::Frame(frame),
            None => return false,
        };
        permit.send(Ok(item));
        true
    }

    struct Projection(i64);

    impl Drop for Projection {
        fn drop(&mut self) {
            lease().release(self.0);
            bridge::stop_projection(self.0);
        }
    }

    pub(crate) struct AndroidDesktopStreamHost;

    impl DesktopStreamHost for AndroidDesktopStreamHost {
        fn serve(
            &self,
            session: HostSession,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
            Box::pin(serve(session))
        }
    }

    fn plan(settings: StreamSettings) -> [i32; 5] {
        let (w, h) = settings.resolution_cap.max_dimensions();
        [
            settings.codec as i32,
            w as i32,
            h as i32,
            settings.target_fps.as_u32() as i32,
            settings.max_bitrate.cap_kbps().unwrap_or(10_000) as i32 * 1000,
        ]
    }

    async fn serve(mut session: HostSession) -> io::Result<()> {
        let mask = bridge::projection_codecs().map_err(io::Error::other)?;
        let codecs: Vec<_> = [Codec::Hevc, Codec::H264]
            .into_iter()
            .filter(|codec| mask & (*codec as i32) != 0)
            .collect();
        session.select_codec(&codecs)?;
        let offer = session.offer();
        let inputs = offer.inputs;
        let opus = offer.opus_48k_stereo;
        let settings = session.initial_settings();
        let cancel = session.cancellation();
        let (video, frames) = mpsc::channel(3);
        let (audio, mut packets) = mpsc::channel(4);
        let (audible, mut sound) = watch::channel(false);
        let (ready, initial) = oneshot::channel();
        let (stopped, mut stop) = oneshot::channel();
        let (id, previous) = lease().replace(Capture {
            ready: Some(ready),
            stopped,
            geometry: None,
            video,
            audio,
            audible,
            control: InputCapabilities::default(),
            input_lost: false,
            pending_epoch: None,
            sequence: 0,
        });
        if let Some(old) = previous {
            let _ = old.stopped.send("共享已被新会话接替。".into());
        }
        let _projection = Projection(id);
        bridge::start_projection(id, plan(settings), opus && settings.audio_enabled)
            .map_err(io::Error::other)?;
        let reason = |msg: Result<String, _>| {
            io::Error::other(msg.unwrap_or_else(|_| "屏幕共享已结束。".into()))
        };
        let capture = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            msg = &mut stop => return Err(reason(msg)),
            result = initial => result.map_err(|_| io::Error::other("屏幕采集已取消。"))?,
            _ = tokio::time::sleep(Duration::from_millis(7500)) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "屏幕共享授权或启动超时，请在本机确认后重试。"));
            }
        };
        let authorized = bridge::projection_control(id);
        {
            let mut slot = lease();
            let Some(c) = slot.current(id) else {
                return Ok(());
            };
            c.control = inputs.intersection(capabilities(authorized && !c.input_lost));
            session.set_input_capabilities(c.control);
        }
        let state = |active| {
            if active {
                AudioHostState::AndroidPlaybackCapture
            } else {
                AudioHostState::Unavailable
            }
        };
        let active = *sound.borrow_and_update();
        session.set_audio_capture(if active {
            AudioCaptureKind::AndroidPlaybackCapture
        } else {
            AudioCaptureKind::None
        });
        session.set_initial_audio_state(state(active), false);
        let mut sender = session.audio_sender();
        let mut updates = session.settings_updates();
        let request = session.keyframe_request();
        let stream = session.serve_capture(capture, frames, None, move |event| {
            let allowed = lease().current(id).is_some_and(|c| {
                c.control != InputCapabilities::default()
                    && c.control.allows(&event)
                    && c.geometry.is_none()
                    && c.pending_epoch.is_none()
            });
            if allowed {
                let json = serde_json::to_string(&event)?;
                if !bridge::projection_input(id, &json) {
                    input_lost(id);
                }
            }
            Ok(())
        });
        tokio::pin!(stream);
        // AudioState can wait for HostReady. Keep polling the video handshake
        // and cancellation even if playback is revoked during that wait.
        let playback = async move {
            loop {
                tokio::select! {
                    Ok(()) = sound.changed() => {
                        let active = *sound.borrow_and_update();
                        let _ = sender.update_host_state(state(active), false).await;
                    }
                    Some(frame) = packets.recv() => {
                        let _ = sender.enqueue_frame(frame);
                    }
                    else => break,
                }
            }
        };
        tokio::pin!(playback);
        let mut tick = tokio::time::interval(Duration::from_millis(16));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut stream => return result,
                _ = cancel.cancelled() => return Ok(()),
                msg = &mut stop => return Err(reason(msg)),
                Ok(()) = updates.changed() => {
                    let next = *updates.borrow_and_update();
                    if codecs.contains(&next.codec) {
                        bridge::update_projection(id, plan(next), opus && next.audio_enabled)
                            .map_err(io::Error::other)?;
                    }
                }
                _ = tick.tick() => {
                    if request.swap(false, Ordering::AcqRel) {
                        bridge::projection_keyframe(id).map_err(io::Error::other)?;
                    }
                }
                _ = &mut playback => return Err(reason(stop.await)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_fences_late_consent_and_cleanup() {
        let mut slot = Lease::default();
        let (old, _) = slot.replace(1);
        assert!(slot.authorized(old).is_none());
        assert_eq!(slot.consent(old, true), Ok(true));
        assert_eq!(slot.consent(old, true), Ok(false));
        assert_eq!(slot.authorized(old).copied(), Some(1));
        let (new, retired) = slot.replace(2);
        assert_eq!(retired, Some(1));
        assert_eq!(slot.consent(old, false), Ok(false));
        assert_eq!(slot.consent(old, true), Ok(false));
        assert!(slot.authorized(new).is_none());
        assert_eq!(slot.release(old), None);
        assert_eq!(slot.current(new).copied(), Some(2));
    }

    #[test]
    fn watch_only_without_authorized_binder() {
        assert_eq!(capabilities(false), InputCapabilities::default());
        assert!(capabilities(true).native_touch);
        assert!(!capabilities(true).sas);
    }

    #[test]
    fn denial_is_terminal_and_explicit() {
        let mut slot = Lease::default();
        let (id, _) = slot.replace(());
        assert_eq!(
            slot.consent(id, false),
            Err(((), "本机用户已拒绝屏幕共享授权。"))
        );
        assert_eq!(slot.consent(id, true), Ok(false));
    }

    #[test]
    fn close_drops_capture_exactly_once() {
        let mut slot = Lease::default();
        let (id, _) = slot.replace(String::from("display"));
        assert_eq!(slot.consent(id, true), Ok(true));
        assert_eq!(slot.release(id).as_deref(), Some("display"));
        assert_eq!(slot.release(id), None);
        assert!(slot.active.is_none());
    }
}
