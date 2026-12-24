// SPDX-License-Identifier: MIT
// Derived from the MIT-declared RustDesk scrap package at
// e78e6ab0eeff817f3d429bb238ca72c8975c8210. Sources: common/codec.rs
// base_bitrate, common/hwcodec.rs HwRamEncoder::{new,calc_bitrate}, and
// common/vram.rs VRamEncoder::try_get / VRamDecoder::available.
// Ram <quadrupleslap@gmail.com>; RustDesk contributors. See ../UPSTREAM.md.

use crate::Codec;
use std::io;

/// Default Parsec-style long GOP duration in seconds (periodic IDR bursts are
/// disabled in favor of on-demand PLI / parameter-change IDR frames).
pub const DEFAULT_LONG_GOP_SECONDS: u32 = 30;
/// Lower bound for long GOP frame interval so even 30 FPS streams never emit
/// frequent periodic IDR spikes.
pub const MIN_LONG_GOP_FRAMES: u32 = 1800;
/// Absolute minimum VBV buffer size in bits (256 kbits = 32 KiB).
pub const MIN_VBV_BUFFER_BITS: u32 = 256_000;
/// Parsec-aligned default VBV floor in bits (2 Mbits = 250 KiB) so low-bitrate
/// streams keep enough headroom for IDR headers and motion bursts without QP collapse.
pub const DEFAULT_MIN_VBV_BITS: u32 = 2_000_000;
/// Upper bound for VBV buffer size in bits (64 Mbits = 8 MiB) so up to 200 Mbps
/// custom LAN streams retain the full 250ms VBV window (50 Mbits) unclamped.
pub const MAX_VBV_BUFFER_BITS: u32 = 64 * 1024 * 1024;
/// Minimum QP bound (`5`) preserving crisp LAN text on NVENC, QSV, and software
/// encoders. AMD AMF enforces its own `>= 18` static-repeat floor inside
/// `ffmpeg_bridge.c` so identical desktop frames do not waste idle bandwidth.
pub const DEFAULT_MIN_QP: u32 = 5;

/// Compute the long GOP interval (in frames) for `fps`: at least `fps * 30` and
/// at least `1800` frames, avoiding periodic 1-second IDR bandwidth spikes.
pub fn long_gop_frames(fps: u32) -> i32 {
    let fps = fps.max(1);
    fps.saturating_mul(DEFAULT_LONG_GOP_SECONDS)
        .max(MIN_LONG_GOP_FRAMES)
        .min(i32::MAX as u32) as i32
}

/// Compute the 125ms VBV buffer size in bits tied to the user's configured
/// ceiling bitrate: `max(2_000_000, ceiling_kbps * 125)` capped at
/// `MAX_VBV_BUFFER_BITS` (64 Mbits). Gives ~15x single-frame burst headroom at
/// 120 FPS while keeping startup IDRs Wi-Fi friendly (~400-550 KB at 50 Mbps).
pub fn vbv_buffer_bits_for_ceiling(ceiling_kbps: u32) -> u32 {
    let window_bits = u64::from(ceiling_kbps).saturating_mul(125);
    window_bits
        .max(u64::from(DEFAULT_MIN_VBV_BITS))
        .min(u64::from(MAX_VBV_BUFFER_BITS)) as u32
}

/// Legacy compatibility wrapper delegating to [`vbv_buffer_bits_for_ceiling`].
pub fn tight_vbv_buffer_bits(bitrate_kbps: u32, _fps: u32) -> u32 {
    vbv_buffer_bits_for_ceiling(bitrate_kbps)
}

/// Inputs to the hardware encoder adapter. Supports explicit target bitrates
/// from the Parsec dynamic congestion controller as well as the legacy
/// resolution/quality curve fallback.
#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub quality: f32,
    pub bitrate_kbps: Option<u32>,
    /// Optional explicit VBV buffer size in bits (when tied to a higher user
    /// ceiling bitrate during congestion step-down). `None` derives the 250ms
    /// Parsec VBV from the resolved `bitrate_kbps`.
    pub vbv_buffer_bits: Option<u32>,
    pub keyframe_interval: Option<u32>,
    pub min_qp: u32,
}

