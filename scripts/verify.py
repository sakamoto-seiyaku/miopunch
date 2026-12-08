#!/usr/bin/env python3
"""Verify MioCube manifests, local tests, and cross-environment scenarios."""
import argparse
from contextlib import contextmanager, redirect_stdout
import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib

from cargo_cache import (
    ROOT,
    GIB,
    allocate_receipt_directory,
    cargo_artifacts,
    discover_rtc_probe_tests,
    ensure_worktree_allowed,
    run_cargo,
)

ROOT_MANIFEST = "Cargo.toml"
NSH_MANIFEST = "platform/nsh-onboarding/Cargo.toml"
NATIVE_MANIFEST = "tools/native/Cargo.toml"
HARNESS = ROOT / "browser-probe/harness"
L3_DRIVERS = {
    "browser": HARNESS / "client-onboarding.mjs",
    "nat": ROOT / "scripts/labs/check_member_fusion_nat.py",
    "bootstrap": ROOT / "scripts/labs/mqtt_bootstrap_lab.py",
}


def read_manifest(name):
    with (ROOT / name).open("rb") as source:
        return tomllib.load(source)


def normalized_patches(name, manifest, errors):
    patches = {}
    for crate, patch in sorted(manifest.get("patch", {}).get("crates-io", {}).items()):
        if not isinstance(patch, dict) or not isinstance(patch.get("path"), str) or not patch["path"]:
            errors.append(f"{name}: patch {crate} must specify a local path")
            continue
        path = (ROOT / Path(name).parent / patch["path"]).resolve()
        patches[crate] = patch | {"path": path}
        if not path.is_dir():
            errors.append(f"{name}: patch {crate} does not resolve to a directory: {path}")
    return patches


def dependency_versions(manifest):
    inherited = manifest.get("workspace", {}).get("dependencies", {})
    versions = {}
    for section in (manifest, *manifest.get("target", {}).values()):
        for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, dependency in section.get(kind, {}).items():
                if isinstance(dependency, dict) and dependency.get("workspace") is True:
                    dependency = inherited.get(name, {})
                if isinstance(dependency, dict):
                    name, version = dependency.get("package", name), dependency.get("version")
                else:
                    version = dependency
                if isinstance(version, str):
                    versions.setdefault(name, set()).add(version)
    return versions


def check_manifests():
    started = time.monotonic()
    errors = []
    root = read_manifest(ROOT_MANIFEST)
    nsh = read_manifest(NSH_MANIFEST)
    root_patches = normalized_patches(ROOT_MANIFEST, root, errors)
    nsh_patches = normalized_patches(NSH_MANIFEST, nsh, errors)
    for crate in sorted(root_patches.keys() | nsh_patches.keys()):
        if crate not in nsh_patches:
            errors.append(f"{NSH_MANIFEST}: missing root patch {crate}")
        elif crate not in root_patches:
            errors.append(f"{NSH_MANIFEST}: patch {crate} is absent from {ROOT_MANIFEST}")
        elif nsh_patches[crate] != root_patches[crate]:
            errors.append(f"patch {crate} differs: {ROOT_MANIFEST}: {root_patches[crate]}; "
                          f"{NSH_MANIFEST}: {nsh_patches[crate]}")
    errors.extend(f"stray vendored lockfile: {path.relative_to(ROOT)}"
                  for path in sorted(ROOT.glob("vendor/*/Cargo.lock")))
    root_versions, nsh_versions = dependency_versions(root), dependency_versions(nsh)
    for crate in sorted(root_versions.keys() & nsh_versions.keys()):
        if root_versions[crate] != nsh_versions[crate]:
            errors.append(f"dependency {crate} has different version requirements: "
                          f"{ROOT_MANIFEST}: {', '.join(sorted(root_versions[crate]))}; "
                          f"{NSH_MANIFEST}: {', '.join(sorted(nsh_versions[crate]))}")
    print(json.dumps({"check": "manifest", "passed": not errors, "errors": errors,
                      "warnings": [], "seconds": round(time.monotonic() - started, 4)}))
    return not errors, root


def command(argv):
    return subprocess.run(argv, cwd=ROOT, stdout=sys.stderr).returncode


def cargo_run(args, action, selection, *, label, output=None, test_args=()):
    arguments = [action, "--locked", "--offline", *selection]
    if args.jobs is not None:
        arguments.extend(["--jobs", str(args.jobs)])
    if test_args:
        arguments.extend(["--", *test_args])
    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    # Keep compiler/test logs and executable retention on the shared runner.
    return run_cargo(arguments, (ROOT / "target").resolve(), output=output, max_cache=max_cache, label=label)


