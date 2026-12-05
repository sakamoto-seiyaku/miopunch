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

/// PCI vendor IDs for supported hardware video encoder backends.
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_INTEL: u32 = 0x8086;

/// Supported physical GPU hardware encoder vendors. Software encoders are
/// intentionally excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareVendor {
    Amd,
    Nvidia,
    Intel,
}

impl HardwareVendor {
    pub fn from_vendor_id(vendor_id: u32) -> Option<Self> {
        match vendor_id {
            VENDOR_AMD => Some(Self::Amd),
            VENDOR_NVIDIA => Some(Self::Nvidia),
            VENDOR_INTEL => Some(Self::Intel),
            _ => None,
        }
    }

    pub fn vendor_id(self) -> u32 {
        match self {
            Self::Amd => VENDOR_AMD,
            Self::Nvidia => VENDOR_NVIDIA,
            Self::Intel => VENDOR_INTEL,
        }
    }

    pub fn encoder_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Self::Amd, Codec::H264) => "h264_amf",
            (Self::Amd, Codec::Hevc) => "hevc_amf",
            (Self::Amd, Codec::Av1) => "av1_amf",
            (Self::Nvidia, Codec::H264) => "h264_nvenc",
            (Self::Nvidia, Codec::Hevc) => "hevc_nvenc",
            (Self::Nvidia, Codec::Av1) => "av1_nvenc",
            (Self::Intel, Codec::H264) => "h264_qsv",
            (Self::Intel, Codec::Hevc) => "hevc_qsv",
            (Self::Intel, Codec::Av1) => "av1_qsv",
        }
    }

    pub fn from_encoder_name(codec: Codec, name: &str) -> Option<Self> {
        [Self::Amd, Self::Nvidia, Self::Intel]
            .into_iter()
            .find(|vendor| vendor.encoder_name(codec) == name)
    }
}

/// One enumerated candidate, not a successful hardware-session assertion.
#[derive(Clone, Debug)]
pub struct CodecCandidate {
    pub codec: Codec,
    pub adapter_luid: i64,
    pub name: String,
}

/// One multi-vendor physical GPU encoder candidate, used for both same-adapter
/// zero-copy selection and cross-adapter virtual-display / hybrid-GPU routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareEncoderCandidate {
    pub codec: Codec,
    pub adapter_luid: i64,
    pub vendor_id: u32,
    pub name: String,
    pub is_software_adapter: bool,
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

/// Verify that an opened encoder session represents a genuine physical GPU
/// hardware implementation for the requested codec (AMD AMF, NVIDIA NVENC, or
/// Intel QSV). Software encoders and unknown/zero adapters are always rejected.
pub fn qualify_encoder_session(
    codec: Codec,
    vendor_id: u32,
    adapter_luid: i64,
    implementation: &str,
) -> Option<HardwareVendor> {
    if adapter_luid == 0 {
        return None;
    }
    let vendor = HardwareVendor::from_vendor_id(vendor_id)?;
    (vendor.encoder_name(codec) == implementation).then_some(vendor)
}

