#!/usr/bin/env python3
"""Refresh the development WASM package, or use --inputs to freeze and pin a build."""
import argparse
from contextlib import ExitStack, contextmanager
import ctypes
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib

from cargo_cache import (
    GIB,
    ROOT,
    allocate_receipt_directory,
    build_environment,
    cache_lease,
    cargo_artifacts,
    cargo_command,
    ensure_worktree_allowed,
    summarize_failure_tail,
)

import frozen_build
from pin_artifact import (
    DEFAULT_KEEP_RUNS, create_artifact_directory, directory_is_active, pin_artifact, prune_runs,
)

WASM_BINDGEN_VERSION = "0.2.129"
WASM_BINDGEN = ROOT / ".artifacts/tools/wasm-bindgen" / WASM_BINDGEN_VERSION / "wasm-bindgen"
WASM_TARGET = "wasm32-unknown-unknown"
WASM_STEM = "miocube_browser"
FROZEN_STEM = "compiled"
DELIVERY_FEATURES = ("rtc-probe",)
PROBE_DEMO_FEATURES = ("rtc-probe", "probe-demo")
NSH = Path("platform/nsh-onboarding")
UI_STEM = "miocube_ui"
WEB_ASSETS = ("index.html", "manifest.webmanifest", "miocube_web_host.js")
RECOVERY_WORKER = "miocube_recovery_worker.js"
NODE_OWNER = Path("platform/browser/miocube_node_owner.js")
MIME = {".js": "text/javascript", ".wasm": "application/wasm", ".html": "text/html",
        ".webmanifest": "application/manifest+json", ".json": "application/json", ".ts": "text/plain"}


def default_bindgen():
    """Prefer the project pin; PATH remains available for explicitly installed tools."""
    if WASM_BINDGEN.is_file():
        return str(WASM_BINDGEN)
    return shutil.which("wasm-bindgen") or str(WASM_BINDGEN)


