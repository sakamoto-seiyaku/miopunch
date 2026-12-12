#!/usr/bin/env python3
"""Build a debug-signed MioCube arm64 APK from the main checkout, or compile Kotlin and DEX alone."""

import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ARTIFACTS = ROOT / ".artifacts"
ANDROID_PACKAGE = ROOT / "platform/nsh-onboarding/android/package.py"
TARGET = "aarch64-linux-android"
NDK_VERSION = "28.2.13676358"
BUILD_TOOLS = "36.1.0"


def load_local_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


android_package = load_local_module("miocube_android_package", ANDROID_PACKAGE)
pin_artifact = load_local_module("pin_artifact", Path(__file__).resolve().with_name("pin_artifact.py"))


def command(*args):
    return ["rtk", "proxy", *map(str, args)]


def run(*args, **kwargs):
    return subprocess.run(command(*args), check=True, cwd=ROOT, **kwargs)


def require_file(path):
    if not path.is_file():
        raise ValueError(f"Required file not found: {path}")
    return path


def executable(path):
    return path.is_file() and os.access(path, os.X_OK)


def find_executable(name, *paths):
    on_path = shutil.which(name)
    candidates = [*paths, Path(on_path)] if on_path else paths
    return next((path for path in candidates if executable(path)), None)


def jdk(name):
    home = os.environ.get("JAVA_HOME")
    candidates = (Path(home) / "bin" / name,) if home else ()
    path = find_executable(name, *candidates)
    if path is None:
        raise ValueError(f"JDK tool not found: {name}")
    return path


def sdk_roots():
    return list(dict.fromkeys([
        *(Path(os.environ[name]).expanduser().resolve() for name in ("ANDROID_HOME", "ANDROID_SDK_ROOT")
          if os.environ.get(name)),
        Path("/mnt/c/Android/SDK"),
        Path.home() / "Android/Sdk",
    ]))


def find_sdk_jar(name, tools=False):
    candidates = []
    for root in sdk_roots():
        directory = (root / "build-tools" / BUILD_TOOLS if tools
                     else root / "platforms" / f"android-{android_package.TARGET_SDK}")
        candidates.append(directory / name)
        if tools:
            candidates.append(directory / "lib" / name)
    for path in candidates:
        if path.is_file():
            return path
    raise ValueError(f"{name} not found; checked {', '.join(map(str, candidates))}")


def build_tools_root(jar):
    directory = jar.parent
    return directory.parent if directory.name == "lib" else directory


def linux_aapt2():
    candidates = [root / "build-tools" / BUILD_TOOLS / "aapt2" for root in sdk_roots()]
    on_path = shutil.which("aapt2")
    if on_path:
        candidates.append(Path(on_path))
    candidates.extend(sorted((Path.home() / ".gradle/caches").glob(
        "*/transforms/*/transformed/aapt2-*-linux/aapt2"
    ), reverse=True))
    for path in candidates:
        if executable(path):
            with path.open("rb") as binary:
                if binary.read(4) == b"\x7fELF":
                    return path
    raise ValueError("Linux aapt2 not found in SDK build-tools, PATH or the extracted Gradle cache")


def android_ndk():
    for sdk in sdk_roots():
        ndk = sdk / "ndk" / NDK_VERSION
        if (ndk / "source.properties").is_file():
            return ndk
    raise ValueError(f"NDK {NDK_VERSION} not found under the Android SDK roots")


def native_toolchain():
    ndk = android_ndk()
    rustup = find_executable("rustup")
    if rustup is None:
        raise ValueError("rustup is required to locate the active Rust Android standard library")
    rustc = Path(run(rustup, "which", "rustc", capture_output=True, text=True).stdout.strip())
    rustlib = rustc.parent.parent / "lib/rustlib"
    if not list((rustlib / TARGET / "lib").glob("libstd-*.rlib")):
        raise ValueError(f"The active Rust toolchain lacks the {TARGET} standard library: {rustlib}")

    prebuilts = ndk / "toolchains/llvm/prebuilt"
    linux_bin = prebuilts / "linux-x86_64/bin"
    linux_clang = linux_bin / f"{TARGET}{android_package.MIN_SDK}-clang"
    stripper = find_executable("llvm-strip", linux_bin / "llvm-strip")
    if stripper is None:
        raise ValueError("Linux llvm-strip is required for the packaged native library")
    if executable(linux_clang) and executable(linux_bin / "llvm-ar"):
        return {"ndk": ndk, "clang": linux_clang, "ar": linux_bin / "llvm-ar", "strip": stripper}

    windows = prebuilts / "windows-x86_64"
    sysroot = windows / "sysroot"
    require_file(sysroot / "usr/lib" / TARGET / str(android_package.MIN_SDK) / "libc.so")
    clang = find_executable("clang")
    ar = find_executable("llvm-ar")
    lld = next((path for path in sorted(rustlib.glob("*/bin/rust-lld")) if executable(path)), None)
    if not (clang and ar and lld):
        raise ValueError("WSL Android cross-linking needs Linux clang and llvm-ar plus the active Rust lld")
    runtimes = sorted((windows / "lib/clang").glob("*/lib/linux/libclang_rt.builtins-aarch64-android.a"))
    if not runtimes:
        raise ValueError(f"Cannot find Android AArch64 compiler-rt in {windows}")
    return {"ndk": ndk, "clang": clang, "ar": ar, "strip": stripper,
            "sysroot": sysroot, "lld": lld, "runtime": runtimes[-1].parent}


