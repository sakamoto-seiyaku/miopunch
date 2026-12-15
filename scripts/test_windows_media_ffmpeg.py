#!/usr/bin/env python3
"""Unit tests for the minimal LGPLv3 Windows FFmpeg SDK and bridge gates."""

import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_windows_media_backend as bridge
import prepare_windows_media_ffmpeg as prep


def write_valid_build_tree(build_dir: Path) -> None:
    (build_dir / "libavcodec").mkdir(parents=True, exist_ok=True)
    config_lines = [f"#define {name} {value}" for name, value in prep.REQUIRED_CONFIG_FLAGS.items()]
    (build_dir / "config.h").write_text("\n".join(config_lines) + "\n", encoding="utf-8")

    comp_lines = [
        *(f"#define CONFIG_{name.upper()}_ENCODER 1" for name in prep.REQUIRED_ENCODERS),
        *(f"#define CONFIG_{name.upper()}_DECODER 1" for name in prep.REQUIRED_DECODERS),
        *(f"#define CONFIG_{name.upper()}_HWACCEL 1" for name in prep.REQUIRED_HWACCELS),
    ]
    (build_dir / "config_components.h").write_text("\n".join(comp_lines) + "\n", encoding="utf-8")

    codec_lines = [
        "static const FFCodec * const codec_list[] = {",
        *(f"    &ff_{name}_encoder," for name in prep.REQUIRED_ENCODERS),
        *(f"    &ff_{name}_decoder," for name in prep.REQUIRED_DECODERS),
        "    NULL };",
    ]
    (build_dir / "libavcodec/codec_list.c").write_text("\n".join(codec_lines) + "\n", encoding="utf-8")