def cargo_test(args, selection, label, *, threads=4, test_filter=None):
    test_args = [test_filter] if test_filter else []
    test_args.append(f"--test-threads={threads}")
    return cargo_run(args, "test", selection, label=label, test_args=test_args)


def l1(args):
    passed, root = check_manifests()
    if not passed:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    selection = ["--lib", "-p", root["package"]["name"]]
    for package in ("miocube-types", "miocube-core"):
        if (ROOT / "crates" / package / "Cargo.toml").is_file():
            selection.extend(["-p", package])
    rust = cargo_test(args, selection, "verify-l1", threads=8)
    nsh = cargo_test(args, ["--manifest-path", NSH_MANIFEST, "--lib"], "verify-l1-nsh", threads=8)
    tests = sorted(HARNESS.glob("*.test.mjs"))
    if not tests:
        raise RuntimeError(f"No Node unit tests found in {HARNESS}")
    node = command(["node", "--test", *map(str, tests)])
    return rust or nsh or node


def browser_package(args, mode):
    argv = [sys.executable, str(ROOT / "scripts/build_browser_client.py"), mode]
    if mode == "--if-needed":
        if args.max_cache_gib is not None:
            argv.extend(["--max-cache-gib", str(args.max_cache_gib)])
        if args.jobs is not None:
            argv.extend(["--jobs", str(args.jobs)])
        if args.allow_worktree_build:
            argv.append("--allow-worktree-build")
    return command(argv)


def integration_suites(all_targets):
    tests = sorted((ROOT / "tests").glob("*.rs"))
    if not all_targets:
        tests = [path for path in tests if path.name.endswith("_it.rs")] or tests
    rtc_targets = set(discover_rtc_probe_tests(ROOT))
    regular, rtc = [], []
    for path in tests:
        (rtc if path.stem in rtc_targets else regular).extend(["--test", path.stem])
    return regular, rtc


def l2(args):
    if not check_manifests()[0]:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    wasm = browser_package(args, "--if-needed")
    regular_exit = rtc_exit = 0
    if not wasm:
        regular, rtc = integration_suites(args.all_targets)
        if not (regular or rtc):
            raise RuntimeError("No integration suites found in tests/")
        if regular:
            regular_exit = cargo_test(args, ["--no-fail-fast", *regular], "verify-l2", threads=6)
        if rtc:
            rtc_exit = cargo_test(args, ["--no-fail-fast", "--features", "rtc-probe", *rtc], "verify-l2-rtc", threads=4)
    crash_exit = cargo_test(args, ["--no-fail-fast", "--features", "replica-test-hooks",
                                  "--test", "management_it"], "verify-l2-offline-replica",
                            threads=6, test_filter="offline_replica")
    return wasm or regular_exit or rtc_exit or crash_exit


def executable(value, hint):
    path = Path(value).expanduser().resolve() if value else None
    if path is None or not path.is_file() or not os.access(path, os.X_OK):
        raise RuntimeError(hint)
    return path


def chromium_path():
    hint = "Chromium is unavailable; set PLAYWRIGHT_CHROMIUM_EXECUTABLE to an installed executable"
    override = os.environ.get("PLAYWRIGHT_CHROMIUM_EXECUTABLE")
    if override:
        return executable(override, hint)
    location = os.environ.get("PLAYWRIGHT_BROWSERS_PATH")
    cache = HARNESS / "node_modules/playwright-core/.local-browsers" if location == "0" else (
        Path(location).expanduser() if location else Path.home() / ".cache/ms-playwright"
    )
    for directory in sorted(cache.glob("chromium-*"), reverse=True):
        for suffix in ("chrome-linux64/chrome", "chrome-linux/chrome"):
            candidate = directory / suffix
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return candidate.resolve()
    return executable(shutil.which("chromium") or shutil.which("chromium-browser"), hint)


def build_executables(args, output, action, selection, kind, names):
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    if cargo_run(args, action, selection, label="verify-l3", output=output):
        raise RuntimeError(f"build for {', '.join(names)} failed; see {output / 'receipt.json'}")
    paths = {}
    for artifact in cargo_artifacts(output / "cargo.jsonl"):
        target = artifact["target"]
        if target["name"] in names and kind in target["kind"] and artifact.get("executable"):
            paths[target["name"]] = artifact["executable"]
    return {name: executable(paths.get(name), f"Cargo did not emit an executable for {name}; "
                             f"see {output / 'cargo.jsonl'}") for name in names}


