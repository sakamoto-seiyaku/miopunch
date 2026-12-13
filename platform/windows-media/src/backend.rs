// SPDX-License-Identifier: MIT
//! Same-process hardware codec connection to FFmpeg's public API.
//!
//! The separately loaded bridge is built from `native/ffmpeg_bridge.c`, against
//! the fixed LGPL shared SDK. No FFmpeg command-line process is involved.

use crate::{
    AdapterInfo, BackendPacket, CapturedFrame, Codec, DesktopCapture, EncoderParameters,
    qualify_encoder_session,
};
use std::{
    borrow::Cow,
    ffi::{CStr, c_char, c_void},
    io,
    marker::PhantomData,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::NonNull,
    rc::Rc,
    slice,
    sync::Arc,
};
use windows::{
    Win32::{
        Foundation::{FARPROC, FreeLibrary, HMODULE},
        System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            LoadLibraryExW,
        },
    },
    core::{Interface, PCSTR, PCWSTR},
};

/// A successful hardware session's actual implementation and local adapter.
/// Encoder coded dimensions describe its configured alignment; independently
/// parse the emitted sample to establish the actual bitstream dimensions.
#[derive(Clone, Debug)]
pub struct HardwareSessionInfo {
    pub codec: Codec,
    pub implementation: String,
    pub adapter: AdapterInfo,
    pub ffmpeg_version: String,
    pub hardware_frame_format: String,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub alignment: String,
}

/// Recorded before CPU readback, from the returned D3D11 texture and AVFrame.
#[derive(Clone, Debug)]
pub struct HardwareFrameEvidence {
    pub adapter_luid: i64,
    pub format: String,
    pub texture_width: u32,
    pub texture_height: u32,
    pub visible_width: u32,
    pub visible_height: u32,
}

/// An owned readback of a hardware-decoded image, preserving the input AU's
/// sequence identity even when the decoder delays its output.
///
/// Width and height are the actual AVFrame dimensions. The session owner applies
/// its negotiated visible rectangle; AV1 AMF 1080p can decode as 1920 x 1082.
#[derive(Debug)]
pub struct DecodedFrame {
    pub seq: u64,
    pub pts_ms: i64,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
    pub hardware: HardwareFrameEvidence,
}

/// Capabilities and adapter identity for a D3D11 Flip-Model presenter bound to
/// a top-level viewer HWND.
#[derive(Clone, Debug)]
pub struct PresenterInfo {
    pub adapter: AdapterInfo,
    pub ffmpeg_version: String,
    pub allow_tearing: bool,
    pub width: u32,
    pub height: u32,
}

/// Outcome of zero-copy decoding and presenting one hardware D3D11 frame.
#[derive(Clone, Debug)]
pub struct PresentedFrame {
    pub seq: u64,
    pub pts_ms: i64,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub presented: bool,
    pub present_us: u32,
    pub hardware: HardwareFrameEvidence,
}

/// Recoverable device loss reported by the native bridge.
#[derive(Clone, Debug)]
pub struct DeviceLostError(pub String);

impl std::fmt::Display for DeviceLostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DeviceLostError {}

pub fn is_device_lost(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<DeviceLostError>())
}

/// Expected ABI version exported by `miocube_ffmpeg_bridge.dll`.
pub const BRIDGE_ABI_VERSION: u32 = 8;

/// Encoded 20 ms stereo Opus audio packet produced by [`OpusEncoder`].
#[derive(Clone, Debug)]
pub struct OpusEncodedPacket {
    pub data: Vec<u8>,
    pub pts_samples: i64,
}

#[derive(Clone)]
pub struct HwBackend {
    library: Arc<Library>,
}

impl HwBackend {
    pub const ERR_DEVICE_LOST: i32 = -2;
    pub const ERR_UNSUPPORTED: i32 = -3;
    pub const ERR_INVALID_ARG: i32 = -4;

    /// Convert a failed bridge call, whether opening a session or running it.
    /// Only the status determines recovery. Unknown faults are not retryable.
    pub fn error_from_status(status: i32, diagnostic: String) -> io::Error {
        match status {
            Self::ERR_DEVICE_LOST => io::Error::other(DeviceLostError(diagnostic)),
            Self::ERR_UNSUPPORTED => io::Error::new(io::ErrorKind::Unsupported, diagnostic),
            Self::ERR_INVALID_ARG => io::Error::new(io::ErrorKind::InvalidInput, diagnostic),
            _ => io::Error::other(diagnostic),
        }
    }

    /// Load the bridge and its pinned shared FFmpeg DLLs from one explicit
    /// directory. DLL dependency search excludes the current directory and PATH.
    pub fn load(runtime_dir: &Path) -> io::Result<Self> {
        let path = runtime_dir
            .join("miocube_ffmpeg_bridge.dll")
            .canonicalize()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(|error| {
            io::Error::other(format!("load media runtime {}: {error}", path.display()))
        })?;
        // Keep module ownership even if symbol resolution or ABI validation fails.
        let mut library = Library { module, api: None };
        let api = unsafe { Api::load(module)? };
        let mut error = ErrorBuffer::default();
        if unsafe { (api.validate)(error.as_mut_ptr(), error.len()) } != 0 {
            return Err(error.into_error());
        }
        library.api = Some(api);
        Ok(Self {
            library: Arc::new(library),
        })
    }

