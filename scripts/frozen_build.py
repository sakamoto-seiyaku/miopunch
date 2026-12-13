"""Shared inputs and build evidence for frozen native and browser clients."""
from contextlib import ExitStack, contextmanager
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import tarfile
import time
import tomllib

from cargo_cache import cache_lease, cargo_command, disk_state
from pin_artifact import create_artifact_directory, regular_file, sha256

RUSTC_VERSION = "rustc 1.98.1 "
# WASM also builds host tools, but does not use the Windows cross-linker.
HOST_BUILD_INPUTS = ("scripts/frozen_build.py", "scripts/linux-mold-linker.sh")


def input_paths(root):
    """Conservatively freeze all local source/assets, not just selected .rs files.

    This also catches newly added modules, include_bytes assets and vendored
    build inputs before Cargo can observe a different graph. Cargo's offline
    locked registry graph remains governed by Cargo.lock checksums.
    """
    names = {"Cargo.toml", "Cargo.lock", ".cargo/config.toml",
             "scripts/build_native_client.py", "scripts/cargo_cache.py", "scripts/pin_artifact.py",
             *HOST_BUILD_INPUTS, "scripts/windows-lld-linker.sh"}
    # Cargo reads workspace member manifests even for a single package.
    # The browser driver adds its own source tree to this baseline.
    manifest = tomllib.loads((root / "Cargo.toml").read_text())
    for member in manifest.get("workspace", {}).get("members", []):
        for directory in root.glob(member):
            path = directory / "Cargo.toml"
            if not path.is_file():
                raise RuntimeError(f"workspace manifest missing: {path}")
            names.add(path.relative_to(root).as_posix())
    for directory in [
        root / "src", root / "crates", root / "vendor",
        root / "platform/windows-media/src", root / "platform/windows-media/examples",
    ]:
        for path in directory.rglob("*"):
            relative = path.relative_to(root)
            if path.is_file() and not {".git", "target", "__pycache__"}.intersection(relative.parts):
                names.add(relative.as_posix())
    for name in ["build.rs", "rust-toolchain", "rust-toolchain.toml"]:
        if (root / name).exists():
            names.add(name)
    return names


def validate_inputs(root, expected, required):
    missing = sorted(required - expected.keys())
    if missing:
        raise RuntimeError("frozen graph omits local source/build inputs: " + ", ".join(missing))
    for name, digest in expected.items():
        path = (root / name).resolve()
        if not path.is_relative_to(root) or sha256(path) != digest:
            raise RuntimeError(f"source precondition failed: {name}")


def capture_depfiles(root, artifacts, output, expected, top, report):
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
        relative = path.relative_to(root / "target")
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
                    source = root / source
                source = source.resolve()
                if source.is_relative_to(root) and not source.is_relative_to(root / "target"):
                    name = source.relative_to(root).as_posix()
                    if name not in expected or sha256(source) != expected[name]:
                        raise RuntimeError("selected compiler input was not frozen: " + name)
                    selected[name] = expected[name]
    dependencies = {"depfiles": depfiles, "selectedRepositoryInputs": selected}
    (output / "selected-dependency-inputs.json").write_text(json.dumps(dependencies, indent=2) + "\n")
    report.update(selectedRepositoryInputCount=len(selected), selectedDepfileCount=len(depfiles),
                  selectedDependencyInputsSHA256=sha256(output / "selected-dependency-inputs.json"))


def validate_receipt_sources(root, output, report, required):
    """Check both inventories against the receipt and today's full input set."""
    def inventory(name, key):
        data = (output / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != report.get(key):
            raise RuntimeError(f"unverified frozen inventory: {name}")
        return json.loads(data)

    expected = inventory("inputs.json", "inputsSHA256")
    selected = inventory("selected-dependency-inputs.json", "selectedDependencyInputsSHA256")["selectedRepositoryInputs"]
    if not selected or any(expected.get(name) != digest for name, digest in selected.items()):
        raise RuntimeError("selected compiler inputs do not match frozen inputs")
    validate_inputs(root, expected, required)
    return selected


def run_cargo(root, output, arguments, environment, report):
    command = cargo_command(arguments, root / "target")
    report["command"] = command
    started = time.monotonic()
    log = output / "cargo.jsonl"
    with log.open("w") as stdout, (output / "cargo.stderr.log").open("w") as stderr:
        result = subprocess.run(command, cwd=root, env=environment, stdout=stdout, stderr=stderr)
        report.update(cargoExit=result.returncode, seconds=time.monotonic() - started)
    artifacts = [json.loads(line) for line in log.read_text().splitlines()]
    artifacts = [entry for entry in artifacts if entry.get("reason") == "compiler-artifact"]
    report.update(freshArtifacts=sum(entry["fresh"] for entry in artifacts),
                  rebuiltArtifacts=sum(not entry["fresh"] for entry in artifacts))
    if result.returncode:
        raise RuntimeError("Cargo failed; inspect retained raw logs before retrying")
    return artifacts


def verify_pin(path, expected):
    """Read the published path, independently of the mutable source and store."""
    regular_file(path)
    if sha256(path) != expected:
        raise RuntimeError(f"pin checksum mismatch: {path}")


@contextmanager
def frozen_receipt(root, output, expected, report):
    """Keep the receipt active through publication, outside the Cargo lease."""
    target = root / "target"
    report.update(cargoExit=None, exit=1)
    with ExitStack() as active:
        create_artifact_directory(output, active, store=root / ".artifacts")
        try:
            (output / "inputs.json").write_text(json.dumps(expected, indent=2) + "\n")
            report["inputsSHA256"] = sha256(output / "inputs.json")
            with tarfile.open(output / "source.tar.gz", "w:gz") as archive:
                for name in sorted(expected):
                    archive.add(root / name, arcname=name)
            with cache_lease(target) as before:
                report["diskBefore"] = before
                yield active
                report["diskAfter"] = disk_state(target)
            if report["cargoExit"] != 0:
                raise RuntimeError("frozen build did not complete Cargo successfully")
        except (OSError, RuntimeError, subprocess.SubprocessError, tarfile.TarError, ValueError, KeyError) as error:
            report["reason"] = str(error)
            report["exit"] = report["cargoExit"] or report["exit"]
        else:
            report["exit"] = 0
        finally:
            (output / "build.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
    print(json.dumps(report, indent=2, default=str))
