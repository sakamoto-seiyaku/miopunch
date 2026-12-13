#!/usr/bin/env python3
"""Package a pinned x64 NSH bundle, without rebuilding or modifying it."""

import argparse
from contextlib import ExitStack
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

from build_windows_media_backend import FFMPEG_DLLS
from pin_artifact import ROOT, STORE, create_artifact_directory, pin_artifact, sha256

MAKENSIS = "/usr/bin/makensis"
SCRIPT = ROOT / "packaging/windows/miocube.nsi"
BINARIES = ("MioCube-Onboarding.exe", "miocube.exe", "wintun.dll", "WINTUN-LICENSE.txt")
MEDIA = ("miocube_ffmpeg_bridge.dll", *FFMPEG_DLLS)


def validate_path(name):
    for part in name.split("/"):
        if (not re.fullmatch(r"[a-zA-Z0-9_+(). -]+", part) or part.endswith((" ", "."))
                or re.fullmatch(r"CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9]", part.split(".")[0], re.I)):
            raise ValueError(f"unsafe Windows payload path: {name}")


def release_manifest(bundle, version):
    if (not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version)
            or any(int(part) > 65535 for part in version.split("."))):
        raise ValueError("version must be major.minor.patch with 16-bit components")
    media = bundle / "media-runtime"
    if bundle.is_symlink() or media.is_symlink() or not media.is_dir():
        raise ValueError("missing or unsafe media-runtime")
    paths = [bundle / name for name in BINARIES]
    for name in MEDIA:
        if not (media / name).is_file():
            raise ValueError(f"missing media-runtime/{name}")
    seen = set()
    for path in sorted(media.rglob("*")):
        name = path.relative_to(bundle).as_posix()
        validate_path(name)
        if path.is_symlink() or name.lower() in seen:
            raise ValueError(f"link or Windows path collision: {name}")
        seen.add(name.lower())
        if not path.is_dir():
            paths.append(path)
    files = []
    for path in sorted(paths):
        if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
            raise ValueError(f"missing, empty or unsafe payload: {path}")
        files.append({"path": path.relative_to(bundle).as_posix(),
                      "size": path.stat().st_size, "sha256": sha256(path)})
    return {"version": version, "arch": "x64", "files": files}


def build(bundle, version, *, store=STORE):
    bundle = Path(bundle).absolute()
    run = store / "runs" / f"win-installer-{time.time_ns()}-{os.getpid()}"
    with ExitStack() as stack:
        if (bundle / ".active").is_file():
            marker = stack.enter_context((bundle / ".active").open("rb"))
            fcntl.flock(marker, fcntl.LOCK_SH)
        manifest = release_manifest(bundle, version)
        compiler = subprocess.check_output([MAKENSIS, "-VERSION"], text=True).strip()
        create_artifact_directory(run, stack, store=store)
        try:
            manifest_path = run / "manifest.json"
            manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
            output = run / f"MioCube-Setup-{version}-x64.exe"
            with tempfile.TemporaryDirectory(dir=run) as work:
                setup = Path(work) / output.name
                # Isolate the NSIS input from .active, optional share assets and receipts.
                payload = Path(work) / "payload"
                for entry in manifest["files"]:
                    dest = payload / entry["path"]
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(bundle / entry["path"], dest)
                    if sha256(dest) != entry["sha256"]:
                        raise ValueError(f"bundle changed during packaging: {dest.name}")
                shutil.copyfile(manifest_path, payload / "manifest.json")
                subprocess.run([MAKENSIS, "-V2", f"-DPAYLOAD={payload}", f"-DOUTPUT={setup}",
                                f"-DVERSION={version}", str(SCRIPT)], check=True, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True)
                shutil.rmtree(payload)
                pin_artifact(setup, output, store=store, keep_runs=3)
            receipt = {**manifest, "bundle": str(bundle), "installer": str(output),
                       "sha256": sha256(output), "bytes": output.stat().st_size,
                       "makensis": compiler}
            (run / "build.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
            return receipt
        except Exception as error:
            shutil.rmtree(run)
            if isinstance(error, subprocess.CalledProcessError):
                raise RuntimeError(f"makensis failed: {error.stdout}") from error
            raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path, required=True, help="win-nsh-{debug,release}-... directory")
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    print(json.dumps(build(args.bundle, args.version), indent=2))
