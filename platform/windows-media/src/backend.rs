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
        Foundation::{FreeLibrary, HMODULE},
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

/// Sentinel error returned inside `io::Error` when DXGI reports
/// `DXGI_ERROR_DEVICE_REMOVED` or `DXGI_ERROR_DEVICE_RESET`.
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

const MIO_ERR_DEVICE_LOST: i32 = -2;

#[derive(Clone)]
pub struct HwBackend {
    library: Arc<Library>,
}

impl HwBackend {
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
        if unsafe { (api.abi)() } != 4 {
            return Err(io::Error::other(
                "media bridge ABI does not match this adapter",
            ));
        }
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

    /// Use the capture's exact device/LUID and the extracted RustDesk session
    /// parameters. Conversion/scaling to encoder NV12 remains on the GPU.
    pub fn open_encoder(
        &self,
        capture: &DesktopCapture,
        parameters: EncoderParameters,
    ) -> io::Result<HwEncoder> {
        let mut raw = RawSessionInfo::default();
        let mut error = ErrorBuffer::default();
        let pointer = unsafe {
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
                &mut raw,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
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
        let pointer = unsafe {
            (self.library.api().decoder_open)(
                codec_number(codec),
                &mut raw,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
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
        let pointer = unsafe {
            (self.library.api().presenter_open)(
                hwnd as *mut c_void,
                width,
                height,
                &mut raw,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
        Ok(HwPresenter {
            library: self.library.clone(),
            pointer,
            info: raw.into_public(),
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
            _ => Err(error.into_error()),
        }
    }

    pub fn encode(
        &mut self,
        frame: &CapturedFrame<'_>,
        pts_ms: i64,
        force_keyframe: bool,
    ) -> io::Result<Vec<BackendPacket>> {
        if frame.info().adapter.luid != self.capture_adapter_luid {
            return Err(io::Error::other(
                "capture frame is from another adapter LUID",
            ));
        }
        let mut output = Vec::new();
        let mut error = ErrorBuffer::default();
        let mut status = unsafe {
            (self.library.api().encoder_send)(
                self.pointer.as_ptr(),
                frame.texture().as_raw(),
                pts_ms,
                i32::from(force_keyframe),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status == 1 {
            self.receive_packets(&mut output)?;
            // FFmpeg's send/receive contract permits retrying the same input
            // after draining. A second EAGAIN indicates no API progress.
            status = unsafe {
                (self.library.api().encoder_send)(
                    self.pointer.as_ptr(),
                    frame.texture().as_raw(),
                    pts_ms,
                    i32::from(force_keyframe),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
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
        Ok(output)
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
                    let data = unsafe { slice::from_raw_parts(packet.data, packet.size) }.to_vec();
                    unsafe { (self.library.api().buffer_free)(packet.data.cast()) };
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
                    let bgra = unsafe { slice::from_raw_parts(frame.data, frame.size) }.to_vec();
                    unsafe { (self.library.api().buffer_free)(frame.data.cast()) };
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
        let pointer = unsafe {
            (self.library.api().decoder_open_with_presenter)(
                self.pointer.as_ptr(),
                codec_number(codec),
                &mut raw,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pointer = NonNull::new(pointer).ok_or_else(|| error.into_error())?;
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

    /// Re-blit and present the last cached hardware frame (or opaque black if
    /// no frame has been decoded yet), e.g. immediately after `WM_SIZE`.
    pub fn present_last(&mut self, vsync: bool) -> io::Result<()> {
        let mut error = ErrorBuffer::default();
        let status = unsafe {
            (self.library.api().presenter_present_last)(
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

impl HwZeroCopyDecoder {
    pub fn info(&self) -> &HardwareSessionInfo {
        &self.info
    }

    pub fn decode_and_present(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: &[u8],
        seq: u64,
        pts_ms: i64,
        vsync: bool,
    ) -> io::Result<Vec<PresentedFrame>> {
        self.decode_zero_copy(presenter, bytes, seq, pts_ms, true, vsync)
    }

    pub fn decode_only(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: &[u8],
        seq: u64,
        pts_ms: i64,
    ) -> io::Result<Vec<PresentedFrame>> {
        self.decode_zero_copy(presenter, bytes, seq, pts_ms, false, false)
    }

    fn decode_zero_copy(
        &mut self,
        presenter: &mut HwPresenter,
        bytes: &[u8],
        seq: u64,
        pts_ms: i64,
        present: bool,
        vsync: bool,
    ) -> io::Result<Vec<PresentedFrame>> {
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
            self.receive_zero_copy(presenter, present, vsync, &mut output)?;
            status = unsafe {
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

fn status_to_error(status: i32, error: ErrorBuffer) -> io::Error {
    if status == MIO_ERR_DEVICE_LOST {
        io::Error::other(DeviceLostError(text(&error.0)))
    } else {
        error.into_error()
    }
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
    *mut RawSessionInfo,
    *mut c_char,
    usize,
) -> *mut c_void;
type SetEncoderBitrate = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_char, usize) -> i32;
type SendEncoder =
    unsafe extern "C" fn(*mut c_void, *mut c_void, i64, i32, *mut c_char, usize) -> i32;
type ReceiveEncoder = unsafe extern "C" fn(*mut c_void, *mut RawPacket, *mut c_char, usize) -> i32;
type OpenDecoder =
    unsafe extern "C" fn(i32, *mut RawSessionInfo, *mut c_char, usize) -> *mut c_void;
type SendDecoder =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, u64, i64, *mut c_char, usize) -> i32;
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
    *mut c_char,
    usize,
) -> *mut c_void;
type ResizePresenter = unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_char, usize) -> i32;
type PresentFlagOp = unsafe extern "C" fn(*mut c_void, i32, *mut c_char, usize) -> i32;
type RecoverPresenter =
    unsafe extern "C" fn(*mut c_void, u32, u32, *mut RawPresenterInfo, *mut c_char, usize) -> i32;
type OpenDecoderWithPresenter =
    unsafe extern "C" fn(*mut c_void, i32, *mut RawSessionInfo, *mut c_char, usize) -> *mut c_void;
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

struct Api {
    abi: unsafe extern "C" fn() -> u32,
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
    decoder_receive: ReceiveDecoder,
    decoder_close: CloseSession,
    presenter_open: OpenPresenter,
    presenter_resize: ResizePresenter,
    presenter_present_last: PresentFlagOp,
    presenter_clear: PresentFlagOp,
    presenter_recover: RecoverPresenter,
    presenter_close: CloseSession,
    decoder_open_with_presenter: OpenDecoderWithPresenter,
    decoder_receive_present: ReceivePresentDecoder,
    decoder_receive_only: ReceiveOnlyDecoder,
}

impl Api {
    unsafe fn load(module: HMODULE) -> io::Result<Self> {
        unsafe {
            Ok(Self {
                abi: symbol(module, c"mio_ffmpeg_bridge_abi")?,
                validate: symbol(module, c"mio_ffmpeg_validate")?,
                configuration: symbol(module, c"mio_ffmpeg_configuration")?,
                license: symbol(module, c"mio_ffmpeg_license")?,
                buffer_free: symbol(module, c"mio_buffer_free")?,
                encoder_open: symbol(module, c"mio_encoder_open")?,
                encoder_set_bitrate: symbol(module, c"mio_encoder_set_bitrate")?,
                encoder_send: symbol(module, c"mio_encoder_send")?,
                encoder_receive: symbol(module, c"mio_encoder_receive")?,
                encoder_close: symbol(module, c"mio_encoder_close")?,
                decoder_open: symbol(module, c"mio_decoder_open")?,
                decoder_send: symbol(module, c"mio_decoder_send")?,
                decoder_receive: symbol(module, c"mio_decoder_receive")?,
                decoder_close: symbol(module, c"mio_decoder_close")?,
                presenter_open: symbol(module, c"mio_presenter_open")?,
                presenter_resize: symbol(module, c"mio_presenter_resize")?,
                presenter_present_last: symbol(module, c"mio_presenter_present_last")?,
                presenter_clear: symbol(module, c"mio_presenter_clear")?,
                presenter_recover: symbol(module, c"mio_presenter_recover")?,
                presenter_close: symbol(module, c"mio_presenter_close")?,
                decoder_open_with_presenter: symbol(module, c"mio_decoder_open_with_presenter")?,
                decoder_receive_present: symbol(module, c"mio_decoder_receive_present")?,
                decoder_receive_only: symbol(module, c"mio_decoder_receive_only")?,
            })
        }
    }
}

unsafe fn symbol<T: Copy>(module: HMODULE, name: &CStr) -> io::Result<T> {
    let address =
        unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }.ok_or_else(|| {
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
    data: *mut u8,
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
    RawPresentResult
);
