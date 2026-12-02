// SPDX-License-Identifier: MIT
// Derived from the MIT-declared RustDesk scrap package at
// e78e6ab0eeff817f3d429bb238ca72c8975c8210. Sources: common/codec.rs
// base_bitrate, common/hwcodec.rs HwRamEncoder::{new,calc_bitrate}, and
// common/vram.rs VRamEncoder::try_get / VRamDecoder::available.
// Ram <quadrupleslap@gmail.com>; RustDesk contributors. See ../UPSTREAM.md.

use crate::Codec;
use std::io;

/// Inputs to the decoupled RustDesk hardware adapter. Bitrate follows the
/// upstream resolution/quality curve; rate control remains constant bitrate.
#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub quality: f32,
    pub keyframe_interval: Option<u32>,
}

impl EncoderConfig {
    /// The streaming experiment targets 60 FPS and a one-second recovery GOP.
    /// The upstream maximum-GOP behavior remains available via `None`.
    pub fn desktop(codec: Codec, width: u32, height: u32) -> Self {
        Self {
            codec,
            width,
            height,
            fps: 60,
            quality: 0.67,
            keyframe_interval: Some(60),
        }
    }

    pub fn parameters(&self) -> io::Result<EncoderParameters> {
        // Validate at the encoder boundary before calculating the upstream curve
        // or narrowing values to FFmpeg's signed frame dimensions/GOP.
        if self.width == 0
            || self.height == 0
            || self.width > i32::MAX as u32
            || self.height > i32::MAX as u32
            || self.width.checked_mul(self.height).is_none()
            || self.fps == 0
            || self.fps > i32::MAX as u32
            || !self.quality.is_finite()
            || self.quality <= 0.0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid hardware encoder dimensions, FPS or quality",
            ));
        }
        let gop = match self.keyframe_interval {
            None => i32::MAX,
            Some(interval) if interval > 0 && interval <= i32::MAX as u32 => interval as i32,
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid keyframe interval",
                ));
            }
        };
        let bitrate_kbps = hardware_bitrate(self.codec, self.width, self.height, self.quality);
        if bitrate_kbps == 0 || bitrate_kbps > i32::MAX as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hardware bitrate is outside the backend range",
            ));
        }
        Ok(EncoderParameters {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate_kbps,
            gop,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EncoderParameters {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Kilobits per second, matching RustDesk's `EncodeContext::kbs`.
    pub bitrate_kbps: u32,
    pub gop: i32,
}

/// One enumerated candidate, not a successful hardware-session assertion.
#[derive(Clone, Debug)]
pub struct CodecCandidate {
    pub codec: Codec,
    pub adapter_luid: i64,
    pub name: String,
}

/// The extracted VRAM qualification boundary: only a candidate for the exact
/// capture adapter and codec may consume its D3D11 textures. No cross-GPU or
/// RAM/software fallback is selected when that candidate is absent.
pub fn select_texture_codec(
    candidates: &[CodecCandidate],
    codec: Codec,
    adapter_luid: i64,
) -> Option<&CodecCandidate> {
    // VRamDecoder::available also excludes an unspecified/zero LUID.
    if adapter_luid == 0 {
        return None;
    }
    candidates
        .iter()
        .find(|candidate| candidate.codec == codec && candidate.adapter_luid == adapter_luid)
}

/// RustDesk's desktop hardware bitrate multiplier. AV1 extends the non-H.264
/// branch used by HEVC; this policy does not imply a hardware backend is present.
fn hardware_bitrate(codec: Codec, width: u32, height: u32, ratio: f32) -> u32 {
    let base = base_bitrate(width, height) as f32 * ratio;
    let threshold = 2000.0;
    let decay_rate = 0.001;
    let factor = if codec == Codec::H264 {
        if base > threshold {
            1.0 + 1.0 / (1.0 + (base - threshold) * decay_rate)
        } else {
            2.0
        }
    } else if base > threshold {
        1.0 + 0.5 / (1.0 + (base - threshold) * decay_rate)
    } else {
        1.5
    };
    (base * factor) as u32
}

pub fn base_bitrate(width: u32, height: u32) -> u32 {
    const RESOLUTION_PRESETS: &[(u32, u32, u32)] = &[
        (640, 480, 400),     // VGA, 307k pixels
        (800, 600, 500),     // SVGA, 480k pixels
        (1024, 768, 800),    // XGA, 786k pixels
        (1280, 720, 1000),   // 720p, 921k pixels
        (1366, 768, 1100),   // HD, 1049k pixels
        (1440, 900, 1300),   // WXGA+, 1296k pixels
        (1600, 900, 1500),   // HD+, 1440k pixels
        (1920, 1080, 2073),  // 1080p, 2073k pixels
        (2048, 1080, 2200),  // 2K DCI, 2211k pixels
        (2560, 1440, 3000),  // 2K QHD, 3686k pixels
        (3440, 1440, 4000),  // UWQHD, 4953k pixels
        (3840, 2160, 5000),  // 4K UHD, 8294k pixels
        (7680, 4320, 12000), // 8K UHD, 33177k pixels
    ];
    let pixels = width * height;

    let (preset_pixels, preset_bitrate) = RESOLUTION_PRESETS
        .iter()
        .map(|(w, h, bitrate)| (w * h, bitrate))
        .min_by_key(|(preset_pixels, _)| {
            if *preset_pixels >= pixels {
                preset_pixels - pixels
            } else {
                pixels - preset_pixels
            }
        })
        .unwrap_or(((1920 * 1080) as u32, &2073)); // default 1080p

    let bitrate = (*preset_bitrate as f32 * (pixels as f32 / preset_pixels as f32)).round() as u32;

    bitrate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_resolution_curve_and_hardware_multipliers_are_retained() {
        assert_eq!(base_bitrate(1280, 720), 1000);
        assert_eq!(base_bitrate(1920, 1080), 2073);
        assert_eq!(base_bitrate(3840, 2160), 5000);
        assert_eq!(hardware_bitrate(Codec::H264, 1280, 720, 1.0), 2000);
        assert_eq!(hardware_bitrate(Codec::Hevc, 1280, 720, 1.0), 1500);
        assert_eq!(hardware_bitrate(Codec::Av1, 1280, 720, 1.0), 1500);
    }

    #[test]
    fn experiment_fps_and_recovery_gop_are_explicit() {
        let mut config = EncoderConfig::desktop(Codec::H264, 1920, 1080);
        let parameters = config.parameters().unwrap();
        assert_eq!(parameters.fps, 60);
        assert_eq!(parameters.gop, 60);
        assert_eq!(parameters.bitrate_kbps, 2777);
        config.keyframe_interval = None;
        assert_eq!(config.parameters().unwrap().gop, i32::MAX);
        config.quality = f32::NAN;
        assert_eq!(
            config.parameters().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn texture_qualification_never_crosses_adapter_or_codec() {
        let candidates = [
            CodecCandidate {
                codec: Codec::Av1,
                adapter_luid: 42,
                name: "av1_amf".into(),
            },
            CodecCandidate {
                codec: Codec::H264,
                adapter_luid: 17,
                name: "h264_amf".into(),
            },
        ];
        assert_eq!(
            select_texture_codec(&candidates, Codec::Av1, 42)
                .unwrap()
                .name,
            "av1_amf"
        );
        assert!(select_texture_codec(&candidates, Codec::H264, 42).is_none());
        assert!(select_texture_codec(&candidates, Codec::Av1, 17).is_none());
        assert!(select_texture_codec(&candidates, Codec::Av1, 0).is_none());
    }
}