@contextmanager
def owned_process(argv, name, *, interrupt_on_exit=False):
    forced = False
    with subprocess.Popen(argv, cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        try:
            yield ProcessPipe(process, name)
        finally:
            process.stdin.close()
            if interrupt_on_exit and process.poll() is None:
                process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                forced = True
                process.kill()
                process.wait()
    require(not forced, f"{name} did not exit after shutdown")
    require(process.returncode == 0, f"{name} exited with status {process.returncode}")


class ProcessPipe:
    def __init__(self, process, name):
        self.process = process
        self.name = name
        self.pending = bytearray()
        self.identifier = 0

    def receive(self, operation, *, deadline=None):
        if deadline is None:
            deadline = time.monotonic() + 60
        while (end := self.pending.find(b"\n")) == -1:
            timeout = max(0, deadline - time.monotonic())
            if not select.select([self.process.stdout], [], [], timeout)[0]:
                raise RuntimeError(f"{self.name} timed out during {operation}")
            chunk = os.read(self.process.stdout.fileno(), 8192)
            if not chunk:
                raise RuntimeError(f"{self.name} exited during {operation}; see stderr")
            self.pending.extend(chunk)
        line = bytes(self.pending[:end])
        del self.pending[:end + 1]
        return line

    def json_message(self, operation, *, deadline=None):
        try:
            message = json.loads(self.receive(operation, deadline=deadline))
        except ValueError:
            raise RuntimeError(f"{self.name} sent invalid JSON during {operation}") from None
        require(isinstance(message, dict), f"{self.name} sent an invalid reply during {operation}")
        return message

    def call(self, op, *, expect_error=None, tolerate_error=None, **fields):
        self.identifier += 1
        request = {"id": self.identifier, "op": op, **fields}
        self.process.stdin.write(json.dumps(request).encode() + b"\n")
        self.process.stdin.flush()
        deadline = time.monotonic() + 60
        while True:
            if time.monotonic() >= deadline:
                raise RuntimeError(f"{self.name} timed out during {op}")
            reply = self.json_message(op, deadline=deadline)
            # Native SDK events can arrive between a request and its reply.
            if reply.get("event") and reply["event"] != "ready" and "id" not in reply:
                continue
            break
        require(reply.get("id") == self.identifier, f"{self.name} returned the wrong reply for {op}")
        if reply.get("ok") is False:
            # Playwright prefixes the thrown JS value. Never publish private pipe contents.
            detail = reply.get("privateError", "").partition("\n")[0]
            if any(reason and detail.endswith(reason) for reason in (expect_error, tolerate_error)):
                return None
        require(reply.get("ok") is True, f"{self.name} rejected {op}")
        require(expect_error is None, f"{self.name} accepted {op} after revocation")
        return reply["result"]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def browser_admission(native, browser, directory, relay_url):
    ready = native.json_message("startup")
    require(ready.get("event") == "ready", "native client did not report readiness")
    native_status = ready["status"]
    native.call("export_recovery_card", path=str(directory / "recovery-card.json"))
    native.call("acknowledge_recovery_saved")
    invitation = directory / "invitation.txt"
    native.call("invite", path=str(invitation), text=True)

    require(browser.json_message("startup").get("event") == "ready", "Chromium harness did not report readiness")

    def joiner(op, *args, **expectation):
        return browser.call(op, actor="joiner", args=args, **expectation)

    opened = joiner("open")
    require(opened.get("browserVersion"), "Chromium did not load the WASM package")
    config = json.dumps({"relays": [relay_url], "rtc_enabled": False})
    joining = joiner("start", "join", config, invitation.read_text())
    browser_id = joining["id"]
    require(joining["network"] == native_status["network"] and browser_id != native_status["node"],
            "browser did not start as a separate node on the native network")
    require(joiner("request_join", False) == "AwaitingApproval", "browser did not request manual admission")
    requests = native.call("requests")["requests"]
    require(len(requests) == 1 and requests[0]["applicant"] == browser_id,
            "native administrator did not receive the browser's admission request")
    native.call("approve", applicant=browser_id, request_id=requests[0]["request_id"])
    require(joiner("request_join", False) == "Complete", "browser did not complete admission")
    status = joiner("status")
    require(status["stage"] == "Complete" and status["authorization_saved"] and status["secret_saved"],
            "browser did not save its authorization and admission secret")

    peer = native_status["node"]
    require(json.loads(joiner("sync_services", peer))["saved_locally"] is True,
            "browser did not synchronize management and service state with native")
    require(json.loads(joiner("ping", peer))["reply"] == "PONG", "native product Ping did not return PONG")

    removal = native.call("genesis_propose", action="remove-member", target=browser_id)
    applied = native.call("device_execute", operation=removal["operation"]["id"])
    require(applied["effective_locally"] is True, "native administrator did not revoke the browser member")
    if joiner("status")["stage"] != "Removed":
        # Background synchronization may receive the same signed removal first.
        joiner("check_membership_removal", peer,
               tolerate_error="current membership required to request a removal notice")
    require(joiner("status")["stage"] == "Removed", "browser did not apply the signed removal")
    joiner("ping", peer, expect_error="identity or admission rejected")
    cleanup = browser.call("close", actor="runner")["cleanup"]
    require(cleanup == [{"actor": "joiner", "closed": True}], "Chromium did not close the joiner profile")
    native.call("stop")
    return opened["browserVersion"]


def browser_e2e(args, driver, output):
    wasm = browser_package(args, "--check-stamp")
    if wasm:
        raise RuntimeError("refresh the WASM package with scripts/build_browser_client.py --if-needed before L3")
    chromium = chromium_path()
    binaries = build_executables(
        args, output / "browser-build", "build",
        ["--manifest-path", NATIVE_MANIFEST, "--bin", "miopunch-client", "--bin", "browser-probe-native"],
        "bin", ("miopunch-client", "browser-probe-native"),
    )
    with tempfile.TemporaryDirectory(prefix="browser-state-", dir=output) as private:
        directory = Path(private)
        profile = directory / "profiles"
        with owned_process([binaries["browser-probe-native"], "relay", "0"], "local relay",
                           interrupt_on_exit=True) as relay:
            address = relay.receive("startup").decode()
            require(address.startswith("RELAY 127.0.0.1:"), "local relay did not report a loopback address")
            relay_url = f"http://{address.removeprefix('RELAY ')}/"
            resources = directory / "resources.json"
            resources.write_text(json.dumps({
                "defaults": {"revision": 1, "resources": [
                    {"url": relay_url, "uses": ["DataRelay"], "limitation": "L3 loopback fixture"},
                ]},
                "replacement": None, "disabled": [], "disabled_uses": [], "lan_discovery": "Disabled",
            }))
            native_argv = [binaries["miopunch-client"], "create", directory / "native", resources]
            browser_argv = ["node", driver, ROOT / "browser-probe/pkg", chromium, profile]
            with owned_process(native_argv, "native client") as native, \
                    owned_process(browser_argv, "Chromium harness") as browser:
                version = browser_admission(native, browser, directory, relay_url)
    print(f"Chromium {version}: native admission, management/service sync, PONG and revocation passed",
          file=sys.stderr)
    return 0


def container_smoke(args, name, driver, output):
    docker = shutil.which("docker")
    if not docker:
        raise RuntimeError("Docker is required to run the NAT and bootstrap smoke labs")
    if name == "nat":
        worker_var, suite = "MIOPUNCH_NAT_TEST_BIN", "services_it"
        lab_args = ["/worker", "/evidence/nat", "--case", "fixed-auto"]
        mounts = []
    else:
        worker_var, suite = "MIOPUNCH_BOOTSTRAP_TEST_BIN", "signaling_it"
        relay_override = os.environ.get("MIOPUNCH_IROH_RELAY_BIN")
        if relay_override:
            iroh_relay = executable(relay_override, "MIOPUNCH_IROH_RELAY_BIN must point to a QAD-capable iroh-relay")
        else:
            # The root dependency graph already enables iroh-relay's server feature.
            iroh_relay = build_executables(args, output / "qad-build", "build",
                                           ["-p", "iroh-relay", "--bin", "iroh-relay"],
                                           "bin", ("iroh-relay",))["iroh-relay"]
        mounts = ["--mount", f"type=bind,src={iroh_relay},target=/iroh-relay,readonly"]
        lab_args = ["/worker", "/iroh-relay", "/evidence/bootstrap", "positive"]

    worker_override = os.environ.get(worker_var)
    if worker_override:
        worker = executable(worker_override, f"{worker_var} must point to an executable {suite} test worker")
    else:
        worker = build_executables(args, output / f"{name}-build", "test",
                                   ["--no-run", "--features", "nat-lab-test-hooks", "--test", suite],
                                   "test", (suite,))[suite]
    image = os.environ.get("MIOPUNCH_LAB_IMAGE", "miopunch-nat61-lab:bookworm")
    mounts.extend([
        "--mount", f"type=bind,src={ROOT / 'scripts/labs'},target=/repo/scripts/labs,readonly",
        "--mount", f"type=bind,src={output},target=/evidence",
        "--mount", f"type=bind,src={worker},target=/worker,readonly",
    ])
    # The privileged lab runs as root; return its evidence to the receipt owner for rotation.
    runner = """owner=$1; shift; trap 'chown -R -- "$owner" /evidence' EXIT; python3 "$@" """
    return command([docker, "run", "--rm", "--pull=never", "--privileged", "--network", "none",
                    *mounts, "--workdir", "/repo", image, "bash", "-c", runner,
                    "verify-lab", f"{os.getuid()}:{os.getgid()}",
                    f"/repo/{driver.relative_to(ROOT).as_posix()}", *lab_args])


def timed(name, run):
    started = time.monotonic()
    try:
        code = run()
        result = {"exit": code, "passed": code == 0}
    except (OSError, RuntimeError, ValueError) as error:
        print(f"{name}: {error}", file=sys.stderr)
        result = {"exit": 1, "passed": False, "error": str(error)}
    return {"name": name, **result, "seconds": round(time.monotonic() - started, 3)}


def l3(args):
    output = allocate_receipt_directory(label="verify-l3")
    output.mkdir()

    def run_driver(name, driver):
        require(driver.is_file(), f"missing L3 {name} driver: {driver}")
        if name == "browser":
            return browser_e2e(args, driver, output)
        return container_smoke(args, name, driver, output)

    steps = [timed(name, lambda: run_driver(name, driver)) for name, driver in L3_DRIVERS.items()
             if args.only in (None, name)]
    code = next((step["exit"] for step in steps if not step["passed"]), 0)
    receipt = output / "receipt.json"
    report = {"layer": "l3", "exit": code, "steps": steps, "receipt": str(receipt)}
    receipt.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))
    return code


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    manifest = sub.add_parser("manifest", help="check patch parity, shared dependency versions, and vendor lockfiles")
    manifest.add_argument("--dry-run", action="store_true", help="explicit read-only check (the default)")
    manifest.add_argument("--strict-patch-parity", action="store_true", help="compatibility flag; parity is always strict")
    layers = {"l1": l1, "l2": l2, "l3": l3}
    help_text = {"l1": "run Rust library and Node unit tests", "l2": "refresh WASM and batch integration tests",
                 "l3": "run native/Chromium onboarding and Docker labs", "all": "run L1, L2, and L3 in order"}
    for name, description in help_text.items():
        layer = sub.add_parser(name, help=description)
        layer.add_argument("--max-cache-gib", type=float)
        layer.add_argument("--jobs", type=int)
        layer.add_argument("--allow-worktree-build", action="store_true")
        if name != "l3":
            layer.add_argument("--strict-patch-parity", action="store_true",
                               help="compatibility flag; parity is always strict")
        if name in ("l2", "all"):
            layer.add_argument("--all-targets", action="store_true", help="include all top-level Rust integration targets")
        if name in ("l3", "all"):
            layer.add_argument("--only", choices=tuple(L3_DRIVERS), help="select one L3 smoke driver")
            layer.epilog = ("Browser: install Playwright Chromium or set PLAYWRIGHT_CHROMIUM_EXECUTABLE. "
                            "Docker labs build their executables unless overridden by MIOPUNCH_NAT_TEST_BIN, "
                            "MIOPUNCH_BOOTSTRAP_TEST_BIN, or MIOPUNCH_IROH_RELAY_BIN (bootstrap QAD). "
                            "MIOPUNCH_LAB_IMAGE overrides the local miopunch-nat61-lab:bookworm image.")
    args = parser.parse_args()
    if args.action == "manifest":
        try:
            return 0 if check_manifests()[0] else 1
        except (OSError, ValueError) as error:
            print(f"manifest: {error}", file=sys.stderr)
            return 1
    if args.jobs is not None and args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.max_cache_gib is not None and not 0 < args.max_cache_gib < float("inf"):
        parser.error("--max-cache-gib must be finite and positive")
    started = time.monotonic()
    with redirect_stdout(sys.stderr):
        results = [timed(name, lambda: layers[name](args))
                   for name in (layers if args.action == "all" else (args.action,))]
    passed = all(result["passed"] for result in results)
    print(json.dumps({"verify": args.action, "passed": passed, "layers": results,
                      "seconds": round(time.monotonic() - started, 3)}))
    return next((result["exit"] for result in results if not result["passed"]), 0)


if __name__ == "__main__":
    raise SystemExit(main())