def sha(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def input_paths():
    names = frozen_build.input_paths(ROOT) | {"scripts/build_browser_client.py", "browser-probe/Cargo.toml"}
    names.update(path.relative_to(ROOT).as_posix()
                 for path in (ROOT / "browser-probe/src").rglob("*") if path.is_file())
    return names


def validate(expected, bindgen, bindgen_sha):
    frozen_build.validate_inputs(ROOT, expected, input_paths())
    if sha(bindgen) != bindgen_sha:
        raise RuntimeError("wasm-bindgen pin changed")
    toolchain = subprocess.check_output(["rtk", "proxy", "rustc", "-Vv"], text=True)
    if not toolchain.startswith(frozen_build.RUSTC_VERSION):
        raise RuntimeError("browser graph requires the declared rustc 1.98.1")
    version = subprocess.check_output(["rtk", "proxy", str(bindgen), "--version"], text=True).strip()
    if version != "wasm-bindgen 0.2.129":
        raise RuntimeError("browser graph requires pinned wasm-bindgen 0.2.129")
    return toolchain, version


def build_frozen(args):
    expected = json.loads(args.inputs.read_text())
    bindgen = args.wasm_bindgen.resolve()
    toolchain, version = validate(expected, bindgen, args.wasm_bindgen_sha)
    if args.validate_only:
        print(json.dumps({"validatedInputs": len(expected), "toolchain": toolchain,
                          "bindgen": version, "cargoInvoked": False}))
        return
    output = args.output.resolve()
    if not output.is_relative_to(ROOT / ".artifacts/runs"):
        raise RuntimeError("browser receipts and pins require the persistent shared artifact filesystem")
    target = ROOT / "target"
    report = {"platform": WASM_TARGET, "profile": "dev", "features": list(DELIVERY_FEATURES),
              "toolchain": toolchain, "bindgen": version, "bindgenSHA256": args.wasm_bindgen_sha}
    with frozen_build.frozen_receipt(ROOT, output, expected, report):
        validate(expected, bindgen, args.wasm_bindgen_sha)
        arguments = ["build", "--locked", "--offline", "-p", "miocube-browser",
                     "--target", WASM_TARGET, "--features", ",".join(DELIVERY_FEATURES), "--lib", "--jobs", "2"]
        artifacts = frozen_build.run_cargo(ROOT, output, arguments, build_environment(target), report)
        validate(expected, bindgen, args.wasm_bindgen_sha)
        wasm = target / WASM_TARGET / "debug" / f"{WASM_STEM}.wasm"
        frozen_build.capture_depfiles(ROOT, artifacts, output, expected, wasm.with_suffix(".d"), report)
        report["compiledSHA256"] = sha(wasm)
        report["compiledPin"] = pin_artifact(wasm, output / "compiled.wasm")
        generated = output / "generated"
        binding = ["rtk", "proxy", str(bindgen), "--target", "web", "--out-dir", str(generated), str(output / "compiled.wasm")]
        with (output / "bindgen.stdout.log").open("w") as stdout, (output / "bindgen.stderr.log").open("w") as stderr:
            result = subprocess.run(binding, cwd=ROOT, stdout=stdout, stderr=stderr)
        report.update(bindgenCommand=binding, bindgenExit=result.returncode)
        if result.returncode:
            report["exit"] = result.returncode
            raise RuntimeError("wasm-bindgen failed; inspect retained raw logs")
        validate(expected, bindgen, args.wasm_bindgen_sha)
        report.update(package_checksums(generated, FROZEN_STEM))
        for name in report["artifacts"]:
            pin_artifact(generated / name, output / "pkg" / name)
        verify_package(output / "pkg", report, FROZEN_STEM)
        frozen_build.verify_pin(report["compiledPin"], report["compiledSHA256"])
        report["sourceFrozenDuringBuild"] = True
    return report["exit"]


def workspace_digest(bindgen, version, features=DELIVERY_FEATURES):
    def unreadable(error):
        raise error

    paths = [".cargo/config.toml", "Cargo.toml", "Cargo.lock", "browser-probe/Cargo.toml",
             *frozen_build.HOST_BUILD_INPUTS]
    for directory in ("crates", "src", "browser-probe/src", "vendor"):
        if directory == "crates" and not (ROOT / directory).exists():
            continue
        for parent, _, names in os.walk(ROOT / directory, onerror=unreadable):
            relative = os.path.relpath(parent, ROOT)
            for name in names:
                if directory != "vendor" or name == "Cargo.toml" or name.endswith(".rs"):
                    paths.append(f"{relative}/{name}")
    bindgen_sha = sha(bindgen)
    feature_key = ",".join(features)
    digest = hashlib.sha256()
    digest.update(f"{version}\0{bindgen_sha}\0{feature_key}\0".encode())
    for name in sorted(paths):
        digest.update(os.fsencode(name) + b"\0" + bytes.fromhex(sha(ROOT / name)))
    return digest.hexdigest(), bindgen_sha


def build_identity(bindgen, expected_sha, features=DELIVERY_FEATURES):
    version = subprocess.check_output([str(bindgen), "--version"], text=True).strip()
    if version != f"wasm-bindgen {WASM_BINDGEN_VERSION}":
        raise RuntimeError(f"expected wasm-bindgen {WASM_BINDGEN_VERSION}, got {version!r}")
    digest, bindgen_sha = workspace_digest(bindgen, version, features=features)
    if expected_sha is not None and bindgen_sha != expected_sha:
        raise RuntimeError("wasm-bindgen pin changed")
    return digest, version, bindgen_sha


def file_manifest(root, *, stamped=False):
    """Hash regular files only. The incremental stamp is metadata, never an SDK file."""
    files = {}

    def visit(directory):
        for path in sorted(directory.iterdir()):
            name = path.relative_to(root).as_posix()
            if path.is_symlink():
                raise RuntimeError(f"unexpected symlink: {name}")
            if path.is_dir():
                visit(path)
            elif not path.is_file():
                raise RuntimeError(f"expected a regular file: {name}")
            elif not (stamped and name == ".stamp.json"):
                files[name] = sha(path)

    visit(root)
    return files


def manifest_digest(files):
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def verify_manifest(actual, expected):
    for name in sorted(actual.keys() | expected.keys()):
        if name not in expected:
            raise RuntimeError(f"unexpected file: {name}")
        if name not in actual:
            raise RuntimeError(f"missing file: {name}")
        if actual[name] != expected[name]:
            raise RuntimeError(f"checksum mismatch: {name}")


def package_checksums(pkg, stem=WASM_STEM):
    files = file_manifest(pkg, stamped=stem == WASM_STEM)
    required = {stem + suffix for suffix in (".js", ".d.ts", "_bg.wasm", "_bg.wasm.d.ts")}
    for name in sorted(required - files.keys()):
        raise RuntimeError(f"missing WASM package file: {name}")
    for name in files:
        if name not in required and not name.startswith("snippets/"):
            raise RuntimeError(f"unexpected WASM package file: {name}")
    return {"artifacts": files, "packageSHA256": manifest_digest(files)}


def verify_package(pkg, record, stem):
    """Return only paths matched against the complete on-disk bindgen inventory."""
    if not isinstance(record.get("artifacts"), dict):
        raise RuntimeError("missing WASM package manifest; rebuild the package")
    actual = package_checksums(pkg, stem)
    verify_manifest(actual["artifacts"], record["artifacts"])
    if actual["packageSHA256"] != record.get("packageSHA256"):
        raise RuntimeError("WASM packageSHA256 mismatch")
    return actual["artifacts"]


def publish_package(staged, pkg):
    if not pkg.exists():
        staged.replace(pkg)
        return
    # Linux/WSL: exchange two populated directories in one rename. Afterward
    # the staging owner cleans up the old package, never the live directory.
    rename_exchange = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    if rename_exchange is None:
        raise RuntimeError("replacing an existing WASM package requires Linux renameat2")
    rename_exchange.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int,
                               ctypes.c_char_p, ctypes.c_uint]
    rename_exchange.restype = ctypes.c_int
    at_fdcwd, rename_exchange_flag = -100, 2
    if rename_exchange(at_fdcwd, os.fsencode(staged), at_fdcwd, os.fsencode(pkg), rename_exchange_flag):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), str(pkg))


