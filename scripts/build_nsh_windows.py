#!/usr/bin/env python3
"""Build or check MioCube-Onboarding.exe and miocube.exe via host MinGW + lld."""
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
    ARTIFACTS,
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
    emitted_executable_paths,
    ensure_worktree_allowed,
    record_used_artifact_units,
    summarize_failure_tail,
)
from pin_artifact import create_artifact_directory, pin_artifact, sha256
from prepare_windows_wintun import (
    WINTUN_DLL_SHA256,
    WINTUN_LICENSE_SHA256,
    ensure_wintun_runtime,
)

DEFAULT_JOBS = max(1, min(os.cpu_count() or 4, 6))
WINDOWS_TARGET = "x86_64-pc-windows-gnu"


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
    parser.add_argument("--max-cache-gib", type=float, help="override MIOCUBE_MAX_CACHE_GIB")
    parser.add_argument("--jobs", type=int, default=DEFAULT_JOBS,
                        help=f"parallel rustc jobs (default: {DEFAULT_JOBS})")
    parser.add_argument("--allow-worktree-build", action="store_true",
                        help="explicitly allow running cargo from a linked git worktree")
    parser.add_argument("--with-share-shell", action="store_true",
                        help="also build/check platform/windows-share-shell (miocube_share_shell.dll)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_const", const="check", dest="mode", help="fast type/resource check without PE linking")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode", help="build both debug executables (default)")
    mode.add_argument("--fast-release", action="store_const", const="release-fast", dest="mode",
                      help="build both optimized incremental executables (profile.release-fast: opt-level=2, no LTO)")
    mode.add_argument("--release", action="store_const", const="release", dest="mode", help="build both release executables")
    parser.set_defaults(mode="debug")
    args = parser.parse_args()

    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    target = (ROOT / "target").resolve()
    with ExitStack() as active:
        if args.output is None:
            output = allocate_receipt_directory(label=f"win-nsh-{args.mode}", active=active)
        else:
            output = create_artifact_directory(args.output, active)
        return build(args, target, output)


def run_phase(name, cargo_args, target, output, env, receipt, *, collected_artifacts=None):
    started = time.monotonic()
    log = output / f"{name}.jsonl"
    with log.open("w") as out, (output / f"{name}.stderr.log").open("w") as err:
        proc = subprocess.run(cargo_command(cargo_args, target), cwd=ROOT, env=env, stdout=out, stderr=err)
    elapsed = time.monotonic() - started
    phase = {"exit": proc.returncode, "seconds": elapsed, "freshArtifacts": 0, "rebuiltArtifacts": 0}
    receipt["phases"][name] = phase
    receipt["exit"] = proc.returncode or 1
    artifacts = list(cargo_artifacts(log))
    record_used_artifact_units(target, artifacts)
    if collected_artifacts is not None:
        collected_artifacts.extend(artifacts)
    for artifact in artifacts:
        key = "freshArtifacts" if artifact["fresh"] else "rebuiltArtifacts"
        phase[key] += 1
    return proc.returncode


def media_runtime_files():
    # The media builder imports require_mingw_tools from this module.
    from build_windows_media_backend import DEFAULT_RUNTIME_DIR, MEDIA_DLLS
    from prepare_windows_media_ffmpeg import verify_media_runtime_directory

    missing = [name for name in MEDIA_DLLS if not (DEFAULT_RUNTIME_DIR / name).is_file()]
    if missing:
        raise RuntimeError(
            f"missing prebuilt media runtime files in {DEFAULT_RUNTIME_DIR}: {', '.join(missing)}; "
            "run scripts/build_windows_media_backend.py first"
        )
    verify_media_runtime_directory(DEFAULT_RUNTIME_DIR)
    return [
        (source, source.relative_to(DEFAULT_RUNTIME_DIR))
        for source in sorted(DEFAULT_RUNTIME_DIR.rglob("*"))
        if source.is_file()
    ]


