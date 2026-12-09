#!/usr/bin/env python3
"""Build selected formal SDK Android actors using the shared Cargo cache."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import time

import cargo_cache
from pin_artifact import create_artifact_directory, pin_artifact

ROOT = Path(__file__).resolve().parents[1]


def capture(args):
    return subprocess.check_output(["rtk", "proxy", *map(str, args)], text=True).strip()


def sources(extra=()):
    paths = {ROOT / "Cargo.toml", ROOT / "Cargo.lock", ROOT / "build.rs",
             ROOT / "tools/native/Cargo.toml", ROOT / "browser-probe/Cargo.toml",
             ROOT / "scripts/cargo_cache.py", ROOT / "scripts/pin_artifact.py",
             ROOT / ".cargo/config", ROOT / ".cargo/config.toml", Path(__file__).resolve(),
             ROOT / "scripts/android/MioPublicShell.java", *map(Path, extra)}
    for directory in (ROOT / "src", ROOT / "crates", ROOT / "vendor"):
        paths.update(path for path in directory.rglob("*")
                     if not {".git", "target", "node_modules", "__pycache__"}.intersection(path.parts))
    return {str(path.relative_to(ROOT)) if path.is_relative_to(ROOT) else "external:" + str(path):
            hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(paths) if path.is_file()}


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def compiler(ndk, output):
    native = ndk / "toolchains/llvm/prebuilt/linux-x86_64"
    if native.is_dir():
        return native / "bin/aarch64-linux-android24-clang", native / "bin/llvm-ar"
    windows = ndk / "toolchains/llvm/prebuilt/windows-x86_64"
    if not (windows / "sysroot").is_dir():
        raise ValueError("NDK Linux toolchain or Windows target sysroot is required")
    clang = shutil.which("clang")
    archiver = shutil.which("llvm-ar")
    if not clang or not archiver:
        raise ValueError("native Linux clang and llvm-ar are required")
    sysroot = Path(capture(["rustc", "--print", "sysroot"]))
    host = next(line.split(": ", 1)[1] for line in capture(["rustc", "-vV"]).splitlines()
                if line.startswith("host: "))
    linker = sysroot / "lib/rustlib" / host / "bin/rust-lld"
    if not linker.is_file():
        raise ValueError("Rust lld is required")
    clang_lib = sorted((windows / "lib/clang").iterdir())[-1] / "lib/linux"
    # A new receipt directory must not change Cargo's linker identity. Hash the
    # real tools/revision so an actual toolchain change gets a different path.
    identity = {
        "ndk": str(ndk.resolve()),
        "revision": (ndk / "source.properties").read_text(),
        "clangLibrary": str(clang_lib.resolve()),
        "tools": {str(Path(tool).resolve()): hashlib.sha256(Path(tool).read_bytes()).hexdigest()
                  for tool in (clang, archiver, linker)},
    }
    cache = ROOT / "target/.miopunch-toolchains/android" / digest(identity)
    cache.mkdir(parents=True, exist_ok=True)
    cached_linker = cache / "ld.lld"
    try:
        cached_linker.symlink_to(linker)
    except FileExistsError:
        if not cached_linker.is_symlink() or cached_linker.resolve() != linker.resolve():
            raise ValueError("cached Android linker differs from the selected Rust toolchain")
    wrapper = cache / "android-clang"
    arguments = ["rtk", "proxy", clang, "--target=aarch64-linux-android24",
                 "--sysroot=" + str(windows / "sysroot"), "-B" + str(cache), "-fuse-ld=lld",
                 "-L" + str(clang_lib), "-L" + str(clang_lib / "aarch64")]
    content = "#!/bin/sh\nexec " + shlex.join(arguments) + ' "$@"\n'
    if not wrapper.is_file() or wrapper.read_text() != content:
        with tempfile.NamedTemporaryFile(mode="w", dir=cache, delete=False) as temporary:
            temporary.write(content)
            temporary_path = Path(temporary.name)
        temporary_path.chmod(0o700)
        temporary_path.replace(wrapper)
    return wrapper, Path(archiver)


class DeploymentFailure(RuntimeError):
    def __init__(self, message, partial, raw_exit=None):
        super().__init__(message)
        self.partial = partial
        self.raw_exit = raw_exit


def prepare_deployment(artifacts, destination):
    """Copy owned build outputs and strip debug sections only from ELF copies."""
    destination = Path(destination)
    destination.mkdir(mode=0o700, exist_ok=False)
    stripper = shutil.which("llvm-strip")
    if not stripper:
        raise DeploymentFailure("native llvm-strip is required for deployment copies", {})
    result = {}
    for artifact in artifacts:
        artifact = Path(artifact)
        copied = destination / artifact.name
        original_hash = hashlib.sha256(artifact.read_bytes()).hexdigest()
        result[artifact.name] = {"compiledPath": str(artifact), "compiledSha256": original_hash,
                                 "deployedPath": str(copied), "compiledBytes": artifact.stat().st_size}
        try:
            shutil.copy2(artifact, copied)
            copied.chmod(copied.stat().st_mode | 0o200)
        except OSError as error:
            result[artifact.name]["transformation"] = {"operation": "copy byte-for-byte", "exit": None,
                                                        "failureClass": type(error).__name__}
            raise DeploymentFailure("owned deployment copy failed", result) from error
        with copied.open("rb") as handle:
            elf = handle.read(4) == b"\x7fELF"
        transform = {"operation": "copy byte-for-byte", "exit": 0}
        if elf:
            command = ["rtk", "proxy", stripper, "--strip-debug", str(copied)]
            try:
                executed = subprocess.run(command, capture_output=True, text=True)
            except OSError as error:
                result[artifact.name]["transformation"] = {"operation": "strip debug sections on owned copy only",
                    "command": command, "exit": None, "failureClass": type(error).__name__}
                raise DeploymentFailure("deployment stripping process failed to launch", result) from error
            transform = {"operation": "strip debug sections on owned copy only",
                         "command": command, "exit": executed.returncode,
                         "stdout": executed.stdout, "stderr": executed.stderr}
            result[artifact.name].update(transformation=transform,
                deployedSha256=hashlib.sha256(copied.read_bytes()).hexdigest() if copied.is_file() else None,
                deployedBytes=copied.stat().st_size if copied.is_file() else None)
            if executed.returncode:
                raise DeploymentFailure("deployment-copy debug stripping failed", result, executed.returncode)
        result[artifact.name].update(deployedSha256=hashlib.sha256(copied.read_bytes()).hexdigest(),
                                     deployedBytes=copied.stat().st_size, transformation=transform)
    return result


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ndk", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="new private build receipt directory")
    parser.add_argument("--target-dir", type=Path, help="shared Cargo target by default")
    parser.add_argument("--isolation-reason", help="required for a separate Cargo cache")
    parser.add_argument("--bin", action="append", dest="bins")
    parser.add_argument("--features", default="rtc-probe")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--online", action="store_true", help="otherwise use existing Cargo cache offline")
    parser.add_argument("--jni-shell", action="store_true")
    parser.add_argument("--d8-jar", type=Path)
    parser.add_argument("--strip-deployment-debug", action="store_true", help="make smaller ELF deployment copies; preserve originals")
    args = parser.parse_args(arguments)
    if args.output.exists():
        parser.error("output exists; preserve prior failures/build receipts")
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.jni_shell and (not args.d8_jar or not args.d8_jar.is_file()):
        parser.error("--jni-shell requires existing --d8-jar")
    try:
        target = cargo_cache.target_directory(ROOT, args.target_dir, args.isolation_reason)
        environment = cargo_cache.build_environment(target)
    except cargo_cache.CacheError as error:
        parser.error(str(error))
    return build(args, target, environment)


def build(args, target, environment):
    output, ndk = args.output.resolve(), args.ndk.resolve()
    report = {"scope": "formal SDK Android build only; no device/NAT/SDK story pass",
              "targetDirectory": str(target), "isolationReason": args.isolation_reason, "exit": 1}
    with ExitStack() as active:
        create_artifact_directory(output, active, store=ROOT / ".artifacts", mode=0o700)
        try:
            with cargo_cache.cache_lease(target):
                build_pair(args, target, environment, output, ndk, report)
        except (OSError, RuntimeError, subprocess.SubprocessError, ValueError) as error:
            report["failure"] = str(error)
            report["exit"] = report["exit"] or 1
        report["qualifiedForFrozenRun"] = report["exit"] == 0 and report["sourceFrozenDuringBuild"]
        (output / "build.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps({"event": "android-build-ended", "exit": report["exit"],
                          "qualifiedForFrozenRun": report["qualifiedForFrozenRun"],
                          "receipt": str(output / "build.json")}), flush=True)
        return report["exit"]


def build_pair(args, target, environment, output, ndk, report):
    clang, archiver = compiler(ndk, output)
    environment.update(CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=str(clang),
                       CC_aarch64_linux_android=str(clang), AR_aarch64_linux_android=str(archiver),
                       CARGO_BUILD_JOBS=str(args.jobs))
    bins = args.bins or ["miopunch-native-probe", "miopunch-client"]
    command = ["rtk", "proxy", "cargo", "build", "--locked", "--target", "aarch64-linux-android",
               "--target-dir", str(target)]
    if not args.online:
        command.append("--offline")
    if args.features:
        command += ["--features", args.features]
    for binary in bins:
        command += ["--bin", binary]
    command = cargo_cache.cargo_command(command[3:], target)
    input_tools = [clang, archiver, ndk / "source.properties"]
    if args.jni_shell:
        input_tools.append(args.d8_jar.resolve())
    if args.strip_deployment_debug and shutil.which("llvm-strip"):
        input_tools.append(Path(shutil.which("llvm-strip")))
    before = sources(input_tools)
    (output / "sources-before.json").write_text(json.dumps(before, indent=2) + "\n")
    report.update(head=capture(["git", "rev-parse", "HEAD"]), command=command,
                  rust=capture(["rustc", "-vV"]), compiler=capture([str(clang), "--version"]),
                  ndk=(ndk / "source.properties").read_text(), sourceDigestBefore=digest(before),
                  builderSha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    print(json.dumps({"event": "android-build-started", "output": str(output), "target": str(target), "bins": bins}), flush=True)
    started = time.monotonic()
    with (output / "build.log").open("w") as log:
        result = subprocess.run(command, cwd=ROOT, env=environment, stdout=log, stderr=subprocess.STDOUT)
    report.update(exit=result.returncode, cargoExit=result.returncode,
                  callerElapsedMs=round((time.monotonic() - started) * 1000, 3))
    entries = list(cargo_cache.cargo_artifacts(output / "build.log"))
    report.update(freshArtifacts=sum(e.get("fresh") is True for e in entries),
                  rebuiltArtifacts=sum(e.get("fresh") is False for e in entries))
    artifacts = [target / "aarch64-linux-android/debug" / binary for binary in bins]
    if args.jni_shell and result.returncode == 0:
        library_command = ["rtk", "proxy", "cargo", "rustc", "--locked", "--lib",
                           "--crate-type", "cdylib", "--target", "aarch64-linux-android",
                           "--target-dir", str(target)]
        if not args.online:
            library_command.append("--offline")
        if args.features:
            library_command += ["--features", args.features]
        library_command = cargo_cache.cargo_command(library_command[3:], target)
        library_started = time.monotonic()
        with (output / "jni-library-build.log").open("w") as log:
            library_result = subprocess.run(library_command, cwd=ROOT, env=environment,
                                            stdout=log, stderr=subprocess.STDOUT)
        report["jniLibrary"] = {"command": library_command, "exit": library_result.returncode,
                                "elapsedMs": round((time.monotonic() - library_started) * 1000, 3)}
        if library_result.returncode:
            report["exit"] = library_result.returncode
        else:
            artifacts.append(target / "aarch64-linux-android/debug/libmiopunch_native_probe.so")
    if args.jni_shell and report["exit"] == 0:
        classes, dex = output / "classes", output / "dex"
        classes.mkdir()
        dex.mkdir()
        shell_source = ROOT / "scripts/android/MioPublicShell.java"
        shell_commands = [
            ["rtk", "proxy", "javac", "--release", "8", "-d", str(classes), str(shell_source)],
            ["rtk", "proxy", "java", "-cp", str(args.d8_jar), "com.android.tools.r8.D8",
             "--min-api", "24", "--output", str(dex), str(classes / "MioPublicShell.class")],
            ["rtk", "proxy", "jar", "cf", str(output / "android-shell.jar"), "-C", str(dex), "classes.dex"],
        ]
        report["jniCommands"] = []
        with (output / "jni-build.log").open("w") as log:
            for shell_command in shell_commands:
                built = subprocess.run(shell_command, stdout=log, stderr=subprocess.STDOUT)
                report["jniCommands"].append({"command": shell_command, "exit": built.returncode})
                if built.returncode:
                    report["exit"] = built.returncode
                    break
        if report["exit"] == 0:
            artifacts.append(output / "android-shell.jar")
    if report["exit"] == 0:
        missing = [str(path) for path in artifacts if not path.is_file()]
        if missing:
            raise RuntimeError("expected Android outputs missing: " + ", ".join(missing))
    report["artifacts"] = {str(path): hashlib.sha256(path.read_bytes()).hexdigest()
                           for path in artifacts if path.is_file() and result.returncode == 0}
    report["compiledArtifacts"] = report["artifacts"]
    pinned = []
    report["artifacts"] = {}
    for path, digest_value in report["compiledArtifacts"].items():
        saved = pin_artifact(Path(path), output / "pinned" / Path(path).name, store=ROOT / ".artifacts")
        pinned.append(saved)
        # pin_artifact verifies the copy; reuse the source digest already recorded.
        report["artifacts"][str(saved)] = digest_value
    if args.strip_deployment_debug and report["exit"] == 0:
        try:
            report["deployment"] = prepare_deployment(pinned, output / "deploy")
        except DeploymentFailure as error:
            report["deployment"] = error.partial
            report["deploymentFailure"] = str(error)
            report["exit"] = error.raw_exit if error.raw_exit is not None and error.raw_exit != 0 else 1
        except OSError as error:
            # Also retain the successful compilation receipt for filesystem failures.
            report["deploymentFailure"] = type(error).__name__ + ": " + str(error)
            report["exit"] = 1
    # Include Java compilation and all deployment transformations in the freeze.
    after = sources(input_tools)
    report.update(sourceDigestAfter=digest(after), sourceFrozenDuringBuild=before == after)
    (output / "sources-after.json").write_text(json.dumps(after, indent=2) + "\n")
    if before != after:
        raise RuntimeError("Android build inputs changed during the build")


if __name__ == "__main__":
    raise SystemExit(main())