impl EncoderConfig {
    /// Default desktop streaming config: 60 FPS, long GOP (`>= 1800`), 250ms VBV,
    /// and safe min-QP bound.
    pub fn desktop(codec: Codec, width: u32, height: u32) -> Self {
        Self {
            codec,
            width,
            height,
            fps: 60,
            quality: 0.67,
            bitrate_kbps: None,
            vbv_buffer_bits: None,
            keyframe_interval: Some(long_gop_frames(60) as u32),
            min_qp: DEFAULT_MIN_QP,
        }
    }

    /// Parsec-aligned desktop stream config with explicit target FPS and
    /// dynamic congestion bitrate (kbps), long GOP, 250ms VBV, and min-QP.
    pub fn desktop_stream(
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Self {
        Self {
            codec,
            width,
            height,
            fps,
            quality: 0.67,
            bitrate_kbps: Some(bitrate_kbps),
            vbv_buffer_bits: None,
            keyframe_interval: Some(long_gop_frames(fps) as u32),
            min_qp: DEFAULT_MIN_QP,
        }
    }

    /// Bind an explicit ceiling-derived VBV buffer size in bits.
    pub fn with_vbv_buffer_bits(mut self, vbv_buffer_bits: u32) -> Self {
        self.vbv_buffer_bits = Some(vbv_buffer_bits);
        self
    }

    pub fn parameters(&self) -> io::Result<EncoderParameters> {
        // Validate at the encoder boundary before calculating bitrates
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
            || self.min_qp > 51
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid hardware encoder dimensions, FPS, quality or min_qp",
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
        let bitrate_kbps = match self.bitrate_kbps {
            Some(explicit) => explicit,
            None => hardware_bitrate(self.codec, self.width, self.height, self.quality),
        };
        if bitrate_kbps == 0 || bitrate_kbps > 500_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hardware bitrate is outside the backend range",
            ));
        }
        let vbv_buffer_bits = match self.vbv_buffer_bits {
            Some(0) | None => vbv_buffer_bits_for_ceiling(bitrate_kbps),
            Some(explicit) => explicit.clamp(MIN_VBV_BUFFER_BITS, MAX_VBV_BUFFER_BITS),
        };
        Ok(EncoderParameters {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate_kbps,
            vbv_buffer_bits,
            gop,
            min_qp: self.min_qp,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EncoderParameters {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Kilobits per second.
    pub bitrate_kbps: u32,
    /// Parsec-aligned 250ms VBV buffer size in bits (`>= 2 Mbits`, capped at 64 MiB).
    pub vbv_buffer_bits: u32,
    pub gop: i32,
    /// Safe minimum QP bound to prevent bit waste on static/flat desktop regions.
    pub min_qp: u32,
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
        if let Some(same_adapter) = candidates.iter().find(|candidate| {
            qualified(candidate) && candidate.adapter_luid == capture_adapter_luid
        }) {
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
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 {
        return 0;
    }

    let (preset_pixels, preset_bitrate) = RESOLUTION_PRESETS
        .iter()
        .map(|(w, h, bitrate)| (u64::from(*w) * u64::from(*h), *bitrate))
        .min_by_key(|(preset_pixels, _)| preset_pixels.abs_diff(pixels))
        .unwrap_or((1920 * 1080, 2073)); // default 1080p

    let scaled = f64::from(preset_bitrate) * (pixels as f64 / preset_pixels as f64);
    scaled.clamp(0.0, f64::from(u32::MAX)).round() as u32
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
    fn base_bitrate_handles_zero_and_large_dimensions_without_overflow() {
        assert_eq!(base_bitrate(0, 1080), 0);
        assert_eq!(base_bitrate(1920, 0), 0);
        assert!(base_bitrate(100_000, 100_000) > 0);
        assert_eq!(base_bitrate(u32::MAX, u32::MAX), u32::MAX);
    }

    #[test]
    fn parsec_long_gop_tight_vbv_and_min_qp_are_explicit() {
        let mut config = EncoderConfig::desktop(Codec::H264, 1920, 1080);
        let parameters = config.parameters().unwrap();
        assert_eq!(parameters.fps, 60);
        assert_eq!(parameters.gop, 1800);
        assert_eq!(parameters.bitrate_kbps, 2777);
        assert_eq!(DEFAULT_MIN_QP, 5);
        assert_eq!(parameters.min_qp, DEFAULT_MIN_QP);
        assert_eq!(parameters.vbv_buffer_bits, vbv_buffer_bits_for_ceiling(2777));
        assert_eq!(parameters.vbv_buffer_bits, DEFAULT_MIN_VBV_BITS);

        // Explicit bitrate stream config at 30 / 60 / 120 FPS:
        // VBV = max(2 Mbits, ceiling_kbps * 125) (125ms window).
        let p30 = EncoderConfig::desktop_stream(Codec::Av1, 1920, 1080, 30, 10_000)
            .parameters()
            .unwrap();
        assert_eq!(p30.gop, 1800);
        assert_eq!(p30.bitrate_kbps, 10_000);
        assert_eq!(p30.vbv_buffer_bits, DEFAULT_MIN_VBV_BITS);

        let p60 = EncoderConfig::desktop_stream(Codec::Hevc, 2560, 1440, 60, 50_000)
            .parameters()
            .unwrap();
        assert_eq!(p60.gop, 1800);
        assert_eq!(p60.vbv_buffer_bits, 6_250_000);

        // Explicit ceiling-bound VBV stays fixed even when target bitrate drops.
        let p120 = EncoderConfig::desktop_stream(Codec::Av1, 1920, 1080, 120, 20_000)
            .with_vbv_buffer_bits(vbv_buffer_bits_for_ceiling(50_000))
            .parameters()
            .unwrap();
        assert_eq!(p120.gop, 3600);
        assert_eq!(p120.vbv_buffer_bits, 6_250_000);

        // Low bitrate clamps at DEFAULT_MIN_VBV_BITS (2 Mbits), never 0.
        assert_eq!(vbv_buffer_bits_for_ceiling(2_000), DEFAULT_MIN_VBV_BITS);
        assert_eq!(vbv_buffer_bits_for_ceiling(0), DEFAULT_MIN_VBV_BITS);
        // 200 Mbps custom LAN stream retains full 25 Mbits (125ms) unclamped.
        assert_eq!(vbv_buffer_bits_for_ceiling(200_000), 25_000_000);
        // Huge bitrate clamps at MAX_VBV_BUFFER_BITS (64 Mbits).
        assert_eq!(vbv_buffer_bits_for_ceiling(600_000), MAX_VBV_BUFFER_BITS);

        config.keyframe_interval = None;
        assert_eq!(config.parameters().unwrap().gop, i32::MAX);
        config.quality = f32::NAN;
        assert_eq!(
            config.parameters().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // Explicit 0 matches C bridge fallback to the 125ms default VBV window.
        let p_zero = EncoderConfig::desktop_stream(Codec::Hevc, 1920, 1080, 60, 50_000)
            .with_vbv_buffer_bits(0)
            .parameters()
            .unwrap();
        assert_eq!(p_zero.vbv_buffer_bits, 6_250_000);

        let over_bitrate = EncoderConfig::desktop_stream(Codec::H264, 1920, 1080, 60, 500_001);
        assert_eq!(
            over_bitrate.parameters().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let invalid_bitrate = EncoderConfig::desktop_stream(Codec::H264, 1920, 1080, 60, 0);
        assert_eq!(
            invalid_bitrate.parameters().unwrap_err().kind(),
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