    pub fn configuration(&self) -> String {
        unsafe { CStr::from_ptr((self.library.api().configuration)()) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn license(&self) -> String {
        unsafe { CStr::from_ptr((self.library.api().license)()) }
            .to_string_lossy()
            .into_owned()
    }

    /// Prefer the capture device, then try other hardware for this exact codec.
    pub fn open_encoder(
        &self,
        capture: &DesktopCapture,
        parameters: EncoderParameters,
    ) -> io::Result<HwEncoder> {
        self.open_encoder_on_adapter(capture, parameters, false)
    }

    /// Probe only the capture adapter. Try each negotiated codec in preference
    /// order here before allowing cross-adapter fallback via open_encoder.
    pub fn open_same_adapter_encoder(
        &self,
        capture: &DesktopCapture,
        parameters: EncoderParameters,
    ) -> io::Result<HwEncoder> {
        self.open_encoder_on_adapter(capture, parameters, true)
    }

    fn open_encoder_on_adapter(
        &self,
        capture: &DesktopCapture,
        parameters: EncoderParameters,
        same_adapter_only: bool,
    ) -> io::Result<HwEncoder> {
        let mut raw = RawSessionInfo::default();
        let mut error = ErrorBuffer::default();
        let mut pointer = std::ptr::null_mut();
        let status = unsafe {
            (self.library.api().encoder_open)(
                capture.device().as_raw(),
                codec_number(parameters.codec),
                capture.info().width,
                capture.info().height,
                parameters.width,
                parameters.height,
                parameters.fps,
                parameters.bitrate_kbps,
                parameters.vbv_buffer_bits,
                parameters.gop,
                parameters.min_qp,
                i32::from(same_adapter_only),
                &mut raw,
                &mut pointer,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = opened_handle(status, pointer, error)?;
        let info = raw.into_public(parameters.codec);
        // Qualify the independently introspected physical GPU backend (AMD AMF,
        // NVIDIA NVENC, or Intel QSV). Cross-adapter sessions (e.g. virtual
        // display capture -> physical GPU encode) are valid as long as the
        // encoder itself runs on a genuine physical hardware vendor with the
        // matching hardware encoder implementation.
        if qualify_encoder_session(
            parameters.codec,
            info.adapter.vendor_id,
            info.adapter.luid,
            &info.implementation,
        )
        .is_none()
        {
            unsafe { (self.library.api().encoder_close)(pointer.as_ptr()) };
            return Err(io::Error::other(format!(
                "hardware encoder '{}' on vendor 0x{:04x} (LUID {}) did not qualify as a physical hardware encoder",
                info.implementation, info.adapter.vendor_id, info.adapter.luid
            )));
        }
        Ok(HwEncoder {
            library: self.library.clone(),
            pointer,
            capture_adapter_luid: capture.info().adapter.luid,
            info,
            _thread: PhantomData,
        })
    }

    /// Open a hardware-only decoder on this computer's physical D3D11 adapter.
    /// It does not open desktop duplication or require the sender's LUID.
    pub fn open_decoder(&self, codec: Codec) -> io::Result<HwDecoder> {
        let mut raw = RawSessionInfo::default();
        let mut error = ErrorBuffer::default();
        let mut pointer = std::ptr::null_mut();
        let status = unsafe {
            (self.library.api().decoder_open)(
                codec_number(codec),
                &mut raw,
                &mut pointer,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = opened_handle(status, pointer, error)?;
        Ok(HwDecoder {
            library: self.library.clone(),
            pointer,
            info: raw.into_public(codec),
            _thread: PhantomData,
        })
    }

    /// Open a persistent D3D11 Flip-Model presenter owning ONE shared
    /// `AVBufferRef*` D3D11VA hardware device context and swap chain bound to
    /// `hwnd`. Reopening decoders via [`HwPresenter::open_decoder`] reuses the
    /// exact same device and swap chain without flashing black.
    pub fn open_presenter(&self, hwnd: isize, width: u32, height: u32) -> io::Result<HwPresenter> {
        let mut raw = RawPresenterInfo::default();
        let mut error = ErrorBuffer::default();
        let mut pointer = std::ptr::null_mut();
        let status = unsafe {
            (self.library.api().presenter_open)(
                hwnd as *mut c_void,
                width,
                height,
                &mut raw,
                &mut pointer,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = opened_handle(status, pointer, error)?;
        Ok(HwPresenter {
            library: self.library.clone(),
            pointer,
            info: raw.into_public(),
        })
    }

    /// Open a 48 kHz stereo `libopus` encoder configured for 20 ms frames,
    /// `application=lowdelay`, and constrained VBR. Passing `0` for
    /// `bitrate_bps` selects the default `128_000` bps.
    pub fn open_opus_encoder(&self, bitrate_bps: u32) -> io::Result<OpusEncoder> {
        let effective_bitrate = if bitrate_bps == 0 {
            OpusEncoder::DEFAULT_BITRATE_BPS
        } else {
            bitrate_bps
        };
        let mut frame_samples = 0u32;
        let mut error = ErrorBuffer::default();
        let pointer = unsafe {
            (self.library.api().opus_encoder_open)(
                OpusEncoder::SAMPLE_RATE,
                OpusEncoder::CHANNELS,
                effective_bitrate,
                &mut frame_samples,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
        Ok(OpusEncoder {
            library: self.library.clone(),
            pointer,
            sample_rate: OpusEncoder::SAMPLE_RATE,
            channels: OpusEncoder::CHANNELS,
            frame_samples_per_ch: frame_samples as usize,
            bitrate_bps: effective_bitrate,
        })
    }

    /// Open a 48 kHz stereo `libopus` decoder outputting interleaved `f32` PCM
    /// (with an internal `libswresample` fallback if the decoder produces a
    /// non-`FLT` sample format).
    pub fn open_opus_decoder(&self) -> io::Result<OpusDecoder> {
        let mut error = ErrorBuffer::default();
        let pointer = unsafe {
            (self.library.api().opus_decoder_open)(
                OpusDecoder::SAMPLE_RATE,
                OpusDecoder::CHANNELS,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
        Ok(OpusDecoder {
            library: self.library.clone(),
            pointer,
            sample_rate: OpusDecoder::SAMPLE_RATE,
            channels: OpusDecoder::CHANNELS,
        })
    }

    /// Open a 48 kHz stereo `f32` -> `f32` `libswresample` drift-compensation
    /// resampler initialized with `SWR_FLAG_RESAMPLE`.
    pub fn open_audio_resampler(&self) -> io::Result<AudioResampler> {
        let mut error = ErrorBuffer::default();
        let pointer = unsafe {
            (self.library.api().audio_resampler_open)(
                AudioResampler::SAMPLE_RATE,
                AudioResampler::CHANNELS,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
        Ok(AudioResampler {
            library: self.library.clone(),
            pointer,
            sample_rate: AudioResampler::SAMPLE_RATE,
            channels: AudioResampler::CHANNELS,
        })
    }
}

pub struct HwEncoder {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    capture_adapter_luid: i64,
    info: HardwareSessionInfo,
    _thread: PhantomData<Rc<()>>,
}

impl HwEncoder {
    pub fn info(&self) -> &HardwareSessionInfo {
        &self.info
    }

    /// Update the active encoder bitrate and tight VBV buffer size in-place.
    ///
    /// Returns `Ok(true)` when the backend applied the update in-place (NVENC
    /// and Intel QSV), or `Ok(false)` when a fast same-device encoder reopen
    /// is required (AMD AMF).
    pub fn set_bitrate(&mut self, bitrate_kbps: u32, vbv_buffer_bits: u32) -> io::Result<bool> {
        let mut error = ErrorBuffer::default();
        match unsafe {
            (self.library.api().encoder_set_bitrate)(
                self.pointer.as_ptr(),
                bitrate_kbps,
                vbv_buffer_bits,
                error.as_mut_ptr(),
                error.len(),
            )
        } {
            1 => Ok(true),
            0 => Ok(false),
            status => Err(status_to_error(status, error)),
        }
    }

    pub fn encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<BackendPacket>> {
        self.send_frame(Some(frame), pts_ms, force_keyframe, false)?
            .ok_or_else(|| io::Error::other("unexpected pending synchronous encode"))
    }

    /// Submit one frame. None means a cross-adapter GPU copy is in flight.
    /// Release the duplication frame immediately and drive poll_encode even
    /// on a static desktop before submitting another frame or reconfiguring.
    pub fn begin_encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_keyframe: bool,
    ) -> io::Result<Option<Vec<BackendPacket>>> {
        self.send_frame(Some(frame), pts_ms, force_keyframe, true)
    }

    /// None means still pending; Some (including empty) completes the input.
    pub fn poll_encode(&mut self) -> io::Result<Option<Vec<BackendPacket>>> {
        self.send_frame(None, 0, false, true)
    }

    fn send_frame(
        &mut self,
        frame: Option<&CapturedFrame<'_>>,
        pts_ms: i64,
        force_keyframe: bool,
        nonblocking: bool,
    ) -> io::Result<Option<Vec<BackendPacket>>> {
        if frame.is_some_and(|f| f.info().adapter.luid != self.capture_adapter_luid) {
            return Err(io::Error::other(
                "capture frame is from another adapter LUID",
            ));
        }
        let mut output = Vec::new();
        let mut error = ErrorBuffer::default();
        let send = self.library.api().encoder_send;
        let pointer = self.pointer.as_ptr();
        let submit = |texture, error: &mut ErrorBuffer| unsafe {
            send(
                pointer,
                texture,
                pts_ms,
                i32::from(force_keyframe),
                i32::from(nonblocking),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let texture = frame.map_or(std::ptr::null_mut(), |f| f.texture().as_raw());
        let mut status = submit(texture, &mut error);
        if status == 2 {
            return Ok(None);
        }
        if status == 1 {
            self.receive_packets(&mut output)?;
            // Retry the retained AVFrame without another GPU conversion.
            status = submit(std::ptr::null_mut(), &mut error);
        }
        if status == 1 {
            return Err(io::Error::other(
                "hardware encoder made no send/receive progress",
            ));
        }
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        self.receive_packets(&mut output)?;
        Ok(Some(output))
    }

    fn receive_packets(&mut self, output: &mut Vec<BackendPacket>) -> io::Result<()> {
        loop {
            let mut packet = RawPacket::default();
            let mut error = ErrorBuffer::default();
            match unsafe {
                (self.library.api().encoder_receive)(
                    self.pointer.as_ptr(),
                    &mut packet,
                    error.as_mut_ptr(),
                    error.len(),
                )
            } {
                0 => {
                    if packet.data.is_null() || packet.size == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "hardware encoder returned an empty packet",
                        ));
                    }
                    // Borrowed until the next receive; copy only into final Rust storage.
                    let data = unsafe { slice::from_raw_parts(packet.data, packet.size) }.to_vec();
                    output.push(BackendPacket {
                        data,
                        pts_ms: packet.pts_ms,
                        key: packet.key,
                    });
                }
                1 => return Ok(()),
                status => return Err(status_to_error(status, error)),
            }
        }
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().encoder_close)(self.pointer.as_ptr()) };
    }
}

pub struct HwDecoder {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    info: HardwareSessionInfo,
    _thread: PhantomData<Rc<()>>,
}

impl HwDecoder {
    pub fn info(&self) -> &HardwareSessionInfo {
        &self.info
    }

    pub fn decode(&mut self, bytes: &[u8], seq: u64, pts_ms: i64) -> io::Result<Vec<DecodedFrame>> {
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "video decoder access unit must be non-empty",
            ));
        }
        let mut output = Vec::new();
        let mut error = ErrorBuffer::default();
        let mut status = unsafe {
            (self.library.api().decoder_send)(
                self.pointer.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                seq,
                pts_ms,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 1 {
            self.receive_frames(&mut output)?;
            status = unsafe {
                (self.library.api().decoder_retry)(
                    self.pointer.as_ptr(),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
        }
        if status == 1 {
            return Err(io::Error::other(
                "hardware decoder made no send/receive progress",
            ));
        }
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        self.receive_frames(&mut output)?;
        Ok(output)
    }

    fn receive_frames(&mut self, output: &mut Vec<DecodedFrame>) -> io::Result<()> {
        loop {
            let mut frame = RawDecodedFrame::default();
            let mut info = RawSessionInfo::default();
            let mut error = ErrorBuffer::default();
            match unsafe {
                (self.library.api().decoder_receive)(
                    self.pointer.as_ptr(),
                    &mut frame,
                    &mut info,
                    error.as_mut_ptr(),
                    error.len(),
                )
            } {
                0 => {
                    let bgra = if !frame.data.is_null() && frame.size > 0 {
                        let copy =
                            unsafe { slice::from_raw_parts(frame.data, frame.size) }.to_vec();
                        unsafe { (self.library.api().buffer_free)(frame.data.cast()) };
                        copy
                    } else {
                        if !frame.data.is_null() {
                            unsafe { (self.library.api().buffer_free)(frame.data.cast()) };
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "hardware decoder returned an empty frame buffer",
                        ));
                    };
                    self.info = info.into_public(self.info.codec);
                    output.push(DecodedFrame {
                        seq: frame.seq,
                        pts_ms: frame.pts_ms,
                        width: frame.width,
                        height: frame.height,
                        stride: frame.stride as usize,
                        bgra,
                        hardware: HardwareFrameEvidence {
                            adapter_luid: frame.hardware.adapter_luid,
                            format: text(&frame.hardware.format),
                            texture_width: frame.hardware.texture_width,
                            texture_height: frame.hardware.texture_height,
                            visible_width: frame.hardware.visible_width,
                            visible_height: frame.hardware.visible_height,
                        },
                    });
                }
                1 => return Ok(()),
                status => return Err(status_to_error(status, error)),
            }
        }
    }
}

impl Drop for HwDecoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().decoder_close)(self.pointer.as_ptr()) };
    }
}

/// Persistent D3D11 Flip-Model presenter bound to a top-level viewer HWND.
///
/// Owns ONE shared `AVBufferRef*` D3D11VA hardware device context so zero-copy
/// `ID3D11VideoProcessorBlt` works directly from decoded NV12 texture array
/// slices and live mid-session decoder reopens never recreate the swap chain.
pub struct HwPresenter {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    info: PresenterInfo,
}

// SAFETY: `MioPresenter` holds free-threaded D3D11/DXGI COM interfaces with
// `ID3D10Multithread::SetMultithreadProtected(TRUE)` and FFmpeg's recursive
// D3D11VA device lock. Exclusive `&mut self` ownership guarantees only one
// thread mutates the swap chain at any time.
unsafe impl Send for HwPresenter {}

impl HwPresenter {
    pub fn info(&self) -> &PresenterInfo {
        &self.info
    }

    /// Open a zero-copy hardware decoder sharing this presenter's D3D11VA
    /// device context.
    pub fn open_decoder(&self, codec: Codec) -> io::Result<HwZeroCopyDecoder> {
        let mut raw = RawSessionInfo::default();
        let mut error = ErrorBuffer::default();
        let mut pointer = std::ptr::null_mut();
        let status = unsafe {
            (self.library.api().decoder_open_with_presenter)(
                self.pointer.as_ptr(),
                codec_number(codec),
                &mut raw,
                &mut pointer,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = opened_handle(status, pointer, error)?;
        Ok(HwZeroCopyDecoder {
            library: self.library.clone(),
            pointer,
            info: raw.into_public(codec),
            _thread: PhantomData,
        })
    }

    /// Resize the DXGI Flip-Model swap chain buffers cleanly after `WM_SIZE`.
    pub fn resize(&mut self, width: u32, height: u32) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_resize)(
                self.pointer.as_ptr(),
                width,
                height,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            self.info.width = width;
            self.info.height = height;
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }

    /// Set the negotiated visible desktop dimensions so the D3D11 VideoProcessor
    /// crops hardware encoder alignment padding (e.g. AV1 1920x1082 -> 1920x1080)
    /// to match pointer letterboxing pixel-for-pixel.
    pub fn set_expected_size(&mut self, width: u32, height: u32) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_set_expected_size)(
                self.pointer.as_ptr(),
                width,
                height,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }

    pub fn retire_candidate(&mut self) {
        unsafe { (self.library.api().presenter_retire_candidate)(self.pointer.as_ptr()) }
    }

    /// The sequence is returned only when DXGI actually accepted the picture.
    pub fn present_candidate(&mut self, vsync: bool) -> io::Result<Option<u64>> {
        let mut result = RawPresentResult::default();
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_present_candidate)(
                self.pointer.as_ptr(),
                i32::from(vsync),
                &mut result,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        Ok((result.presented != 0).then_some(result.seq))
    }

    /// Repaint the committed picture (or opaque black) without advancing playback.
    pub fn repaint(&mut self, vsync: bool) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_repaint)(
                self.pointer.as_ptr(),
                i32::from(vsync),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }

    /// Clear the swap chain backbuffer to opaque black and present.
    pub fn clear(&mut self, vsync: bool) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_clear)(
                self.pointer.as_ptr(),
                i32::from(vsync),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }

    /// Tear down and recreate the D3D11 device and DXGI swap chain after
    /// `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`. Callers must
    /// reopen any active [`HwZeroCopyDecoder`] afterwards.
    pub fn recover(&mut self, width: u32, height: u32) -> io::Result<()> {
        let mut raw = RawPresenterInfo::default();
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_recover)(
                self.pointer.as_ptr(),
                width,
                height,
                &mut raw,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            self.info = raw.into_public();
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }
}

impl Drop for HwPresenter {
    fn drop(&mut self) {
        unsafe { (self.library.api().presenter_close)(self.pointer.as_ptr()) };
    }
}

/// Hardware D3D11VA decoder sharing an [`HwPresenter`]'s `AVBufferRef*` device
/// context for zero-copy `ID3D11VideoProcessorBlt` presentation.
pub struct HwZeroCopyDecoder {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    info: HardwareSessionInfo,
    _thread: PhantomData<Rc<()>>,
}

unsafe extern "C" fn release_packet(capacity: *mut c_void, data: *mut u8) {
    // SAFETY: the callback receives the original Vec allocation and capacity
    // exactly once, after all readers have released it. u8 needs no drop.
    unsafe { drop(Vec::from_raw_parts(data, 0, capacity.addr())) };
}

fn padded_packet(mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    bytes
        .try_reserve(HwZeroCopyDecoder::INPUT_PADDING)
        .map_err(io::Error::other)?;
    bytes.resize(bytes.len() + HwZeroCopyDecoder::INPUT_PADDING, 0);
    Ok(bytes)
}

impl HwZeroCopyDecoder {
    /// Reserve this much extra capacity when reading the AU. Keep len equal
    /// to the payload length: decode_owned appends the required zero padding.
    pub const INPUT_PADDING: usize = 64;

    pub fn info(&self) -> &HardwareSessionInfo {
        &self.info
    }

    /// Discard reference state and the uncommitted candidate on a transport
    /// reset. Only reuse a healthy decoder with unchanged headers, dimensions,
    /// rotation and surface. Resume at validated random access; reopen on error.
    pub fn flush(&mut self, presenter: &mut HwPresenter) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().decoder_flush)(
                self.pointer.as_ptr(),
                presenter.pointer.as_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        Ok(())
    }

    pub fn decode_and_present(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: &[u8],
        seq: u64,
        pts_ms: i64,
        vsync: bool,
    ) -> io::Result<Vec<PresentedFrame>> {
        self.decode_zero_copy(presenter, Cow::Borrowed(bytes), seq, pts_ms, Some(vsync))
    }

    pub fn decode_only(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: &[u8],
        seq: u64,
        pts_ms: i64,
    ) -> io::Result<Vec<PresentedFrame>> {
        self.decode_zero_copy(presenter, Cow::Borrowed(bytes), seq, pts_ms, None)
    }

    /// Transfer the AU to FFmpeg. None queues a candidate as in decode_only;
    /// Some(vsync) presents immediately as in decode_and_present.
    pub fn decode_owned(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: Vec<u8>,
        seq: u64,
        pts_ms: i64,
        present_vsync: Option<bool>,
    ) -> io::Result<Vec<PresentedFrame>> {
        self.decode_zero_copy(presenter, Cow::Owned(bytes), seq, pts_ms, present_vsync)
    }

    fn decode_zero_copy(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: Cow<'_, [u8]>,
        seq: u64,
        pts_ms: i64,
        present_vsync: Option<bool>,
    ) -> io::Result<Vec<PresentedFrame>> {
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "video decoder access unit must be non-empty",
            ));
        }
        let mut output = Vec::new();
        let mut error = ErrorBuffer::default();
        let present = present_vsync.is_some();
        let vsync = present_vsync.unwrap_or(false);
        let mut status = match bytes {
            Cow::Borrowed(bytes) => unsafe {
                (self.library.api().decoder_send)(
                    self.pointer.as_ptr(),
                    bytes.as_ptr(),
                    bytes.len(),
                    seq,
                    pts_ms,
                    error.as_mut_ptr(),
                    error.len(),
                )
            },
            Cow::Owned(bytes) => {
                let len = bytes.len();
                let mut bytes = std::mem::ManuallyDrop::new(padded_packet(bytes)?);
                // The opaque callback argument holds an integer, not a pointer
                // to a second heap allocation.
                let capacity = std::ptr::without_provenance_mut(bytes.capacity());
                // SAFETY: padding is initialized and the allocation is kept
                // alive until FFmpeg invokes release_packet exactly once.
                unsafe {
                    (self.library.api().decoder_send_owned)(
                        self.pointer.as_ptr(),
                        bytes.as_mut_ptr(),
                        len,
                        seq,
                        pts_ms,
                        release_packet,
                        capacity,
                        error.as_mut_ptr(),
                        error.len(),
                    )
                }
            }
        };
        if status == 1 {
            self.receive_zero_copy(presenter, present, vsync, &mut output)?;
            status = unsafe {
                (self.library.api().decoder_retry)(
                    self.pointer.as_ptr(),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
        }
        if status == 1 {
            return Err(io::Error::other(
                "hardware decoder made no send/receive progress",
            ));
        }
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        self.receive_zero_copy(presenter, present, vsync, &mut output)?;
        Ok(output)
    }

    fn receive_zero_copy(
        &mut self,
        presenter: &mut HwPresenter,
        present: bool,
        vsync: bool,
        output: &mut Vec<PresentedFrame>,
    ) -> io::Result<()> {
        loop {
            let mut result = RawPresentResult::default();
            let mut info = RawSessionInfo::default();
            let mut error = ErrorBuffer::default();
            let status = if present {
                unsafe {
                    (self.library.api().decoder_receive_present)(
                        self.pointer.as_ptr(),
                        presenter.pointer.as_ptr(),
                        i32::from(vsync),
                        &mut result,
                        &mut info,
                        error.as_mut_ptr(),
                        error.len(),
                    )
                }
            } else {
                unsafe {
                    (self.library.api().decoder_receive_only)(
                        self.pointer.as_ptr(),
                        presenter.pointer.as_ptr(),
                        &mut result,
                        &mut info,
                        error.as_mut_ptr(),
                        error.len(),
                    )
                }
            };
            match status {
                0 => {
                    self.info = info.into_public(self.info.codec);
                    output.push(PresentedFrame {
                        seq: result.seq,
                        pts_ms: result.pts_ms,
                        visible_width: result.visible_width,
                        visible_height: result.visible_height,
                        coded_width: result.coded_width,
                        coded_height: result.coded_height,
                        presented: result.presented != 0,
                        present_us: result.present_us,
                        hardware: HardwareFrameEvidence {
                            adapter_luid: result.hardware.adapter_luid,
                            format: text(&result.hardware.format),
                            texture_width: result.hardware.texture_width,
                            texture_height: result.hardware.texture_height,
                            visible_width: result.hardware.visible_width,
                            visible_height: result.hardware.visible_height,
                        },
                    });
                }
                1 => return Ok(()),
                _ => return Err(status_to_error(status, error)),
            }
        }
    }
}

impl Drop for HwZeroCopyDecoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().decoder_close)(self.pointer.as_ptr()) };
    }
}

