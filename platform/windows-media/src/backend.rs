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
        if unsafe { (api.abi)() } != 2 {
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
            return Err(error.into_error());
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
                _ => return Err(error.into_error()),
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
            return Err(error.into_error());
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
                _ => return Err(error.into_error()),
            }
        }
    }
}

impl Drop for HwDecoder {
    fn drop(&mut self) {
        unsafe { (self.library.api().decoder_close)(self.pointer.as_ptr()) };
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
type SetEncoderBitrate =
    unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_char, usize) -> i32;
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

macro_rules! zeroed_default {
    ($($name:ty),+) => { $(impl Default for $name {
        fn default() -> Self { unsafe { std::mem::zeroed() } }
    })+ };
}

zeroed_default!(RawSessionInfo, RawPacket, RawFrameEvidence, RawDecodedFrame);