def discover(kotlin_only, install):
    nsh_java = android_package.validate_nsh_checkout()
    kotlin_home = android_package.KOTLIN
    version = require_file(kotlin_home / "build.txt").read_text().strip()
    if not version.startswith("2.1."):
        raise ValueError(f"Expected Kotlin 2.1, found {version} in {kotlin_home}")
    kotlin = kotlin_home / "bin/kotlinc"
    if not executable(kotlin):
        raise ValueError(f"Kotlin compiler missing or not executable: {kotlin}")
    tools = {
        "kotlinc": kotlin, "kotlin_stdlib": require_file(kotlin_home / "lib/kotlin-stdlib.jar"),
        "kotlin_version": version, "java": jdk("java"), "javac": jdk("javac"),
        "nsh_java": nsh_java, "android_jar": find_sdk_jar("android.jar"), "d8": find_sdk_jar("d8.jar", tools=True),
    }
    if not kotlin_only:
        tools["apksigner"] = find_sdk_jar("apksigner.jar", tools=True)
        if build_tools_root(tools["apksigner"]) != build_tools_root(tools["d8"]):
            raise ValueError("d8.jar and apksigner.jar must come from the same Android build-tools directory")
        tools["aapt2"] = linux_aapt2()
        tools["native"] = native_toolchain()
        if not (Path.home() / ".android/debug.keystore").is_file():
            tools["keytool"] = jdk("keytool")
    if install:
        adb = find_executable("adb", Path.home() / "Android/Sdk/platform-tools/adb")
        if adb is None:
            raise ValueError("Linux adb not found in ~/Android/Sdk/platform-tools or PATH")
        tools["adb"] = adb
    return tools


def prepare_linker(native, directory):
    if "sysroot" not in native:
        return native["clang"]
    # Clang invokes Rust lld in GNU mode via its ld.lld name, not the Windows eponym.
    ld = directory / "ld.lld"
    if not ld.is_symlink() or ld.readlink() != native["lld"]:
        ld.unlink(missing_ok=True)
        ld.symlink_to(native["lld"])
    path = directory / "android-clang"
    args = [native["clang"], f"--target={TARGET}{android_package.MIN_SDK}", f"--sysroot={native['sysroot']}",
            f"-B{directory}", "-fuse-ld=lld", f"-L{native['runtime']}", f"-L{native['runtime'] / 'aarch64'}"]
    script = '#!/bin/sh\nexec ' + shlex.join(str(arg) for arg in args) + ' "$@"\n'
    if not path.is_file() or path.read_text() != script:
        path.write_text(script)
        path.chmod(0o755)
    return path


