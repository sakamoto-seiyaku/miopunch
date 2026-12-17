#!/usr/bin/env python3
"""Package a pinned x64 NSH bundle, without rebuilding or modifying it."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import time

from build_windows_media_backend import INSTALLER_SCRIPT as SCRIPT, MEDIA_DLLS, ROOT_FILES
from generate_app_icons import DEFAULT_WINDOWS_ICO, verify_windows_ico
from pin_artifact import ROOT, STORE, create_artifact_directory, hold_run, pin_artifact, sha256
from prepare_windows_media_ffmpeg import verify_media_runtime_directory

MAKENSIS = "/usr/bin/makensis"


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
    paths = [bundle / name for name in ROOT_FILES]
    for name in MEDIA_DLLS:
        if not (media / name).is_file():
            raise ValueError(f"missing media-runtime/{name}")
    try:
        verify_media_runtime_directory(media)
    except (RuntimeError, ValueError, json.JSONDecodeError) as error:
        raise ValueError(str(error)) from error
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


def _copy_regular_file_nofollow(source: Path, dest: Path) -> None:
    if source.is_symlink():
        raise ValueError(f"unsafe symlink icon: {source}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(source, flags)
    except OSError as error:
        raise ValueError(f"cannot open icon {source}: {error}") from error
    with os.fdopen(fd, "rb") as src:
        st = os.fstat(src.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_size == 0:
            raise ValueError(f"missing, empty or non-regular icon: {source}")
        with dest.open("wb") as dst:
            shutil.copyfileobj(src, dst)


def build(bundle, version, *, store=STORE, icon=DEFAULT_WINDOWS_ICO):
    bundle = Path(bundle).absolute()
    icon = Path(icon).absolute()
    if icon.is_symlink() or not icon.is_file():
        raise ValueError(f"missing or unsafe icon: {icon}")
    run = store / "runs" / f"win-installer-{time.time_ns()}-{os.getpid()}"
    with ExitStack() as stack:
        hold_run(bundle, stack, store=store)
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
                installer_icon = Path(work) / "miocube.ico"
                _copy_regular_file_nofollow(icon, installer_icon)
                verify_windows_ico(installer_icon)
                icon_sha256 = sha256(installer_icon)
                subprocess.run([MAKENSIS, "-V2", f"-DPAYLOAD={payload}", f"-DOUTPUT={setup}",
                                f"-DVERSION={version}", f"-DICON={installer_icon}", str(SCRIPT)],
                               check=True, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True)
                shutil.rmtree(payload)
                pin_artifact(setup, output, store=store)
            receipt = {**manifest, "bundle": str(bundle), "installer": str(output),
                       "sha256": sha256(output), "bytes": output.stat().st_size,
                       "iconSha256": icon_sha256, "makensis": compiler}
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
    parser.add_argument("--icon", type=Path, default=DEFAULT_WINDOWS_ICO,
                        help="Windows .ico file embedded into the NSIS installer/uninstaller")
    args = parser.parse_args()
    print(json.dumps(build(args.bundle, args.version, icon=args.icon), indent=2))
