use std::{io, path::Path, sync::Arc};

use iroh::EndpointAddr;
use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, HardwareSessionInfo, HwBackend, HwDecoder,
    HwEncoder, HwPresenter, HwZeroCopyDecoder, desktop_switch::DesktopSwitchPolicy,
};
use tokio::sync::{mpsc, watch};

use crate::{
    native_client::{ClientError, NativeClient},
    windows_service::user_bridge::UserControlClient,
};

use super::{
    Codec, DesktopStreamHost, Frame, PlaybackStatus, PresentedPicture, SasDispatcher, StreamIssue,
    ViewerCommand, WindowsCaptureHost, WindowsVideoDecoder, WindowsVideoEncoder,
    WindowsVideoPresenter, WindowsZeroCopyDecoder,
    viewer_prefs::ViewerPrefsStore,
    windows_player::{
        DecodedPicture, play_product, play_product_via_service_pipe, play_windows_view_with_audio,
    },
    windows_view::BgraFrame,
};

/// Optional configuration for constructing a [`WindowsCaptureHost`] in either
/// standalone mode or Session 0 Host Service / Session N Desktop Agent mode.
///
/// Defaults to [`DesktopSwitchPolicy::standalone()`]; Session N service agents
/// opt into [`DesktopSwitchPolicy::service_agent()`] explicitly.
#[derive(Clone)]
pub struct CaptureHostOptions {
    pub host_mute_rx: Option<watch::Receiver<bool>>,
    pub desktop_policy: DesktopSwitchPolicy,
    pub audio_exclude_pid_rx: Option<watch::Receiver<Option<u32>>>,
    pub sas_dispatcher: Option<Arc<dyn SasDispatcher>>,
}

impl Default for CaptureHostOptions {
    fn default() -> Self {
        Self {
            host_mute_rx: None,
            desktop_policy: DesktopSwitchPolicy::standalone(),
            audio_exclude_pid_rx: None,
            sas_dispatcher: None,
        }
    }
}

/// Open the one in-process Windows hardware runtime used by desktop streaming.
#[derive(Clone)]
pub struct WindowsMedia(Arc<HwBackend>);

impl WindowsMedia {
    pub fn load(runtime: &Path) -> io::Result<Self> {
        Ok(Self(Arc::new(HwBackend::load(runtime)?)))
    }

