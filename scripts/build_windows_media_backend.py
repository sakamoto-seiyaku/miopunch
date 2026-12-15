#!/usr/bin/env python3
"""Build and stage MioCube's same-process Windows FFmpeg bridge via host mingw-w64."""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import time

from build_nsh_windows import require_mingw_tools
from cargo_cache import ARTIFACTS, ROOT, allocate_receipt_directory, cache_lease, disk_state, prune_receipts
from pin_artifact import create_artifact_directory
from prepare_windows_media_ffmpeg import (
    REQUIRED_LICENSE_FILES,
    SDK,
    prepare,
    verify_pe_imports,
)

DEFAULT_RUNTIME_DIR = ROOT / ".artifacts/tools/windows-media-runtime"
INSTALLER_SCRIPT = ROOT / "packaging/windows/miocube.nsi"


def required_payload(script):
    """Read the checked-in NSIS declarations, not the bundle's file inventory."""
    roles = {"Root": [], "Bridge": [], "FFmpeg": []}
    seen = set()
    for line in script.read_text(encoding="utf-8").splitlines():
        if not line.strip().startswith("!insertmacro RequirePayload"):
            continue
        match = re.fullmatch(r'!insertmacro RequirePayload (Root|Bridge|FFmpeg) "([^"]+)"', line.strip())
        if not match:
            raise ValueError(f"invalid required payload declaration: {line}")
        role, path = match.groups()
        prefix = "" if role == "Root" else "media-runtime/"
        name = path.removeprefix(prefix)
        if (not path.startswith(prefix) or not re.fullmatch(r"[A-Za-z0-9_-]+[.][A-Za-z0-9]+", name)
                or path.lower() in seen):
            raise ValueError(f"invalid or duplicate required payload: {path}")
        seen.add(path.lower())
        roles[role].append(name)
    if not roles["Root"] or not roles["FFmpeg"] or len(roles["Bridge"]) != 1:
        raise ValueError("incomplete Windows payload declarations")
    return tuple(roles["Root"]), roles["Bridge"][0], tuple(roles["FFmpeg"])


ROOT_FILES, BRIDGE_DLL, FFMPEG_DLLS = required_payload(INSTALLER_SCRIPT)
MEDIA_DLLS = (BRIDGE_DLL, *FFMPEG_DLLS)


def expected_bridge_exports(header: Path) -> set[str]:
    names = set(re.findall(r"^\s*MIO_EXPORT\b[^;]*?\b(mio_[a-z0-9_]+)\s*\(", header.read_text(encoding="utf-8"), re.M))
    if not names:
        raise RuntimeError(f"no MIO_EXPORT declarations found in {header}")
    return names


def parse_pe_exports(objdump_output: str) -> set[str]:
    exports: set[str] = set()
    in_table = False
    for line in objdump_output.splitlines():
        if "[Ordinal/Name Pointer] Table" in line:
            in_table = True
            continue
        if in_table:
            match = re.match(r"^\s*\[\s*\d+\]\s+(\S+)\s*$", line)
            if match:
                exports.add(match.group(1))
            elif line.strip():
                break
    return exports


def verify_bridge_exports(dll_path: Path, header: Path, exports: set[str] | None = None) -> list[str]:
    expected = expected_bridge_exports(header)
    if exports is None:
        result = subprocess.run(
            ["rtk", "proxy", "x86_64-w64-mingw32-objdump", "-p", str(dll_path)],
            check=True,
            capture_output=True,
            text=True,
        )
        actual = parse_pe_exports(result.stdout)
    else:
        actual = set(exports)
    if actual != expected:
        missing = sorted(expected - actual)
        extra = sorted(actual - expected)
        raise RuntimeError(
            f"bridge PE export gate failed for {dll_path.name}: missing={missing}, extra={extra}"
        )
    return sorted(actual)


def sha256(path: Path) -> str:
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def link_or_copy_readonly(source: Path, destination: Path) -> str:
    if destination.exists() or destination.is_symlink():
        destination.unlink()
    source.chmod(0o444)
    try:
        os.link(source, destination)
        return "hardlink"
    except OSError:
        shutil.copy2(source, destination)
        destination.chmod(0o444)
        return "copy"


