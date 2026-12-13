#!/usr/bin/env python3
"""Build a frozen native-client graph under the shared Cargo lease and pin it.

Inputs are a JSON mapping of repository-relative paths to SHA256, captured by
the caller before the batch. Every listed input must still match before Cargo.
Windows cross-builds use the host mingw-w64 + lld toolchain directly.
"""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

from cargo_cache import ROOT, build_environment
import frozen_build
from pin_artifact import hold_run, pin_artifact, sha256


def input_paths():
    return frozen_build.input_paths(ROOT)


def validate_inputs(expected):
    frozen_build.validate_inputs(ROOT, expected, input_paths())


def require_mingw_toolchain():
    missing = [
        tool for tool in ("x86_64-w64-mingw32-gcc", "x86_64-w64-mingw32-ar", "x86_64-w64-mingw32-windres")
        if shutil.which(tool) is None
    ]
    if missing:
        raise RuntimeError("missing host mingw-w64 tools: " + ", ".join(missing))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["linux", "windows"], required=True)
    target_choice = parser.add_mutually_exclusive_group()
    target_choice.add_argument("--bin", dest="binary", choices=["miocube-client", "miocube-windows-stream", "browser-probe-native", "miocube-native"])
    target_choice.add_argument("--example", choices=["capture_probe", "desktop_codec_probe"])
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--validate-only", action="store_true", help="Check complete inputs/toolchain without Cargo or pinning")
    parser.add_argument("--pin-library", action="store_true", help="Pin this graph's own SDK library for a declared standalone test consumer")
    args = parser.parse_args()
    if args.example and (args.platform != "windows" or args.pin_library):
        parser.error("Windows media examples require --platform windows and do not build the SDK library")
    name = args.example or args.binary or "miocube-client"
    if args.example:
        selection = ["-p", "miocube-windows-media", "--example", name]
        artifact = Path("examples") / name
    else:
        selection = ["--bin", name]
        artifact = Path(name)
    expected = json.loads(args.inputs.read_text())
    validate_inputs(expected)
    toolchain = subprocess.check_output(["rtk", "proxy", "rustc", "-Vv"], text=True)
    if not toolchain.startswith(frozen_build.RUSTC_VERSION):
        raise RuntimeError("native client graph requires the declared rustc 1.98.1 toolchain")
    if args.validate_only:
        print(json.dumps({"validatedInputs": len(expected), "toolchain": toolchain, "cargoInvoked": False}))
        return
    target = ROOT / "target"
    report = {"platform": args.platform, "binary": name, "profile": "dev", "features": [],
              "toolchain": toolchain}
    with frozen_build.frozen_receipt(ROOT, args.output, expected, report) as active:
        validate_inputs(expected)
        environment = build_environment(target)
        arguments = ["build", "--locked", "--offline", *selection, "--jobs", "2"]
        binary = target / "debug" / artifact
        if args.platform == "windows":
            require_mingw_toolchain()
            environment.update(
                CC_x86_64_pc_windows_gnu="x86_64-w64-mingw32-gcc",
                AR_x86_64_pc_windows_gnu="x86_64-w64-mingw32-ar",
                RC_x86_64_pc_windows_gnu="x86_64-w64-mingw32-windres",
            )
            arguments += ["--target", "x86_64-pc-windows-gnu"]
            binary = target / "x86_64-pc-windows-gnu/debug" / artifact.with_suffix(".exe")
            report["compilerToolchain"] = "host-mingw-w64"
        artifacts = frozen_build.run_cargo(ROOT, args.output, arguments, environment, report)
        validate_inputs(expected)
        frozen_build.capture_depfiles(ROOT, artifacts, args.output, expected, binary.with_suffix(".d"), report)
        pins = ROOT / ".artifacts" / "runs" / args.output.name
        hold_run(pins, active, store=ROOT / ".artifacts", publish=True)
        if args.platform == "windows" and name == "miocube-windows-stream":
            # The experiment ships one exact deployment executable. Keep
            # compiler DWARF in Cargo's cache, not the shared pin store.
            with tempfile.TemporaryDirectory(dir=args.output) as directory:
                deployment = Path(directory) / binary.name
                archive = deployment.with_suffix(".zip")
                strip = ["rtk", "proxy", "llvm-strip", "--strip-all",
                         "-o", str(deployment), str(binary)]
                subprocess.run(strip, check=True)
                entry = zipfile.ZipInfo(binary.name)
                entry.compress_type = zipfile.ZIP_DEFLATED
                with zipfile.ZipFile(archive, "w") as bundle, deployment.open("rb") as source:
                    with bundle.open(entry, "w") as compressed:
                        shutil.copyfileobj(source, compressed)
                report["deploymentCommand"] = strip
                report["deploymentExecutableSha256"] = sha256(deployment)
                report["sha256"] = sha256(archive)
                report["pin"] = pin_artifact(archive, pins / archive.name)
        else:
            report["sha256"] = sha256(binary)
            report["pin"] = pin_artifact(binary, pins / binary.name)
        if args.pin_library:
            library = next((Path(path) for entry in artifacts if entry["target"]["name"] == "miocube_native"
                            for path in entry["filenames"] if path.endswith(".rlib")), None)
            if library is None:
                raise RuntimeError("Cargo emitted no miocube_native SDK library")
            library_pin = args.output.resolve() / "sdk" / "libmiocube_native.rlib"
            report["sdkLibrary"] = {"sha256": sha256(library),
                                    "pin": pin_artifact(library, library_pin)}
        frozen_build.verify_pin(report["pin"], report["sha256"])
        if args.pin_library:
            frozen_build.verify_pin(report["sdkLibrary"]["pin"], report["sdkLibrary"]["sha256"])
    return report["exit"]


if __name__ == "__main__":
    raise SystemExit(main())