    /// The installed Windows app and its versioned bridge share a directory
    /// boundary; nothing is loaded from the working directory or PATH.
    pub fn installed() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let directory = exe
            .parent()
            .ok_or_else(|| io::Error::other("missing app directory"))?;
        Self::load(&directory.join("media-runtime")).map_err(|error| {
            eprintln!("Windows desktop media runtime could not load: {error}");
            io::Error::new(
                io::ErrorKind::Unsupported,
                super::RemoteIssue(
                    StreamIssue::Hardware,
                    "MioCube Windows hardware media runtime is unavailable",
                ),
            )
        })
    }

    pub fn backend(&self) -> Arc<HwBackend> {
        Arc::clone(&self.0)
    }

    pub async fn run_viewer(
        &self,
        client: &NativeClient,
        peer: iroh::EndpointId,
        prefs_store: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
    ) -> Result<(), ClientError> {
        let backend = self.0.clone();
        let audio_backend = self.0.clone();
        play_product(
            client,
            EndpointAddr::new(peer),
            prefs_store,
            stop,
            status,
            audio_backend,
            None,
            move |hwnd, width, height| backend.open_presenter(hwnd, width, height),
        )
        .await
    }

    pub async fn run_viewer_with_commands(
        &self,
        client: &NativeClient,
        peer: iroh::EndpointId,
        prefs_store: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
        commands: mpsc::UnboundedReceiver<ViewerCommand>,
    ) -> Result<(), ClientError> {
        let backend = self.0.clone();
        let audio_backend = self.0.clone();
        play_product(
            client,
            EndpointAddr::new(peer),
            prefs_store,
            stop,
            status,
            audio_backend,
            Some(commands),
            move |hwnd, width, height| backend.open_presenter(hwnd, width, height),
        )
        .await
    }

    pub async fn run_viewer_via_service_pipe_with_commands(
        &self,
        pipe_name: &str,
        control: &UserControlClient,
        peer: iroh::EndpointId,
        prefs_store: ViewerPrefsStore,
        stop: watch::Receiver<bool>,
        status: PlaybackStatus,
        commands: mpsc::UnboundedReceiver<ViewerCommand>,
    ) -> Result<(), ClientError> {
        let backend = self.0.clone();
        let audio_backend = self.0.clone();
        play_product_via_service_pipe(
            pipe_name,
            control,
            EndpointAddr::new(peer),
            prefs_store,
            stop,
            status,
            audio_backend,
            Some(commands),
            move |hwnd, width, height| backend.open_presenter(hwnd, width, height),
        )
        .await
    }

    /// `display_restore` is the data directory that persists the original host
    /// display mode (`desktop-stream-display-restore.json`) while `跟随观看端` is active.
    pub fn capture_host(
        &self,
        evidence: Option<&Path>,
        display_restore: &Path,
    ) -> io::Result<Arc<dyn DesktopStreamHost>> {
        self.capture_host_with_options(evidence, display_restore, CaptureHostOptions::default())
    }

    /// Same as [`Self::capture_host`], plus a live `host_mute_enabled` watch
    /// channel so toggling `被观看时自动静音本机扬声器` takes effect immediately
    /// without restarting the active stream.
    pub fn capture_host_with_mute(
        &self,
        evidence: Option<&Path>,
        display_restore: &Path,
        host_mute_rx: watch::Receiver<bool>,
    ) -> io::Result<Arc<dyn DesktopStreamHost>> {
        self.capture_host_with_options(
            evidence,
            display_restore,
            CaptureHostOptions {
                host_mute_rx: Some(host_mute_rx),
                ..CaptureHostOptions::default()
            },
        )
    }

    /// Full capture host constructor supporting desktop-switching policy,
    /// companion audio PID exclusion, and a custom SAS (`Ctrl+Alt+Del`) dispatcher.
    pub fn capture_host_with_options(
        &self,
        evidence: Option<&Path>,
        display_restore: &Path,
        options: CaptureHostOptions,
    ) -> io::Result<Arc<dyn DesktopStreamHost>> {
        let audio_backend = self.0.clone();
        let factory = |local_only: bool| {
            let backend = self.0.clone();
            move |capture: &DesktopCapture, parameters| {
                if local_only {
                    backend.open_same_adapter_encoder(capture, parameters)
                } else {
                    backend.open_encoder(capture, parameters)
                }
            }
        };
        let mut host = WindowsCaptureHost::new(factory(false))
            .with_local_encoder(factory(true))
            .with_display_restore(display_restore)
            .with_audio_backend(audio_backend)
            .with_desktop_policy(options.desktop_policy);
        if let Some(rx) = options.host_mute_rx {
            host = host.with_host_mute_enabled(rx);
        }
        if let Some(rx) = options.audio_exclude_pid_rx {
            host = host.with_audio_exclude_pid(rx);
        }
        if let Some(sas) = options.sas_dispatcher {
            host = host.with_sas_dispatcher(sas);
        }
        if let Some(directory) = evidence {
            host = host.record_to(directory)?;
        }
        Ok(Arc::new(host))
    }

    pub async fn watch(
        &self,
        client: &NativeClient,
        sender: EndpointAddr,
        codec: Codec,
        evidence: Option<&Path>,
    ) -> Result<(), ClientError> {
        let backend = self.0.clone();
        let audio_backend = self.0.clone();
        play_windows_view_with_audio(
            client,
            sender,
            codec,
            "MioCube — Desktop Stream",
            evidence,
            audio_backend,
            move |hwnd, width, height| backend.open_presenter(hwnd, width, height),
        )
        .await
    }
}

pub(super) fn media_codec(codec: Codec) -> miocube_windows_media::Codec {
    match codec {
        Codec::H264 => miocube_windows_media::Codec::H264,
        Codec::Hevc => miocube_windows_media::Codec::Hevc,
        Codec::Av1 => miocube_windows_media::Codec::Av1,
    }
}

pub(super) fn stream_codec(codec: miocube_windows_media::Codec) -> Codec {
    match codec {
        miocube_windows_media::Codec::H264 => Codec::H264,
        miocube_windows_media::Codec::Hevc => Codec::Hevc,
        miocube_windows_media::Codec::Av1 => Codec::Av1,
    }
}

impl WindowsVideoEncoder for HwEncoder {
    fn hardware_session(&self) -> &HardwareSessionInfo {
        self.info()
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_random_access: bool,
    ) -> io::Result<Vec<BackendPacket>> {
        HwEncoder::encode(self, frame, pts_ms, force_random_access)
    }

