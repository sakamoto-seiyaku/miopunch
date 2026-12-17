"""Linux packaging tests. Only the NSH payload is synthetic."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_windows_installer as installer
import prepare_windows_media_ffmpeg as prep


class WindowsInstallerTest(unittest.TestCase):
    def setUp(self):
        installer.STORE.mkdir(exist_ok=True)
        temporary = tempfile.TemporaryDirectory(dir=installer.ROOT / ".artifacts")
        self.addCleanup(temporary.cleanup)
        self.store = Path(temporary.name)
        self.bundle = self.store / "debug"
        # Independent x64 release fixture: changing just the builder must not
        # silently update the files exercised by the installer tests.
        self.required = [
            "MioCube-Onboarding.exe", "miocube.exe", "wintun.dll", "WINTUN-LICENSE.txt",
            "media-runtime/miocube_ffmpeg_bridge.dll", "media-runtime/avcodec-62.dll",
            "media-runtime/avutil-60.dll", "media-runtime/swscale-9.dll", "media-runtime/swresample-6.dll",
        ]
        self.required_media_meta = [
            f"media-runtime/{rel}" for rel in prep.REQUIRED_RUNTIME_METADATA
        ]
        for name in [*self.required, *self.required_media_meta, "media-runtime/licenses/notice.txt", ".active", "other.dll"]:
            if name == "media-runtime/ffmpeg-receipt.json":
                continue
            path = self.bundle / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode())
        self.write_media_receipt()

    def write_media_receipt(self):
        media = self.bundle / "media-runtime"
        receipt = {
            "schemaVersion": prep.SCHEMA_VERSION,
            "version": prep.VERSION,
            "sdk": str(prep.SDK),
            "licenseVariant": "LGPL version 3 or later",
            "sources": prep.SOURCES,
            "verifiedComponents": {
                "configFlags": dict(prep.REQUIRED_CONFIG_FLAGS),
                "encoders": list(prep.REQUIRED_ENCODERS),
                "decoders": list(prep.REQUIRED_DECODERS),
                "hwaccels": list(prep.REQUIRED_HWACCELS),
            },
            "dlls": {
                dll: {
                    "bytes": (media / dll).stat().st_size,
                    "sha256": prep.sha256_file(media / dll),
                    "imports": ["KERNEL32.dll", "msvcrt.dll"],
                }
                for dll in prep.REQUIRED_DLLS
            },
            "licenses": {
                "LICENSE.txt": prep.sha256_file(media / "FFmpeg-LICENSE.txt"),
                **{rel: prep.sha256_file(media / rel) for rel in prep.REQUIRED_LICENSE_FILES},
            },
        }
        (media / "ffmpeg-receipt.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")

    def test_manifest(self):
        manifest = installer.release_manifest(self.bundle, "1.10.0")
        self.assertEqual(manifest, installer.release_manifest(self.bundle, "1.10.0"))
        self.assertEqual(manifest["arch"], "x64")
        self.assertEqual(manifest["version"], "1.10.0")
        expected_paths = sorted([*self.required, *self.required_media_meta, "media-runtime/licenses/notice.txt"])
        self.assertEqual([item["path"] for item in manifest["files"]], expected_paths)
        for entry in manifest["files"]:
            content = (self.bundle / entry["path"]).read_bytes()
            self.assertEqual(entry["size"], len(content))
            self.assertEqual(entry["sha256"], hashlib.sha256(content).hexdigest())

    def test_required_inputs(self):
        for name in (*self.required, *self.required_media_meta):
            with self.subTest(name=name):
                path = self.bundle / name
                original = path.read_bytes()
                path.unlink()
                with self.assertRaisesRegex(ValueError, "missing"):
                    installer.build(self.bundle, "1.0.0", store=self.store)
                path.write_bytes(original)
        shutil.rmtree(self.bundle / "media-runtime")
        with self.assertRaisesRegex(ValueError, "media-runtime"):
            installer.build(self.bundle, "1.0.0", store=self.store)
        self.assertFalse((self.store / "runs").exists())

    def test_mismatched_ffmpeg_receipt_is_rejected(self):
        media = self.bundle / "media-runtime"
        (media / "avcodec-62.dll").write_bytes(b"different-dll-bytes")
        with self.assertRaisesRegex(ValueError, "does not match ffmpeg-receipt.json digest"):
            installer.release_manifest(self.bundle, "1.2.3")

    def test_optional_license_cannot_substitute_for_a_required_dll(self):
        media = self.bundle / "media-runtime"
        (media / "licenses/notice.txt").unlink()
        manifest = installer.release_manifest(self.bundle, "1.2.3")
        self.assertCountEqual([row["path"] for row in manifest["files"]],
                              [*self.required, *self.required_media_meta])
        (media / "avcodec-62.dll").rename(media / "avcodec-63.dll")
        with self.assertRaisesRegex(ValueError, "missing media-runtime/avcodec-62.dll"):
            installer.release_manifest(self.bundle, "1.2.3")

    def test_unsafe_inputs(self):
        for version in ("1.0", "01.2.3", "0.0.65536", "../0.1.0"):
            with self.assertRaises(ValueError):
                installer.release_manifest(self.bundle, version)
        media = self.bundle / "media-runtime"
        for name in ("con.dll", "invalid:stream", "AVCODEC-62.DLL", "trailing."):
            path = media / name
            path.write_bytes(b"unsafe")
            with self.assertRaises(ValueError):
                installer.release_manifest(self.bundle, "1.0.0")
            path.unlink()
        (media / "outside").symlink_to(self.store)
        with self.assertRaises(ValueError):
            installer.release_manifest(self.bundle, "1.0.0")

    def test_machine_transactions_delegate_waiting_and_refresh_start_menu_on_success(self):
        template = installer.SCRIPT.read_text(encoding="utf-8")
        finish = template.split("!macro FinishTransaction Step", 1)[1].split("!macroend", 1)[0]
        self.assertIn('${If} $ResultCode == "error"\n'
                      '    StrCpy $HelperOutput "nsExec: $ResultCode $HelperOutput"\n'
                      '    StrCpy $ResultCode 2', finish)
        timeout = finish.split('${ElseIf} $ResultCode == "timeout"', 1)[1].split("${EndIf}", 1)[0]
        self.assertIn("StrCpy $ResultCode 4", timeout)
        self.assertIn("SetErrorLevel $ResultCode", finish)
        self.assertRegex(finish, r"(?s)\$\{If\} \$ResultCode == 3010\s+SetRebootFlag true\s+"
                                 r"\$\{ElseIf\} \$ResultCode != 0.*?\bQuit\b")
        for section, action in (("MioCube ${VERSION}", "apply"), ("Uninstall", "uninstall")):
            with self.subTest(section=section):
                body = template.split(f'Section "{section}"', 1)[1].split("SectionEnd", 1)[0]
                # NSIS delegates both changes to the helper. Refresh only after success.
                lines = [line.strip() for line in body.splitlines() if not line.strip().startswith(";")]
                execute = lines.index("nsExec::ExecToStack $HelperCommand")
                self.assertTrue(lines[execute - 1].startswith("StrCpy $HelperCommand "))
                self.assertIn(f"internal-installer {action} ", lines[execute - 1])
                self.assertIn(r'--data-dir "$APPDATA\MioCube"', lines[execute - 1])
                self.assertEqual(body.count("nsExec::"), 1)
                self.assertNotIn("start-service", body.lower())
                self.assertEqual(lines[execute + 1], f"!insertmacro FinishTransaction {action}")
                self.assertIn('shell32::SHChangeNotify(i 0x1000, i 0x5, w "$SMPROGRAMS", p 0)',
                              lines[execute + 2])
                if action == "apply":
                    self.assertNotIn('File "/oname=miocube.exe"', body)
                    self.assertIn(r'"$PLUGINSDIR\payload\miocube.exe" internal-installer apply ',
                                  lines[execute - 1])
                else:
                    self.assertIn('File "/oname=miocube.exe" "${PAYLOAD}/miocube.exe"', body)

    def test_makensis_rejects_missing_staged_dll_independently(self):
        (self.bundle / "media-runtime/avcodec-62.dll").unlink()
        result = subprocess.run([installer.MAKENSIS, "-V2", f"-DPAYLOAD={self.bundle}",
                                 f"-DOUTPUT={self.store / 'setup.exe'}", "-DVERSION=1.2.3",
                                 f"-DICON={installer.DEFAULT_WINDOWS_ICO}",
                                 installer.SCRIPT], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Missing FFmpeg payload: media-runtime/avcodec-62.dll", result.stdout + result.stderr)

    def test_makensis_rejects_missing_icon_independently(self):
        result = subprocess.run([installer.MAKENSIS, "-V2", f"-DPAYLOAD={self.bundle}",
                                 f"-DOUTPUT={self.store / 'setup.exe'}", "-DVERSION=1.2.3",
                                 installer.SCRIPT], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Missing installer icon", result.stdout + result.stderr)

    def test_rejects_symlink_icon(self):
        link = self.store / "link.ico"
        link.symlink_to(installer.DEFAULT_WINDOWS_ICO)
        with self.assertRaisesRegex(ValueError, "missing or unsafe icon"):
            installer.build(self.bundle, "1.2.3", store=self.store, icon=link)

    def test_makensis_pe_and_receipt(self):
        receipt = installer.build(self.bundle, "1.2.3", store=self.store)
        setup = Path(receipt["installer"])
        self.assertEqual(setup.name, "MioCube-Setup-1.2.3-x64.exe")
        binary = setup.read_bytes()
        self.assertEqual(binary[:2], b"MZ")
        pe = int.from_bytes(binary[60:64], "little")
        self.assertEqual(binary[pe:pe + 4], b"PE\0\0")
        self.assertIn(b"PerMonitorV2", binary)
        self.assertEqual(receipt["bytes"], len(binary))
        self.assertEqual(receipt["sha256"], hashlib.sha256(binary).hexdigest())
        self.assertEqual(
            receipt["iconSha256"],
            hashlib.sha256(installer.DEFAULT_WINDOWS_ICO.read_bytes()).hexdigest(),
        )
        self.assertTrue(receipt["makensis"].startswith("v3."))
        self.assertEqual(receipt, json.loads((setup.parent / "build.json").read_text()))
        manifest = json.loads((setup.parent / "manifest.json").read_text())
        self.assertEqual(manifest, installer.release_manifest(self.bundle, "1.2.3"))
        self.assertEqual(receipt["files"], manifest["files"])


if __name__ == "__main__":
    unittest.main()
