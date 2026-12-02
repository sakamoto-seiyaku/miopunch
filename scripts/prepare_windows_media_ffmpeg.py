#!/usr/bin/env python3
"""Fetch the fixed LGPL shared FFmpeg SDK used by MioCube's Windows media bridge."""

import hashlib
import json
from pathlib import Path
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]
VERSION = "n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1"
RELEASE = "autobuild-2026-11-30-12-45"
ARCHIVE = f"ffmpeg-{VERSION}.zip"
URL = f"https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/{RELEASE}/{ARCHIVE}"
# GitHub's published release-asset digest, used for download integrity.
SHA256 = "ee25bbe9f737686b2184ff119cada3f3db3371e73d9a5839c63feaee84537d4e"
SDK = ROOT / ".artifacts/tools/ffmpeg" / VERSION


def prepare():
    receipt = SDK / "receipt.json"
    if receipt.is_file():
        value = json.loads(receipt.read_text())
        if value.get("url") != URL or value.get("archiveSHA256") != SHA256:
            raise RuntimeError("FFmpeg SDK receipt differs from the fixed release")
        for name in ("include/libavcodec/avcodec.h", "lib/libavcodec.dll.a", "bin/avcodec-62.dll"):
            if not (SDK / name).is_file():
                raise RuntimeError(f"FFmpeg SDK is incomplete: {name}")
        return value

    downloads = ROOT / ".artifacts/tools/downloads"
    downloads.mkdir(parents=True, exist_ok=True)
    archive = downloads / ARCHIVE
    digest = hashlib.sha256()
    if archive.is_file():
        with archive.open("rb") as source:
            for block in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(block)
    else:
        partial = archive.with_suffix(".zip.part")
        with urllib.request.urlopen(URL, timeout=120) as source, partial.open("wb") as destination:
            for block in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(block)
                destination.write(block)
        if digest.hexdigest() != SHA256:
            raise RuntimeError("FFmpeg download does not match the publisher's asset digest")
        partial.replace(archive)
    if digest.hexdigest() != SHA256:
        raise RuntimeError("cached FFmpeg archive fails publisher integrity verification")

    SDK.mkdir(parents=True, exist_ok=False)
    with zipfile.ZipFile(archive) as source:
        roots = {Path(name).parts[0] for name in source.namelist() if Path(name).parts}
        if len(roots) != 1:
            raise RuntimeError("FFmpeg archive must contain exactly one SDK directory")
        for entry in source.infolist():
            parts = Path(entry.filename).parts
            if not parts or entry.is_dir():
                continue
            relative = Path(*parts[1:])
            destination = (SDK / relative).resolve()
            if not destination.is_relative_to(SDK.resolve()):
                raise RuntimeError("unsafe FFmpeg archive member")
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(source.read(entry))
            destination.chmod(0o444)
    value = {
        "version": VERSION,
        "release": RELEASE,
        "url": URL,
        "archiveSHA256": SHA256,
        "sdk": str(SDK),
        "licenseVariant": "LGPL shared; retain bundled licenses and build configuration",
    }
    receipt.write_text(json.dumps(value, indent=2) + "\n")
    return value


if __name__ == "__main__":
    print(json.dumps(prepare(), indent=2))