    fn begin_encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force: bool,
    ) -> io::Result<Option<Vec<BackendPacket>>> {
        HwEncoder::begin_encode(self, frame, pts_ms, force)
    }

    fn poll_encode(&mut self) -> io::Result<Option<Vec<BackendPacket>>> {
        HwEncoder::poll_encode(self)
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32, vbv_buffer_bits: u32) -> io::Result<bool> {
        HwEncoder::set_bitrate(self, bitrate_kbps, vbv_buffer_bits)
    }
}

impl WindowsVideoPresenter for HwPresenter {
    type Decoder = HwZeroCopyDecoder;

    fn open_decoder(&self, codec: Codec) -> io::Result<Self::Decoder> {
        HwPresenter::open_decoder(self, media_codec(codec))
    }

    fn resize(&mut self, width: u32, height: u32) -> io::Result<()> {
        HwPresenter::resize(self, width, height)
    }

    fn retire_candidate(&mut self) {
        HwPresenter::retire_candidate(self)
    }

    fn present_candidate(&mut self, vsync: bool) -> io::Result<Option<u64>> {
        HwPresenter::present_candidate(self, vsync)
    }

    fn repaint(&mut self, vsync: bool) -> io::Result<()> {
        HwPresenter::repaint(self, vsync)
    }

    fn clear(&mut self, vsync: bool) -> io::Result<()> {
        HwPresenter::clear(self, vsync)
    }

    fn recover(&mut self, width: u32, height: u32) -> io::Result<()> {
        HwPresenter::recover(self, width, height)
    }

    fn set_expected_size(&mut self, width: u32, height: u32) -> io::Result<()> {
        HwPresenter::set_expected_size(self, width, height)
    }
}

impl WindowsZeroCopyDecoder<HwPresenter> for HwZeroCopyDecoder {
    fn flush_epoch(&mut self, presenter: &mut HwPresenter) -> io::Result<bool> {
        HwZeroCopyDecoder::flush(self, presenter)?;
        Ok(true)
    }

    fn hardware_session(&self) -> &HardwareSessionInfo {
        HwZeroCopyDecoder::info(self)
    }

    fn decode_and_present(
        &mut self,
        presenter: &mut HwPresenter,
        frame: Frame,
        vsync: bool,
    ) -> io::Result<Vec<PresentedPicture>> {
        let pts = i64::try_from(frame.capture_us / 1000).map_err(io::Error::other)?;
        let mut out = Vec::new();
        for picture in HwZeroCopyDecoder::decode_owned(
            self,
            presenter,
            frame.data,
            frame.sequence,
            pts,
            Some(vsync),
        )? {
            out.push(PresentedPicture {
                sequence: picture.seq,
                visible_width: picture.visible_width,
                visible_height: picture.visible_height,
                coded_width: picture.coded_width,
                coded_height: picture.coded_height,
                presented: picture.presented,
                present_us: picture.present_us,
                hardware: picture.hardware,
            });
        }
        Ok(out)
    }

    fn decode_only(
        &mut self,
        presenter: &mut HwPresenter,
        frame: Frame,
    ) -> io::Result<Vec<PresentedPicture>> {
        let pts = i64::try_from(frame.capture_us / 1000).map_err(io::Error::other)?;
        let mut out = Vec::new();
        for picture in
            HwZeroCopyDecoder::decode_owned(self, presenter, frame.data, frame.sequence, pts, None)?
        {
            out.push(PresentedPicture {
                sequence: picture.seq,
                visible_width: picture.visible_width,
                visible_height: picture.visible_height,
                coded_width: picture.coded_width,
                coded_height: picture.coded_height,
                presented: picture.presented,
                present_us: picture.present_us,
                hardware: picture.hardware,
            });
        }
        Ok(out)
    }
}

impl WindowsVideoDecoder for HwDecoder {
    fn hardware_session(&self) -> &HardwareSessionInfo {
        self.info()
    }

    fn decode(&mut self, frame: Frame) -> io::Result<Vec<DecodedPicture>> {
        let pts = i64::try_from(frame.capture_us / 1000).map_err(io::Error::other)?;
        HwDecoder::decode(self, &frame.data, frame.sequence, pts)?
            .into_iter()
            .map(|picture| {
                Ok(DecodedPicture {
                    pixels: BgraFrame {
                        sequence: picture.seq,
                        width: picture.width,
                        height: picture.height,
                        stride: u32::try_from(picture.stride).map_err(io::Error::other)?,
                        pixels: picture.bgra,
                    },
                    hardware: picture.hardware,
                })
            })
            .collect()
    }
}