/// 48 kHz stereo `libopus` encoder (`lowdelay`, 20 ms frames, constrained VBR).
pub struct OpusEncoder {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    sample_rate: u32,
    channels: u32,
    frame_samples_per_ch: usize,
    bitrate_bps: u32,
}

// SAFETY: `MioOpusEncoder` owns only pure-C FFmpeg `libopus` encoder state with
// no thread-affine COM/D3D11 handles; `&mut self` enforces exclusive access.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const CHANNELS: u32 = 2;
    pub const DEFAULT_BITRATE_BPS: u32 = 128_000;

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    pub fn frame_samples_per_ch(&self) -> usize {
        self.frame_samples_per_ch
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// Encode exactly one interleaved stereo `f32` frame (`960 * 2 = 1920`
    /// floats) into zero or more Opus packets.
    pub fn encode(
        &mut self,
        interleaved_pcm: &[f32],
        pts_samples: i64,
    ) -> io::Result<Vec<OpusEncodedPacket>> {
        let expected_len = self.frame_samples_per_ch * self.channels as usize;
        if interleaved_pcm.len() != expected_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Opus encoder expects {expected_len} interleaved f32 samples (got {})",
                    interleaved_pcm.len()
                ),
            ));
        }
        let mut output = Vec::new();
        let mut error = ErrorBuffer::default();
        let mut status = unsafe {
            (self.library.api().opus_encoder_send)(
                self.pointer.as_ptr(),
                interleaved_pcm.as_ptr(),
                self.frame_samples_per_ch,
                pts_samples,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 1 {
            self.receive_packets(&mut output)?;
            status = unsafe {
                (self.library.api().opus_encoder_send)(
                    self.pointer.as_ptr(),
                    interleaved_pcm.as_ptr(),
                    self.frame_samples_per_ch,
                    pts_samples,
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
        }
        if status == 1 {
            return Err(io::Error::other(
                "Opus encoder made no send/receive progress",
            ));
        }
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        self.receive_packets(&mut output)?;
        Ok(output)
    }

    fn receive_packets(&mut self, output: &mut Vec<OpusEncodedPacket>) -> io::Result<()> {
        loop {
            let mut packet = RawAudioPacket::default();
            let mut error = ErrorBuffer::default();
            match unsafe {
                (self.library.api().opus_encoder_receive)(
                    self.pointer.as_ptr(),
                    &mut packet,
                    error.as_mut_ptr(),
                    error.len(),
                )
            } {
                0 => {
                    let data = if packet.size > 0 && !packet.data.is_null() {
                        // The encoder retains the AVPacket until the next receive.
                        unsafe { slice::from_raw_parts(packet.data, packet.size) }.to_vec()
                    } else {
                        Vec::new()
                    };
                    output.push(OpusEncodedPacket {
                        data,
                        pts_samples: packet.pts_samples,
                    });
                }
                1 => return Ok(()),
                status => return Err(status_to_error(status, error)),
            }
        }
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().opus_encoder_close)(self.pointer.as_ptr()) };
    }
}