/// Select the best hardware encoder candidate for a capture adapter:
/// 1. Prefer a verified hardware encoder on the exact capture adapter LUID
///    (zero-copy same-device path).
/// 2. Otherwise allow a verified physical GPU hardware encoder on another
///    adapter (cross-adapter staging for virtual displays such as Parsec/Zako/
///    Microsoft Basic, or hybrid-GPU systems where only another GPU supports
///    the requested codec).
/// 3. Never select a software adapter, unknown vendor, or software encoder.
pub fn select_hardware_encoder(
    candidates: &[HardwareEncoderCandidate],
    codec: Codec,
    capture_adapter_luid: i64,
) -> Option<&HardwareEncoderCandidate> {
    let qualified = |candidate: &&HardwareEncoderCandidate| {
        !candidate.is_software_adapter
            && candidate.codec == codec
            && qualify_encoder_session(
                codec,
                candidate.vendor_id,
                candidate.adapter_luid,
                &candidate.name,
            )
            .is_some()
    };
    if capture_adapter_luid != 0 {
        if let Some(same_adapter) = candidates
            .iter()
            .find(|candidate| qualified(candidate) && candidate.adapter_luid == capture_adapter_luid)
        {
            return Some(same_adapter);
        }
    }
    candidates.iter().find(qualified)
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

    #[test]
    fn multi_vendor_hardware_encoder_mapping_covers_amd_nvidia_and_intel() {
        for (vendor_id, vendor, names) in [
            (
                VENDOR_AMD,
                HardwareVendor::Amd,
                ("h264_amf", "hevc_amf", "av1_amf"),
            ),
            (
                VENDOR_NVIDIA,
                HardwareVendor::Nvidia,
                ("h264_nvenc", "hevc_nvenc", "av1_nvenc"),
            ),
            (
                VENDOR_INTEL,
                HardwareVendor::Intel,
                ("h264_qsv", "hevc_qsv", "av1_qsv"),
            ),
        ] {
            assert_eq!(HardwareVendor::from_vendor_id(vendor_id), Some(vendor));
            assert_eq!(vendor.encoder_name(Codec::H264), names.0);
            assert_eq!(vendor.encoder_name(Codec::Hevc), names.1);
            assert_eq!(vendor.encoder_name(Codec::Av1), names.2);
            assert_eq!(
                qualify_encoder_session(Codec::H264, vendor_id, 100, names.0),
                Some(vendor)
            );
            assert_eq!(
                qualify_encoder_session(Codec::Hevc, vendor_id, 100, names.1),
                Some(vendor)
            );
            assert_eq!(
                qualify_encoder_session(Codec::Av1, vendor_id, 100, names.2),
                Some(vendor)
            );
        }
        assert_eq!(HardwareVendor::from_vendor_id(0x1414), None);
        assert_eq!(
            qualify_encoder_session(Codec::H264, VENDOR_NVIDIA, 100, "h264_amf"),
            None
        );
        assert_eq!(
            qualify_encoder_session(Codec::H264, VENDOR_NVIDIA, 100, "libx264"),
            None
        );
        assert_eq!(
            qualify_encoder_session(Codec::Av1, VENDOR_INTEL, 0, "av1_qsv"),
            None
        );
    }

    #[test]
    fn virtual_display_and_hybrid_gpu_route_to_physical_encoder_without_software_fallback() {
        let candidates = [
            HardwareEncoderCandidate {
                codec: Codec::H264,
                adapter_luid: 99,
                vendor_id: 0x1414,
                name: "libx264".into(),
                is_software_adapter: true,
            },
            HardwareEncoderCandidate {
                codec: Codec::H264,
                adapter_luid: 10,
                vendor_id: VENDOR_INTEL,
                name: "h264_qsv".into(),
                is_software_adapter: false,
            },
            HardwareEncoderCandidate {
                codec: Codec::H264,
                adapter_luid: 20,
                vendor_id: VENDOR_NVIDIA,
                name: "h264_nvenc".into(),
                is_software_adapter: false,
            },
            HardwareEncoderCandidate {
                codec: Codec::Av1,
                adapter_luid: 20,
                vendor_id: VENDOR_NVIDIA,
                name: "av1_nvenc".into(),
                is_software_adapter: false,
            },
        ];

        // Same-adapter preference when capture runs on Intel iGPU for H.264.
        let intel_same = select_hardware_encoder(&candidates, Codec::H264, 10).unwrap();
        assert_eq!(intel_same.adapter_luid, 10);
        assert_eq!(intel_same.name, "h264_qsv");

        // Hybrid laptop: Intel iGPU (LUID 10) lacks AV1, so route cross-adapter to NVIDIA (LUID 20).
        let hybrid_av1 = select_hardware_encoder(&candidates, Codec::Av1, 10).unwrap();
        assert_eq!(hybrid_av1.adapter_luid, 20);
        assert_eq!(hybrid_av1.name, "av1_nvenc");

        // Virtual display (Parsec/Zako/Microsoft Basic, LUID 777): skip software adapter and pick physical HW GPU.
        let virtual_h264 = select_hardware_encoder(&candidates, Codec::H264, 777).unwrap();
        assert_eq!(virtual_h264.adapter_luid, 10);
        assert_eq!(virtual_h264.name, "h264_qsv");

        // Unsupported codec (HEVC absent from all physical GPUs): NEVER fall back to software.
        let sw_only = [HardwareEncoderCandidate {
            codec: Codec::Hevc,
            adapter_luid: 20,
            vendor_id: VENDOR_NVIDIA,
            name: "libx265".into(),
            is_software_adapter: false,
        }];
        assert!(select_hardware_encoder(&sw_only, Codec::Hevc, 20).is_none());
        assert!(select_hardware_encoder(&candidates, Codec::Hevc, 777).is_none());
    }
}