def check_stamp(pkg, bindgen, expected_sha, profile, features=DELIVERY_FEATURES):
    result = {"fresh": False, "rebuilt": False, "package": str(pkg)}
    stamp_path = pkg / ".stamp.json"
    expected_features = list(features)
    try:
        recorded = stamp_path.read_bytes()
        stamp = json.loads(recorded)
        if not isinstance(stamp, dict) or stamp.get("profile") not in ("debug", "release"):
            raise RuntimeError("invalid WASM stamp")
        if profile is not None and stamp["profile"] != profile:
            raise RuntimeError(f"WASM package uses {stamp['profile']}, expected {profile}")
        if stamp.get("features") != expected_features:
            raise RuntimeError(
                f"WASM package uses features {stamp.get('features')!r}, expected {expected_features!r}"
            )
        artifacts = verify_package(pkg, stamp, WASM_STEM)
        digest, version, _ = build_identity(bindgen, expected_sha, features=features)
        if stamp.get("inputDigest") != digest or stamp.get("bindgen") != version:
            raise RuntimeError("workspace source or wasm-bindgen differs from the WASM stamp")
        if stamp_path.read_bytes() != recorded:
            raise RuntimeError("WASM stamp changed during the check")
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        return result | {"reason": str(error)}
    return result | {
        "fresh": True,
        "profile": stamp["profile"],
        "features": stamp["features"],
        "inputDigest": digest,
        "stampSHA256": hashlib.sha256(recorded).hexdigest(),
        "artifacts": artifacts,
        "packageSHA256": stamp["packageSHA256"],
    }


@contextmanager
def pin_verified_browser_package(pkg, pins, *, max_cache=None):
    """Snapshot one publication under the builder's lease; release it before use."""
    with tempfile.TemporaryDirectory(prefix="wasm-", dir=pins) as directory:
        snapshot = Path(directory)
        with cache_lease((ROOT / "target").resolve(), max_cache=max_cache, read_only=True):
            status = check_stamp(pkg, Path(default_bindgen()).resolve(), None, None)
            if not status["fresh"]:
                raise RuntimeError(f"WASM package is not fresh ({status['reason']}); "
                                   "refresh with scripts/build_browser_client.py --if-needed before L3")
            for name in (*status["artifacts"], ".stamp.json"):
                destination = snapshot / name
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(pkg / name, destination)
                destination.chmod(0o444)

            # Check against the original identity, not a possibly different copied stamp.
            verify_package(snapshot, status, WASM_STEM)
            if sha(snapshot / ".stamp.json") != status["stampSHA256"]:
                raise RuntimeError("WASM stamp changed during package pinning")
        identity = {key: status[key] for key in
                    ("packageSHA256", "inputDigest", "stampSHA256", "profile", "features")}
        yield snapshot, identity