/// 48 kHz stereo `libopus` decoder outputting interleaved `f32` PCM.
pub struct OpusDecoder {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    sample_rate: u32,
    channels: u32,
}

// SAFETY: `MioOpusDecoder` owns only pure-C FFmpeg `libopus` decoder and
// optional `SwrContext` state; `&mut self` enforces exclusive access.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const CHANNELS: u32 = 2;

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Decode one non-empty Opus packet into interleaved 48 kHz stereo `f32` PCM.
    pub fn decode(&mut self, packet: &[u8]) -> io::Result<Vec<f32>> {
        let mut output = Vec::new();
        self.decode_into(packet, &mut output)?;
        Ok(output)
    }

    /// Replace the caller's samples, retaining capacity between packets.
    pub fn decode_into(&mut self, packet: &[u8], output: &mut Vec<f32>) -> io::Result<()> {
        output.clear();
        if packet.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Opus decoder packet must be non-empty",
            ));
        }
        let mut error = ErrorBuffer::default();
        let mut status = unsafe {
            (self.library.api().opus_decoder_send)(
                self.pointer.as_ptr(),
                packet.as_ptr(),
                packet.len(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 1 {
            self.receive_pcm(output)?;
            status = unsafe {
                (self.library.api().opus_decoder_send)(
                    self.pointer.as_ptr(),
                    packet.as_ptr(),
                    packet.len(),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
        }
        if status == 1 {
            return Err(io::Error::other(
                "Opus decoder made no send/receive progress",
            ));
        }
        if status != 0 {
            return Err(status_to_error(status, error));
        }
        self.receive_pcm(output)?;
        Ok(())
    }

    /// Flush internal decoder buffers when switching audio epochs.
    pub fn reset(&mut self) {
        unsafe { (self.library.api().opus_decoder_reset)(self.pointer.as_ptr()) };
    }

    fn receive_pcm(&mut self, output: &mut Vec<f32>) -> io::Result<()> {
        loop {
            let mut pcm = RawAudioPcm::default();
            let mut error = ErrorBuffer::default();
            match unsafe {
                (self.library.api().opus_decoder_receive)(
                    self.pointer.as_ptr(),
                    &mut pcm,
                    error.as_mut_ptr(),
                    error.len(),
                )
            } {
                0 => {
                    if pcm.samples_per_ch > 0 {
                        if pcm.samples.is_null() || pcm.channels != self.channels {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid Opus PCM frame",
                            ));
                        }
                        let count = pcm_sample_count(pcm.samples_per_ch, self.channels)?;
                        // Borrowed from the decoder until the next receive.
                        let slice = unsafe { slice::from_raw_parts(pcm.samples, count) };
                        output.extend_from_slice(slice);
                    }
                }
                1 => return Ok(()),
                status => return Err(status_to_error(status, error)),
            }
        }
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().opus_decoder_close)(self.pointer.as_ptr()) };
    }
}

