"""Build the Kotlin DEX and package an arm64 MioCube APK without Gradle."""

import argparse
import fcntl
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import tomllib
import zipfile

SOURCE = Path(__file__).resolve().parent
ROOT = SOURCE.parents[2]
KOTLIN = ROOT / ".artifacts/tools/kotlin/kotlinc"
NSH_CRATE = "nsh-platform-android"
NSH_CHECKOUT_CACHE = Path("git/checkouts/nsh-9218b667fc8c8325")
NSH_JAVA_SUBDIR = Path("crates") / NSH_CRATE / "java"
# NshShell in MioCubeAppActivity.kt reflects on these package-private hooks,
# so neither javac nor kotlinc checks their signatures for us.
NSH_BRIDGE_SIGNATURES = {
    "AppActivity": (),
    "DevActivity": (r"static void edgeToEdge\(Activity \w+\)", r"static void systemBars\(Activity \w+\)"),
    "NshView": (r"void useStandaloneLimits\(\)", r"void ownSystemBars\(\)", r"Mounter mounter\(\)"),
    "Mounter": (r"void applySystemBars\(\)",),
}
MIN_SDK = 26
TARGET_SDK = 36
PAGE_SIZE = 16384
LIB_ENTRY = "lib/arm64-v8a/libnsh.so"
APK_NAME = "MioCube-Android.apk"
SIGNING_MODE = "debug-signed"
SIGNING_NOTICE = "NOT for public/release distribution; use a separate release distribution key"
LOCAL_HEADER = struct.Struct("<4s5H3I2H")


def run(*argv):
    subprocess.run(["rtk", "proxy", *map(str, argv)], check=True)


def nsh_pin():
    """Read the Android NSH pin from the same manifest and lockfile as the Rust build."""
    manifest_path = SOURCE.parent / "Cargo.toml"
    lock_path = SOURCE.parent / "Cargo.lock"
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    dependency = manifest.get("target", {}).get('cfg(target_os = "android")', {}).get(
        "dependencies", {}).get(NSH_CRATE, {})
    repository, tag = dependency.get("git"), dependency.get("tag")
    if not repository or not tag:
        raise ValueError(f"{manifest_path}: {NSH_CRATE} must be pinned to a Git tag")
    prefix = f"git+{repository}?tag={tag}#"
    packages = [entry for entry in lock.get("package", []) if entry["name"] == NSH_CRATE]
    if len(packages) == 1:
        package = packages[0]
        source = package.get("source", "")
        revision = source.removeprefix(prefix)
        if source.startswith(prefix) and re.fullmatch(r"[0-9a-f]{40}", revision):
            return repository, tag, revision, package["version"]
    raise ValueError(f"{lock_path}: expected one {NSH_CRATE} locked to {repository} at {tag}")


def validate_nsh_checkout(java_dir=None):
    repository, tag, revision, version = nsh_pin()
    if java_dir is None:
        cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).expanduser()
        java_dir = cargo_home / NSH_CHECKOUT_CACHE / revision[:7] / NSH_JAVA_SUBDIR
    java_dir = java_dir.resolve()
    if not java_dir.is_dir() or java_dir.parts[-len(NSH_JAVA_SUBDIR.parts):] != NSH_JAVA_SUBDIR.parts:
        raise ValueError(f"Expected {NSH_JAVA_SUBDIR} in the pinned NSH {tag} checkout: {java_dir}")
    checkout = java_dir.parents[len(NSH_JAVA_SUBDIR.parts) - 1]

    def git(*args):
        result = subprocess.run(
            ["rtk", "proxy", "git", "--no-optional-locks", "-C", str(checkout), *args],
            capture_output=True, text=True,
        )
        if result.returncode:
            raise ValueError(f"Cannot verify NSH checkout {checkout}: {result.stderr.strip()}")
        return result.stdout.strip()

    if git("rev-parse", "--show-toplevel", "HEAD").splitlines() != [str(checkout), revision]:
        raise ValueError(f"NSH checkout {checkout} must be at {tag} revision {revision}")

    manifest_path = checkout / "Cargo.toml"
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    metadata = manifest.get("workspace", {}).get("package", {})
    if (metadata.get("repository"), metadata.get("version")) != (repository, version):
        raise ValueError(f"{manifest_path}: expected NSH {version} from {repository}")

    # Check declarations, not call sites or commented-out methods.
    for name, signatures in NSH_BRIDGE_SIGNATURES.items():
        path = java_dir / "com/longbridge/nsh" / f"{name}.java"
        if not path.is_file():
            raise ValueError(f"Missing NSH bridge source: {path}")
        source = re.sub(r"/\*.*?\*/|//[^\n]*", "", path.read_text(encoding="utf-8"), flags=re.DOTALL)
        if not (re.search(r"^\s*package\s+com\.longbridge\.nsh\s*;", source, re.MULTILINE)
                and re.search(rf"\bclass\s+{name}\b", source)):
            raise ValueError(f"{path}: expected bridge class com.longbridge.nsh.{name}")
        if name == "DevActivity" and not re.search(r"^\s*import\s+android\.app\.Activity\s*;", source, re.MULTILINE):
            raise ValueError(f"{path}: NSH bridge expects android.app.Activity")
        for signature in signatures:
            if not re.search(rf"^\s*{signature}\s*\{{", source, re.MULTILINE):
                raise ValueError(f"{path}: missing or incompatible NSH bridge signature /{signature}/")

    # HEAD alone does not pin the files javac consumes, including untracked Java files.
    changes = git("status", "--porcelain", "--untracked-files=all", "--ignored=matching", "--",
                  "Cargo.toml", NSH_JAVA_SUBDIR.as_posix())
    if changes:
        raise ValueError(f"NSH Java checkout differs from locked revision {revision}: {checkout}\n{changes}")
    return java_dir


