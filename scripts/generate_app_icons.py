#!/usr/bin/env python3
"""Generate platform icon artifacts from the ADR 0033 single source of truth."""

from __future__ import annotations

import argparse
import base64
import io
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import tempfile
from typing import Iterable

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ICONS_DIR = ROOT / "assets" / "icons"
TOKENS_PATH = ICONS_DIR / "tokens.json"
DEFAULT_WINDOWS_ICO = ROOT / "platform" / "nsh-onboarding" / "windows" / "miocube.ico"
WINDOWS_ICO_SIZES = (16, 24, 32, 48, 256)
FILTER_RE = re.compile(r"<\s*filter\b", re.IGNORECASE)


def find_chromium() -> Path:
    """Locate a local headless Chromium binary (Playwright cache or system)."""
    candidates: list[Path] = []
    cache_root = Path.home() / ".cache" / "ms-playwright"
    if cache_root.is_dir():
        for rev in sorted(cache_root.glob("chromium_headless_shell-*"), reverse=True):
            for rel in (
                "chrome-headless-shell-linux64/chrome-headless-shell",
                "chrome-linux/headless_shell",
            ):
                path = rev / rel
                if path.is_file():
                    candidates.append(path)
        for rev in sorted(cache_root.glob("chromium-*"), reverse=True):
            for rel in ("chrome-linux64/chrome", "chrome-linux/chrome"):
                path = rev / rel
                if path.is_file():
                    candidates.append(path)
    for system in ("/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome"):
        path = Path(system)
        if path.is_file():
            candidates.append(path)
    for path in candidates:
        if path.is_file():
            return path
    raise RuntimeError("No Chromium executable found to rasterize ADR 0033 SVG icons")


def load_windows_ico_frames(tokens_path: Path = TOKENS_PATH) -> list[tuple[int, Path]]:
    """Read the ADR 0033 Windows .ico frame table and verify SVG invariants."""
    tokens = json.loads(tokens_path.read_text(encoding="utf-8"))
    forbid_filter = bool(tokens.get("rules", {}).get("forbid_svg_filter", True))
    raw_frames = tokens["host_mapping"]["windows"]["exe_ico_frames"]
    frames: list[tuple[int, Path]] = []
    for entry in raw_frames:
        size = int(entry["size"])
        source = (tokens_path.parent / entry["source"]).resolve()
        if not source.is_relative_to(tokens_path.parent.resolve()) or not source.is_file():
            raise ValueError(f"missing ADR 0033 SVG source: {entry['source']}")
        svg_text = source.read_text(encoding="utf-8")
        if forbid_filter and FILTER_RE.search(svg_text):
            raise ValueError(f"ADR 0033 forbids <filter> in icon source: {source}")
        frames.append((size, source))
    sizes = tuple(size for size, _ in frames)
    if sizes != WINDOWS_ICO_SIZES:
        raise ValueError(f"unexpected Windows .ico sizes {sizes}, expected {WINDOWS_ICO_SIZES}")
    return frames


def rasterize_svg_chromium(svg_path: Path, size: int, chromium: Path, work_dir: Path) -> Image.Image:
    """Rasterize one SVG directly at `size x size` RGBA with transparent background."""
    svg_b64 = base64.b64encode(svg_path.read_bytes()).decode("ascii")
    html = (
        "<!doctype html><html><head><style>"
        "html,body{margin:0;padding:0;width:100%;height:100%;background:transparent;overflow:hidden;}"
        f"img{{display:block;width:{size}px;height:{size}px;}}"
        "</style></head><body>"
        f'<img src="data:image/svg+xml;base64,{svg_b64}" width="{size}" height="{size}" />'
        "</body></html>"
    )
    html_path = work_dir / f"frame-{size}.html"
    png_path = work_dir / f"frame-{size}.png"
    html_path.write_text(html, encoding="utf-8")
    cmd = [
        str(chromium),
        "--headless",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--no-sandbox",
        "--disable-crash-reporter",
        "--no-first-run",
        "--hide-scrollbars",
        "--default-background-color=00000000",
        "--force-device-scale-factor=1",
        f"--user-data-dir={work_dir / f'profile-{size}'}",
        f"--window-size={size},{size}",
        f"--screenshot={png_path}",
        html_path.as_uri(),
    ]
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY")
    }
    env.update(
        {
            "HOME": str(work_dir),
            "XDG_CONFIG_HOME": str(work_dir),
            "XDG_CACHE_HOME": str(work_dir),
        }
    )
    result = subprocess.run(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=30,
    )
    if result.returncode != 0 or not png_path.is_file():
        raise RuntimeError(
            f"Chromium rasterization failed for {svg_path.name}@{size}px "
            f"(rc={result.returncode}): {result.stderr.strip()}"
        )
    image = Image.open(png_path).convert("RGBA")
    if image.size != (size, size):
        # Some Chromium builds clamp very small window sizes horizontally (e.g. min width);
        # the SVG is pinned to top-left (0, 0, size, size).
        if image.width >= size and image.height >= size:
            image = image.crop((0, 0, size, size))
        else:
            raise RuntimeError(
                f"Chromium output {image.size} is smaller than requested {size}x{size}"
            )
    return image


