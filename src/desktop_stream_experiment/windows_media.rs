use std::{io, path::Path, sync::Arc};

use iroh::EndpointAddr;
use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, HardwareSessionInfo, HwBackend, HwDecoder,
    HwEncoder,
};
use tokio::sync::watch;

use crate::native_client::{ClientError, NativeClient};

use super::{
    Codec, DesktopStreamHost, Frame, PlaybackStatus, StreamIssue, WindowsCaptureHost,
    WindowsVideoDecoder, WindowsVideoEncoder, play_windows_view,
    windows_player::{DecodedPicture, play_product},
    windows_view::BgraFrame,
};

/// Open the one in-process Windows hardware runtime used by the experiment.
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

    pub async fn run_viewer(
        &self,
        client: &NativeClient,
        peer: iroh::EndpointId,
        requested: watch::Receiver<Option<Codec>>,
        status: PlaybackStatus,
    ) -> Result<(), ClientError> {
        let backend = self.0.clone();
        play_product(
            client,
            EndpointAddr::new(peer),
            requested,
            status,
            move |codec| backend.open_decoder(codec.into()),
        )
        .await
    }

    pub fn capture_host(&self, evidence: Option<&Path>) -> io::Result<Arc<dyn DesktopStreamHost>> {
        let backend = self.0.clone();
        let mut host = WindowsCaptureHost::new(move |capture: &DesktopCapture, parameters| {
            backend.open_encoder(capture, parameters)
        });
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
        play_windows_view(
            client,
            sender,
            codec,
            "MioCube — Desktop Stream",
            evidence,
            move || backend.open_decoder(codec.into()),
        )
        .await
    }
}

impl From<Codec> for miocube_windows_media::Codec {
    fn from(codec: Codec) -> Self {
        match codec {
            Codec::H264 => Self::H264,
            Codec::Hevc => Self::Hevc,
            Codec::Av1 => Self::Av1,
        }
    }
}

impl From<miocube_windows_media::Codec> for Codec {
    fn from(codec: miocube_windows_media::Codec) -> Self {
        match codec {
            miocube_windows_media::Codec::H264 => Self::H264,
            miocube_windows_media::Codec::Hevc => Self::Hevc,
            miocube_windows_media::Codec::Av1 => Self::Av1,
        }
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

    fn set_bitrate(&mut self, bitrate_kbps: u32, vbv_buffer_bits: u32) -> io::Result<bool> {
        HwEncoder::set_bitrate(self, bitrate_kbps, vbv_buffer_bits)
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
