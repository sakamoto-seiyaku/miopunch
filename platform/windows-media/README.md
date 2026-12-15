# Windows media for the MioCube streaming experiment

Capture a real Windows desktop through the extracted RustDesk DXGI layer, then
use the same-process FFmpeg hardware bridge. Sending supports multi-vendor
physical GPU hardware encoders (AMD AMF, NVIDIA NVENC, Intel QSV) with
cross-adapter staging for virtual displays; receiving requires a physical D3D11
hardware decoder. Unsupported hardware and missing runtime files fail explicitly
with zero software encoding or decoding fallback.

```rust,ignore
let backend = HwBackend::load(runtime_dir)?;
let mut capture = DesktopCapture::primary()?;
let settings = EncoderConfig::desktop(Codec::Av1, 1920, 1080).parameters()?;
let mut encoder = backend.open_encoder(&capture, settings)?;
let mut decoder = backend.open_decoder(Codec::Av1)?;

if let Some(frame) = capture.next_frame(Duration::from_millis(100))? {
    let packets = encoder.encode(&frame, pts_ms, force_keyframe)?;
    frame.finish()?;
    if !packets.is_empty() {
        let video = map_encoded_video(Codec::Av1, packets)?;
        for unit in video.frames {
            // The member-session owner supplies its access-unit sequence.
            let images = decoder.decode(&unit.data, sequence, unit.pts_ms)?;
            // Each image owns its BGRA pixels and retains the original sequence.
        }
    }
}
```

`HwBackend` is a cloneable, `Send + Sync` owner of an immutable loaded DLL/API.
Create, use and drop each capture, encoder and decoder on its own worker thread.
Their mutable sessions are deliberately not transferable between threads.
The capture texture is converted/scaled to an encoder-owned NV12 texture by the
D3D11 video processor on the capture adapter directly (zero-copy when the
capture adapter is a supported physical GPU), or staged onto a physical GPU
encoder when capturing from a virtual/non-encoder adapter or hybrid display.
Readback and BGRA conversion happen only after the decoder has returned a
verified D3D11 frame.

`encoder.info()`, `decoder.info()` and each decoded image's `hardware` fields
report the actual local implementation, adapter and hardware frame dimensions.
Decoder session dimensions become known after a frame is decoded. These records
must be paired with actual packets and independently parsed bitstream samples;
opening a session alone is not hardware acceptance.

## Prepare the fixed shared runtime

```sh
rtk proxy python3 scripts/prepare_windows_media_ffmpeg.py
rtk proxy python3 scripts/build_windows_media_backend.py
```

The builder compiles `ffmpeg_bridge.c` directly with the host `x86_64-w64-mingw32-gcc`
toolchain under the shared compilation lease (no Docker container required) and
stages `miocube_ffmpeg_bridge.dll` plus the four required FFmpeg DLLs and
license/receipt files into `.artifacts/tools/windows-media-runtime/` by default;
pass that directory to `HwBackend::load` and deploy those files together.

The preparation script cross-builds the minimal LGPLv3 shared FFmpeg 8.1 SDK
from pinned upstream source archives (verifying every SHA-256 digest, generated
codec/hwaccel registration, PE import hygiene, and third-party license bundle).
External SDK DLLs stay as one read-only copy under `.artifacts/tools/ffmpeg/`;
runtime directories hardlink that fixed copy and stage `licenses/` alongside
`FFmpeg-LICENSE.txt`, `MioCube-bridge-LICENSE-MIT.txt`, and `ffmpeg-receipt.json`.
The small compiled bridge is verified against `ffmpeg_bridge.h` PE exports and
pinned through the repository's immutable output store.

## Verify the backend on the test desktop

Build the `desktop_codec_probe` example with the existing Windows native build
driver and its frozen input manifest. In an exclusively held interactive
Windows session, put the full-screen **MioCube stream test** fixture in front,
then run:

```text
desktop_codec_probe.exe <runtime-dir> <new-output-dir> av1
```

Repeat with `h264` and `hevc`. The probe stops if the dedicated test scene loses
the foreground. It uses the real RustDesk-derived capture/configuration/packet
adapter, records 60 hardware-decoded frames with sequence and PTS checks, and
saves the actual source/decoded BMPs, packets and hardware metadata. Inspect the
images and independently parse `received.es` using `sample.json`.

For the explicitly authorized LAPTOP test session, the normal low-privilege
PowerShell interactive-task runner is
`tools/run_desktop_probe.py --probe <selected-exe> --runtime <runtime-dir>
--output <new-evidence-dir>`. It checks the unlocked session, creates only its
own full-screen WPF scene, starts the probe without a console window, and
returns each codec's original artifacts. It needs no Python installation on
Windows. Remote execution, real-screen capture and the evidence destination
must be authorized before invoking it; a permission denial stops that run.

AV1 on the target AMF runtime explicitly uses `align=1080p`: 1920 x 1080 input
can have **1920 x 1082 coded/decoded pixels**. The session owner retains the
negotiated 1920 x 1080 display rectangle and removes the two bottom padding rows.
The decoder reports actual dimensions; it never guesses a crop from a codec tag.

The complete member-session, visible-window, input, recovery and sustained-run
acceptance remains in the [streaming evidence record](../../docs/evidence/windows-streaming-prototype/README.md).
Source and licensing boundaries are in [UPSTREAM.md](UPSTREAM.md).