def encode_dib_frame(image: Image.Image) -> bytes:
    """Encode an RGBA image as a 32-bit BGRA BI_RGB ICO DIB + 1-bit AND mask."""
    width, height = image.size
    rgba = image.convert("RGBA").tobytes()
    header = struct.pack(
        "<IIIHHIIIIII",
        40,  # biSize
        width,
        height * 2,  # color XOR bitmap + monochrome AND mask
        1,  # biPlanes
        32,  # biBitCount
        0,  # BI_RGB
        width * height * 4,
        0,
        0,
        0,
        0,
    )
    xor_rows = bytearray()
    and_row_stride = ((width + 31) // 32) * 4
    and_rows = bytearray()
    for y in range(height - 1, -1, -1):
        row_start = y * width * 4
        mask_row = bytearray(and_row_stride)
        for x in range(width):
            idx = row_start + x * 4
            r, g, b, a = rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]
            xor_rows.extend((b, g, r, a))
            if a == 0:
                mask_row[x // 8] |= 0x80 >> (x % 8)
        and_rows.extend(mask_row)
    return header + bytes(xor_rows) + bytes(and_rows)


def encode_png_frame(image: Image.Image) -> bytes:
    buf = io.BytesIO()
    image.convert("RGBA").save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def pack_windows_ico(frames: Iterable[tuple[int, Image.Image]]) -> bytes:
    """Pack RGBA frames into a Windows .ico (DIB for <=48px, PNG for 256px)."""
    encoded: list[tuple[int, bytes]] = []
    for size, image in frames:
        if image.size != (size, size):
            raise ValueError(f"frame size mismatch: expected {size}x{size}, got {image.size}")
        payload = encode_png_frame(image) if size >= 256 else encode_dib_frame(image)
        encoded.append((size, payload))

    count = len(encoded)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    blobs = bytearray()
    for size, payload in encoded:
        dim = 0 if size >= 256 else size
        entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        blobs.extend(payload)
        offset += len(payload)
    return header + bytes(entries) + bytes(blobs)


def verify_windows_ico(ico_path: Path) -> list[dict[str, object]]:
    """Parse and validate a Windows .ico file against ADR 0033 requirements."""
    data = ico_path.read_bytes()
    if len(data) < 6:
        raise ValueError("ICO file is truncated")
    reserved, kind, count = struct.unpack_from("<HHH", data, 0)
    if reserved != 0 or kind != 1:
        raise ValueError(f"invalid ICO header: reserved={reserved}, type={kind}")
    if len(data) < 6 + 16 * count:
        raise ValueError("ICO directory is truncated")

    report: list[dict[str, object]] = []
    seen_sizes: list[int] = []
    for idx in range(count):
        w, h, _, _, planes, bpp, byte_len, offset = struct.unpack_from(
            "<BBBBHHII", data, 6 + idx * 16
        )
        width = 256 if w == 0 else w
        height = 256 if h == 0 else h
        if width != height or bpp != 32 or planes != 1:
            raise ValueError(
                f"invalid ICO entry #{idx}: {width}x{height}, planes={planes}, bpp={bpp}"
            )
        if offset + byte_len > len(data):
            raise ValueError(f"ICO entry #{idx} exceeds file size")
        blob = data[offset : offset + byte_len]
        if blob.startswith(b"\x89PNG\r\n\x1a\n"):
            if width != 256:
                raise ValueError(
                    f"ICO entry #{idx} ({width}px) must use 32-bit DIB for NSIS compatibility, got PNG"
                )
            fmt = "png"
            try:
                img = Image.open(io.BytesIO(blob)).convert("RGBA")
            except Exception as error:
                raise ValueError(f"corrupt PNG payload in ICO entry #{idx}: {error}") from error
            if img.size != (width, height):
                raise ValueError(f"PNG frame #{idx} size {img.size} != {(width, height)}")
            corners = [
                img.getpixel((0, 0))[3],
                img.getpixel((width - 1, 0))[3],
                img.getpixel((0, height - 1))[3],
                img.getpixel((width - 1, height - 1))[3],
            ]
            center_alpha = img.getpixel((width // 2, height // 2))[3]
        else:
            if width == 256:
                raise ValueError(f"ICO entry #{idx} (256px) must use PNG payload")
            fmt = "dib"
            if len(blob) < 40:
                raise ValueError(f"truncated DIB header in ICO entry #{idx}: {len(blob)} bytes")
            bi_size, bi_w, bi_h, bi_planes, bi_bpp, bi_comp = struct.unpack_from("<IIIHHI", blob, 0)
            if (bi_size, bi_w, bi_h, bi_planes, bi_bpp, bi_comp) != (
                40,
                width,
                height * 2,
                1,
                32,
                0,
            ):
                raise ValueError(f"invalid DIB header in ICO entry #{idx}")
            xor_len = width * height * 4
            and_stride = ((width + 31) // 32) * 4
            expected_len = 40 + xor_len + and_stride * height
            if len(blob) != expected_len:
                raise ValueError(
                    f"invalid DIB payload size in ICO entry #{idx}: {len(blob)} != {expected_len}"
                )
            xor = blob[40 : 40 + xor_len]

            def dib_alpha(px: int, py: int) -> int:
                row = height - 1 - py
                return xor[(row * width + px) * 4 + 3]

            corners = [
                dib_alpha(0, 0),
                dib_alpha(width - 1, 0),
                dib_alpha(0, height - 1),
                dib_alpha(width - 1, height - 1),
            ]
            center_alpha = dib_alpha(width // 2, height // 2)

        if any(a != 0 for a in corners):
            raise ValueError(
                f"ICO frame {width}px corners are not transparent (alphas={corners}); "
                "ADR 0033 F2 requires transparent rounded corners"
            )
        if center_alpha < 200:
            raise ValueError(f"ICO frame {width}px center is unexpectedly transparent ({center_alpha})")
        seen_sizes.append(width)
        report.append({"size": width, "format": fmt, "bytes": byte_len})

    if tuple(seen_sizes) != WINDOWS_ICO_SIZES:
        raise ValueError(f"ICO frame sizes {tuple(seen_sizes)} != expected {WINDOWS_ICO_SIZES}")
    return report


def generate_windows_ico(
    output_path: Path = DEFAULT_WINDOWS_ICO,
    *,
    tokens_path: Path = TOKENS_PATH,
    preview_dir: Path | None = None,
) -> list[dict[str, object]]:
    frames_spec = load_windows_ico_frames(tokens_path)
    chromium = find_chromium()
    rendered: list[tuple[int, Image.Image]] = []
    with tempfile.TemporaryDirectory(prefix="miocube-icons-") as tmp:
        work_dir = Path(tmp)
        for size, svg_path in frames_spec:
            img = rasterize_svg_chromium(svg_path, size, chromium, work_dir)
            if preview_dir is not None:
                preview_dir.mkdir(parents=True, exist_ok=True)
                img.save(preview_dir / f"f2-{size}.png", format="PNG")
            rendered.append((size, img))
    ico_bytes = pack_windows_ico(rendered)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_bytes(ico_bytes)
    return verify_windows_ico(output_path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=DEFAULT_WINDOWS_ICO)
    parser.add_argument("--verify", action="store_true", help="Only verify existing .ico")
    parser.add_argument("--preview-dir", type=Path, default=None, help="Save rendered PNG previews")
    args = parser.parse_args()
    if args.verify:
        report = verify_windows_ico(args.output)
    else:
        report = generate_windows_ico(args.output, preview_dir=args.preview_dir)
    print(json.dumps({"ico": str(args.output), "bytes": args.output.stat().st_size, "frames": report}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