/// 48 kHz stereo `f32` -> `f32` `libswresample` clock-drift compensator.
pub struct AudioResampler {
    library: Arc<Library>,
    pointer: NonNull<c_void>,
    sample_rate: u32,
    channels: u32,
}

// SAFETY: `MioAudioResampler` owns only a pure-C `SwrContext`; `&mut self`
// enforces exclusive access.
unsafe impl Send for AudioResampler {}

impl AudioResampler {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const CHANNELS: u32 = 2;

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Apply soft resampling drift compensation via `swr_set_compensation`.
    /// Passing `(0, 0)` restores 1:1 passthrough resampling.
    pub fn set_compensation(
        &mut self,
        sample_delta: i32,
        compensation_distance: i32,
    ) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().audio_resampler_set_compensation)(
                self.pointer.as_ptr(),
                sample_delta,
                compensation_distance,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(status_to_error(status, error))
        }
    }

    /// Process interleaved 48 kHz stereo `f32` samples through the resampler.
    pub fn process(&mut self, input_interleaved_pcm: &[f32]) -> io::Result<Vec<f32>> {
        let mut output = Vec::new();
        self.process_into(input_interleaved_pcm, &mut output)?;
        Ok(output)
    }

    /// Resample directly into reusable storage. Output length is the actual
    /// interleaved sample count, including drift correction.
    pub fn process_into(
        &mut self,
        input_interleaved_pcm: &[f32],
        output: &mut Vec<f32>,
    ) -> io::Result<()> {
        output.clear();
        let channels = self.channels as usize;
        if !input_interleaved_pcm.len().is_multiple_of(channels) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "audio resampler input length {} is not a multiple of {channels} channels",
                    input_interleaved_pcm.len()
                ),
            ));
        }
        if input_interleaved_pcm.is_empty() {
            return Ok(());
        }
        let samples_per_ch = input_interleaved_pcm.len() / channels;
        let mut error = ErrorBuffer::default();
        loop {
            let mut pcm = RawAudioPcm {
                samples: output.as_mut_ptr(),
                samples_per_ch: output.capacity() / channels,
                channels: self.channels,
                sample_rate: self.sample_rate,
            };
            let status = unsafe {
                (self.library.api().audio_resampler_process)(
                    self.pointer.as_ptr(),
                    input_interleaved_pcm.as_ptr(),
                    samples_per_ch,
                    &mut pcm,
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
            if status != 0 && status != 1 {
                return Err(status_to_error(status, error));
            }
            let count = pcm_sample_count(pcm.samples_per_ch, self.channels)?;
            if status == 1 && count > output.capacity() {
                // Capacity query consumed no samples and did not advance swr.
                output.try_reserve(count).map_err(io::Error::other)?;
                continue;
            }
            if status != 0 || count > output.capacity() || pcm.channels != self.channels {
                return Err(io::Error::other("invalid resampler output size"));
            }
            // SAFETY: ABI 8 writes exactly count packed floats on success.
            unsafe { output.set_len(count) };
            return Ok(());
        }
    }

    /// Return the internal resampler delay in samples per channel at 48 kHz.
    pub fn delay_samples(&mut self) -> i64 {
        unsafe { (self.library.api().audio_resampler_delay)(self.pointer.as_ptr()) }
    }
}