def write_stamp(path, stamp):
    handle = tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False)
    pending = Path(handle.name)
    try:
        with handle:
            handle.write(json.dumps(stamp, indent=2) + "\n")
        pending.replace(path)
    finally:
        pending.unlink(missing_ok=True)


def build_incremental(args):
    pkg = args.pkg.resolve() if args.pkg else ROOT / "browser-probe/pkg"
    bindgen = args.wasm_bindgen.resolve()
    profile = "release" if args.release else "debug"
    features = PROBE_DEMO_FEATURES if args.probe_demo else DELIVERY_FEATURES
    if args.check_stamp or args.if_needed:
        selected_profile = profile if args.release or args.if_needed else None
        status = check_stamp(pkg, bindgen, args.wasm_bindgen_sha, selected_profile, features=features)
        if args.check_stamp or status["fresh"]:
            print(json.dumps(status))
            return 0 if status["fresh"] else 1

    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    target = (ROOT / "target").resolve()
    cargo_args = ["build", "--locked", "--offline", "--manifest-path", str(ROOT / "browser-probe/Cargo.toml"),
                  "--target", WASM_TARGET, "--lib", "--features", ",".join(features)]
    if args.release:
        cargo_args.append("--release")
    if args.jobs is not None:
        cargo_args.extend(["--jobs", str(args.jobs)])
    command = cargo_command(cargo_args, target)
    env = build_environment(target)
    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    started = time.monotonic()
    with cache_lease(target, max_cache=max_cache) as before:
        if args.if_needed:
            # Another builder could have published while we waited for the lease.
            status = check_stamp(pkg, bindgen, args.wasm_bindgen_sha, profile, features=features)
            if status["fresh"]:
                print(json.dumps(status))
                return 0
        digest, version, bindgen_sha = build_identity(bindgen, args.wasm_bindgen_sha, features=features)
        with ExitStack() as active:
            if args.output:
                output = args.output.resolve()
                create_artifact_directory(output, active, store=ROOT / ".artifacts")
            else:
                output = allocate_receipt_directory(label="browser-wasm", active=active)
            receipt = output / "build-report.json"
            report = {"fresh": False, "rebuilt": False, "freshArtifacts": 0, "rebuiltArtifacts": 0,
                      "platform": WASM_TARGET, "profile": profile, "features": list(features),
                      "command": command, "diskBefore": before, "bindgenSha256": bindgen_sha,
                      "receipt": str(receipt), "exit": 1}
            try:
                with (output / "cargo.jsonl").open("w") as out, (output / "cargo.stderr.log").open("w") as err:
                    result = subprocess.run(command, cwd=ROOT, env=env, stdout=out, stderr=err)
                report.update(cargoExit=result.returncode, exit=result.returncode or 1)
                for artifact in cargo_artifacts(output / "cargo.jsonl"):
                    key = "freshArtifacts" if artifact["fresh"] else "rebuiltArtifacts"
                    report[key] += 1
                if result.returncode:
                    tail = summarize_failure_tail(output / "cargo.stderr.log", output / "cargo.jsonl")
                    if tail:
                        print(tail, file=sys.stderr)
                    raise RuntimeError("Cargo failed")

                wasm = target / WASM_TARGET / profile / f"{WASM_STEM}.wasm"
                with tempfile.TemporaryDirectory(prefix=".pkg-", dir=pkg.parent) as temp:
                    staged = Path(temp) / "pkg"
                    binding = [str(bindgen), "--target", "web", "--out-dir", str(staged), str(wasm)]
                    report["bindgenCommand"] = binding
                    with (output / "bindgen.log").open("w") as log:
                        result = subprocess.run(binding, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
                    report["bindgenExit"] = result.returncode
                    if result.returncode:
                        report["exit"] = result.returncode
                        raise RuntimeError(f"wasm-bindgen failed; see {output / 'bindgen.log'}")
                    if workspace_digest(bindgen, version, features=features)[0] != digest:
                        raise RuntimeError("workspace source or wasm-bindgen changed during the build; rebuild the package")
                    stamp = {"inputDigest": digest, "bindgen": version, "profile": profile,
                             "features": list(features), **package_checksums(staged), "updatedAt": time.time()}
                    write_stamp(staged / ".stamp.json", stamp)
                    publish_package(staged, pkg)
                report["rebuilt"] = True
                report.update(stamp, exit=0, fresh=True, package=str(pkg))
            except (OSError, RuntimeError, subprocess.SubprocessError, KeyError, ValueError) as error:
                report["reason"] = str(error)
            finally:
                report["seconds"] = round(time.monotonic() - started, 3)
                receipt.write_text(json.dumps(report, indent=2) + "\n")
            print(json.dumps(report))
            return report["exit"]


def shared_node_assets(entry):
    """Both hosts import the same sibling module from the assembled site root."""
    if NODE_OWNER.name in entry.read_text():
        return (NODE_OWNER,)
    return ()


def web_assets():
    # A module worker resolves its SDK import relative to the host, not
    # inside pkg/. A host referencing a missing worker must fail packaging.
    web = ROOT / NSH / "web"
    if (web / RECOVERY_WORKER).is_file() or RECOVERY_WORKER in (web / "miocube_web_host.js").read_text():
        return (*WEB_ASSETS, RECOVERY_WORKER)
    return WEB_ASSETS


def web_inputs():
    names = input_paths() | {(NSH / name).as_posix() for name in ("Cargo.toml", "Cargo.lock")}
    names.update((NSH / "web" / name).as_posix() for name in web_assets())
    names.update(path.as_posix() for path in shared_node_assets(ROOT / NSH / "web/miocube_web_host.js"))
    names.update(path.relative_to(ROOT).as_posix() for path in (ROOT / NSH / "src").rglob("*")
                 if path.is_file())
    return names


def check_web_versions():
    for path in (ROOT / "Cargo.lock", ROOT / NSH / "Cargo.lock"):
        packages = tomllib.loads(path.read_text())["package"]
        versions = {p["version"] for p in packages if p["name"] == "wasm-bindgen"}
        if versions != {WASM_BINDGEN_VERSION}:
            raise RuntimeError(f"{path}: expected wasm-bindgen {WASM_BINDGEN_VERSION}, got {versions}")


def adapt_nsh_glue(source):
    """Mirror nsh-cli v0.6.1 bindgen::adapt; the player supplies NSH imports."""
    for hook in ("__wbg_get_imports", "__wbg_finalize_init"):
        if f"function {hook}(" not in source:
            raise RuntimeError(f"unrecognized wasm-bindgen glue: missing {hook}")
    lines = []
    for line in source.splitlines():
        foreign = re.fullmatch(r"""import \* as (\w+) from ["'](?:nsh|env)["'];?""", line.strip())
        if foreign:
            line = f"const {foreign[1]} = {{}};"
        elif re.match(r"""^\s*(?:import\s+|(?:import|export|}).*?\sfrom\s+)["'](?!\./)""", line):
            raise RuntimeError(f"unsupported import in NSH glue: {line}")
        lines.append(line)
    lines.append("export { __wbg_get_imports as __nsh_imports, __wbg_finalize_init as __nsh_finalize };")
    return "\n".join(lines) + "\n"


def assemble_web_app(site, ui, player, sdk, stamp, profile):
    if (stamp["bindgen"] != f"wasm-bindgen {WASM_BINDGEN_VERSION}"
            or stamp["profile"] != profile or stamp["features"] != list(DELIVERY_FEATURES)):
        raise RuntimeError("SDK and NSH delivery versions, profile or features differ")
    files = package_checksums(ui, UI_STEM)["artifacts"]
    site.mkdir()
    for name in files:
        destination = site / name
        destination.parent.mkdir(exist_ok=True, parents=True)
        if name == f"{UI_STEM}.js":
            destination.write_text(adapt_nsh_glue((ui / name).read_text()))
        else:
            shutil.copyfile(ui / name, destination)
    shutil.copyfile(player, site / "nsh.js")
    for name in web_assets():
        shutil.copyfile(ROOT / NSH / "web" / name, site / name)
    for path in shared_node_assets(ROOT / NSH / "web/miocube_web_host.js"):
        shutil.copyfile(ROOT / path, site / path.name)
    for name in stamp["artifacts"]:
        destination = site / "pkg" / name
        destination.parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(sdk / name, destination)
    verify_package(site / "pkg", stamp, WASM_STEM)
    artifacts = file_manifest(site)
    types = {}
    for name in artifacts:
        suffix = Path(name).suffix
        if suffix not in MIME:
            raise RuntimeError(f"no delivery MIME for {name}")
        types[name] = MIME[suffix]
    types["release.json"] = MIME[".json"]
    release = {"bindgen": stamp["bindgen"], "profile": profile, "sdkSHA256": stamp["packageSHA256"],
               "artifacts": artifacts, "mime": types, "version": manifest_digest(artifacts)}
    (site / "release.json").write_text(json.dumps(release, indent=2) + "\n")
    return release


def pin_web_app(site, release, active):
    store = ROOT / ".artifacts"
    runs = store / "runs"
    bundle = runs / f"web-app-{time.time_ns()}-{os.getpid()}"
    create_artifact_directory(bundle, active, store=store, keep_runs=None)
    try:
        # Publish only complete releases. Per-file global GC would evict other platforms.
        staged = bundle / ".staged"
        for name in (*release["artifacts"], "release.json"):
            pin_artifact(site / name, staged / name, store=store, keep_runs=None)
        verify_manifest(file_manifest(staged), release["artifacts"] | {"release.json": sha(site / "release.json")})
        staged.rename(bundle / "web-app")
    except (OSError, RuntimeError, ValueError):
        shutil.rmtree(bundle)
        raise
    with (store / ".pin.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        older = sorted((run for run in runs.glob("web-app-*")
                        if re.fullmatch(r"web-app-\d+-\d+", run.name) and run != bundle
                        and run.is_dir() and not run.is_symlink() and not directory_is_active(run)),
                       key=lambda run: int(run.name.split("-")[2]), reverse=True)
        for run in older[DEFAULT_KEEP_RUNS - 1:]:
            shutil.rmtree(run)
    prune_runs(store=store, keep_runs=-1)
    return bundle / "web-app"


