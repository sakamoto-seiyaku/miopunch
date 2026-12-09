#!/usr/bin/env python3
"""Build or check MioCube-Onboarding.exe (x86_64-pc-windows-gnu) on the host via MinGW + lld."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

from cargo_cache import (
    DEFAULT_KEEP_VERSIONS,
    GIB,
    ROOT,
    allocate_receipt_directory,
    bound_profile_executables,
    build_environment,
    cache_lease,
    cargo_artifacts,
    cargo_command,
    disk_state,
    ensure_worktree_allowed,
    summarize_failure_tail,
)
from pin_artifact import create_artifact_directory, sha256

DEFAULT_JOBS = max(1, min(os.cpu_count() or 4, 6))


def require_mingw_tools() -> None:
    missing = [
        tool for tool in ("x86_64-w64-mingw32-gcc", "x86_64-w64-mingw32-ar", "x86_64-w64-mingw32-windres")
        if shutil.which(tool) is None
    ]
    if missing:
        raise RuntimeError(
            "missing host mingw-w64 tools (" + ", ".join(missing) + "); install via `sudo apt-get install -y mingw-w64`"
        )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="optional receipt directory (defaults to rotating .artifacts/receipts/)")
    parser.add_argument("--max-cache-gib", type=float, help="override MIOPUNCH_MAX_CACHE_GIB")
    parser.add_argument("--jobs", type=int, default=DEFAULT_JOBS,
                        help=f"parallel rustc jobs (default: {DEFAULT_JOBS})")
    parser.add_argument("--allow-worktree-build", action="store_true",
                        help="explicitly allow running cargo from a linked git worktree")
    parser.add_argument("--with-share-shell", action="store_true",
                        help="also build/check platform/windows-share-shell (miocube_share_shell.dll)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_const", const="check", dest="mode", help="fast type/resource check without PE linking")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode", help="build debug MioCube-Onboarding.exe (default)")
    mode.add_argument("--release", action="store_const", const="release", dest="mode", help="build release MioCube-Onboarding.exe")
    parser.set_defaults(mode="debug")
    args = parser.parse_args()

    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    target = (ROOT / "target").resolve()
    with ExitStack() as active:
        if args.output is None:
            output = allocate_receipt_directory(label=f"win-nsh-{args.mode}", active=active)
        else:
            output = args.output.resolve()
            create_artifact_directory(output, active)
        return build(args, target, output)


def run_phase(name, cargo_args, target, output, env, receipt):
    started = time.monotonic()
    log = output / f"{name}.jsonl"
    with log.open("w") as out, (output / f"{name}.stderr.log").open("w") as err:
        proc = subprocess.run(cargo_command(cargo_args, target), cwd=ROOT, env=env, stdout=out, stderr=err)
    elapsed = time.monotonic() - started
    phase = {"exit": proc.returncode, "seconds": elapsed, "freshArtifacts": 0, "rebuiltArtifacts": 0}
    receipt["phases"][name] = phase
    receipt["exit"] = proc.returncode or 1
    for artifact in cargo_artifacts(log):
        key = "freshArtifacts" if artifact["fresh"] else "rebuiltArtifacts"
        phase[key] += 1
    return proc.returncode


def build(args, target, output):
    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    subcommand = "check" if args.mode == "check" else "build"
    profile_dir = "release" if args.mode == "release" else "debug"
    cargo_args = [
        subcommand,
        "--locked",
        "--offline",
        "--manifest-path",
        str(ROOT / "platform/nsh-onboarding/Cargo.toml"),
        "--target",
        "x86_64-pc-windows-gnu",
        "--bin",
        "MioCube-Onboarding",
        "--jobs",
        str(args.jobs),
    ]
    if args.mode == "release":
        cargo_args.append("--release")

    exe = target / "x86_64-pc-windows-gnu" / profile_dir / "MioCube-Onboarding.exe"
    receipt = {
        "exit": 1,
        "mode": args.mode,
        "toolchain": "host-mingw-w64-lld" if shutil.which("ld.lld") else "host-mingw-w64",
        "binary": str(exe) if subcommand == "build" else None,
        "binaryBytes": None,
        "binarySha256": None,
        "shareShellDll": None,
        "phases": {},
        "receipt": str(output / "receipt.json"),
    }
    last_phase = "cargo"
    try:
        require_mingw_tools()
        env = build_environment(target)
        with cache_lease(target, max_cache=max_cache) as before:
            receipt["diskBefore"] = before
            code = run_phase("cargo", cargo_args, target, output, env, receipt)
            if code == 0 and subcommand == "build":
                receipt["binaryBytes"] = exe.stat().st_size
                receipt["binarySha256"] = sha256(exe)
                bound_profile_executables(target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=[exe])
            if code == 0 and args.with_share_shell:
                last_phase = "share-shell"
                shell_args = [
                    subcommand, "--locked", "--offline",
                    "--manifest-path", str(ROOT / "platform/windows-share-shell/Cargo.toml"),
                    "--target", "x86_64-pc-windows-gnu", "--jobs", str(args.jobs),
                ]
                if args.mode == "release":
                    shell_args.append("--release")
                code = run_phase(last_phase, shell_args, target, output, env, receipt)
                if code == 0 and subcommand == "build":
                    dll = exe.with_name("miocube_share_shell.dll")
                    if not dll.is_file():
                        raise RuntimeError(f"expected Share Shell output missing: {dll}")
                    receipt["shareShellDll"] = str(dll)
            receipt["diskAfter"] = disk_state(target)
        receipt["exit"] = code
    except (OSError, RuntimeError, subprocess.SubprocessError, KeyError, ValueError) as error:
        receipt["failure"] = str(error)

    phases = list(receipt["phases"].values())
    receipt["seconds"] = round(sum(phase["seconds"] for phase in phases), 3)
    for key in ("freshArtifacts", "rebuiltArtifacts"):
        receipt[key] = sum(phase[key] for phase in phases)
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    if receipt["exit"]:
        tail = summarize_failure_tail(output / f"{last_phase}.stderr.log", output / f"{last_phase}.jsonl")
        if tail:
            print(tail, file=sys.stderr)
    print(json.dumps(receipt))
    return receipt["exit"]


if __name__ == "__main__":
    raise SystemExit(main())