impl Drop for AudioResampler {
    fn drop(&mut self) {
        unsafe { (self.library.api().audio_resampler_close)(self.pointer.as_ptr()) };
    }
}

fn pcm_sample_count(frames: usize, channels: u32) -> io::Result<usize> {
    frames
        .checked_mul(channels as usize)
        .filter(|&n| n <= isize::MAX as usize / size_of::<f32>())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PCM sample count overflow"))
}

fn status_to_error(status: i32, error: ErrorBuffer) -> io::Error {
    HwBackend::error_from_status(status, text(&error.0))
}

fn opened_handle(
    status: i32,
    pointer: *mut c_void,
    error: ErrorBuffer,
) -> io::Result<NonNull<c_void>> {
    if status != 0 {
        return Err(status_to_error(status, error));
    }
    NonNull::new(pointer).ok_or_else(|| io::Error::other("media bridge returned a null handle"))
}

struct Library {
    module: HMODULE,
    api: Option<Api>,
}

// SAFETY: Library owns only an immutable OS module handle and immutable C
// function pointers. Windows permits LoadLibrary/FreeLibrary on different
// threads. Each live codec session retains its own Arc, so the final unload
// cannot race any call through this table. Mutable FFmpeg/D3D11 session state
// lives in !Send HwEncoder/HwDecoder values, never in Library.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    fn api(&self) -> &Api {
        self.api.as_ref().expect("validated media bridge API")
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

type OpenEncoder = unsafe extern "C" fn(
    *mut c_void,
    i32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    i32,
    u32,
    i32,
    *mut RawSessionInfo,
    *mut *mut c_void,
    *mut c_char,
    usize,
) -> i32;
type SetEncoderBitrate = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_char, usize) -> i32;
type SendEncoder =
    unsafe extern "C" fn(*mut c_void, *mut c_void, i64, i32, i32, *mut c_char, usize) -> i32;
type ReceiveEncoder = unsafe extern "C" fn(*mut c_void, *mut RawPacket, *mut c_char, usize) -> i32;
type OpenDecoder =
    unsafe extern "C" fn(i32, *mut RawSessionInfo, *mut *mut c_void, *mut c_char, usize) -> i32;
type SendDecoder =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, u64, i64, *mut c_char, usize) -> i32;
type SendOwnedDecoder = unsafe extern "C" fn(
    *mut c_void,
    *mut u8,
    usize,
    u64,
    i64,
    unsafe extern "C" fn(*mut c_void, *mut u8),
    *mut c_void,
    *mut c_char,
    usize,
) -> i32;
type ReceiveDecoder = unsafe extern "C" fn(
    *mut c_void,
    *mut RawDecodedFrame,
    *mut RawSessionInfo,
    *mut c_char,
    usize,
) -> i32;
type OpenPresenter = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    *mut RawPresenterInfo,
    *mut *mut c_void,
    *mut c_char,
    usize,
) -> i32;
type ResizePresenter = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_char, usize) -> i32;
type PresentCandidate =
    unsafe extern "C" fn(*mut c_void, i32, *mut RawPresentResult, *mut c_char, usize) -> i32;
type PresentFlagOp = unsafe extern "C" fn(*mut c_void, i32, *mut c_char, usize) -> i32;
type RecoverPresenter =
    unsafe extern "C" fn(*mut c_void, u32, u32, *mut RawPresenterInfo, *mut c_char, usize) -> i32;
type OpenDecoderWithPresenter = unsafe extern "C" fn(
    *mut c_void,
    i32,
    *mut RawSessionInfo,
    *mut *mut c_void,
    *mut c_char,
    usize,
) -> i32;
type ReceivePresentDecoder = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    i32,
    *mut RawPresentResult,
    *mut RawSessionInfo,
    *mut c_char,
    usize,
) -> i32;
type ReceiveOnlyDecoder = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    *mut RawPresentResult,
    *mut RawSessionInfo,
    *mut c_char,
    usize,
) -> i32;
type CloseSession = unsafe extern "C" fn(*mut c_void);
type OpenOpusEncoder =
    unsafe extern "C" fn(u32, u32, u32, *mut u32, *mut c_char, usize) -> *mut c_void;
type SendOpusEncoder =
    unsafe extern "C" fn(*mut c_void, *const f32, usize, i64, *mut c_char, usize) -> i32;
type ReceiveOpusEncoder =
    unsafe extern "C" fn(*mut c_void, *mut RawAudioPacket, *mut c_char, usize) -> i32;
type OpenOpusDecoder = unsafe extern "C" fn(u32, u32, *mut c_char, usize) -> *mut c_void;
type SendOpusDecoder =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut c_char, usize) -> i32;
type ReceiveOpusDecoder =
    unsafe extern "C" fn(*mut c_void, *mut RawAudioPcm, *mut c_char, usize) -> i32;
