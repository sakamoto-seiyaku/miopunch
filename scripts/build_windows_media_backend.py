#!/usr/bin/env python3
"""Build and pin the same-process Windows FFmpeg bridge under the shared lease."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import time

from build_native_client import IMAGE
from cargo_cache import ROOT, cache_lease, disk_state
from pin_artifact import pin_artifact
from prepare_windows_media_ffmpeg import SDK, prepare


def build(output):
    # SDK preparation must finish before taking the compilation lease.
    if not (SDK / "receipt.json").is_file():
        raise RuntimeError("run scripts/prepare_windows_media_ffmpeg.py first")
    sdk = prepare()
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    source = ROOT / "platform/windows-media/native"
    source_copy = output / "source"
    source_copy.mkdir()
    for name in ("ffmpeg_bridge.c", "ffmpeg_bridge.h"):
        (source_copy / name).write_bytes((source / name).read_bytes())
    report = {"exit": None, "compilerImage": IMAGE, "sdk": sdk}
    target = ROOT / "target"
    container = None
    try:
        with cache_lease(target) as before:
            report["diskBefore"] = before
            image = subprocess.check_output(
                ["rtk", "proxy", "docker", "image", "inspect", IMAGE, "--format", "{{.Id}}"],
                text=True,
            ).strip()
            if image != IMAGE:
                raise RuntimeError("Windows compiler image differs from the established toolchain")
            name = "miocube-media-compiler-" + IMAGE[7:19]
            launch = [
                "rtk", "proxy", "docker", "run", "--rm", "-d", "--name", name,
                "--network", "none", "--user", f"{os.getuid()}:{os.getgid()}",
                "-v", f"{ROOT}:{ROOT}:ro", "-v", f"{target}:{target}",
                "-v", "/tmp:/tmp", "-w", str(ROOT), IMAGE, "sleep", "infinity",
            ]
            container = subprocess.check_output(launch, text=True).strip()
            report["compilerContainerCommand"] = launch
            artifact = target / "x86_64-pc-windows-gnu/miocube-media/miocube_ffmpeg_bridge.dll"
            artifact.parent.mkdir(parents=True, exist_ok=True)
            command = [
                "rtk", "proxy", "docker", "exec", "-i", "-w", str(ROOT), name,
                "x86_64-w64-mingw32-gcc", "-std=c11", "-O2", "-Wall", "-Wextra",
                "-Werror=implicit-function-declaration", "-Werror=incompatible-pointer-types",
                "-shared", "-static-libgcc", "-Wl,--no-undefined",
                "-I", str(SDK / "include"), "-I", str(source), str(source / "ffmpeg_bridge.c"),
                "-L", str(SDK / "lib"), "-lavcodec", "-lavutil", "-lswscale",
                "-ld3d11", "-ldxgi", "-ldxguid", "-lole32", "-luuid", "-o", str(artifact),
            ]
            report["command"] = command
            start = time.monotonic()
            with (output / "compiler.stdout").open("w") as stdout, (output / "compiler.stderr").open("w") as stderr:
                result = subprocess.run(command, cwd=ROOT, stdout=stdout, stderr=stderr)
            report.update(exit=result.returncode, seconds=time.monotonic() - start)
            if result.returncode:
                raise RuntimeError("Windows media bridge compilation failed; inspect compiler.stderr")
            # Retain exactly the linked libraries and their actual transitive
            # FFmpeg dependency. All other imports are Windows system DLLs.
            runtime = output / "runtime"
            files = [SDK / "bin" / name for name in (
                "avcodec-62.dll", "avutil-60.dll", "swscale-9.dll", "swresample-6.dll",
            )]
            report["runtime"] = {
                artifact.name: pin_artifact(artifact, runtime / artifact.name),
            }
            for path in files:
                # The fixed external SDK already has one permanent copy under
                # .artifacts/tools/. Do not duplicate its 100+ MiB in the SDK
                # output store, which is reserved for selected compiled outputs.
                # This source is not a mutable compiler output or an existing pin.
                path.chmod(0o444)
                destination = runtime / path.name
                os.link(path, destination)
                report["runtime"][path.name] = {
                    "path": str(destination), "source": str(path),
                    "kind": "read-only fixed external SDK hardlink",
                }
            (runtime / "FFmpeg-LICENSE.txt").write_bytes((SDK / "LICENSE.txt").read_bytes())
            (runtime / "MioCube-bridge-LICENSE-MIT.txt").write_bytes(
                (ROOT / "platform/windows-media/LICENSE-MIT").read_bytes()
            )
            (runtime / "ffmpeg-receipt.json").write_text(json.dumps(sdk, indent=2) + "\n")
            report["diskAfter"] = disk_state(target)
    finally:
        if container:
            report["compilerCleanupExit"] = subprocess.run(
                ["rtk", "proxy", "docker", "stop", "--time", "10", container],
                stdout=subprocess.DEVNULL,
            ).returncode
        (output / "build.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    arguments = parser.parse_args()
    print(json.dumps(build(arguments.output), indent=2, default=str))
