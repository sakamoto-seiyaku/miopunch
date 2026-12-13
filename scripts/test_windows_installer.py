"""Linux packaging tests. Only the NSH payload is synthetic."""

import hashlib
import json
from pathlib import Path
import shutil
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
        self.required = [*installer.BINARIES, *("media-runtime/" + n for n in installer.MEDIA)]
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
