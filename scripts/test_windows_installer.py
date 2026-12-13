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
        for name in [*self.required, "media-runtime/licenses/notice.txt", ".active", "other.dll"]:
            path = self.bundle / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode())

    def test_manifest(self):
        manifest = installer.release_manifest(self.bundle, "1.10.0")
        self.assertEqual(manifest, installer.release_manifest(self.bundle, "1.10.0"))
        self.assertEqual(manifest["arch"], "x64")
        self.assertEqual(manifest["version"], "1.10.0")
        self.assertEqual([item["path"] for item in manifest["files"]],
                         sorted([*self.required, "media-runtime/licenses/notice.txt"]))
        for entry in manifest["files"]:
            content = entry["path"].encode()
            self.assertEqual(entry["size"], len(content))
            self.assertEqual(entry["sha256"], hashlib.sha256(content).hexdigest())

    def test_required_inputs(self):
        for name in self.required:
            with self.subTest(name=name):
                path = self.bundle / name
                path.unlink()
                with self.assertRaisesRegex(ValueError, "missing"):
                    installer.build(self.bundle, "1.0.0", store=self.store)
                path.write_bytes(name.encode())
        shutil.rmtree(self.bundle / "media-runtime")
        with self.assertRaisesRegex(ValueError, "media-runtime"):
            installer.build(self.bundle, "1.0.0", store=self.store)
        self.assertFalse((self.store / "runs").exists())

    def test_optional_license_cannot_substitute_for_a_required_dll(self):
        media = self.bundle / "media-runtime"
        (media / "licenses/notice.txt").unlink()
        manifest = installer.release_manifest(self.bundle, "1.2.3")
        self.assertCountEqual([row["path"] for row in manifest["files"]], self.required)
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

    def test_notification_shortcut_transactions_refresh_start_menu(self):
        template = installer.SCRIPT.read_text(encoding="utf-8")
        for section, action in (("MioCube ${VERSION}", "apply"), ("Uninstall", "uninstall")):
            with self.subTest(section=section):
                body = template.split(f'Section "{section}"', 1)[1].split("SectionEnd", 1)[0]
                if action == "apply":
                    self.assertIn("MioCube.lnk (MioCube.Desktop.Companion)", body)
                    self.assertIn("ToastActivatorCLSID and LocalServer32", body)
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

    def test_notification_shortcut_and_toast_registration_are_symmetric(self):
        helper = (installer.ROOT / "crates/miocube-cli/src/windows_installer.rs").read_text(encoding="utf-8")
        clsid = "{742484b1-611b-4db4-b0cf-0ecb8e3fba79}"
        self.assertIn('folder(CSIDL_COMMON_PROGRAMS)?.join("MioCube.lnk")', helper)
        self.assertIn(rf"$toastClass = 'SOFTWARE\Classes\CLSID\{clsid}'", helper)
        self.assertIn(r'$toastServer = "$toastClass\LocalServer32"', helper)

        # Uninstall has no release. Clear all four fields before its early return.
        desired = helper.split("fn desired(", 1)[1].split("let Some(release) = release else", 1)[0]
        self.assertIn("state.shortcut = release.is_some();", desired)
        self.assertIn('state.aumid = release.map(|_| "MioCube.Desktop.Companion".into());', desired)
        self.assertIn(f'state.activator = release.map(|_| "{clsid}".into());', desired)
        self.assertIn('state.toast_server = release.map(|_| format!(r#""{}" --tray"#, '
                      'self.target.join(HOST).display()));', " ".join(desired.split()))

        self.assertIn("Set(store, 5, app);", helper)
        self.assertIn("Set(store, 26, clsid);", helper)
        integrate = " ".join(helper.split("fn integrate(", 1)[1].split("fn desired(", 1)[0].split())
        self.assertIn("if ($v.toast_server) { Put $toastServer '' $v.toast_server 'String' } else { "
                      "$lm.DeleteSubKey($toastServer, $false) $lm.DeleteSubKey($toastClass, $false) }", integrate)
        shortcut = integrate.split("if ($v.shortcut) {", 1)[1]
        create, remove = shortcut.split("} elseif (Test-Path -LiteralPath $link) {", 1)
        self.assertIn("[LinkProperties]::Write($link, $v.aumid, $v.activator)", create)
        self.assertIn("[IO.File]::Delete($link)", remove.split("}", 1)[0])

    def test_makensis_rejects_missing_staged_dll_independently(self):
        (self.bundle / "media-runtime/avcodec-62.dll").unlink()
        result = subprocess.run([installer.MAKENSIS, "-V2", f"-DPAYLOAD={self.bundle}",
                                 f"-DOUTPUT={self.store / 'setup.exe'}", "-DVERSION=1.2.3",
                                 installer.SCRIPT], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Missing FFmpeg payload: media-runtime/avcodec-62.dll", result.stdout + result.stderr)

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
        self.assertTrue(receipt["makensis"].startswith("v3."))
        self.assertEqual(receipt, json.loads((setup.parent / "build.json").read_text()))
        manifest = json.loads((setup.parent / "manifest.json").read_text())
        self.assertEqual(manifest, installer.release_manifest(self.bundle, "1.2.3"))
        self.assertEqual(receipt["files"], manifest["files"])


if __name__ == "__main__":
    unittest.main()