def build_web_app(args):
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    check_web_versions()
    # Keep the canonical SDK publication path and its lease. Revalidate under
    # the UI lease: another builder may have replaced pkg between the two.
    sdk_args = argparse.Namespace(**vars(args))
    sdk_args.output = None
    if build_incremental(sdk_args):
        return 1
    sdk = ROOT / "browser-probe/pkg"
    target = (ROOT / "target").resolve()
    profile = "release" if args.release else "debug"
    bindgen = args.wasm_bindgen.resolve()
    arguments = ["rustc", "--locked", "--offline", "--manifest-path", str(ROOT / NSH / "Cargo.toml"),
                 "--lib", "--crate-type", "cdylib", "--no-default-features", "--features", "web-host",
                 "--target", WASM_TARGET]
    if args.release:
        arguments.append("--release")
    if args.jobs:
        arguments.extend(["--jobs", str(args.jobs)])
    env = build_environment(target)
    env.setdefault("CC_wasm32_unknown_unknown", "clang")
    env.setdefault("AR_wasm32_unknown_unknown", "llvm-ar")
    maximum = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    with cache_lease(target, max_cache=maximum), ExitStack() as active:
        if args.output:
            output = args.output.resolve()
            create_artifact_directory(output, active, store=ROOT / ".artifacts")
        else:
            output = allocate_receipt_directory(label="web-app", active=active)
        expected = {name: sha(ROOT / name) for name in sorted(web_inputs())}
        (output / "inputs.json").write_text(json.dumps(expected, indent=2) + "\n")
        status = check_stamp(sdk, bindgen, args.wasm_bindgen_sha, profile)
        if not status["fresh"]:
            raise RuntimeError(status["reason"])
        stamp = json.loads((sdk / ".stamp.json").read_text())
        report = {"profile": profile, "exit": 1, "receipt": str(output), "bindgen": stamp["bindgen"]}
        try:
            artifacts = frozen_build.run_cargo(ROOT, output, arguments, env, report)
            # Use exactly the player paired with the locked Rust backend.
            players = {Path(a["manifest_path"]).parent / "web/nsh.js" for a in artifacts
                       if a["target"]["name"] == "nsh_platform_web"}
            modules = {Path(name) for a in artifacts if a["target"]["name"] == "miocube_onboarding"
                       for name in a["filenames"] if name.endswith(".wasm")}
            if len(players) != 1 or len(modules) != 1:
                raise RuntimeError("expected one NSH player and one onboarding cdylib")
            with tempfile.TemporaryDirectory(dir=output) as temp:
                generated = Path(temp) / "generated"
                staged = Path(temp) / "web-app"
                command = ["rtk", "proxy", str(bindgen), "--target", "web", "--out-name", UI_STEM,
                           "--out-dir", str(generated), str(modules.pop())]
                report["bindgenCommand"] = command
                with (output / "bindgen.log").open("w") as log:
                    subprocess.run(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT, check=True)
                release = assemble_web_app(staged, generated, players.pop(), sdk, stamp, profile)
                frozen_build.validate_inputs(ROOT, expected, web_inputs())
                staged.replace(output / "web-app")
                pinned = pin_web_app(output / "web-app", release, active)
                report.update(exit=0, webApp=str(pinned), receiptWebApp=str(output / "web-app"),
                              version=release["version"])
        except (OSError, RuntimeError, subprocess.SubprocessError, KeyError, ValueError) as error:
            report["reason"] = str(error)
        finally:
            (output / "build-report.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report))
        return report["exit"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inputs", type=Path, help="frozen source digest manifest")
    parser.add_argument("--output", type=Path, help="receipt directory (rotating by default for incremental builds)")
    parser.add_argument("--wasm-bindgen", type=Path, default=default_bindgen())
    parser.add_argument("--wasm-bindgen-sha")
    parser.add_argument("--validate-only", action="store_true", help="validate frozen inputs without building")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check-stamp", action="store_true", help="check the package without invoking Cargo")
    parser.add_argument("--pkg", type=Path, help="package directory to verify with --check-stamp")
    mode.add_argument("--if-needed", action="store_true", help="build only when the package is stale")
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--with-web-app", action="store_true",
                        help="also build the NSH Rust workbench and assemble a deployable web-app/")
    parser.add_argument(
        "--probe-demo",
        action="store_true",
        help="enable the standalone BrowserNode probe export (development only; excluded from delivery builds)",
    )
    parser.add_argument("--max-cache-gib", type=float)
    parser.add_argument("--jobs", type=int)
    parser.add_argument("--allow-worktree-build", action="store_true")
    args = parser.parse_args()
    if args.with_web_app and (args.inputs or args.check_stamp or args.probe_demo):
        parser.error("--with-web-app requires the incremental delivery SDK, not --inputs, --check-stamp or --probe-demo")
    if args.pkg is not None and not args.check_stamp:
        parser.error("--pkg requires --check-stamp")
    if args.inputs is not None:
        if args.wasm_bindgen_sha is None or (args.output is None and not args.validate_only):
            parser.error("--inputs requires --wasm-bindgen-sha and, when building, --output")
        if (args.check_stamp or args.if_needed or args.release or args.probe_demo
                or args.allow_worktree_build or args.max_cache_gib is not None or args.jobs is not None):
            parser.error("--inputs cannot be combined with incremental build options")
        try:
            return build_frozen(args)
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
            print(json.dumps({"exit": 1, "reason": str(error)}))
            return 1
    if args.validate_only:
        parser.error("--validate-only requires --inputs; use --check-stamp for the development package")
    if args.jobs is not None and args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.max_cache_gib is not None and not 0 < args.max_cache_gib < float("inf"):
        parser.error("--max-cache-gib must be finite and positive")
    try:
        return build_web_app(args) if args.with_web_app else build_incremental(args)
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        print(json.dumps({"fresh": False, "rebuilt": False, "reason": str(error)}))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
