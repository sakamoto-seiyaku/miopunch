use std::{io, path::Path, sync::Arc};

use iroh::EndpointAddr;
use miocube_windows_media::{
    BackendPacket, CapturedFrame, DesktopCapture, HardwareSessionInfo, HwBackend, HwDecoder,
    HwEncoder,
};

use crate::native_client::{ClientError, NativeClient};

use super::{
    Codec, DesktopStreamHost, Frame, WindowsCaptureHost, WindowsVideoDecoder, WindowsVideoEncoder,
    play_windows_view, windows_player::DecodedPicture, windows_view::BgraFrame,
};

/// Open the one in-process Windows hardware runtime used by the experiment.
pub struct WindowsMedia(Arc<HwBackend>);

impl WindowsMedia {
    pub fn load(runtime: &Path) -> io::Result<Self> {
        Ok(Self(Arc::new(HwBackend::load(runtime)?)))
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
