#!/usr/bin/env python3
"""Build a frozen native-client graph under the shared Cargo lease and pin it.

Inputs are a JSON mapping of repository-relative paths to SHA256, captured by
the caller before the batch. Every listed input must still match before Cargo.
Windows uses the existing image and stable, image-identified compiler wrappers.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import time
import tomllib
import zipfile

from cargo_cache import ROOT, build_environment, cache_lease, cargo_command, disk_state
from pin_artifact import pin_artifact

IMAGE = "sha256:af5de852d8a8ae263b8eaa6278aea87c3fedc9030d7eb51a0d1b2613c9ce4c4f"
RUSTC_VERSION = "rustc 1.98.1 "


def input_paths():
    """Conservatively freeze all local source/assets, not just selected .rs files.

    This also catches newly added modules, include_bytes assets and vendored
    build inputs before Cargo can observe a different graph. Cargo's offline
    locked registry graph remains governed by Cargo.lock checksums.
    """
    names = {"Cargo.toml", "Cargo.lock", ".cargo/config.toml",
             "scripts/build_native_client.py", "scripts/cargo_cache.py", "scripts/pin_artifact.py"}
    # Cargo reads workspace member manifests even when only the native package
    # is selected. Browser source is not part of this native compilation.
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
    for member in manifest.get("workspace", {}).get("members", []):
        for directory in ROOT.glob(member):
            path = directory / "Cargo.toml"
            if not path.is_file():
                raise RuntimeError(f"workspace manifest missing: {path}")
            names.add(path.relative_to(ROOT).as_posix())
    for directory in [
        ROOT / "src", ROOT / "vendor", ROOT / "demo/host",
        ROOT / "platform/windows-media/src", ROOT / "platform/windows-media/examples",
    ]:
        for path in directory.rglob("*"):
            relative = path.relative_to(ROOT)
            if path.is_file() and not {".git", "target", "__pycache__"}.intersection(relative.parts):
                names.add(relative.as_posix())
    for name in ["build.rs", "rust-toolchain", "rust-toolchain.toml"]:
        if (ROOT / name).exists():
            names.add(name)
    return names


def validate_inputs(expected):
    required = input_paths()
    missing = sorted(required - expected.keys())
    if missing:
        raise RuntimeError("frozen graph omits local source/build inputs: " + ", ".join(missing))
    for name, digest in expected.items():
        path = (ROOT / name).resolve()
        if not path.is_relative_to(ROOT) or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"source precondition failed: {name}")


def capture_depfiles(artifacts, output, expected, top):
    """Retain selected compiler dependency evidence without copying the cache."""
    paths = set()
    for artifact in artifacts:
        for filename in artifact["filenames"]:
            path = Path(filename)
            candidate = path.with_name(path.stem.removeprefix("lib") + ".d")
            if candidate.is_file():
                paths.add(candidate)
    if top.is_file():
        paths.add(top)
    if not paths:
        raise RuntimeError("graph emitted no selected dependency information")
    selected, depfiles = {}, {}
    for path in sorted(paths):
        relative = path.relative_to(ROOT / "target")
        destination = output / "depfiles" / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        content = path.read_bytes()
        destination.write_bytes(content)
        depfiles[str(relative)] = hashlib.sha256(content).hexdigest()
        for line in content.decode().replace("\\\n", "").splitlines():
            if ": " not in line:
                continue
            for name in shlex.split(line.split(": ", 1)[1]):
                source = Path(name)
                if not source.is_absolute():
                    source = ROOT / source
                source = source.resolve()
                if source.is_relative_to(ROOT) and not source.is_relative_to(ROOT / "target"):
                    name = source.relative_to(ROOT).as_posix()
                    if name not in expected or hashlib.sha256(source.read_bytes()).hexdigest() != expected[name]:
                        raise RuntimeError("selected compiler input was not frozen: " + name)
                    selected[name] = expected[name]
    return {"depfiles": depfiles, "selectedRepositoryInputs": selected}


def compiler_container(name, target):
    """Return the matching shared compiler, or start a container owned by this build."""
    user = f"{os.getuid()}:{os.getgid()}"
    mounts = {
        ROOT: False,
        target: True,
        Path.home() / ".cargo/registry": False,
        Path.home() / ".rustup/toolchains/stable-x86_64-unknown-linux-gnu": False,
        Path("/tmp"): True,
    }
    docker = ["rtk", "proxy", "docker"]
    existing = subprocess.check_output(
        [*docker, "container", "ls", "--all", "--filter", f"name=^/{name}$",
         "--format", "{{.ID}}"], text=True).splitlines()
    if existing:
        details = subprocess.check_output(
            [*docker, "container", "inspect", name, "--format",
             "{{.Id}}\n{{.Image}}\n{{.State.Status}}\n{{.Config.User}}\n"
             "{{.HostConfig.NetworkMode}}\n{{json .Config.Cmd}}\n{{json .Mounts}}"],
            text=True).splitlines()
        identity, image, state, actual_user, network, command, actual_mounts = details
        expected = {(str(path), str(path), writable) for path, writable in mounts.items()}
        rows = json.loads(actual_mounts)
        observed = {(row["Source"], row["Destination"], row["RW"])
                    for row in rows if row["Type"] == "bind"}
        if (len(existing) != 1 or not identity.startswith(existing[0])
                or (image, state, actual_user, network) != (IMAGE, "running", user, "none")
                or json.loads(command) != ["sleep", "infinity"]
                or len(rows) != len(expected) or observed != expected):
            raise RuntimeError(f"existing Windows compiler {name} has a different runtime configuration")
        return identity, None

    launch = [*docker, "run", "--rm", "-d", "--name", name, "--network", "none", "--user", user]
    for path, writable in mounts.items():
        launch.extend(["-v", f"{path}:{path}" + ("" if writable else ":ro")])
    launch.extend(["-w", str(ROOT), IMAGE, "sleep", "infinity"])
    return subprocess.check_output(launch, text=True).strip(), launch


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["linux", "windows"], required=True)
    target_choice = parser.add_mutually_exclusive_group()
    target_choice.add_argument("--bin", dest="binary", choices=["miopunch-client", "miopunch-network-demo", "miopunch-windows-stream", "client_resource_probe", "browser-probe-native", "miopunch-native-probe"])
    target_choice.add_argument("--example", choices=["capture_probe", "desktop_codec_probe"])
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--validate-only", action="store_true", help="Check complete inputs/toolchain without Cargo or pinning")
    parser.add_argument("--pin-library", action="store_true", help="Pin this graph's own SDK library for a declared standalone test consumer")
    args = parser.parse_args()
    if args.example and (args.platform != "windows" or args.pin_library):
        parser.error("Windows media examples require --platform windows and do not build the SDK library")
    name = args.example or args.binary or "miopunch-client"
    if args.example:
        selection = ["-p", "miocube-windows-media", "--example", name]
        artifact = Path("examples") / name
    else:
        selection = ["--bin", name]
        artifact = Path(name)
    expected = json.loads(args.inputs.read_text())
    validate_inputs(expected)
    toolchain = subprocess.check_output(["rtk", "proxy", "rustc", "-Vv"], text=True)
    if not toolchain.startswith(RUSTC_VERSION):
        raise RuntimeError("native client graph requires the declared rustc 1.98.1 toolchain")
    if args.validate_only:
        print(json.dumps({"validatedInputs": len(expected), "toolchain": toolchain, "cargoInvoked": False}))
        return
    args.output.mkdir(parents=True, exist_ok=False)
    (args.output / "inputs.json").write_text(json.dumps(expected, indent=2) + "\n")
    with tarfile.open(args.output / "source.tar.gz", "w:gz") as archive:
        for path_name in sorted(expected):
            archive.add(ROOT / path_name, arcname=path_name)
    target = ROOT / "target"
    environment = build_environment(target)
    container = None
    report = {"platform": args.platform, "binary": name, "profile": "dev", "features": [],
              "toolchain": toolchain,
              "exit": None}
    try:
        with cache_lease(target) as before:
            validate_inputs(expected)
            report["diskBefore"] = before
            arguments = ["build", "--locked", "--offline", *selection, "--jobs", "2"]
            binary = target / "debug" / artifact
            if args.platform == "windows":
                actual = subprocess.check_output(["rtk", "proxy", "docker", "image", "inspect",
                    "miopunch-desktop-compiler:bookworm", "--format", "{{.Id}}"], text=True).strip()
                if actual != IMAGE:
                    raise RuntimeError("Windows compiler image changed")
                tools = target / ".miopunch-toolchains" / "windows" / IMAGE.removeprefix("sha256:")
                tools.mkdir(parents=True, exist_ok=True)
                container_name = "miopunch-client-compiler-" + IMAGE[7:19]
                identity, launch = compiler_container(container_name, target)
                report["compilerContainer"] = identity
                report["compilerContainerReused"] = launch is None
                if launch is not None:
                    container = identity
                    report["compilerContainerCommand"] = launch
                for tool in ["gcc", "ar", "dlltool"]:
                    path = tools / ("x86_64-w64-mingw32-" + tool)
                    content = "#!/bin/sh\nexec rtk proxy docker exec -i -w \"$PWD\" " + shlex.quote(container_name) + " " + path.name + ' "$@"\n'
                    if path.exists() and path.read_text() != content:
                        raise RuntimeError("stable compiler wrapper changed")
                    if not path.exists():
                        path.write_text(content)
                        path.chmod(0o700)
                environment.update(CC_x86_64_pc_windows_gnu=str(tools / "x86_64-w64-mingw32-gcc"),
                    AR_x86_64_pc_windows_gnu=str(tools / "x86_64-w64-mingw32-ar"),
                    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=str(tools / "x86_64-w64-mingw32-gcc"))
                environment["PATH"] = str(tools) + os.pathsep + environment["PATH"]
                arguments += ["--target", "x86_64-pc-windows-gnu"]
                binary = target / "x86_64-pc-windows-gnu/debug" / artifact.with_suffix(".exe")
                report["compilerImage"] = IMAGE
            command = cargo_command(arguments, target)
            report["command"] = command
            started = time.monotonic()
            with (args.output / "cargo.jsonl").open("w") as out, (args.output / "cargo.stderr.log").open("w") as err:
                result = subprocess.run(command, cwd=ROOT, env=environment, stdout=out, stderr=err)
            report.update(exit=result.returncode, seconds=time.monotonic() - started)
            artifacts = [json.loads(line) for line in (args.output / "cargo.jsonl").read_text().splitlines()]
            artifacts = [entry for entry in artifacts if entry.get("reason") == "compiler-artifact"]
            report.update(freshArtifacts=sum(entry["fresh"] for entry in artifacts),
                          rebuiltArtifacts=sum(not entry["fresh"] for entry in artifacts))
            if result.returncode:
                raise RuntimeError("Cargo failed; inspect raw logs before retrying")
            validate_inputs(expected)
            dependencies = capture_depfiles(artifacts, args.output, expected, binary.with_suffix(".d"))
            (args.output / "selected-dependency-inputs.json").write_text(json.dumps(dependencies, indent=2) + "\n")
            report.update(selectedRepositoryInputCount=len(dependencies["selectedRepositoryInputs"]),
                          selectedDepfileCount=len(dependencies["depfiles"]))
            pins = ROOT / ".artifacts" / "runs" / args.output.name
            if args.platform == "windows" and name == "miopunch-windows-stream":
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
                    report["deploymentExecutableSha256"] = hashlib.sha256(deployment.read_bytes()).hexdigest()
                    report["pin"] = pin_artifact(archive, pins / archive.name)
                    report["sha256"] = hashlib.sha256(archive.read_bytes()).hexdigest()
            else:
                report["pin"] = pin_artifact(binary, pins / binary.name)
                report["sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
            if args.pin_library:
                library = next(Path(name) for entry in artifacts if entry["target"]["name"] == "miopunch_native_probe"
                               for name in entry["filenames"] if name.endswith(".rlib"))
                library_pin = args.output.resolve() / "sdk" / "libmiopunch_native_probe.rlib"
                report["sdkLibrary"] = {"pin": pin_artifact(library, library_pin),
                                        "sha256": hashlib.sha256(library.read_bytes()).hexdigest()}
            report["diskAfter"] = disk_state(target)
    finally:
        if container:
            report["compilerCleanupExit"] = subprocess.run(["rtk", "proxy", "docker", "stop", "--time", "10", container],
                stdout=subprocess.DEVNULL).returncode
        (args.output / "build.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
    print(json.dumps(report, indent=2, default=str))


if __name__ == "__main__":
    main()