type OpenAudioResampler = unsafe extern "C" fn(u32, u32, *mut c_char, usize) -> *mut c_void;
type SetResamplerCompensation =
    unsafe extern "C" fn(*mut c_void, i32, i32, *mut c_char, usize) -> i32;
type ProcessAudioResampler = unsafe extern "C" fn(
    *mut c_void,
    *const f32,
    usize,
    *mut RawAudioPcm,
    *mut c_char,
    usize,
) -> i32;
type AudioResamplerDelay = unsafe extern "C" fn(*mut c_void) -> i64;

struct Api {
    validate: unsafe extern "C" fn(*mut c_char, usize) -> i32,
    configuration: unsafe extern "C" fn() -> *const c_char,
    license: unsafe extern "C" fn() -> *const c_char,
    buffer_free: unsafe extern "C" fn(*mut c_void),
    encoder_open: OpenEncoder,
    encoder_set_bitrate: SetEncoderBitrate,
    encoder_send: SendEncoder,
    encoder_receive: ReceiveEncoder,
    encoder_close: CloseSession,
    decoder_open: OpenDecoder,
    decoder_send: SendDecoder,
    decoder_send_owned: SendOwnedDecoder,
    decoder_retry: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> i32,
    decoder_flush: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_char, usize) -> i32,
    decoder_receive: ReceiveDecoder,
    decoder_close: CloseSession,
    presenter_open: OpenPresenter,
    presenter_resize: ResizePresenter,
    presenter_set_expected_size: ResizePresenter,
    presenter_retire_candidate: CloseSession,
    presenter_present_candidate: PresentCandidate,
    presenter_repaint: PresentFlagOp,
    presenter_clear: PresentFlagOp,
    presenter_recover: RecoverPresenter,
    presenter_close: CloseSession,
    decoder_open_with_presenter: OpenDecoderWithPresenter,
    decoder_receive_present: ReceivePresentDecoder,
    decoder_receive_only: ReceiveOnlyDecoder,
    opus_encoder_open: OpenOpusEncoder,
    opus_encoder_send: SendOpusEncoder,
    opus_encoder_receive: ReceiveOpusEncoder,
    opus_encoder_close: CloseSession,
    opus_decoder_open: OpenOpusDecoder,
    opus_decoder_send: SendOpusDecoder,
    opus_decoder_receive: ReceiveOpusDecoder,
    opus_decoder_reset: CloseSession,
    opus_decoder_close: CloseSession,
    audio_resampler_open: OpenAudioResampler,
    audio_resampler_set_compensation: SetResamplerCompensation,
    audio_resampler_process: ProcessAudioResampler,
    audio_resampler_delay: AudioResamplerDelay,
    audio_resampler_close: CloseSession,
}

impl Api {
    unsafe fn load(module: HMODULE) -> io::Result<Self> {
        unsafe {
            // Check the ABI before resolving or calling any version-specific entry point.
            let lookup = |name: &CStr| GetProcAddress(module, PCSTR(name.as_ptr().cast()));
            let abi: unsafe extern "C" fn() -> u32 = symbol(lookup, c"mio_ffmpeg_bridge_abi")?;
            Self::validate_abi(abi())?;
            Self::resolve(lookup)
        }
    }

    fn validate_abi(actual: u32) -> io::Result<()> {
        if actual != BRIDGE_ABI_VERSION {
            return Err(io::Error::other(format!(
                "media bridge ABI does not match this adapter (expected {BRIDGE_ABI_VERSION}, got {actual})"
            )));
        }
        Ok(())
    }

    unsafe fn resolve(lookup: impl Fn(&CStr) -> FARPROC + Copy) -> io::Result<Self> {
        unsafe {
            Ok(Self {
                validate: symbol(lookup, c"mio_ffmpeg_validate")?,
                configuration: symbol(lookup, c"mio_ffmpeg_configuration")?,
                license: symbol(lookup, c"mio_ffmpeg_license")?,
                buffer_free: symbol(lookup, c"mio_buffer_free")?,
                encoder_open: symbol(lookup, c"mio_encoder_open")?,
                encoder_set_bitrate: symbol(lookup, c"mio_encoder_set_bitrate")?,
                encoder_send: symbol(lookup, c"mio_encoder_send")?,
                encoder_receive: symbol(lookup, c"mio_encoder_receive")?,
                encoder_close: symbol(lookup, c"mio_encoder_close")?,
                decoder_open: symbol(lookup, c"mio_decoder_open")?,
                decoder_send: symbol(lookup, c"mio_decoder_send")?,
                decoder_send_owned: symbol(lookup, c"mio_decoder_send_owned")?,
                decoder_retry: symbol(lookup, c"mio_decoder_retry")?,
                decoder_flush: symbol(lookup, c"mio_decoder_flush")?,
                decoder_receive: symbol(lookup, c"mio_decoder_receive")?,
                decoder_close: symbol(lookup, c"mio_decoder_close")?,
                presenter_open: symbol(lookup, c"mio_presenter_open")?,
                presenter_resize: symbol(lookup, c"mio_presenter_resize")?,
                presenter_set_expected_size: symbol(lookup, c"mio_presenter_set_expected_size")?,
                presenter_retire_candidate: symbol(lookup, c"mio_presenter_retire_candidate")?,
                presenter_present_candidate: symbol(lookup, c"mio_presenter_present_candidate")?,
                presenter_repaint: symbol(lookup, c"mio_presenter_repaint")?,
                presenter_clear: symbol(lookup, c"mio_presenter_clear")?,
                presenter_recover: symbol(lookup, c"mio_presenter_recover")?,
                presenter_close: symbol(lookup, c"mio_presenter_close")?,
                decoder_open_with_presenter: symbol(lookup, c"mio_decoder_open_with_presenter")?,
                decoder_receive_present: symbol(lookup, c"mio_decoder_receive_present")?,
                decoder_receive_only: symbol(lookup, c"mio_decoder_receive_only")?,
                opus_encoder_open: symbol(lookup, c"mio_opus_encoder_open")?,
                opus_encoder_send: symbol(lookup, c"mio_opus_encoder_send")?,
                opus_encoder_receive: symbol(lookup, c"mio_opus_encoder_receive")?,
                opus_encoder_close: symbol(lookup, c"mio_opus_encoder_close")?,
                opus_decoder_open: symbol(lookup, c"mio_opus_decoder_open")?,
                opus_decoder_send: symbol(lookup, c"mio_opus_decoder_send")?,
                opus_decoder_receive: symbol(lookup, c"mio_opus_decoder_receive")?,
                opus_decoder_reset: symbol(lookup, c"mio_opus_decoder_reset")?,
                opus_decoder_close: symbol(lookup, c"mio_opus_decoder_close")?,
                audio_resampler_open: symbol(lookup, c"mio_audio_resampler_open")?,
                audio_resampler_set_compensation: symbol(
                    lookup,
                    c"mio_audio_resampler_set_compensation",
                )?,
                audio_resampler_process: symbol(lookup, c"mio_audio_resampler_process")?,
                audio_resampler_delay: symbol(lookup, c"mio_audio_resampler_delay")?,
                audio_resampler_close: symbol(lookup, c"mio_audio_resampler_close")?,
            })
        }
    }
}

