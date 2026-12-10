#!/usr/bin/env python3
"""Verify MioCube manifests, local tests, and cross-environment scenarios."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack, contextmanager, redirect_stdout
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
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
DEFAULT_RUST_TEST_STACK = "16777216"
INTEGRATION_TIMEOUT = 600
NAT_LAB_TIMEOUT = 300
BOOTSTRAP_LAB_TIMEOUT = 180
IRC_LAB_TIMEOUT = 120
DEFAULT_LAB_IMAGE = "miopunch-nat61-lab:bookworm"
DEFAULT_IRC_LAB_IMAGE = "miopunch45-irc-lab:ergo270"
L3_NAT_CASES = ("nat3-auto", "fixed-auto", "fixed-blocked", "standby-retry", "random-auto")
HARNESS = ROOT / "browser-probe/harness"
L3_DRIVERS = {
    "browser": HARNESS / "client-onboarding.mjs",
    "nat": ROOT / "scripts/labs/check_member_fusion_nat.py",
    "bootstrap": ROOT / "scripts/labs/mqtt_bootstrap_lab.py",
    "irc": ROOT / "scripts/labs/irc_bootstrap_lab.py",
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


def command(argv, *, timeout=None):
    return subprocess.run(argv, cwd=ROOT, stdout=sys.stderr, timeout=timeout).returncode


def set_test_stack_defaults(environment):
    # libtest threads use Rust's RUST_MIN_STACK; retain the requested override too.
    environment.setdefault("RUST_TEST_STACK", DEFAULT_RUST_TEST_STACK)
    environment.setdefault("RUST_MIN_STACK", environment["RUST_TEST_STACK"])


def cargo_run(args, action, selection, *, label, output=None, test_args=(), timeout=None):
    arguments = [action, "--locked", "--offline", *selection]
    if args.jobs is not None:
        arguments.extend(["--jobs", str(args.jobs)])
    if test_args:
        arguments.extend(["--", *test_args])
    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
    # run_cargo takes its subprocess environment from the current process.
    set_test_stack_defaults(os.environ)
    # Keep compiler/test logs and executable retention on the shared runner.
    return run_cargo(arguments, (ROOT / "target").resolve(), output=output, max_cache=max_cache,
                     label=label, timeout=timeout)


def cargo_test(args, selection, label, *, threads=4, test_filter=None):
    test_args = [test_filter] if test_filter else []
    test_args.append(f"--test-threads={threads}")
    return cargo_run(args, "test", selection, label=label, test_args=test_args)


def l1(args):
    started = time.monotonic()
    passed, root = check_manifests()
    if not passed:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    selection = ["--lib"]
    for package in (root["package"]["name"], "miocube-types", "miocube-core",
                    "miocube-mdns", "miocube-share-ipc", "iroh", "iroh-relay",
                    "netwatch", "noq", "noq-proto", "portmapper", "swarm-discovery",
                    "p2panda-auth", "p2panda-net", "p2panda-sync"):
        selection.extend(["-p", package])
    rust = cargo_test(args, selection, "verify-l1", threads=8)
    nsh = cargo_test(args, ["--manifest-path", NSH_MANIFEST, "--lib"], "verify-l1-nsh", threads=8)
    nsh_pure = cargo_test(args, ["--manifest-path", NSH_MANIFEST, "--lib", "--no-default-features"],
                          "verify-l1-nsh-ui-pure", threads=8)
    tests = sorted(HARNESS.glob("*.test.mjs"))
    if not tests:
        raise RuntimeError(f"No Node unit tests found in {HARNESS}")
    node = command(["node", "--test", *map(str, tests)])
    code = rust or nsh or nsh_pure or node
    print(json.dumps({"layer": "l1", "exit": code,
                      "passedSteps": sum(result == 0 for result in (rust, nsh, nsh_pure, node)),
                      "totalSteps": 4, "seconds": round(time.monotonic() - started, 3)}))
    return code


def browser_package(args, mode, output=None):
    argv = [sys.executable, str(ROOT / "scripts/build_browser_client.py"), mode]
    if mode == "--if-needed":
        if output is not None:
            argv.extend(["--output", str(output)])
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


def integration_shards(suite, binary, output):
    log = output / f"{suite}.list.log"
    listing = subprocess.run([binary, "--list"], cwd=ROOT, capture_output=True,
                             text=True, errors="replace")
    log.write_text(listing.stdout + listing.stderr)
    require(listing.returncode == 0, f"{suite} --list failed; see {log}")
    modules = {}
    for line in listing.stdout.splitlines():
        name, sep, kind = line.rpartition(": ")
        if sep and kind in ("test", "benchmark"):
            module, nested, _ = name.partition("::")
            modules.setdefault(module if nested else "<root>", []).append(name)
    require(modules, f"{suite} listed no tests; see {log}")
    return [(f"{suite}/{module}", binary, names, output / f"{suite}.{index}")
            for index, (module, names) in enumerate(modules.items(), start=1)]


def run_shard(name, binary, tests, logs):
    stdout, stderr = Path(f"{logs}.stdout.log"), Path(f"{logs}.stderr.log")
    # Exact names keep root tests and modules with similar names disjoint.
    argv = [binary, "--exact", "--test-threads=2", *tests]
    environment = os.environ.copy()
    set_test_stack_defaults(environment)

    def run():
        with stdout.open("w") as out, stderr.open("w") as err:
            try:
                return subprocess.run(argv, cwd=ROOT, env=environment, stdout=out, stderr=err,
                                      timeout=INTEGRATION_TIMEOUT).returncode
            except subprocess.TimeoutExpired:
                print(f"{name} timed out after {INTEGRATION_TIMEOUT}s", file=err)
                return 124

    step = timed(name, run)
    if step["exit"] == 124:
        step["timeoutSeconds"] = INTEGRATION_TIMEOUT
    lines = stdout.read_text(errors="replace").splitlines() if stdout.is_file() else []
    failed = [line.removeprefix("test ").removesuffix(" ... FAILED") for line in lines
              if line.startswith("test ") and line.endswith(" ... FAILED")]
    summary = next((line for line in reversed(lines) if line.startswith("test result: ")), "")
    return step | {"summary": summary, "failedTests": failed, "stdout": str(stdout), "stderr": str(stderr)}


def l2(args):
    started = time.monotonic()
    if not check_manifests()[0]:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    regular, rtc = integration_suites(args.all_targets)
    require(regular or rtc, "No integration suites found in tests/")
    with ExitStack() as active:
        output = allocate_receipt_directory(label="verify-l2", active=active)
        output.mkdir(exist_ok=True)

        steps = [timed("browser-wasm", lambda: browser_package(args, "--if-needed", output / "browser-wasm"))]
        binaries = {}

        def build(label, selection, features):
            binaries.update(build_executables(args, output / label, "test",
                                              ["--no-run", *features, *selection],
                                              "test", selection[1::2]))
            return 0

        # Integration fixtures enable scoped fault hooks via dev-dependencies; RTC adds its own feature.
        for label, selection, features in (("regular", regular, ()),
                                           ("rtc", rtc, ("--features", "rtc-probe"))):
            if selection:
                steps.append(timed(f"build-{label}", lambda: build(label, selection, features)))

        shards = []
        for suite, binary in binaries.items():
            try:
                shards.extend(integration_shards(suite, binary, output))
            except (OSError, RuntimeError) as error:
                print(f"{suite}: {error}", file=sys.stderr)
                steps.append({"name": f"list-{suite}", "passed": False, "exit": 1, "error": str(error)})

        # Each libtest process runs two multi-node tests with Tokio/QUIC/SQLite I/O tasks;
        # keep ~3 vCPUs per active multi-node test so 150-250ms protocol timers do not starve.
        workers = args.jobs if args.jobs is not None else min(4, max(1, (os.cpu_count() or 1) // 6))
        sweep_started = time.monotonic()
        print(f"L2: {len(shards)} shards, up to {workers} processes, 2 test threads each", flush=True)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            # Start larger shards first so they don't dominate the tail of the sweep.
            futures = [pool.submit(run_shard, *shard) for shard in sorted(shards, key=lambda shard: -len(shard[2]))]
            for future in as_completed(futures):
                step = future.result()
                status = step["summary"] or f"exit {step['exit']}"
                print(f"{step['name']}: {status} ({step['seconds']:.1f}s)", flush=True)
                if not step["passed"]:
                    for name in step["failedTests"]:
                        print(f"  FAILED: {name}")
                    print(f"  Logs: {step['stdout']}, {step['stderr']}", flush=True)
            steps.extend(future.result() for future in futures)
        sweep_seconds = round(time.monotonic() - sweep_started, 3)

        offline = timed("offline-replica", lambda: cargo_run(
            args, "test", ["--features", "replica-test-hooks", "--test", "management_it"],
            label="verify-l2-offline-replica", output=output / "offline-replica",
            test_args=["offline_replica", "--test-threads=6"], timeout=INTEGRATION_TIMEOUT,
        ))
        if offline["exit"] == 124:
            offline["timeoutSeconds"] = INTEGRATION_TIMEOUT
        steps.append(offline)
        code = next((step["exit"] for step in steps if not step["passed"]), 0)
        receipt = output / "receipt.json"
        receipt.write_text(json.dumps({
            "layer": "l2", "exit": code, "seconds": round(time.monotonic() - started, 3),
            "shardSeconds": sweep_seconds, "steps": steps,
        }, indent=2) + "\n")
        print(f"L2 receipt: {receipt}")
        return code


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
    if cargo_run(args, action, selection, label=output.name, output=output):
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
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(f"{self.name} timed out during {operation}")
            end = self.pending.find(b"\n")
            if end != -1:
                line = bytes(self.pending[:end])
                del self.pending[:end + 1]
                return line
            if not select.select([self.process.stdout], [], [], remaining)[0]:
                raise RuntimeError(f"{self.name} timed out during {operation}")
            chunk = os.read(self.process.stdout.fileno(), 8192)
            if not chunk:
                raise RuntimeError(f"{self.name} exited during {operation}; see stderr")
            self.pending.extend(chunk)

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
    with tempfile.NamedTemporaryFile(dir=directory, prefix="recovery-password-") as password:
        password.write(secrets.token_urlsafe(32).encode())
        password.flush()
        native.call("export_recovery_card", path=str(directory / "recovery-card.json"),
                    password_path=password.name)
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


def cached_build_executables(args, output, action, selection, kind, names, build_cache=None):
    if build_cache is None:
        return build_executables(args, output, action, selection, kind, names)
    lock, cache = build_cache
    key = (action, tuple(selection), kind, tuple(names))
    with lock:
        if key not in cache:
            cache[key] = build_executables(args, output, action, selection, kind, names)
        return dict(cache[key])


def ensure_irc_lab_image(docker):
    override = os.environ.get("MIOPUNCH_IRC_LAB_IMAGE")
    if override:
        return override
    inspected = subprocess.run(
        [docker, "image", "inspect", DEFAULT_IRC_LAB_IMAGE],
        cwd=ROOT,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if inspected.returncode == 0:
        return DEFAULT_IRC_LAB_IMAGE
    dockerfile = ROOT / "scripts/labs/irc_lab.Dockerfile"
    require(dockerfile.is_file(), f"missing Ergo IRCd lab Dockerfile: {dockerfile}")
    base_image = os.environ.get("MIOPUNCH_LAB_IMAGE", DEFAULT_LAB_IMAGE)
    code = command([
        docker, "build",
        "--file", str(dockerfile),
        "--tag", DEFAULT_IRC_LAB_IMAGE,
        "--build-arg", f"BASE_IMAGE={base_image}",
        str(ROOT / "scripts/labs"),
    ], timeout=IRC_LAB_TIMEOUT)
    require(code == 0,
            f"failed to build {DEFAULT_IRC_LAB_IMAGE} from {dockerfile.relative_to(ROOT)}; "
            f"build it locally or set MIOPUNCH_IRC_LAB_IMAGE")
    return DEFAULT_IRC_LAB_IMAGE


def container_smoke(args, name, driver, output, *, build_cache=None):
    docker = shutil.which("docker")
    if not docker:
        raise RuntimeError("Docker is required to run the NAT, bootstrap, and IRC smoke labs")
    worker_override = None
    if name == "nat":
        worker_var, suite = "MIOPUNCH_NAT_TEST_BIN", "management_it"
        case_args = [item for case in L3_NAT_CASES for item in ("--case", case)]
        lab_args = ["/worker", "/evidence/nat", *case_args]
        mounts = []
        image = os.environ.get("MIOPUNCH_LAB_IMAGE", DEFAULT_LAB_IMAGE)
        timeout = NAT_LAB_TIMEOUT
    elif name == "bootstrap":
        worker_var, suite = "MIOPUNCH_BOOTSTRAP_TEST_BIN", "signaling_it"
        relay_override = os.environ.get("MIOPUNCH_IROH_RELAY_BIN")
        if relay_override:
            iroh_relay = executable(relay_override, "MIOPUNCH_IROH_RELAY_BIN must point to a QAD-capable iroh-relay")
        else:
            # The iroh-relay binary target requires its server feature.
            iroh_relay = cached_build_executables(
                args, output / "qad-build", "build",
                ["-p", "iroh-relay", "--features", "server", "--bin", "iroh-relay"],
                "bin", ("iroh-relay",), build_cache=build_cache)["iroh-relay"]
        mounts = ["--mount", f"type=bind,src={iroh_relay},target=/iroh-relay,readonly"]
        lab_args = ["/worker", "/iroh-relay", "/evidence/bootstrap", "positive"]
        image = os.environ.get("MIOPUNCH_LAB_IMAGE", DEFAULT_LAB_IMAGE)
        timeout = BOOTSTRAP_LAB_TIMEOUT
    elif name == "irc":
        worker_var, suite = "MIOPUNCH_IRC_TEST_BIN", "management_it"
        worker_override = os.environ.get(worker_var) or os.environ.get("MIOPUNCH_NAT_TEST_BIN")
        ergo_config = ROOT / "tests/fixtures/irc/ergo.yaml"
        require(ergo_config.is_file(), f"missing Ergo IRCd fixture config: {ergo_config}")
        mounts = ["--mount", f"type=bind,src={ergo_config.parent},target=/repo/tests/fixtures/irc,readonly"]
        lab_args = ["/worker", "/evidence/irc", "--config", "/repo/tests/fixtures/irc/ergo.yaml"]
        image = ensure_irc_lab_image(docker)
        timeout = IRC_LAB_TIMEOUT
    else:
        raise ValueError(f"unsupported container L3 driver: {name}")

    if worker_override is None:
        worker_override = os.environ.get(worker_var)
    if worker_override:
        worker = executable(worker_override, f"{worker_var} must point to an executable {suite} test worker")
    else:
        worker = cached_build_executables(
            args, output / f"{name}-build", "test",
            ["--no-run", "--features", "nat-lab-test-hooks", "--test", suite],
            "test", (suite,), build_cache=build_cache)[suite]
    mounts.extend([
        "--mount", f"type=bind,src={ROOT / 'scripts/labs'},target=/repo/scripts/labs,readonly",
        "--mount", f"type=bind,src={output},target=/evidence",
        "--mount", f"type=bind,src={worker},target=/worker,readonly",
    ])
    # The privileged lab runs as root; return its evidence to the receipt owner for rotation.
    runner = """owner=$1; shift; trap 'chown -R -- "$owner" /evidence' EXIT; python3 "$@" """
    environment = os.environ.copy()
    set_test_stack_defaults(environment)
    container_name = f"miopunch-verify-{name}-{os.getpid()}-{time.time_ns()}"
    try:
        return command([docker, "run", "--rm", "--name", container_name,
                        "--pull=never", "--privileged", "--network", "none",
                        "--env", f"RUST_TEST_STACK={environment['RUST_TEST_STACK']}",
                        "--env", f"RUST_MIN_STACK={environment['RUST_MIN_STACK']}",
                        *mounts, "--workdir", "/repo", image, "bash", "-c", runner,
                        "verify-lab", f"{os.getuid()}:{os.getgid()}",
                        f"/repo/{driver.relative_to(ROOT).as_posix()}", *lab_args],
                       timeout=timeout)
    except subprocess.TimeoutExpired:
        subprocess.run([docker, "rm", "--force", container_name],
                       cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        raise


def timed(name, run):
    started = time.monotonic()
    try:
        code = run()
        result = {"exit": code, "passed": code == 0}
    except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        print(f"{name}: {error}", file=sys.stderr)
        result = {"exit": 1, "passed": False, "error": str(error)}
    return {"name": name, **result, "seconds": round(time.monotonic() - started, 3)}


def step_evidence_metadata(name, driver_output):
    if name == "nat":
        meta = {"cases": list(L3_NAT_CASES)}
        results_path = driver_output / "nat/results.json"
        if results_path.is_file():
            meta["evidence"] = str(results_path)
            try:
                meta["completedCells"] = len(json.loads(results_path.read_text()))
            except ValueError:
                pass
        return meta
    if name == "bootstrap":
        evidence = driver_output / "bootstrap"
        return {"evidence": str(evidence)} if evidence.exists() else {}
    if name == "irc":
        result_path = driver_output / "irc/result.json"
        return {"evidence": str(result_path)} if result_path.is_file() else {}
    return {}


def l3(args):
    started = time.monotonic()
    with ExitStack() as active:
        output = allocate_receipt_directory(label="verify-l3", active=active)
        output.mkdir(exist_ok=True)
        build_cache = (threading.Lock(), {})

        def run_driver(name, driver):
            require(driver.is_file(), f"missing L3 {name} driver: {driver}")
            driver_output = output / name
            driver_output.mkdir(exist_ok=True)
            if name == "browser":
                return browser_e2e(args, driver, driver_output)
            return container_smoke(args, name, driver, driver_output, build_cache=build_cache)

        selected = [(name, driver) for name, driver in L3_DRIVERS.items() if args.only in (None, name)]
        with ThreadPoolExecutor(max_workers=max(1, len(selected))) as pool:
            futures = [(name, pool.submit(timed, name, lambda n=name, d=driver: run_driver(n, d)))
                       for name, driver in selected]
            steps = [future.result() | step_evidence_metadata(name, output / name)
                     for name, future in futures]
        code = next((step["exit"] for step in steps if not step["passed"]), 0)
        receipt = output / "receipt.json"
        report = {"layer": "l3", "exit": code, "seconds": round(time.monotonic() - started, 3),
                  "steps": steps, "receipt": str(receipt)}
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
    help_text = {"l1": "run Rust library and Node unit tests", "l2": "refresh WASM and run integration shards in parallel",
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
                            "MIOPUNCH_BOOTSTRAP_TEST_BIN, MIOPUNCH_IRC_TEST_BIN, or MIOPUNCH_IROH_RELAY_BIN (bootstrap QAD). "
                            "MIOPUNCH_LAB_IMAGE overrides the local miopunch-nat61-lab:bookworm image; "
                            "MIOPUNCH_IRC_LAB_IMAGE overrides the local miopunch45-irc-lab:ergo270 image.")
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