def jdk_tool(name):
    home = os.environ.get("JAVA_HOME")
    path = Path(home) / "bin" / name if home else None
    if path and path.is_file() and os.access(path, os.X_OK):
        return path
    path = shutil.which(name)
    if not path:
        raise ValueError(f"JDK tool not found: {name}")
    return Path(path)


def build_tools_jar(directory, name):
    for path in (directory / "lib" / name, directory / name):
        if path.is_file():
            return path
    raise ValueError(f"{name} not found in {directory}")


def dex(java, d8, android_jar, destination, inputs, release, classpath=None):
    destination.mkdir()
    run(java, "-cp", d8, "com.android.tools.r8.D8",
        "--release" if release else "--debug", "--min-api", MIN_SDK, "--lib", android_jar,
        *(("--classpath", classpath) if classpath else ()), "--output", destination, *inputs)
    files = sorted(
        (path for path in destination.iterdir() if re.fullmatch(r"classes(?:[2-9]|[1-9][0-9]+)?\.dex", path.name)),
        key=lambda path: int(path.stem.removeprefix("classes") or 1),
    )
    if not files or files[0].name != "classes.dex":
        raise ValueError(f"D8 did not emit classes.dex in {destination}")
    return files


def jar_classes(directory, jar):
    with zipfile.ZipFile(jar, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(directory.rglob("*.class")):
            archive.write(path, path.relative_to(directory).as_posix())


def compile_kotlin(args, destination, classpath, sources, *options):
    cp = os.pathsep.join(map(str, (*classpath, args.kotlin_stdlib)))
    run(args.kotlinc, "-language-version", "2.1", "-api-version", "2.1", "-jvm-target", "1.8",
        "-no-stdlib", "-no-reflect", "-classpath", cp, "-d", destination, *options, *sources)


def run_host_lifecycle_test(args, work):
    # Compile against the app's internal Kotlin declarations, never into its DEX inputs.
    app = work / "kt-classes"
    tests = work / "test-classes"
    suites = ("HostLifecycleTest", "StreamControlsTest", "NotificationBridgeTest")
    sources = [SOURCE.parent / "android-tests" / f"{suite}.kt" for suite in suites]
    compile_kotlin(args, tests, [app], sources, f"-Xfriend-paths={app}")
    cp = os.pathsep.join(map(str, (tests, app, args.kotlin_stdlib)))
    entries = [f"{suite}Kt" for suite in suites] + ["RecoveryPickerTest", "ProjectionUpdateTest"]
    for entry in entries:
        run(jdk_tool("java"), "-cp", cp, f"org.miocube.onboarding.{entry}")


def compile_dex(args, work):
    nsh_java = validate_nsh_checkout(args.nsh_java)
    java = jdk_tool("java")
    d8 = build_tools_jar(args.build_tools, "d8.jar")
    classes = work / "nsh-classes"
    classes.mkdir()
    run(jdk_tool("javac"), "--release", "17", "-Xlint:-options", "-encoding", "UTF-8",
        "-classpath", args.android_jar,
        "-d", classes, *sorted(nsh_java.rglob("*.java")))
    # Kotlin's classpath and the primary DEX share this one javac output.
    nsh_classes = work / "nsh-classes.jar"
    jar_classes(classes, nsh_classes)
    runtime = dex(java, d8, args.android_jar, work / "nsh-dex", [nsh_classes], args.release)
    if len(runtime) != 1:
        raise ValueError("The NSH runtime must fit in the primary classes.dex")

    kt_classes = work / "kt-classes"
    kt_classes.mkdir()
    compile_kotlin(args, kt_classes, [args.android_jar, nsh_classes], sorted(SOURCE.glob("*.kt")))
    kt_jar = work / "kt-classes.jar"
    jar_classes(kt_classes, kt_jar)
    app = dex(java, d8, args.android_jar, work / "app-dex", [kt_jar, args.kotlin_stdlib],
              args.release, classpath=nsh_classes)
    return [*runtime, *app]


def check_elf(path):
    header = struct.Struct("<16sHHIQQQIHHHHHH")
    program = struct.Struct("<II6Q")
    with path.open("rb") as elf:
        data = elf.read(header.size)
        if len(data) != header.size or data[:6] != b"\x7fELF\x02\x01":
            raise ValueError(f"Expected a little-endian ELF64 library: {path}")
        _, kind, machine, _, _, phoff, _, _, _, phsize, phnum, *_ = header.unpack(data)
        if kind != 3 or machine != 183 or phsize != program.size or phoff < header.size:
            raise ValueError(f"Expected an AArch64 shared library: {path}")
        loads = 0
        elf.seek(phoff)
        for _ in range(phnum):
            segment = elf.read(program.size)
            if len(segment) != program.size:
                raise ValueError(f"Truncated ELF program headers: {path}")
            kind, _, offset, address, _, _, _, alignment = program.unpack(segment)
            if kind == 1:  # PT_LOAD
                loads += 1
                if alignment < PAGE_SIZE or (address - offset) % PAGE_SIZE:
                    raise ValueError(f"ELF PT_LOAD is not 16 KiB aligned: {path}")
        if not loads:
            raise ValueError(f"No loadable ELF segments: {path}")


def write_entry(archive, name, size, compression, source, alignment=4):
    if size * 1.05 > zipfile.ZIP64_LIMIT:
        raise ValueError(f"APK entry would require a ZIP64 header: {name}")
    info = zipfile.ZipInfo(name)
    info.file_size = size
    info.compress_type = compression
    if compression == zipfile.ZIP_STORED and not info.is_dir():
        offset = archive.fp.tell() + LOCAL_HEADER.size + len(name.encode("utf-8"))
        if offset % alignment:
            # Android's alignment extra field: ID, payload size, uint16 alignment, zero padding.
            padding = (-(offset + 6)) % alignment
            info.extra = struct.pack("<HHH", 0xD935, 2 + padding, alignment) + bytes(padding)
    with archive.open(info, "w") as out:
        shutil.copyfileobj(source, out)


def add_path(archive, name, path, compression, alignment=4):
    with path.open("rb") as source:
        write_entry(archive, name, path.stat().st_size, compression, source, alignment)


def verify_native_entry(apk):
    with zipfile.ZipFile(apk) as archive, apk.open("rb") as raw:
        entry = archive.getinfo(LIB_ENTRY)
        raw.seek(entry.header_offset)
        magic, *_, name_size, extra_size = LOCAL_HEADER.unpack(raw.read(LOCAL_HEADER.size))
        elf_data_offset = entry.header_offset + LOCAL_HEADER.size + name_size + extra_size
        if magic != b"PK\x03\x04" or entry.compress_type != zipfile.ZIP_STORED or elf_data_offset % PAGE_SIZE != 0:
            raise ValueError(f"Uncompressed native library does not start on a 16 KiB ZIP boundary: {apk}")
        raw.seek(elf_data_offset)
        if raw.read(4) != b"\x7fELF":
            raise ValueError(f"ZIP native entry does not point to ELF data: {apk}")
        return elf_data_offset


def ensure_debug_keystore(path):
    if path.is_file():
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with (path.parent / (path.name + ".lock")).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if path.is_file():
            return
        with tempfile.TemporaryDirectory(dir=path.parent) as temp:
            temporary = Path(temp) / "debug.keystore"
            run(jdk_tool("keytool"), "-genkeypair", "-noprompt", "-keystore", temporary,
                "-storetype", "JKS", "-storepass", "android", "-keypass", "android",
                "-alias", "androiddebugkey", "-keyalg", "RSA", "-keysize", 2048,
                "-validity", 10000, "-dname", "CN=Android Debug,O=Android,C=US")
            temporary.chmod(0o600)
            temporary.replace(path)


def package_apk(args, out, work, dex_files):
    check_elf(args.lib)
    base = work / "base.apk"
    run(args.aapt2, "link", "-o", base, "--manifest", SOURCE / "AndroidManifest.xml",
        "-I", args.android_jar, "--min-sdk-version", MIN_SDK, "--target-sdk-version", TARGET_SDK,
        "--version-code", "1", "--version-name", "0.1",
        *(("--debug-mode",) if args.debug_mode else ()))
    aligned = work / "aligned.apk"
    # Align local ZIP file data ourselves, including on WSL with only Windows SDK zipalign.exe.
    with zipfile.ZipFile(base) as original, zipfile.ZipFile(aligned, "w") as archive:
        for entry in original.infolist():
            with original.open(entry) as source:
                write_entry(archive, entry.filename, entry.file_size, entry.compress_type, source)
        for index, file in enumerate(dex_files, 1):
            name = "classes.dex" if index == 1 else f"classes{index}.dex"
            add_path(archive, name, file, zipfile.ZIP_DEFLATED)
        add_path(archive, LIB_ENTRY, args.lib, zipfile.ZIP_STORED, PAGE_SIZE)
    verify_native_entry(aligned)

    ensure_debug_keystore(args.keystore)
    java = jdk_tool("java")
    signer = build_tools_jar(args.build_tools, "apksigner.jar")
    signed = work / APK_NAME
    run(java, "-jar", signer, "sign", "--ks", args.keystore, "--ks-pass", "pass:android",
        "--key-pass", "pass:android", "--ks-key-alias", "androiddebugkey", "--v4-signing-enabled",
        "false", "--out", signed, aligned)
    run(java, "-jar", signer, "verify", "--verbose", signed)
    offset = verify_native_entry(signed)
    result = out / APK_NAME
    signed.replace(result)
    dex_mode = "release" if args.release else "debug"
    print(f"{result} (libnsh.so offset: {offset}, aligned to {PAGE_SIZE}; D8 mode={dex_mode}; "
          f"debuggable={str(args.debug_mode).lower()}; "
          f"signing_mode={SIGNING_MODE}: {SIGNING_NOTICE})")


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=f"{SIGNING_MODE}: {SIGNING_NOTICE}.")
    parser.add_argument("output", type=Path)
    parser.add_argument("--lib", type=Path, help="AArch64 Android cdylib; not needed with --kotlin-only")
    parser.add_argument("--nsh-java", type=Path, help=f"{NSH_JAVA_SUBDIR} in a checkout matching Cargo.lock "
                        "(default: Cargo's pinned checkout)")
    parser.add_argument("--kotlinc", type=Path, default=KOTLIN / "bin/kotlinc")
    parser.add_argument("--kotlin-stdlib", type=Path, default=KOTLIN / "lib/kotlin-stdlib.jar")
    parser.add_argument("--android-jar", type=Path, required=True)
    parser.add_argument("--aapt2", type=Path)
    parser.add_argument("--build-tools", type=Path, required=True)
    parser.add_argument("--keystore", type=Path, default=Path.home() / ".android/debug.keystore",
                        help="debug keystore path (androiddebugkey alias and Android debug passwords only)")
    parser.add_argument("--kotlin-only", action="store_true", help="emit DEX only; no APK or signing")
    parser.add_argument("--host-lifecycle-test", action="store_true",
                        help="run JVM host lifecycle, stream controls, and notification bridge tests "
                             "alongside the Kotlin build")
    parser.add_argument("--release", action="store_true", help="use D8 release mode; APK remains debug-signed")
    parser.add_argument("--debug-mode", action="store_true", help="mark the linked APK debuggable")
    args = parser.parse_args()
    if args.release and args.debug_mode:
        parser.error("--release and --debug-mode are incompatible")
    if not args.kotlin_only and (args.lib is None or args.aapt2 is None):
        parser.error("--lib and --aapt2 are required unless --kotlin-only is set")
    out = args.output.resolve()
    try:
        # The build driver owns the entire run, including DEX-only outputs.
        # Never recreate a disappeared slot outside the rotation lease.
        if ROOT / ".artifacts" / "runs" not in out.parents:
            out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".package-", dir=out) as temporary:
            work = Path(temporary)
            dex_files = compile_dex(args, work)
            if args.host_lifecycle_test:
                run_host_lifecycle_test(args, work)
            if args.kotlin_only:
                output = out / "dex"
                output.mkdir()
                for index, file in enumerate(dex_files, 1):
                    name = "classes.dex" if index == 1 else f"classes{index}.dex"
                    shutil.copyfile(file, output / name)
                print(f"{output} (DEX only; signing_mode=none)")
            else:
                package_apk(args, out, work, dex_files)
    except (OSError, ValueError, zipfile.BadZipFile, subprocess.CalledProcessError) as failure:
        parser.exit(1, f"Android packaging failed: {failure}\n")


if __name__ == "__main__":
    main()