unsafe fn symbol<T: Copy>(lookup: impl Fn(&CStr) -> FARPROC, name: &CStr) -> io::Result<T> {
    let address = lookup(name).ok_or_else(|| {
        io::Error::other(format!("media bridge lacks {}", name.to_string_lossy()))
    })?;
    // Every instantiation is one of the C function-pointer types declared above.
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

fn codec_number(codec: Codec) -> i32 {
    match codec {
        Codec::H264 => 0,
        Codec::Hevc => 1,
        Codec::Av1 => 2,
    }
}

fn text(value: &[c_char]) -> String {
    let bytes: Vec<u8> = value
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

struct ErrorBuffer([c_char; 1024]);

impl Default for ErrorBuffer {
    fn default() -> Self {
        Self([0; 1024])
    }
}

impl ErrorBuffer {
    fn as_mut_ptr(&mut self) -> *mut c_char {
        self.0.as_mut_ptr()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn into_error(self) -> io::Error {
        io::Error::other(text(&self.0))
    }
}

#[repr(C)]
struct RawSessionInfo {
    codec: i32,
    adapter_luid: i64,
    vendor_id: u32,
    device_id: u32,
    visible_width: u32,
    visible_height: u32,
    coded_width: u32,
    coded_height: u32,
    adapter_name: [c_char; 256],
    implementation: [c_char; 64],
    ffmpeg_version: [c_char; 128],
    hardware_format: [c_char; 32],
    alignment: [c_char; 32],
}

impl RawSessionInfo {
    fn into_public(self, codec: Codec) -> HardwareSessionInfo {
        HardwareSessionInfo {
            codec,
            implementation: text(&self.implementation),
            adapter: AdapterInfo {
                name: text(&self.adapter_name),
                luid: self.adapter_luid,
                vendor_id: self.vendor_id,
                device_id: self.device_id,
            },
            ffmpeg_version: text(&self.ffmpeg_version),
            hardware_frame_format: text(&self.hardware_format),
            visible_width: self.visible_width,
            visible_height: self.visible_height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            alignment: text(&self.alignment),
        }
    }
}

#[repr(C)]
struct RawPacket {
    data: *const u8,
    size: usize,
    pts_ms: i64,
    key: i32,
}

#[repr(C)]
struct RawFrameEvidence {
    adapter_luid: i64,
    texture_width: u32,
    texture_height: u32,
    visible_width: u32,
    visible_height: u32,
    format: [c_char; 32],
}

#[repr(C)]
struct RawDecodedFrame {
    data: *mut u8,
    size: usize,
    seq: u64,
    pts_ms: i64,
    width: u32,
    height: u32,
    stride: u32,
    hardware: RawFrameEvidence,
}

#[repr(C)]
struct RawPresenterInfo {
    adapter_luid: i64,
    vendor_id: u32,
    device_id: u32,
    allow_tearing: u32,
    width: u32,
    height: u32,
    adapter_name: [c_char; 256],
    ffmpeg_version: [c_char; 128],
}

impl RawPresenterInfo {
    fn into_public(self) -> PresenterInfo {
        PresenterInfo {
            adapter: AdapterInfo {
                name: text(&self.adapter_name),
                luid: self.adapter_luid,
                vendor_id: self.vendor_id,
                device_id: self.device_id,
            },
            ffmpeg_version: text(&self.ffmpeg_version),
            allow_tearing: self.allow_tearing != 0,
            width: self.width,
            height: self.height,
        }
    }
}

#[repr(C)]
struct RawPresentResult {
    seq: u64,
    pts_ms: i64,
    visible_width: u32,
    visible_height: u32,
    coded_width: u32,
    coded_height: u32,
    presented: u32,
    present_us: u32,
    hardware: RawFrameEvidence,
}

#[repr(C)]
struct RawAudioPacket {
    data: *const u8,
    size: usize,
    pts_samples: i64,
}

#[repr(C)]
struct RawAudioPcm {
    samples: *mut f32,
    samples_per_ch: usize,
    channels: u32,
    sample_rate: u32,
}

macro_rules! zeroed_default {
    ($($name:ty),+) => { $(impl Default for $name {
        fn default() -> Self { unsafe { std::mem::zeroed() } }
    })+ };
}

zeroed_default!(
    RawSessionInfo,
    RawPacket,
    RawFrameEvidence,
    RawDecodedFrame,
    RawPresenterInfo,
    RawPresentResult,
    RawAudioPacket,
    RawAudioPcm
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_packet_zeroes_spare_bytes_without_moving_the_payload() {
        let mut bytes = vec![0xa5; 3 + HwZeroCopyDecoder::INPUT_PADDING];
        bytes.truncate(3);
        let data = bytes.as_mut_ptr();
        let mut owner = std::mem::ManuallyDrop::new(padded_packet(bytes).unwrap());
        assert_eq!(owner.as_ptr(), data.cast_const());
        assert_eq!(&owner[..3], &[0xa5; 3]);
        assert_eq!(&owner[3..], &[0; HwZeroCopyDecoder::INPUT_PADDING]);
        let capacity = std::ptr::without_provenance_mut(owner.capacity());
        unsafe { release_packet(capacity, owner.as_mut_ptr()) };
    }

    #[test]
    fn interleaved_capacity_uses_actual_drift_corrected_frames() {
        for frames in [0, 957, 960, 963] {
            assert_eq!(pcm_sample_count(frames, 2).unwrap(), frames * 2);
        }
        assert!(pcm_sample_count(usize::MAX, 2).is_err());
        assert!(pcm_sample_count(isize::MAX as usize / 4, 2).is_err());
    }

    #[test]
    fn rejects_old_or_incomplete_presentation_contract() {
        assert!(Api::validate_abi(6).is_err());
        assert!(Api::validate_abi(7).is_err());
        Api::validate_abi(8).unwrap();
        unsafe extern "system" fn unused() -> isize {
            unreachable!()
        }
        for missing in [
            c"mio_presenter_set_expected_size",
            c"mio_presenter_retire_candidate",
            c"mio_presenter_present_candidate",
            c"mio_presenter_repaint",
            c"mio_decoder_send_owned",
            c"mio_decoder_retry",
            c"mio_decoder_flush",
        ] {
            // SAFETY: resolve only fills the table; no function pointer is invoked.
            let result = unsafe { Api::resolve(|name| (name != missing).then_some(unused)) };
            assert_eq!(
                result.err().unwrap().to_string(),
                format!("media bridge lacks {}", missing.to_str().unwrap())
            );
        }
    }

    #[test]
    fn failed_open_and_runtime_use_the_same_status_even_without_diagnostics() {
        for code in [HwBackend::ERR_DEVICE_LOST, HwBackend::ERR_UNSUPPORTED] {
            let open =
                opened_handle(code, std::ptr::null_mut(), ErrorBuffer::default()).unwrap_err();
            let runtime = status_to_error(code, ErrorBuffer::default());
            assert_eq!(open.kind(), runtime.kind());
            assert_eq!(is_device_lost(&open), is_device_lost(&runtime));
            assert_eq!(is_device_lost(&open), code == HwBackend::ERR_DEVICE_LOST);
        }
    }
}
