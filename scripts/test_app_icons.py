#!/usr/bin/env python3
"""Regression tests for ADR 0033 application icon generation and validation."""

from pathlib import Path
import struct
import sys
import tempfile
import unittest

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generate_app_icons as icons


class AppIconsTest(unittest.TestCase):
    def test_tokens_and_svg_sources_follow_adr_0033(self):
        frames = icons.load_windows_ico_frames()
        self.assertEqual(tuple(size for size, _ in frames), (16, 24, 32, 48, 256))
        self.assertEqual(frames[0][1].name, "16.svg")
        self.assertEqual(frames[1][1].name, "24.svg")
        self.assertEqual(frames[2][1].name, "24.svg")
        self.assertEqual(frames[3][1].name, "master.svg")
        self.assertEqual(frames[4][1].name, "master.svg")

    def test_checked_in_windows_ico_matches_adr_0033(self):
        report = icons.verify_windows_ico(icons.DEFAULT_WINDOWS_ICO)
        self.assertEqual([f["size"] for f in report], [16, 24, 32, 48, 256])
        self.assertEqual([f["format"] for f in report], ["dib", "dib", "dib", "dib", "png"])

    def test_verify_rejects_opaque_corners(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "opaque.ico"
            frames = [
                (size, Image.new("RGBA", (size, size), (255, 255, 255, 255)))
                for size in icons.WINDOWS_ICO_SIZES
            ]
            bad.write_bytes(icons.pack_windows_ico(frames))
            with self.assertRaisesRegex(ValueError, "transparent"):
                icons.verify_windows_ico(bad)

    def test_verify_rejects_missing_frames(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "short.ico"
            img = Image.new("RGBA", (16, 16), (0, 0, 0, 0))
            img.putpixel((8, 8), (83, 157, 242, 255))
            bad.write_bytes(icons.pack_windows_ico([(16, img)]))
            with self.assertRaisesRegex(ValueError, "ICO frame sizes"):
                icons.verify_windows_ico(bad)

    def test_verify_rejects_corrupt_header(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.ico"
            bad.write_bytes(struct.pack("<HHH", 0, 2, 0))
            with self.assertRaisesRegex(ValueError, "invalid ICO header"):
                icons.verify_windows_ico(bad)

    def test_verify_rejects_short_dib_blob_with_value_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "short-dib.ico"
            header = struct.pack("<HHH", 0, 1, 1)
            entry = struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, 10, 22)
            bad.write_bytes(header + entry + b"\x00" * 10)
            with self.assertRaisesRegex(ValueError, "truncated DIB header"):
                icons.verify_windows_ico(bad)

    def test_verify_rejects_truncated_and_mask(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "short-and.ico"
            raw = bytearray(icons.DEFAULT_WINDOWS_ICO.read_bytes())
            # Shrink the first 16px DIB entry byte_len by 4 bytes (missing part of AND mask).
            byte_len = struct.unpack_from("<I", raw, 6 + 8)[0]
            struct.pack_into("<I", raw, 6 + 8, byte_len - 4)
            bad.write_bytes(bytes(raw))
            with self.assertRaisesRegex(ValueError, "invalid DIB payload size"):
                icons.verify_windows_ico(bad)

    def test_verify_rejects_png_in_small_frame(self):
        import io
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "png16.ico"
            buf = io.BytesIO()
            img = Image.new("RGBA", (16, 16), (0, 0, 0, 0))
            img.putpixel((8, 8), (83, 157, 242, 255))
            img.save(buf, format="PNG")
            blob = buf.getvalue()
            header = struct.pack("<HHH", 0, 1, 1)
            entry = struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(blob), 22)
            bad.write_bytes(header + entry + blob)
            with self.assertRaisesRegex(ValueError, "must use 32-bit DIB"):
                icons.verify_windows_ico(bad)


if __name__ == "__main__":
    unittest.main()