def pin_nsh_bundle(mode, exe, cli, shell_dll, runtime, wintun):
    """Pin one deployable layout under the shared build lease."""
    bundle = ARTIFACTS / "runs" / f"win-nsh-{mode}-{time.time_ns()}-{os.getpid()}"
    with ExitStack() as active:
        create_artifact_directory(bundle, active)
        try:
            for binary in (exe, cli, shell_dll):
                if binary is not None:
                    pin_artifact(binary, bundle / binary.name)
            for source, relative in runtime:
                pin_artifact(source, bundle / "media-runtime" / relative)
            for name, expected in (("wintun.dll", WINTUN_DLL_SHA256),
                                   ("WINTUN-LICENSE.txt", WINTUN_LICENSE_SHA256)):
                pinned = pin_artifact(wintun / name, bundle / name)
                if sha256(pinned) != expected:
                    raise RuntimeError(f"bundled Wintun file fails integrity verification: {name}")
        except (OSError, RuntimeError, ValueError):
            shutil.rmtree(bundle)
            raise
    return bundle


def build(args, target, output):
    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    subcommand = "check" if args.mode == "check" else "build"
    profile_dir = args.mode if args.mode in ("release", "release-fast") else "debug"
    common_args = [
        subcommand, "--locked", "--offline",
        "--target", WINDOWS_TARGET, "--jobs", str(args.jobs),
    ]
    if args.mode == "release":
        common_args.append("--release")
    elif args.mode == "release-fast":
        common_args.extend(["--profile", "release-fast"])
    cargo_args = common_args + [
        "--manifest-path", str(ROOT / "platform/nsh-onboarding/Cargo.toml"),
        "--bin", "MioCube-Onboarding",
    ]
    cli_args = common_args + ["-p", "miocube-cli", "--bin", "miocube"]

    exe = target / WINDOWS_TARGET / profile_dir / "MioCube-Onboarding.exe"
    cli = exe.with_name("miocube.exe")
    shell_dll = None
    receipt = {
        "exit": 1,
        "mode": args.mode,
        "toolchain": "host-mingw-w64-lld" if shutil.which("ld.lld") else "host-mingw-w64",
        "binary": str(exe) if subcommand == "build" else None,
        "binaryBytes": None,
        "binarySha256": None,
        "shareShellDll": None,
        "bundle": None,
        "cliBinary": None,
        "wintunDll": None,
        "wintunDllSha256": None,
        "phases": {},
        "receipt": str(output / "receipt.json"),
    }
    last_phase = "cargo"
    try:
        wintun = ensure_wintun_runtime(ROOT) if subcommand == "build" else None
        require_mingw_tools()
        env = build_environment(target, incremental=args.mode != "release")
        with cache_lease(target, max_cache=max_cache) as before:
            receipt["diskBefore"] = before
            runtime = media_runtime_files() if subcommand == "build" else ()
            built_artifacts = []
            code = run_phase("cargo", cargo_args, target, output, env, receipt, collected_artifacts=built_artifacts)
            if code == 0 and subcommand == "build":
                receipt["binaryBytes"] = exe.stat().st_size
                receipt["binarySha256"] = sha256(exe)
            if code == 0:
                last_phase = "cli"
                code = run_phase(last_phase, cli_args, target, output, env, receipt, collected_artifacts=built_artifacts)
                if code == 0 and subcommand == "build":
                    protected = [*emitted_executable_paths(built_artifacts), exe, cli]
                    bound_profile_executables(
                        target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=protected,
                    )
            if code == 0 and args.with_share_shell:
                last_phase = "share-shell"
                shell_args = common_args + [
                    "--manifest-path", str(ROOT / "platform/windows-share-shell/Cargo.toml"),
                ]
                code = run_phase(last_phase, shell_args, target, output, env, receipt)
                if code == 0 and subcommand == "build":
                    shell_dll = exe.with_name("miocube_share_shell.dll")
            if code == 0 and subcommand == "build":
                last_phase = "bundle"
                bundle = pin_nsh_bundle(args.mode, exe, cli, shell_dll, runtime, wintun)
                receipt["bundle"] = str(bundle)
                receipt["binary"] = str(bundle / exe.name)
                receipt["cliBinary"] = str(bundle / cli.name)
                receipt["wintunDll"] = str(bundle / "wintun.dll")
                receipt["wintunDllSha256"] = WINTUN_DLL_SHA256
                if shell_dll is not None:
                    receipt["shareShellDll"] = str(bundle / shell_dll.name)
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