def build(output: Path | None = None, runtime_dir: Path | None = None) -> dict:
    if not (SDK / "receipt.json").is_file():
        raise RuntimeError("run scripts/prepare_windows_media_ffmpeg.py first")
    sdk = prepare()
    require_mingw_tools()
    mingw = "host-mingw-w64"

    auto_receipt = output is None
    with ExitStack() as active:
        if auto_receipt:
            receipt_dir = allocate_receipt_directory("win-media-bridge", active=active)
        else:
            receipt_dir = output.resolve()
            create_artifact_directory(receipt_dir, active, store=ARTIFACTS)
        runtime = (
            (runtime_dir.resolve() if runtime_dir is not None else DEFAULT_RUNTIME_DIR)
            if auto_receipt
            else (receipt_dir / "runtime" if runtime_dir is None else runtime_dir.resolve())
        )

        source = ROOT / "platform/windows-media/native"
        target = ROOT / "target"
        artifact = target / "x86_64-pc-windows-gnu/miocube-media" / BRIDGE_DLL
        report = {
            "exit": None,
            "toolchain": mingw,
            "sdk": sdk,
            "runtimeDir": str(runtime),
            "receipt": str(receipt_dir / "build.json"),
        }
        try:
            with cache_lease(target) as before:
                report["diskBefore"] = before
                artifact.parent.mkdir(parents=True, exist_ok=True)
                command = [
                    "rtk", "proxy", "x86_64-w64-mingw32-gcc",
                    "-std=c11", "-O2", "-Wall", "-Wextra",
                    "-Werror=implicit-function-declaration",
                    "-Werror=incompatible-pointer-types",
                    "-shared", "-static-libgcc", "-Wl,--no-undefined", "-Wl,-s",
                    "-I", str(SDK / "include"),
                    "-I", str(source),
                    str(source / "ffmpeg_bridge.c"),
                    "-L", str(SDK / "lib"),
                    "-lavcodec", "-lavutil", "-lswscale", "-lswresample",
                    "-ld3d11", "-ldxgi", "-ldxguid", "-lole32", "-luuid",
                    "-o", str(artifact),
                ]
                report["command"] = command
                start = time.monotonic()
                with (
                    (receipt_dir / "compiler.stdout").open("w") as stdout,
                    (receipt_dir / "compiler.stderr").open("w") as stderr,
                ):
                    result = subprocess.run(command, cwd=ROOT, stdout=stdout, stderr=stderr)
                report.update(exit=result.returncode, seconds=round(time.monotonic() - start, 3))
                if result.returncode:
                    raise RuntimeError(
                        f"Windows media bridge compilation failed; inspect {receipt_dir / 'compiler.stderr'}"
                    )

                runtime.mkdir(parents=True, exist_ok=True)
                bridge_dest = runtime / artifact.name
                if bridge_dest.exists() or bridge_dest.is_symlink():
                    bridge_dest.chmod(0o644)
                    bridge_dest.unlink()
                shutil.copy2(artifact, bridge_dest)
                bridge_dest.chmod(0o444)

                bridge_exports = verify_bridge_exports(bridge_dest, source / "ffmpeg_bridge.h")
                bridge_imports = verify_pe_imports(bridge_dest)

                runtime_manifest = {
                    artifact.name: {
                        "path": str(bridge_dest),
                        "bytes": bridge_dest.stat().st_size,
                        "sha256": sha256(bridge_dest),
                        "imports": bridge_imports,
                        "exportCount": len(bridge_exports),
                    }
                }
                for dll_name in FFMPEG_DLLS:
                    src_dll = SDK / "bin" / dll_name
                    dst_dll = runtime / dll_name
                    mode = link_or_copy_readonly(src_dll, dst_dll)
                    dll_imports = verify_pe_imports(dst_dll)
                    runtime_manifest[dll_name] = {
                        "path": str(dst_dll),
                        "source": str(src_dll),
                        "mode": mode,
                        "bytes": dst_dll.stat().st_size,
                        "sha256": sha256(dst_dll),
                        "imports": dll_imports,
                    }

                licenses_dst = runtime / "licenses"
                if licenses_dst.exists():
                    for item in licenses_dst.rglob("*"):
                        if item.is_file():
                            item.chmod(0o644)
                    shutil.rmtree(licenses_dst)
                licenses_dst.mkdir(parents=True, exist_ok=True)
                for rel in REQUIRED_LICENSE_FILES:
                    src_license = SDK / rel
                    dst_license = runtime / rel
                    dst_license.parent.mkdir(parents=True, exist_ok=True)
                    dst_license.write_bytes(src_license.read_bytes())
                    dst_license.chmod(0o444)

                for license_dst, license_src in (
                    (runtime / "FFmpeg-LICENSE.txt", SDK / "LICENSE.txt"),
                    (runtime / "MioCube-bridge-LICENSE-MIT.txt", ROOT / "platform/windows-media/LICENSE-MIT"),
                ):
                    if license_dst.exists():
                        license_dst.chmod(0o644)
                    license_dst.write_bytes(license_src.read_bytes())
                    license_dst.chmod(0o444)
                receipt_dst = runtime / "ffmpeg-receipt.json"
                if receipt_dst.exists():
                    receipt_dst.chmod(0o644)
                receipt_dst.write_text(json.dumps(sdk, indent=2) + "\n", encoding="utf-8")

                report["runtime"] = runtime_manifest
                report["diskAfter"] = disk_state(target)
        finally:
            (receipt_dir / "build.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
    if auto_receipt:
        prune_receipts()
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Optional receipt directory; defaults to rotating .artifacts/receipts/ slot",
    )
    parser.add_argument(
        "--runtime-dir",
        type=Path,
        default=None,
        help="Optional destination for staged DLLs; defaults to .artifacts/tools/windows-media-runtime",
    )
    arguments = parser.parse_args()
    print(json.dumps(build(arguments.output, arguments.runtime_dir), indent=2, default=str))
