#!/usr/bin/env python3
"""Build or check MioCube-Onboarding.exe (x86_64-pc-windows-gnu) on the host via MinGW + lld."""
import argparse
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
    cargo_command,
    disk_state,
    ensure_worktree_allowed,
    summarize_failure_tail,
)
from pin_artifact import sha256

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
    require_mingw_tools()
    target = (ROOT / "target").resolve()
    env = build_environment(target)
    output = args.output.resolve() if args.output is not None else allocate_receipt_directory(label=f"win-nsh-{args.mode}")
    output.mkdir(parents=True, exist_ok=False)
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

    with cache_lease(target, max_cache=max_cache) as before:
        cmd = cargo_command(cargo_args, target)
        started = time.monotonic()
        with (output / "cargo.jsonl").open("w") as out, (output / "cargo.stderr.log").open("w") as err:
            proc = subprocess.run(cmd, cwd=ROOT, env=env, stdout=out, stderr=err)
        elapsed = time.monotonic() - started

        artifacts = [
            json.loads(line)
            for line in (output / "cargo.jsonl").read_text().splitlines()
            if line.strip().startswith("{")
        ]
        compiler_artifacts = [a for a in artifacts if a.get("reason") == "compiler-artifact"]
        exe = target / "x86_64-pc-windows-gnu" / profile_dir / "MioCube-Onboarding.exe"
        if subcommand == "build" and proc.returncode == 0:
            bound_profile_executables(target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=[exe])
        has_exe = subcommand == "build" and proc.returncode == 0 and exe.is_file()
        share_shell_dll = None
        if proc.returncode == 0 and args.with_share_shell:
            shell_args = [
                subcommand, "--locked", "--offline",
                "--manifest-path", str(ROOT / "platform/windows-share-shell/Cargo.toml"),
                "--target", "x86_64-pc-windows-gnu", "--jobs", str(args.jobs),
            ]
            if args.mode == "release":
                shell_args.append("--release")
            shell_cmd = cargo_command(shell_args, target)
            with (output / "share-shell.jsonl").open("w") as sout, (output / "share-shell.stderr.log").open("w") as serr:
                shell_proc = subprocess.run(shell_cmd, cwd=ROOT, env=env, stdout=sout, stderr=serr)
            proc = shell_proc
            dll_candidate = target / "x86_64-pc-windows-gnu" / profile_dir / "miocube_share_shell.dll"
            if subcommand == "build" and proc.returncode == 0 and dll_candidate.is_file():
                share_shell_dll = str(dll_candidate)
        receipt = {
            "exit": proc.returncode,
            "mode": args.mode,
            "seconds": round(elapsed, 3),
            "toolchain": "host-mingw-w64-lld" if shutil.which("ld.lld") else "host-mingw-w64",
            "freshArtifacts": sum(bool(a.get("fresh")) for a in compiler_artifacts),
            "rebuiltArtifacts": sum(not bool(a.get("fresh")) for a in compiler_artifacts),
            "diskBefore": before,
            "diskAfter": disk_state(target),
            "binary": str(exe) if subcommand == "build" else None,
            "binaryBytes": exe.stat().st_size if has_exe else None,
            "binarySha256": sha256(exe) if has_exe else None,
            "shareShellDll": share_shell_dll,
            "receipt": str(output / "receipt.json"),
        }
        (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
        if proc.returncode != 0:
            err_log = output / ("share-shell.stderr.log" if (output / "share-shell.stderr.log").is_file() else "cargo.stderr.log")
            out_log = output / ("share-shell.jsonl" if (output / "share-shell.jsonl").is_file() else "cargo.jsonl")
            tail = summarize_failure_tail(err_log, out_log)
            if tail:
                print(tail, file=sys.stderr)
        print(json.dumps(receipt))
        return proc.returncode


if __name__ == "__main__":
    raise SystemExit(main())