def build_native(native, release, copy):
    directory = ARTIFACTS / "tools/android" / f"ndk-{NDK_VERSION}"
    directory.mkdir(parents=True, exist_ok=True)
    # Serialize users of the stable wrapper path and the Android cdylib artifact.
    with (directory / ".build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        clang = prepare_linker(native, directory)
        env = os.environ.copy()
        env.update(CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=str(clang),
                   CC_aarch64_linux_android=str(clang), AR_aarch64_linux_android=str(native["ar"]))
        manifest = ROOT / "platform/nsh-onboarding/Cargo.toml"
        summary = run(sys.executable, ROOT / "scripts/cargo_cache.py", "run", "--",
                      "rustc", "--locked", "--offline", "--manifest-path", manifest,
                      "--target", TARGET, "--lib", "--crate-type=cdylib",
                      *(("--release",) if release else ()),
                      "--", "-C", f"link-arg=-Wl,-z,max-page-size={android_package.PAGE_SIZE}",
                      env=env, stdout=subprocess.PIPE, text=True).stdout
        print(summary.rstrip(), flush=True)
        receipt = Path(json.loads(summary)["receipt"])
        artifacts = set()
        with receipt.with_name("cargo.jsonl").open() as messages:
            for line in messages:
                try:
                    record = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if record.get("reason") == "compiler-artifact" and record["target"]["name"] == "miocube_onboarding":
                    artifacts.update(Path(path) for path in record["filenames"] if path.endswith(".so"))
        if len(artifacts) != 1:
            raise ValueError(f"Cargo did not emit exactly one MioCube cdylib; see {receipt}")
        run(native["strip"], "--strip-debug", "-o", copy, artifacts.pop())


def build(args, tools, out):
    # The packaging script locates d8/apksigner relative to build-tools, not an executable SDK wrapper.
    build_tools = build_tools_root(tools["d8"])
    package = [
        sys.executable, ANDROID_PACKAGE, out,
        "--android-jar", tools["android_jar"], "--build-tools", build_tools,
        "--kotlinc", tools["kotlinc"], "--kotlin-stdlib", tools["kotlin_stdlib"], "--nsh-java", tools["nsh_java"],
    ]
    if args.release:
        package.append("--release")
    elif build_modes(args)["debuggable"]:
        package.append("--debug-mode")
    if args.host_lifecycle_test:
        package.append("--host-lifecycle-test")
    if args.kotlin_only:
        run(*package, "--kotlin-only")
    else:
        with tempfile.TemporaryDirectory(prefix=".native-", dir=out) as temporary:
            native = Path(temporary) / "libnsh.so"
            build_native(tools["native"], args.release, native)
            run(*package, "--lib", native, "--aapt2", tools["aapt2"])


def build_modes(args):
    profile = "release" if args.release else "debug"
    return {
        "rust_profile": None if args.kotlin_only else profile,
        "dex_mode": profile,
        "debuggable": not args.kotlin_only and not args.release,
        "signing_mode": "none" if args.kotlin_only else android_package.SIGNING_MODE,
        "signing_notice": None if args.kotlin_only else android_package.SIGNING_NOTICE,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     epilog=f"{android_package.SIGNING_MODE}: {android_package.SIGNING_NOTICE}.")
    parser.add_argument("--check-env", action="store_true", help="discover tools without building or installing")
    profile = parser.add_mutually_exclusive_group()
    profile.add_argument("--debug", action="store_true", help="Rust/D8 debug mode and debuggable APK (default)")
    profile.add_argument("--release", action="store_true",
                         help="Rust release optimizations and D8 release mode; APK remains debug-signed")
    parser.add_argument("--kotlin-only", action="store_true", help="compile and dex without Rust, aapt2 or signing")
    parser.add_argument("--host-lifecycle-test", action="store_true",
                        help="also run the JVM host lifecycle test; combine with --kotlin-only to skip Rust")
    parser.add_argument("--install", action="store_true", help="adb install -r after signature and alignment checks")
    args = parser.parse_args()
    if args.kotlin_only and args.install:
        parser.error("--install requires a full APK build")

    try:
        modes = build_modes(args)
        tools = discover(args.kotlin_only, args.install)
        if args.check_env:
            print(json.dumps({**tools, **modes}, default=str, indent=2))
            return
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
        out = ARTIFACTS / "runs" / f"android-apk-{stamp}"
        with ExitStack() as active:
            pin_artifact.create_artifact_directory(out, active)
            pin_artifact.prune_runs()
            if pin_artifact.artifact_bytes(ARTIFACTS) >= 6 * 1024**3:
                raise ValueError("The shared .artifacts store already meets or exceeds its 6 GiB limit")
            build(args, tools, out)
            print(f"Rust profile={modes['rust_profile'] or 'none'}; D8 mode={modes['dex_mode']}; "
                  f"debuggable={str(modes['debuggable']).lower()}; "
                  f"signing_mode={modes['signing_mode']}"
                  + (f": {modes['signing_notice']}" if modes["signing_notice"] else " (DEX only)"))
            if args.install:
                run(tools["adb"], "install", "-r", out / android_package.APK_NAME)
    except subprocess.CalledProcessError as failure:
        parser.exit(failure.returncode, f"Android build command failed (exit {failure.returncode}).\n")
    except (OSError, ValueError) as failure:
        parser.exit(1, f"Android build failed: {failure}\n")


if __name__ == "__main__":
    main()
