#!/usr/bin/env python3
"""Build and verify MioCube's minimal LGPLv3 shared FFmpeg 8.1 SDK for Windows x64."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
VERSION = "n8.1.3-1018-g945159fc5b-win64-lgpl-minimal-8.1"
SCHEMA_VERSION = 2
SDK = ROOT / ".artifacts/tools/ffmpeg" / VERSION
DOWNLOADS = ROOT / ".artifacts/tools/downloads"
DEFAULT_JOBS = max(1, os.cpu_count() or 4)

SOURCES = {
    "ffmpeg": {
        "ref": "945159fc5ba05803b630b64bfe62ace6d50b85ad",
        "archive": "ffmpeg-945159fc5b.tar.gz",
        "url": "https://github.com/FFmpeg/FFmpeg/archive/945159fc5b.tar.gz",
        "sha256": "5c7e577c1b820fb0f7f22354878e540cd08a025125b893e55bfc8d4dc200647a",
        "license": "LGPL-3.0-or-later",
    },
    "nv-codec-headers": {
        "ref": "n12.2.72.0",
        "archive": "nv-codec-headers-n12.2.72.0.tar.gz",
        "url": "https://github.com/FFmpeg/nv-codec-headers/archive/refs/tags/n12.2.72.0.tar.gz",
        "sha256": "dbeaec433d93b850714760282f1d0992b1254fc3b5a6cb7d76fc1340a1e47563",
        "license": "MIT",
        "minWindowsDriver": "551.76",
    },
    "amf": {
        "ref": "v1.4.36",
        "archive": "AMF-v1.4.36.tar.gz",
        "url": "https://github.com/GPUOpen-LibrariesAndSDKs/AMF/archive/refs/tags/v1.4.36.tar.gz",
        "sha256": "240a42033babc7920e5476506d5ac0c5628f67908833168e746406808d0ef146",
        "license": "MIT",
    },
    "libvpl": {
        "ref": "v2.15.0",
        "archive": "libvpl-v2.15.0.tar.gz",
        "url": "https://github.com/intel/libvpl/archive/refs/tags/v2.15.0.tar.gz",
        "sha256": "7218c3b8206b123204c3827ce0cf7c008d5c693c1f58ab461958d05fe6f847b3",
        "license": "MIT",
    },
    "opus": {
        "ref": "v1.5.2",
        "archive": "opus-v1.5.2.tar.gz",
        "url": "https://github.com/xiph/opus/archive/refs/tags/v1.5.2.tar.gz",
        "sha256": "9480e329e989f70d69886ded470c7f8cfe6c0667cc4196d4837ac9e668fb7404",
        "license": "BSD-3-Clause",
    },
}

REQUIRED_CONFIG_FLAGS = {
    "CONFIG_FFNVCODEC": 1,
    "CONFIG_NVENC": 1,
    "CONFIG_AMF": 1,
    "CONFIG_LIBVPL": 1,
    "CONFIG_LIBOPUS": 1,
    "CONFIG_D3D11VA": 1,
    "CONFIG_SWSCALE": 1,
    "CONFIG_SWRESAMPLE": 1,
    "HAVE_W32THREADS": 1,
    "HAVE_PTHREADS": 0,
    "CONFIG_GPL": 0,
    "CONFIG_NONFREE": 0,
    "CONFIG_VERSION3": 1,
    "HAVE_X86ASM": 1,
}

REQUIRED_ENCODERS = (
    "h264_nvenc",
    "hevc_nvenc",
    "av1_nvenc",
    "h264_amf",
    "hevc_amf",
    "av1_amf",
    "h264_qsv",
    "hevc_qsv",
    "av1_qsv",
    "libopus",
)

REQUIRED_DECODERS = (
    "h264",
    "hevc",
    "av1",
    "libopus",
)

REQUIRED_HWACCELS = (
    # FFmpeg's libavcodec/Makefile builds dxva2_{h264,hevc,av1}.o and exposes
    # AV_PIX_FMT_D3D11 in get_format under CONFIG_*_D3D11VA_HWACCEL, while
    # ffmpeg_bridge.c consumes the AV_PIX_FMT_D3D11 HW_DEVICE_CTX hw_config
    # registered by *_d3d11va2. Both families are required for all three codecs.
    "h264_d3d11va",
    "h264_d3d11va2",
    "hevc_d3d11va",
    "hevc_d3d11va2",
    "av1_d3d11va",
    "av1_d3d11va2",
)

REQUIRED_DLLS = (
    "avcodec-62.dll",
    "avutil-60.dll",
    "swscale-9.dll",
    "swresample-6.dll",
)

REQUIRED_SDK_FILES = (
    "include/libavcodec/avcodec.h",
    "include/libavutil/hwcontext_d3d11va.h",
    "include/libavutil/hwcontext_qsv.h",
    "include/libswscale/swscale.h",
    "include/libswresample/swresample.h",
    "lib/libavcodec.dll.a",
    "lib/libavutil.dll.a",
    "lib/libswscale.dll.a",
    "lib/libswresample.dll.a",
    "LICENSE.txt",
    *(f"bin/{dll}" for dll in REQUIRED_DLLS),
)

REQUIRED_LICENSE_FILES = (
    "licenses/FFmpeg-LGPLv3.txt",
    "licenses/FFmpeg-GPLv3.txt",
    "licenses/libvpl-LICENSE-MIT.txt",
    "licenses/opus-COPYING-BSD.txt",
    "licenses/AMF-LICENSE-MIT.txt",
    "licenses/nv-codec-headers-LICENSE-MIT.txt",
    "licenses/SOURCE-PROVENANCE.txt",
    "licenses/prepare_windows_media_ffmpeg.py",
)

REQUIRED_RUNTIME_METADATA = (
    "FFmpeg-LICENSE.txt",
    "MioCube-bridge-LICENSE-MIT.txt",
    "ffmpeg-receipt.json",
    *REQUIRED_LICENSE_FILES,
)

ALLOWED_PE_IMPORTS = frozenset({
    "advapi32.dll",
    "bcrypt.dll",
    "d3d11.dll",
    "dxgi.dll",
    "kernel32.dll",
    "msvcrt.dll",
    "ole32.dll",
    "user32.dll",
    *(dll.lower() for dll in REQUIRED_DLLS),
})

FFMPEG_CONFIGURE_BASE = (
    "--pkg-config=pkg-config",
    "--pkg-config-flags=--static",
    "--cross-prefix=x86_64-w64-mingw32-",
    "--arch=x86_64",
    "--target-os=mingw32",
    "--enable-version3",
    "--disable-gpl",
    "--disable-nonfree",
    "--disable-debug",
    "--disable-doc",
    "--disable-programs",
    "--disable-avdevice",
    "--disable-avformat",
    "--disable-avfilter",
    "--disable-network",
    "--disable-autodetect",
    "--disable-everything",
    "--enable-shared",
    "--disable-static",
    "--enable-w32threads",
    "--disable-pthreads",
    "--enable-swscale",
    "--enable-swresample",
    "--enable-d3d11va",
    "--enable-ffnvcodec",
    "--enable-nvenc",
    "--enable-amf",
    "--enable-libvpl",
    "--enable-libopus",
    "--enable-decoder=" + ",".join(REQUIRED_DECODERS),
    "--enable-hwaccel=" + ",".join(REQUIRED_HWACCELS),
    "--enable-encoder=" + ",".join(REQUIRED_ENCODERS),
)

OPUS_CMAKE_FLAGS = (
    "-DCMAKE_BUILD_TYPE=Release",
    "-DBUILD_SHARED_LIBS=OFF",
    "-DOPUS_BUILD_SHARED_LIBRARY=OFF",
    "-DOPUS_BUILD_TESTING=OFF",
    "-DOPUS_BUILD_PROGRAMS=OFF",
    "-DOPUS_INSTALL_PKG_CONFIG_MODULE=ON",
    "-DCMAKE_C_FLAGS=-Os -ffunction-sections",
)

LIBVPL_CMAKE_FLAGS = (
    "-DCMAKE_BUILD_TYPE=Release",
    "-DBUILD_SHARED_LIBS=OFF",
    "-DBUILD_EXAMPLES=OFF",
    "-DBUILD_TESTS=OFF",
    "-DBUILD_EXPERIMENTAL=OFF",
    "-DINSTALL_EXAMPLES=OFF",
    "-DCMAKE_C_FLAGS=-Os -ffunction-sections",
    "-DCMAKE_CXX_FLAGS=-Os -ffunction-sections",
)

FFMPEG_EXTRA_CFLAGS = "-Os -ffunction-sections"
FFMPEG_EXTRA_LDFLAGS = "-static-libgcc -static-libstdc++ -Wl,--gc-sections -Wl,-s"


def sha256_file(path: Path) -> str:
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def parse_c_defines(text: str) -> dict[str, int]:
    defines: dict[str, int] = {}
    for line in text.splitlines():
        match = re.match(r"^\s*#define\s+([A-Z0-9_]+)\s+([01])\s*$", line)
        if match:
            defines[match.group(1)] = int(match.group(2))
    return defines


def parse_codec_list_split(text: str) -> tuple[set[str], set[str]]:
    encoders = set(re.findall(r"&ff_([a-z0-9_]+)_encoder\b", text))
    decoders = set(re.findall(r"&ff_([a-z0-9_]+)_decoder\b", text))
    return encoders, decoders


def verify_ffmpeg_build_config(build_dir: Path) -> dict:
    """Hard gate: verify exact FFmpeg config flags, codec registry, and hwaccels."""
    config_h = build_dir / "config.h"
    components_h = build_dir / "config_components.h"
    codec_list_c = build_dir / "libavcodec/codec_list.c"
    for path in (config_h, components_h, codec_list_c):
        if not path.is_file():
            raise RuntimeError(f"missing generated FFmpeg config file: {path}")

    config_defines = parse_c_defines(config_h.read_text(encoding="utf-8", errors="replace"))
    component_defines = parse_c_defines(components_h.read_text(encoding="utf-8", errors="replace"))
    codec_list_text = codec_list_c.read_text(encoding="utf-8", errors="replace")

    mismatched_flags = []
    for name, expected in REQUIRED_CONFIG_FLAGS.items():
        actual = config_defines.get(name, component_defines.get(name))
        if actual != expected:
            mismatched_flags.append(f"{name}={actual!r} (expected {expected})")
    if mismatched_flags:
        raise RuntimeError("FFmpeg config gate failed: " + ", ".join(mismatched_flags))

    actual_encoders, actual_decoders = parse_codec_list_split(codec_list_text)
    expected_encoders = set(REQUIRED_ENCODERS)
    expected_decoders = set(REQUIRED_DECODERS)
    if actual_encoders != expected_encoders:
        missing = sorted(expected_encoders - actual_encoders)
        extra = sorted(actual_encoders - expected_encoders)
        raise RuntimeError(f"FFmpeg encoder gate failed: missing={missing}, extra={extra}")
    for name in REQUIRED_ENCODERS:
        if component_defines.get(f"CONFIG_{name.upper()}_ENCODER") != 1:
            raise RuntimeError(f"FFmpeg encoder macro gate failed: {name}")

    if actual_decoders != expected_decoders:
        missing = sorted(expected_decoders - actual_decoders)
        extra = sorted(actual_decoders - expected_decoders)
        raise RuntimeError(f"FFmpeg decoder gate failed: missing={missing}, extra={extra}")
    for name in REQUIRED_DECODERS:
        if component_defines.get(f"CONFIG_{name.upper()}_DECODER") != 1:
            raise RuntimeError(f"FFmpeg decoder macro gate failed: {name}")

    actual_hwaccels = {
        name.removeprefix("CONFIG_").removesuffix("_HWACCEL").lower()
        for name, val in component_defines.items()
        if val == 1 and name.startswith("CONFIG_") and name.endswith("_HWACCEL")
    }
    expected_hwaccels = set(REQUIRED_HWACCELS)
    if actual_hwaccels != expected_hwaccels:
        missing = sorted(expected_hwaccels - actual_hwaccels)
        extra = sorted(actual_hwaccels - expected_hwaccels)
        raise RuntimeError(f"FFmpeg hwaccel gate failed: missing={missing}, extra={extra}")

    return {
        "configFlags": dict(REQUIRED_CONFIG_FLAGS),
        "encoders": list(REQUIRED_ENCODERS),
        "decoders": list(REQUIRED_DECODERS),
        "hwaccels": list(REQUIRED_HWACCELS),
    }


def parse_pe_imports(objdump_output: str) -> list[str]:
    return sorted({match.group(1) for match in re.finditer(r"^\s*DLL Name:\s+(\S+)", objdump_output, re.M)})


def inspect_pe_imports(dll_path: Path) -> list[str]:
    result = subprocess.run(
        ["rtk", "proxy", "x86_64-w64-mingw32-objdump", "-p", str(dll_path)],
        check=True,
        capture_output=True,
        text=True,
    )
    return parse_pe_imports(result.stdout)


def verify_pe_imports(dll_path: Path, imports: list[str] | None = None) -> list[str]:
    actual = inspect_pe_imports(dll_path) if imports is None else list(imports)
    disallowed = [name for name in actual if name.lower() not in ALLOWED_PE_IMPORTS]
    if disallowed:
        raise RuntimeError(
            f"PE import gate failed for {dll_path.name}: unexpected DLL imports: {', '.join(disallowed)}"
        )
    return actual


def verify_existing_sdk(sdk_dir: Path = SDK, *, check_live_pe: bool = True) -> dict | None:
    receipt_path = sdk_dir / "receipt.json"
    if not receipt_path.is_file():
        return None
    value = json.loads(receipt_path.read_text(encoding="utf-8"))
    if value.get("schemaVersion") != SCHEMA_VERSION or value.get("version") != VERSION:
        raise RuntimeError("FFmpeg SDK receipt schema/version differs from the fixed minimal LGPL build")
    if value.get("sources") != SOURCES:
        raise RuntimeError("FFmpeg SDK receipt sources differ from pinned upstream sources")
    if value.get("configureArgs") != list(FFMPEG_CONFIGURE_BASE):
        raise RuntimeError("FFmpeg SDK receipt configureArgs differ from fixed minimal configuration")
    if value.get("extraCflags") != FFMPEG_EXTRA_CFLAGS or value.get("extraLdflags") != FFMPEG_EXTRA_LDFLAGS:
        raise RuntimeError("FFmpeg SDK receipt compiler/linker flags differ from fixed configuration")
    if value.get("opusCmakeArgs") != list(OPUS_CMAKE_FLAGS) or value.get("libvplCmakeArgs") != list(LIBVPL_CMAKE_FLAGS):
        raise RuntimeError("FFmpeg SDK receipt dependency CMake flags differ from fixed configuration")

    verified = value.get("verifiedComponents") or {}
    if (
        verified.get("configFlags") != dict(REQUIRED_CONFIG_FLAGS)
        or verified.get("encoders") != list(REQUIRED_ENCODERS)
        or verified.get("decoders") != list(REQUIRED_DECODERS)
        or verified.get("hwaccels") != list(REQUIRED_HWACCELS)
    ):
        raise RuntimeError("FFmpeg SDK receipt verifiedComponents are incomplete")

    for rel in (*REQUIRED_SDK_FILES, *REQUIRED_LICENSE_FILES):
        if not (sdk_dir / rel).is_file():
            raise RuntimeError(f"FFmpeg SDK is incomplete: {rel}")

    dll_meta = value.get("dlls") or {}
    for dll in REQUIRED_DLLS:
        entry = dll_meta.get(dll)
        if not isinstance(entry, dict):
            raise RuntimeError(f"FFmpeg SDK receipt missing DLL entry: {dll}")
        recorded_imports = entry.get("imports")
        if not isinstance(recorded_imports, list) or not recorded_imports:
            raise RuntimeError(f"FFmpeg SDK receipt missing PE import list: {dll}")
        actual_path = sdk_dir / "bin" / dll
        if sha256_file(actual_path) != entry.get("sha256"):
            raise RuntimeError(f"FFmpeg SDK DLL digest mismatch: {dll}")
        verify_pe_imports(actual_path, recorded_imports)
        if check_live_pe:
            live_imports = verify_pe_imports(actual_path)
            if live_imports != sorted(recorded_imports):
                raise RuntimeError(f"FFmpeg SDK live PE imports differ from receipt for {dll}")

    license_meta = value.get("licenses") or {}
    for rel in ("LICENSE.txt", *REQUIRED_LICENSE_FILES):
        if sha256_file(sdk_dir / rel) != license_meta.get(rel):
            raise RuntimeError(f"FFmpeg SDK license digest mismatch: {rel}")

    return value


def verify_media_runtime_directory(runtime_dir: Path) -> dict:
    """Hard gate for staged/bundled media-runtime directories before packaging."""
    for rel in (*REQUIRED_DLLS, *REQUIRED_RUNTIME_METADATA):
        path = runtime_dir / rel
        if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
            raise RuntimeError(f"missing or empty media-runtime file: media-runtime/{rel}")

    receipt_path = runtime_dir / "ffmpeg-receipt.json"
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    if receipt.get("schemaVersion") != SCHEMA_VERSION or receipt.get("version") != VERSION:
        raise RuntimeError("media-runtime/ffmpeg-receipt.json schema/version does not match fixed minimal SDK")
    if receipt.get("sources") != SOURCES:
        raise RuntimeError("media-runtime/ffmpeg-receipt.json sources do not match pinned upstream sources")
    verified = receipt.get("verifiedComponents") or {}
    if (
        verified.get("configFlags") != dict(REQUIRED_CONFIG_FLAGS)
        or verified.get("encoders") != list(REQUIRED_ENCODERS)
        or verified.get("decoders") != list(REQUIRED_DECODERS)
        or verified.get("hwaccels") != list(REQUIRED_HWACCELS)
    ):
        raise RuntimeError("media-runtime/ffmpeg-receipt.json verifiedComponents are incomplete")

    dll_meta = receipt.get("dlls") or {}
    for dll in REQUIRED_DLLS:
        entry = dll_meta.get(dll)
        if not isinstance(entry, dict) or not entry.get("sha256"):
            raise RuntimeError(f"media-runtime/ffmpeg-receipt.json missing DLL digest: {dll}")
        actual = sha256_file(runtime_dir / dll)
        if actual != entry["sha256"]:
            raise RuntimeError(f"media-runtime/{dll} does not match ffmpeg-receipt.json digest")

    license_meta = receipt.get("licenses") or {}
    if sha256_file(runtime_dir / "FFmpeg-LICENSE.txt") != license_meta.get("LICENSE.txt"):
        raise RuntimeError("media-runtime/FFmpeg-LICENSE.txt does not match ffmpeg-receipt.json digest")
    for rel in REQUIRED_LICENSE_FILES:
        if sha256_file(runtime_dir / rel) != license_meta.get(rel):
            raise RuntimeError(f"media-runtime/{rel} does not match ffmpeg-receipt.json digest")

    return receipt


def require_build_tools() -> None:
    required = (
        "x86_64-w64-mingw32-gcc",
        "x86_64-w64-mingw32-g++",
        "x86_64-w64-mingw32-ar",
        "x86_64-w64-mingw32-windres",
        "x86_64-w64-mingw32-objdump",
        "cmake",
        "make",
        "nasm",
        "pkg-config",
    )
    missing = [tool for tool in required if shutil.which(tool) is None]
    if missing:
        raise RuntimeError(f"missing host build tools for minimal FFmpeg SDK: {', '.join(missing)}")


def ensure_download(name: str, spec: dict, downloads_dir: Path = DOWNLOADS) -> Path:
    downloads_dir.mkdir(parents=True, exist_ok=True)
    archive = downloads_dir / spec["archive"]
    expected = spec["sha256"]
    if archive.is_file():
        actual = sha256_file(archive)
        if actual != expected:
            raise RuntimeError(
                f"cached source archive {archive.name} failed SHA-256 verification: {actual} != {expected}"
            )
        return archive

    partial = archive.with_suffix(archive.suffix + ".part")
    digest = hashlib.sha256()
    with urllib.request.urlopen(spec["url"], timeout=180) as response, partial.open("wb") as out:
        for chunk in iter(lambda: response.read(1024 * 1024), b""):
            digest.update(chunk)
            out.write(chunk)
    actual = digest.hexdigest()
    if actual != expected:
        partial.unlink(missing_ok=True)
        raise RuntimeError(
            f"downloaded source archive {name} failed SHA-256 verification: {actual} != {expected}"
        )
    partial.replace(archive)
    return archive


def extract_tarball_safe(archive: Path, destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    root = destination.resolve()
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        top_dirs = {Path(m.name).parts[0] for m in members if Path(m.name).parts}
        if len(top_dirs) != 1:
            raise RuntimeError(f"archive {archive.name} must contain exactly one top-level directory")
        for member in members:
            parts = Path(member.name).parts
            if len(parts) <= 1:
                continue
            relative = Path(*parts[1:])
            target = (root / relative).resolve()
            if not target.is_relative_to(root):
                raise RuntimeError(f"unsafe path in archive {archive.name}: {member.name}")
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif member.isreg():
                target.parent.mkdir(parents=True, exist_ok=True)
                extracted = tar.extractfile(member)
                if extracted is None:
                    continue
                with extracted, target.open("wb") as out:
                    shutil.copyfileobj(extracted, out)
                if member.mode & 0o111:
                    target.chmod(0o755)
            elif member.issym():
                link_target = Path(member.linkname)
                if link_target.is_absolute():
                    raise RuntimeError(f"unsafe absolute symlink in archive {archive.name}: {member.name}")
                resolved = (target.parent / link_target).resolve()
                if not resolved.is_relative_to(root):
                    raise RuntimeError(f"unsafe escaping symlink in archive {archive.name}: {member.name}")
                target.parent.mkdir(parents=True, exist_ok=True)
                if target.exists() or target.is_symlink():
                    target.unlink()
                target.symlink_to(member.linkname)


def run_step(command: list[str], *, cwd: Path, env: dict[str, str] | None = None) -> None:
    subprocess.run(command, cwd=cwd, env=env, check=True)


def write_mingw_toolchain(path: Path) -> None:
    path.write_text(
        "\n".join([
            "set(CMAKE_SYSTEM_NAME Windows)",
            "set(CMAKE_SYSTEM_PROCESSOR x86_64)",
            "set(CMAKE_C_COMPILER x86_64-w64-mingw32-gcc)",
            "set(CMAKE_CXX_COMPILER x86_64-w64-mingw32-g++)",
            "set(CMAKE_RC_COMPILER x86_64-w64-mingw32-windres)",
            "set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)",
            "set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)",
            "set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)",
            "",
        ]),
        encoding="utf-8",
    )


def extract_header_license_block(header_path: Path) -> str:
    text = header_path.read_text(encoding="utf-8", errors="replace")
    end = text.find("*/")
    return text[: end + 2].strip() if end != -1 else text[:1600].strip()


def extract_nv_codec_headers_license(nv_src: Path) -> str:
    readme = (nv_src / "README").read_text(encoding="utf-8", errors="replace").strip()
    sections = [readme]
    for header_name in ("nvEncodeAPI.h", "dynlink_loader.h", "dynlink_cuda.h"):
        header_path = nv_src / "include/ffnvcodec" / header_name
        if header_path.is_file():
            sections.append(f"=== include/ffnvcodec/{header_name} ===\n{extract_header_license_block(header_path)}")
    return "\n\n---\n\n".join(sections) + "\n"


def render_source_provenance(builder_script_sha256: str) -> str:
    lines = [
        f"MioCube Minimal Windows FFmpeg Runtime ({VERSION})",
        "License: GNU Lesser General Public License v3.0 or later (LGPL-3.0-or-later)",
        "",
        "Build Script Snapshot: licenses/prepare_windows_media_ffmpeg.py",
        f"Build Script SHA-256:  {builder_script_sha256}",
        "Pinned Upstream Sources:",
    ]
    for name, spec in SOURCES.items():
        extra = f", minWindowsDriver={spec['minWindowsDriver']}" if "minWindowsDriver" in spec else ""
        lines.append(f"  - {name}: ref={spec['ref']} license={spec['license']}{extra}")
        lines.append(f"    url: {spec['url']}")
        lines.append(f"    sha256: {spec['sha256']}")
    lines.extend([
        "",
        "FFmpeg Configure Arguments:",
        "  " + " ".join(FFMPEG_CONFIGURE_BASE),
        f"  --extra-cflags={FFMPEG_EXTRA_CFLAGS!r}",
        f"  --extra-ldflags={FFMPEG_EXTRA_LDFLAGS!r}",
        "",
        "Static MinGW/GCC Runtime Libraries:",
        "  Linked with -static-libgcc -static-libstdc++ and static libwinpthread/libssp under",
        "  the GCC Runtime Library Exception 3.1 and mingw-w64 permissive runtime terms.",
        "",
        "LGPLv3 Compliance & Corresponding Source Delivery:",
        "  FFmpeg is dynamically linked as shared DLLs (avcodec-62.dll, avutil-60.dll,",
        "  swscale-9.dll, swresample-6.dll) so users may replace them with ABI-compatible",
        "  rebuilds and debug modifications in accordance with LGPLv3 Section 4.",
        "  An exact snapshot of the build script is bundled alongside this notice at",
        "  licenses/prepare_windows_media_ffmpeg.py. Public release downloads must",
        "  publish the matching source archive bundle (pinned upstream tarballs + build",
        "  script) alongside the binary installer on the same release page.",
        "",
    ])
    return "\n".join(lines)


def prepare(jobs: int = DEFAULT_JOBS, force_rebuild: bool = False) -> dict:
    if not force_rebuild:
        existing = verify_existing_sdk(SDK)
        if existing is not None:
            return existing

    require_build_tools()
    archives = {name: ensure_download(name, spec) for name, spec in SOURCES.items()}

    SDK.parent.mkdir(parents=True, exist_ok=True)
    staging = SDK.parent / f".{VERSION}.staging-{os.getpid()}"
    if staging.exists():
        shutil.rmtree(staging)

    try:
        with tempfile.TemporaryDirectory(prefix="miocube-ffmpeg-min-") as tmp:
            work = Path(tmp)
            src_dir = work / "src"
            build_dir = work / "build"
            prefix = work / "prefix"
            (prefix / "include").mkdir(parents=True, exist_ok=True)
            (prefix / "lib/pkgconfig").mkdir(parents=True, exist_ok=True)
            toolchain = build_dir / "mingw-x64.cmake"
            build_dir.mkdir(parents=True, exist_ok=True)
            write_mingw_toolchain(toolchain)

            for name, archive in archives.items():
                extract_tarball_safe(archive, src_dir / name)

            # 1. Install nv-codec-headers (header-only + ffnvcodec.pc)
            run_step(["make", f"PREFIX={prefix}", "install"], cwd=src_dir / "nv-codec-headers")

            # 2. Install AMF headers (header-only)
            shutil.copytree(src_dir / "amf/amf/public/include", prefix / "include/AMF", dirs_exist_ok=True)

            # 3. Build static libvpl dispatcher
            vpl_build = build_dir / "libvpl"
            run_step(
                [
                    "cmake",
                    "-S", str(src_dir / "libvpl"),
                    "-B", str(vpl_build),
                    f"-DCMAKE_TOOLCHAIN_FILE={toolchain}",
                    f"-DCMAKE_INSTALL_PREFIX={prefix}",
                    *LIBVPL_CMAKE_FLAGS,
                ],
                cwd=work,
            )
            run_step(["cmake", "--build", str(vpl_build), f"-j{jobs}"], cwd=work)
            run_step(["cmake", "--install", str(vpl_build)], cwd=work)
            (prefix / "lib/pkgconfig/vpl.pc").write_text(
                "\n".join([
                    f"prefix={prefix}",
                    "exec_prefix=${prefix}",
                    "libdir=${exec_prefix}/lib",
                    "includedir=${prefix}/include",
                    "",
                    "Name: vpl",
                    "Description: Intel Video Processing Library (oneVPL) static dispatcher",
                    "Version: 2.15.0",
                    "Cflags: -I${includedir} -I${includedir}/vpl",
                    "Libs: -L${libdir} -lvpl -lole32 -lgdi32 -luuid",
                    "Libs.private: -Wl,-Bstatic -lstdc++ -lwinpthread -Wl,-Bdynamic -ladvapi32",
                    "",
                ]),
                encoding="utf-8",
            )

            # 4. Build static Opus keeping stack protector and fortify enabled
            opus_build = build_dir / "opus"
            run_step(
                [
                    "cmake",
                    "-S", str(src_dir / "opus"),
                    "-B", str(opus_build),
                    f"-DCMAKE_TOOLCHAIN_FILE={toolchain}",
                    f"-DCMAKE_INSTALL_PREFIX={prefix}",
                    *OPUS_CMAKE_FLAGS,
                ],
                cwd=work,
            )
            run_step(["cmake", "--build", str(opus_build), f"-j{jobs}"], cwd=work)
            run_step(["cmake", "--install", str(opus_build)], cwd=work)
            opus_pc = prefix / "lib/pkgconfig/opus.pc"
            if opus_pc.is_file():
                opus_pc_text = opus_pc.read_text(encoding="utf-8")
                if "-lssp" not in opus_pc_text:
                    if re.search(r"^Libs\.private:", opus_pc_text, re.M):
                        opus_pc_text = re.sub(
                            r"^(Libs\.private:.*)$",
                            r"\1 -Wl,-Bstatic -lssp -lssp_nonshared -Wl,-Bdynamic",
                            opus_pc_text,
                            count=1,
                            flags=re.M,
                        )
                    else:
                        opus_pc_text = (
                            opus_pc_text.rstrip()
                            + "\nLibs.private: -Wl,-Bstatic -lssp -lssp_nonshared -Wl,-Bdynamic\n"
                        )
                    opus_pc.write_text(opus_pc_text, encoding="utf-8")

            # 5. Configure and build minimal LGPLv3 shared FFmpeg 8.1
            ffmpeg_build = build_dir / "ffmpeg"
            ffmpeg_build.mkdir(parents=True, exist_ok=True)
            ffmpeg_env = dict(os.environ)
            ffmpeg_env["PKG_CONFIG_LIBDIR"] = str(prefix / "lib/pkgconfig")
            ffmpeg_env["PKG_CONFIG_PATH"] = str(prefix / "lib/pkgconfig")
            configure_cmd = [
                str(src_dir / "ffmpeg/configure"),
                f"--prefix={staging}",
                *FFMPEG_CONFIGURE_BASE,
                f"--extra-cflags=-I{prefix}/include {FFMPEG_EXTRA_CFLAGS}",
                f"--extra-ldflags=-L{prefix}/lib {FFMPEG_EXTRA_LDFLAGS}",
            ]
            run_step(configure_cmd, cwd=ffmpeg_build, env=ffmpeg_env)

            verified_components = verify_ffmpeg_build_config(ffmpeg_build)
            run_step(["make", f"-j{jobs}"], cwd=ffmpeg_build, env=ffmpeg_env)
            run_step(["make", "install"], cwd=ffmpeg_build, env=ffmpeg_env)

            # 6. Verify staged DLLs and PE imports (hard gate)
            dll_manifest: dict[str, dict] = {}
            for dll in REQUIRED_DLLS:
                dll_path = staging / "bin" / dll
                if not dll_path.is_file():
                    raise RuntimeError(f"missing built FFmpeg DLL: {dll}")
                imports = verify_pe_imports(dll_path)
                dll_manifest[dll] = {
                    "bytes": dll_path.stat().st_size,
                    "sha256": sha256_file(dll_path),
                    "imports": imports,
                }

            # 7. Bundle full LGPLv3/GPLv3 + third-party licenses and provenance
            licenses_dir = staging / "licenses"
            licenses_dir.mkdir(parents=True, exist_ok=True)
            lgpl3_bytes = (src_dir / "ffmpeg/COPYING.LGPLv3").read_bytes()
            (staging / "LICENSE.txt").write_bytes(lgpl3_bytes)
            (licenses_dir / "FFmpeg-LGPLv3.txt").write_bytes(lgpl3_bytes)
            (licenses_dir / "FFmpeg-GPLv3.txt").write_bytes((src_dir / "ffmpeg/COPYING.GPLv3").read_bytes())
            (licenses_dir / "libvpl-LICENSE-MIT.txt").write_bytes((src_dir / "libvpl/LICENSE").read_bytes())
            (licenses_dir / "opus-COPYING-BSD.txt").write_bytes((src_dir / "opus/COPYING").read_bytes())
            (licenses_dir / "AMF-LICENSE-MIT.txt").write_bytes((src_dir / "amf/LICENSE.txt").read_bytes())
            (licenses_dir / "nv-codec-headers-LICENSE-MIT.txt").write_text(
                extract_nv_codec_headers_license(src_dir / "nv-codec-headers"),
                encoding="utf-8",
            )
            builder_snapshot = licenses_dir / "prepare_windows_media_ffmpeg.py"
            builder_snapshot.write_bytes(Path(__file__).resolve().read_bytes())
            (licenses_dir / "SOURCE-PROVENANCE.txt").write_text(
                render_source_provenance(sha256_file(builder_snapshot)),
                encoding="utf-8",
            )

            license_digests = {
                rel: sha256_file(staging / rel)
                for rel in ("LICENSE.txt", *REQUIRED_LICENSE_FILES)
            }

            receipt = {
                "schemaVersion": SCHEMA_VERSION,
                "version": VERSION,
                "sdk": str(SDK),
                "licenseVariant": "LGPL version 3 or later",
                "sources": SOURCES,
                "configureArgs": list(FFMPEG_CONFIGURE_BASE),
                "extraCflags": FFMPEG_EXTRA_CFLAGS,
                "extraLdflags": FFMPEG_EXTRA_LDFLAGS,
                "opusCmakeArgs": list(OPUS_CMAKE_FLAGS),
                "libvplCmakeArgs": list(LIBVPL_CMAKE_FLAGS),
                "verifiedComponents": verified_components,
                "dlls": dll_manifest,
                "licenses": license_digests,
            }
            (staging / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")

            # Verify staged SDK completely before atomic swap.
            verify_existing_sdk(staging)

            for item in staging.rglob("*"):
                if item.is_file():
                    item.chmod(0o444)

        if SDK.exists():
            shutil.rmtree(SDK)
        staging.replace(SDK)
        return verify_existing_sdk(SDK)
    finally:
        if staging.exists():
            shutil.rmtree(staging, ignore_errors=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-j", "--jobs", type=int, default=DEFAULT_JOBS, help="Parallel build jobs")
    parser.add_argument("--rebuild", action="store_true", help="Force clean rebuild of the minimal FFmpeg SDK")
    arguments = parser.parse_args()
    print(json.dumps(prepare(jobs=arguments.jobs, force_rebuild=arguments.rebuild), indent=2))
