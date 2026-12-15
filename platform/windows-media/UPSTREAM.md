# RustDesk-derived Windows media

The capture source is RustDesk commit
[`e78e6ab0eeff817f3d429bb238ca72c8975c8210`](https://github.com/rustdesk/rustdesk/tree/e78e6ab0eeff817f3d429bb238ca72c8975c8210),
whose [`libs/scrap/Cargo.toml`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/Cargo.toml)
explicitly declares **MIT** and credits Ram <quadrupleslap@gmail.com>.
The original declaration is retained in `upstream/scrap-Cargo.toml`; the MIT
permission text is in `LICENSE-MIT`. The package names
[quadrupleslap/scrap](https://github.com/quadrupleslap/scrap) as its ancestor.
The independently fixed ancestor is
[`de3cd4cd8610f1cac7f80e29f59dbdb93ffefc6d`](https://github.com/quadrupleslap/scrap/commit/de3cd4cd8610f1cac7f80e29f59dbdb93ffefc6d)
(2019-06-29), whose
[`Cargo.toml`](https://github.com/quadrupleslap/scrap/blob/de3cd4cd8610f1cac7f80e29f59dbdb93ffefc6d/Cargo.toml)
explicitly declares MIT. Its
[`src/dxgi/mod.rs`](https://github.com/quadrupleslap/scrap/blob/de3cd4cd8610f1cac7f80e29f59dbdb93ffefc6d/src/dxgi/mod.rs)
and [`src/dxgi/ffi.rs`](https://github.com/quadrupleslap/scrap/blob/de3cd4cd8610f1cac7f80e29f59dbdb93ffefc6d/src/dxgi/ffi.rs)
provide the original acquisition/readback lineage, not the later codec wrappers.
RustDesk contributors' modifications are credited in the derived source.

RustDesk's repository-wide [`LICENCE`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/LICENCE)
is AGPLv3; this extraction relies on the explicit MIT declaration of **scrap**,
not on an assumption that all RustDesk code is MIT. Neither the pinned scrap
directory nor its declared ancestor supplies a separate LICENSE file.

## File-level provenance

| Local file | Source and changes |
| --- | --- |
| `src/capture.rs` | Adapted from [`libs/scrap/src/dxgi/mod.rs`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/dxgi/mod.rs): `Capturer::new`, `get_texture`, `ohgodwhat`, `release_frame`, `Displays`, `Display`, and HRESULT mapping. Replaced winapi raw COM ownership with windows-rs 0.62.2; selected the physical primary display; exposed a borrowed texture; reused a staging texture; packed readback rows; made release explicit. Removed product logging, configuration, message/UI types, GDI fallback, HDR/tone mapping, rotation and non-Windows code. |
| `src/config.rs` | Extracted [`common/codec.rs`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/common/codec.rs) `base_bitrate`, [`common/hwcodec.rs`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/common/hwcodec.rs) `HwRamEncoder::new` / `calc_bitrate`, and [`common/vram.rs`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/common/vram.rs) LUID qualification. Preserved the resolution curve, desktop hardware multipliers, maximum-GOP option and exact-adapter/codec selection. Removed configuration/IPC/global-peer state and every independent hwcodec type. The experiment explicitly selects 60 FPS and a one-second GOP; AV1 uses the existing HEVC/non-H.264 bitrate branch. |
| `src/media.rs` | Extracted [`libs/scrap/src/common/hwcodec.rs`](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/common/hwcodec.rs), `HwRamEncoder::encode_to_message`: retained packet order, owned bytes, PTS and `key == 1` mapping; replaced product protobuf with plain types and added an AV1 tag. This maps backend output but does not implement a codec. |
| `src/backend.rs`, `native/ffmpeg_bridge.c`, `native/ffmpeg_bridge.h` | New connection code against the fixed FFmpeg public C API and Windows SDK. Uses the extracted `EncoderParameters`, physical GPU qualification (`qualify_encoder_session`), and `BackendPacket`; no independent hwcodec implementation or private ABI is copied. GPU conversion, multi-vendor hardware encoding (AMD AMF, NVIDIA NVENC, Intel QSV), virtual-display cross-adapter staging, hardware-only D3D11 decoding, and packet identity propagation are new code. |
| `examples/desktop_codec_probe.rs` | New real-desktop near-backend acceptance entry through the extracted capture/configuration/packet path; retains actual samples, BMP readbacks and hardware metadata. |
| `tools/desktop_probe_controller.ps1`, `tools/run_desktop_probe.py` | New LAPTOP-only test orchestration. Uses the repository's existing low-privilege `Schedule.Service` interactive-token pattern, an owned full-screen WPF scene and `CreateNoWindow` codec probes. No Windows runtime or service is installed. |
| `src/lib.rs`, `Cargo.toml`, `examples/capture_probe.rs` | New MioCube crate entry, dependency declaration and independent desktop readback diagnostic. No RustDesk connection, ID service or UI dependency. |
| `upstream/scrap-Cargo.toml` | Unmodified pinned upstream package declaration, retained as license/source evidence; not built. |

The upstream
[updated-region/Aspia and rotation/dxgcap-rs references](https://github.com/rustdesk/rustdesk/blob/e78e6ab0eeff817f3d429bb238ca72c8975c8210/libs/scrap/src/dxgi/mod.rs#L963-L966),
including `create_rotations` and all dirty/move-rectangle optimizations, are
excluded. Aspia's cited
[DXGI implementation at `29aeae1a8553a22989c3c0c09fa52c38c89009e7`](https://github.com/dchapyshev/aspia/blob/29aeae1a8553a22989c3c0c09fa52c38c89009e7/source/base/desktop/win/dxgi_output_duplicator.cc)
is GPL-3.0-or-later. dxgcap's
[current fixed LICENSE](https://github.com/bryal/dxgcap-rs/blob/208d93368bc64aed783791242410459c878a10fb/LICENSE)
is AGPLv3; its older
[`18b3fde9ce38243da7970f82978582b519372adc` source](https://github.com/bryal/dxgcap-rs/blob/18b3fde9ce38243da7970f82978582b519372adc/src/lib.rs)
has an explicit MIT/Apache-2.0 grant. None of those rotation implementations is
copied here. A reference comment alone does not establish copying, but the
scrap package declaration also cannot establish another project's license.

## Capture contract

`DesktopCapture::primary()` opens the unrotated primary display on a physical
D3D11 adapter. `next_frame(Duration)` returns a borrowed `CapturedFrame`, or
`None` for a timeout or pointer-only update;
`next_frame_with_initial(Duration, bool)` additionally accepts a successful
unchanged DXGI surface while waiting for the initial keyframe of a session or
codec switch. Drop the frame before acquiring
another. `texture()` and `device()` expose D3D11 handles for a hardware backend;
copy the borrowed desktop texture into backend-owned storage before queuing it.
`copy_bgra()` provides an independent, tightly packed CPU readback.
`finish()` reports release errors; Drop also releases outstanding capture state.
The capture and its frames stay on their creating thread.
Pixel dimensions come from `DuplicateOutput`'s `ModeDesc`, not potentially
DPI-virtualized output desktop coordinates. The acquired texture must still
match those actual dimensions; a real display-mode change requires reopening.

An access-loss or size-change error requires reopening capture. Unsupported
rotation/texture format and access failures are surfaced to the owner rather
than selecting a different capture or software backend. Last-present QPC is a
local Windows clock value and must not be subtracted from another device's time.

## Encoding parameters and adapter qualification

`EncoderConfig::desktop(codec, width, height).parameters()` produces the actual
session bitrate, FPS and GOP. The resolution/quality curve comes from scrap,
with the upstream balanced quality ratio `0.67`. The experiment sets 60 FPS and
GOP 60 explicitly; `keyframe_interval = None` retains the upstream `i32::MAX`
GOP behavior. The backend must use constant bitrate and the returned units are
kilobits per second. There is no global RustDesk quality or IPC configuration.

`select_texture_codec()` retains scrap's exact-adapter LUID boundary for
zero-copy VRAM surfaces, while `qualify_encoder_session()` validates the
independently introspected physical GPU backend across AMD (`0x1002`), NVIDIA
(`0x10DE`), and Intel (`0x8086`) — permitting cross-adapter staging onto a
physical GPU when desktop capture runs on a virtual display or an adapter
lacking the requested codec. A capability entry is still only a candidate;
actual hardware-session creation and hardware-frame evidence must establish
support. No software encoder or software adapter is ever selected on failure.

## Hardware codec dependency boundary

The pinned scrap hardware adapters call a separate repository,
[`rustdesk-org/hwcodec` at `ec38ebaf2454269d4c5668a57e3813c6e5541be7`](https://github.com/rustdesk-org/hwcodec/tree/ec38ebaf2454269d4c5668a57e3813c6e5541be7).
Its [complete pinned tree](https://api.github.com/repos/rustdesk-org/hwcodec/git/trees/ec38ebaf2454269d4c5668a57e3813c6e5541be7?recursive=1)
has no license file, and its
[own package metadata](https://github.com/rustdesk-org/hwcodec/blob/ec38ebaf2454269d4c5668a57e3813c6e5541be7/Cargo.toml)
has no license field. The official
[License? issue #10](https://github.com/rustdesk-org/hwcodec/issues/10) was still
open with no visible grant when checked on 2026-12-01. The crates.io package
named `hwcodec` belongs to **Mumcord**, not rustdesk-org, so its MIT/Apache
metadata does not establish permission for this source. That dependency is **not copied** into
this crate. The MIT declaration of its caller does not license its implementation.
The user explicitly authorized replacing that dependency boundary inside the
extracted media layer with newly written FFmpeg public-API connection code on
2026-12-02. That authorization does not resolve or override the independent
hwcodec license. The separate library remains excluded.

## Fixed FFmpeg backend

The dependency is MioCube's minimal **LGPLv3 shared** Windows x86-64 SDK built from
pinned upstream source commit
[`945159fc5ba05803b630b64bfe62ace6d50b85ad`](https://github.com/FFmpeg/FFmpeg/commit/945159fc5ba05803b630b64bfe62ace6d50b85ad)
(`n8.1.3-1018-g945159fc5b-win64-lgpl-minimal-8.1`), together with pinned upstream
`nv-codec-headers` (`n12.2.72.0`, Windows NVIDIA driver >= 551.76), `AMF` (`v1.4.36`),
static `libvpl` (`v2.15.0`), and static `opus` (`v1.5.2`, stack protector enabled and
statically linked against MinGW `libssp`).
`scripts/prepare_windows_media_ffmpeg.py` fixes every upstream tarball URL and
SHA-256 digest, builds only the required codecs/hwaccels (`h264`/`hevc`/`av1`
with both `*_d3d11va` for `dxva2_*.o` and `get_format` `AV_PIX_FMT_D3D11`
candidates plus `*_d3d11va2` for `AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX`
registration, NVENC/AMF/QSV encoders, `libopus` encoder/decoder, `swscale`,
`swresample`), and enforces hard gates on generated `config.h`,
`config_components.h`, `libavcodec/codec_list.c`, PE import tables (forbidding
external MinGW runtime DLLs), and bundled licenses (`FFmpeg-LICENSE.txt` plus
`licenses/` covering LGPLv3, GPLv3, libvpl MIT, Opus BSD, AMF MIT,
nv-codec-headers MIT, and source provenance).
`HwBackend::license()` and `configuration()` expose the loaded FFmpeg libraries'
actual license and build configuration. On startup, `mio_ffmpeg_validate()`
checks the four linked library ABI majors, requires LGPL libraries, and
verifies that `h264`/`hevc`/`av1` expose D3D11VA2 `HW_DEVICE_CTX` decode
configs and that both the `libopus` encoder and decoder are present.

`scripts/build_windows_media_backend.py` compiles the bridge directly with the host
`x86_64-w64-mingw32-gcc` toolchain under the shared build lease (no Docker container
required), strips debug symbols while verifying the exact PE export symbol set
against `ffmpeg_bridge.h` and PE import cleanliness across all five runtime DLLs.
The receipt includes the compiler command, verified SDK receipt, and exact staged
runtime digests. There is no FFmpeg CLI or codec subprocess. The four redistributed
runtime DLLs are `avcodec-62.dll`, `avutil-60.dll`, `swscale-9.dll`, and
`swresample-6.dll`. The external DLLs remain replaceable alongside the independently
built bridge.

All three codecs pass through the same extracted RustDesk parameter and packet
adapter. The bridge selects vendor-native hardware encoders by PCI vendor ID:
AMD AMF (`h264_amf`, `hevc_amf`, `av1_amf`), NVIDIA NVENC (`h264_nvenc`,
`hevc_nvenc`, `av1_nvenc`), and Intel QSV (`h264_qsv`, `hevc_qsv`, `av1_qsv`),
configured for ultra-low-latency constant bitrate, zero B frames, `LOW_DELAY`,
forced IDR/keyframe support, and in-band parameter/sequence headers. AMD AV1
explicitly selects `align=1080p` rather than AMF's unsupported unrestricted
alignment default; Intel QSV derives an `AV_HWDEVICE_TYPE_QSV` /
`AV_PIX_FMT_QSV` context from a fixed D3D11 NV12 array pool and maps frames via
`av_hwframe_map`.

The public API basis is FFmpeg's fixed
[`avcodec.h`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavcodec/avcodec.h),
[`hwcontext_d3d11va.h`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavutil/hwcontext_d3d11va.h),
[`amfenc.c`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavcodec/amfenc.c),
[`amfenc_av1.c`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavcodec/amfenc_av1.c),
[`nvenc.c`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavcodec/nvenc.c),
and [`qsvenc.c`](https://github.com/FFmpeg/FFmpeg/blob/945159fc5b/libavcodec/qsvenc.c).
Their code remains in the shared FFmpeg dependency, rather than being copied
into this bridge. The encoder converts captured BGRA to its own D3D11/NV12
frames with Windows' GPU video processor (staging across devices when capture
runs on a virtual or non-encoder adapter). The decoder's `get_format` callback
accepts only D3D11 hardware frames, checks their actual device ownership before
readback, and uses `AV_CODEC_FLAG_COPY_OPAQUE` to preserve each access unit's
sequence and presentation time. No software codec candidate is accepted.

AV1's AMF alignment crop is FFmpeg packet side data, not a promise that a raw
elementary stream conveys the display rectangle. The decoder therefore reports
the actual 1082-row image and texture separately; the MioCube member-session
owner applies its negotiated 1080-row display rectangle. Actual bitstream and
hardware acceptance still require the real runtime evidence.

The LAPTOP probe found one required encoder setting for the future AMF backend:
Radeon 780M with AMF 1.4.34 rejected 1920×1080 AV1 in the default alignment mode.
[AMD's 1080p alignment mode](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/wiki/AMF-Encoder-Settings-and-Tuning-in-FFmpeg#-align)
accepted that input and produced 1920×1082 coded pictures with two padded
bottom rows. Those rows are excluded from presentation and pointer mapping.
Keep the coded dimensions distinct from the 1920×1080 experiment image when
writing codec evidence. See [the Windows streaming record](../../docs/evidence/windows-streaming-prototype/README.md)
for the failed and corrected hardware probe receipts.

## Build and independent readback

Capture the native driver's full input list before building. The shared
`scripts/frozen_build.py` inventory includes itself and both linkers configured
in `.cargo/config.toml`: `scripts/linux-mold-linker.sh` for host tools and
`scripts/windows-lld-linker.sh` for Windows outputs.

```sh
rtk proxy env PYTHONPATH=scripts python3 -c \
  'import hashlib,json; from build_native_client import ROOT,input_paths; print(json.dumps({p:hashlib.sha256((ROOT/p).read_bytes()).hexdigest() for p in sorted(input_paths())}))' \
  > /tmp/miocube-capture-inputs.json
rtk proxy python3 scripts/build_native_client.py --platform windows \
  --example capture_probe --inputs /tmp/miocube-capture-inputs.json \
  --output /tmp/miocube-capture-build
```

Use `pin` from `/tmp/miocube-capture-build/build.json` only if `exit` is 0.
`cargoExit: 0` alone does not establish that the probe was pinned and read
back successfully or that the Cargo lease closed cleanly. In an interactive Windows
session with only the intended test scene visible, run `capture_probe.exe desktop.bmp`.
The file contains the actual primary desktop; the log identifies adapter,
LUID, dimensions and last-present QPC. Compilation is not a hardware or desktop
runtime result. The complete three-codec, two-device acceptance record belongs
in `docs/evidence/windows-streaming-prototype/README.md`.