class WindowsMediaFfmpegGateTests(unittest.TestCase):
    def test_configure_base_explicitly_enables_nvenc_and_lgplv3(self):
        self.assertIn("--enable-ffnvcodec", prep.FFMPEG_CONFIGURE_BASE)
        self.assertIn("--enable-nvenc", prep.FFMPEG_CONFIGURE_BASE)
        self.assertIn("--enable-version3", prep.FFMPEG_CONFIGURE_BASE)
        self.assertIn("--disable-gpl", prep.FFMPEG_CONFIGURE_BASE)
        self.assertIn("--disable-nonfree", prep.FFMPEG_CONFIGURE_BASE)
        self.assertEqual(
            prep.REQUIRED_HWACCELS,
            (
                "h264_d3d11va",
                "h264_d3d11va2",
                "hevc_d3d11va",
                "hevc_d3d11va2",
                "av1_d3d11va",
                "av1_d3d11va2",
            ),
        )
        self.assertIn(
            "--enable-hwaccel=h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2,av1_d3d11va,av1_d3d11va2",
            prep.FFMPEG_CONFIGURE_BASE,
        )
        self.assertNotIn("-fdata-sections", prep.FFMPEG_EXTRA_CFLAGS)
        for flag in prep.OPUS_CMAKE_FLAGS:
            self.assertNotIn("OPUS_STACK_PROTECTOR=OFF", flag)
            self.assertNotIn("OPUS_FORTIFY_SOURCE=OFF", flag)

    def test_build_config_gate_passes_valid_and_rejects_missing_nvenc(self):
        with tempfile.TemporaryDirectory() as tmp:
            build_dir = Path(tmp)
            write_valid_build_tree(build_dir)
            verified = prep.verify_ffmpeg_build_config(build_dir)
            self.assertEqual(verified["encoders"], list(prep.REQUIRED_ENCODERS))
            self.assertEqual(verified["decoders"], list(prep.REQUIRED_DECODERS))
            self.assertEqual(verified["hwaccels"], list(prep.REQUIRED_HWACCELS))

            # Simulate the P0 bug: CONFIG_NVENC=0 under --disable-autodetect.
            cfg = (build_dir / "config.h").read_text(encoding="utf-8")
            (build_dir / "config.h").write_text(cfg.replace("CONFIG_NVENC 1", "CONFIG_NVENC 0"), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "CONFIG_NVENC=0"):
                prep.verify_ffmpeg_build_config(build_dir)

    def test_build_config_gate_rejects_unregistered_or_extra_codec_in_codec_list(self):
        with tempfile.TemporaryDirectory() as tmp:
            build_dir = Path(tmp)
            write_valid_build_tree(build_dir)
            codec_list = build_dir / "libavcodec/codec_list.c"
            original = codec_list.read_text(encoding="utf-8")
            codec_list.write_text(original.replace("&ff_av1_nvenc_encoder,", ""), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "av1_nvenc"):
                prep.verify_ffmpeg_build_config(build_dir)

            codec_list.write_text(original.replace("NULL };", "    &ff_vp9_encoder,\n    NULL };"), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "extra=\\['vp9'\\]"):
                prep.verify_ffmpeg_build_config(build_dir)

    def test_pe_import_gate_rejects_mingw_runtime_dlls(self):
        sample = "\n".join([
            "\tDLL Name: KERNEL32.dll",
            "\tDLL Name: msvcrt.dll",
            "\tDLL Name: avutil-60.dll",
        ])
        imports = prep.parse_pe_imports(sample)
        self.assertEqual(prep.verify_pe_imports(Path("avcodec-62.dll"), imports), imports)

        for forbidden in ("libssp-0.dll", "libwinpthread-1.dll", "libstdc++-6.dll", "libgcc_s_seh-1.dll"):
            with self.subTest(forbidden=forbidden):
                with self.assertRaisesRegex(RuntimeError, "unexpected DLL imports"):
                    prep.verify_pe_imports(Path("avcodec-62.dll"), [*imports, forbidden])

    def test_bridge_export_gate_matches_exact_header_symbol_set(self):
        header = prep.ROOT / "platform/windows-media/native/ffmpeg_bridge.h"
        expected = bridge.expected_bridge_exports(header)
        self.assertEqual(len(expected), 43)
        self.assertIn("mio_ffmpeg_bridge_abi", expected)
        self.assertIn("mio_encoder_open", expected)

        fake_objdump = "\n".join([
            "[Ordinal/Name Pointer] Table",
            *(f"\t[{idx:4d}] {name}" for idx, name in enumerate(sorted(expected))),
            "",
        ])
        parsed = bridge.parse_pe_exports(fake_objdump)
        self.assertEqual(parsed, expected)
        self.assertEqual(bridge.verify_bridge_exports(Path("miocube_ffmpeg_bridge.dll"), header, parsed), sorted(expected))

        with self.assertRaisesRegex(RuntimeError, "missing="):
            bridge.verify_bridge_exports(
                Path("miocube_ffmpeg_bridge.dll"), header, expected - {"mio_encoder_open"}
            )
        with self.assertRaisesRegex(RuntimeError, "extra="):
            bridge.verify_bridge_exports(
                Path("miocube_ffmpeg_bridge.dll"), header, expected | {"mio_unexpected_extra"}
            )

    def test_verify_existing_sdk_rejects_stale_or_tampered_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            sdk = Path(tmp) / "sdk"
            for rel in (*prep.REQUIRED_SDK_FILES, *prep.REQUIRED_LICENSE_FILES):
                target = sdk / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(f"content:{rel}".encode("utf-8"))
            receipt = {
                "schemaVersion": prep.SCHEMA_VERSION,
                "version": prep.VERSION,
                "sdk": str(sdk),
                "licenseVariant": "LGPL version 3 or later",
                "sources": prep.SOURCES,
                "configureArgs": list(prep.FFMPEG_CONFIGURE_BASE),
                "extraCflags": prep.FFMPEG_EXTRA_CFLAGS,
                "extraLdflags": prep.FFMPEG_EXTRA_LDFLAGS,
                "opusCmakeArgs": list(prep.OPUS_CMAKE_FLAGS),
                "libvplCmakeArgs": list(prep.LIBVPL_CMAKE_FLAGS),
                "verifiedComponents": {
                    "configFlags": dict(prep.REQUIRED_CONFIG_FLAGS),
                    "encoders": list(prep.REQUIRED_ENCODERS),
                    "decoders": list(prep.REQUIRED_DECODERS),
                    "hwaccels": list(prep.REQUIRED_HWACCELS),
                },
                "dlls": {
                    dll: {
                        "bytes": (sdk / "bin" / dll).stat().st_size,
                        "sha256": prep.sha256_file(sdk / "bin" / dll),
                        "imports": ["KERNEL32.dll", "msvcrt.dll"],
                    }
                    for dll in prep.REQUIRED_DLLS
                },
                "licenses": {
                    rel: prep.sha256_file(sdk / rel)
                    for rel in ("LICENSE.txt", *prep.REQUIRED_LICENSE_FILES)
                },
            }
            (sdk / "receipt.json").write_text(json.dumps(receipt), encoding="utf-8")
            self.assertEqual(prep.verify_existing_sdk(sdk, check_live_pe=False)["version"], prep.VERSION)

            # Missing imports list must fail (never default to empty).
            bad_receipt = json.loads((sdk / "receipt.json").read_text(encoding="utf-8"))
            del bad_receipt["dlls"]["avcodec-62.dll"]["imports"]
            (sdk / "receipt.json").write_text(json.dumps(bad_receipt), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "missing PE import list"):
                prep.verify_existing_sdk(sdk, check_live_pe=False)

            (sdk / "receipt.json").write_text(json.dumps(receipt), encoding="utf-8")
            # Tamper with a DLL -> must fail digest check.
            (sdk / "bin/avcodec-62.dll").write_bytes(b"tampered")
            with self.assertRaisesRegex(RuntimeError, "DLL digest mismatch"):
                prep.verify_existing_sdk(sdk, check_live_pe=False)

    def test_verify_media_runtime_directory_accepts_valid_and_rejects_missing_d3d11va2(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime_dir = Path(tmp) / "media-runtime"
            for rel in (*prep.REQUIRED_DLLS, *prep.REQUIRED_RUNTIME_METADATA):
                if rel == "ffmpeg-receipt.json":
                    continue
                target = runtime_dir / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(f"runtime:{rel}".encode("utf-8"))
            receipt = {
                "schemaVersion": prep.SCHEMA_VERSION,
                "version": prep.VERSION,
                "licenseVariant": "LGPL version 3 or later",
                "sources": prep.SOURCES,
                "verifiedComponents": {
                    "configFlags": dict(prep.REQUIRED_CONFIG_FLAGS),
                    "encoders": list(prep.REQUIRED_ENCODERS),
                    "decoders": list(prep.REQUIRED_DECODERS),
                    "hwaccels": [
                        "h264_d3d11va",
                        "h264_d3d11va2",
                        "hevc_d3d11va",
                        "hevc_d3d11va2",
                        "av1_d3d11va",
                        "av1_d3d11va2",
                    ],
                },
                "dlls": {
                    dll: {"sha256": prep.sha256_file(runtime_dir / dll)}
                    for dll in prep.REQUIRED_DLLS
                },
                "licenses": {
                    "LICENSE.txt": prep.sha256_file(runtime_dir / "FFmpeg-LICENSE.txt"),
                    **{rel: prep.sha256_file(runtime_dir / rel) for rel in prep.REQUIRED_LICENSE_FILES},
                },
            }
            (runtime_dir / "ffmpeg-receipt.json").write_text(json.dumps(receipt), encoding="utf-8")
            verified = prep.verify_media_runtime_directory(runtime_dir)
            self.assertEqual(verified["version"], prep.VERSION)

            # Reject a stale 3-hwaccel receipt missing *_d3d11va2.
            stale = json.loads((runtime_dir / "ffmpeg-receipt.json").read_text(encoding="utf-8"))
            stale["verifiedComponents"]["hwaccels"] = ["h264_d3d11va", "hevc_d3d11va", "av1_d3d11va"]
            (runtime_dir / "ffmpeg-receipt.json").write_text(json.dumps(stale), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "verifiedComponents are incomplete"):
                prep.verify_media_runtime_directory(runtime_dir)

    def test_windows_media_backend_rejects_symlinked_receipt_output(self):
        import build_windows_media_backend as backend
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / ".artifacts"
            outside = root / "outside"
            outside.mkdir()
            sdk = root / "sdk"
            sdk.mkdir()
            (sdk / "receipt.json").write_text("{}", encoding="utf-8")
            (artifacts / "receipts").parent.mkdir(parents=True, exist_ok=True)
            (artifacts / "receipts").symlink_to(outside)
            with mock.patch.object(backend, "SDK", sdk), \
                 mock.patch.object(backend, "ARTIFACTS", artifacts), \
                 mock.patch.object(backend, "prepare", return_value={"version": "v"}), \
                 mock.patch.object(backend, "require_mingw_tools"):
                with self.assertRaises(RuntimeError):
                    backend.build(output=artifacts / "receipts/custom")
            self.assertEqual(list(outside.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
