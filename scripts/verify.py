#!/usr/bin/env python3
"""Verify MioCube manifests, local tests, and cross-environment scenarios."""
import argparse
from collections import Counter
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

from build_browser_client import pin_verified_browser_package
from cargo_cache import (
    ROOT,
    GIB,
    allocate_receipt_directory,
    discover_rtc_probe_tests,
    ensure_worktree_allowed,
    host_test_packages,
    run_cargo,
    run_node_tests,
    run_with_deadline,
    temporary_pins,
)

ROOT_MANIFEST = "Cargo.toml"
NSH_MANIFEST = "platform/nsh-onboarding/Cargo.toml"
NATIVE_MANIFEST = "tools/native/Cargo.toml"
L1_VENDOR_PACKAGES = (
    "iroh", "iroh-relay", "netwatch", "noq", "noq-proto", "portmapper",
    "swarm-discovery", "p2panda-auth", "p2panda-net", "p2panda-sync",
)
DEFAULT_RUST_TEST_STACK = "16777216"
INTEGRATION_TIMEOUT = 600
REPLICA_TARGETS = {"admission_it", "management_it", "transport_it"}
NAT_LAB_TIMEOUT = 300
DEFAULT_LAB_IMAGE = "miopunch-nat61-lab:bookworm"
L3_NAT_CASES = ("nat3-auto", "fixed-auto", "fixed-blocked", "standby-retry", "random-auto",
                "restricted-fixed", "restricted-fixed-blocked")
HARNESS = ROOT / "browser-probe/harness"
L3_DRIVERS = {
    "browser": HARNESS / "client-onboarding.mjs",
    "nat": ROOT / "scripts/labs/check_member_fusion_nat.py",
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


def cargo_run(args, action, selection, *, label, output=None, test_args=(), timeout=None,
              executable_pins=None):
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
                     label=label, timeout=timeout, executable_pins=executable_pins)


def cargo_test(args, selection, label, *, threads=4, test_filter=None):
    test_args = [test_filter] if test_filter else []
    test_args.append(f"--test-threads={threads}")
    return cargo_run(args, "test", selection, label=label, test_args=test_args)


def l1(args, *, details=None):
    started = time.monotonic()
    passed, root = check_manifests()
    if not passed:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    selection = ["--lib"]
    libraries = host_test_packages(ROOT, libraries_only=True, manifest=root)
    for package in (*libraries, *L1_VENDOR_PACKAGES):
        selection.extend(["-p", package])
    rust = cargo_test(args, selection, "verify-l1", threads=8)
    nsh = cargo_test(args, ["--manifest-path", NSH_MANIFEST, "--lib"], "verify-l1-nsh", threads=8)
    nsh_pure = cargo_test(args, ["--manifest-path", NSH_MANIFEST, "--lib", "--no-default-features"],
                          "verify-l1-nsh-ui-pure", threads=8)
    with tempfile.TemporaryDirectory() as directory:
        node = run_node_tests(HARNESS, Path(directory))
    steps = (rust, nsh, nsh_pure, node["exit"])
    code = next((code for code in steps if code), 0)
    if details is None:
        details = {}
    details.update(passedSteps=steps.count(0), totalSteps=len(steps),
                   node={key: value for key, value in node.items() if key not in ("start", "finish")})
    print(json.dumps({"layer": "l1", "exit": code, **details, "seconds": round(time.monotonic() - started, 3)}))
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
    groups = {}
    for path in tests:
        # The default dev-dependency hooks do not include replica fault injection.
        features = []
        if path.stem in rtc_targets:
            features.append("rtc-probe")
        if path.stem in REPLICA_TARGETS:
            features.append("replica-test-hooks")
        groups.setdefault(tuple(features), []).append(path.stem)
    return groups


def integration_shards(suite, binary, output, cli):
    log = output / f"{suite}.list.log"
    listing = subprocess.run([binary, "--list"], cwd=ROOT, env=dict(os.environ, MIOCUBE_TEST_CLI=str(cli)),
                             capture_output=True, text=True, errors="replace")
    log.write_text(listing.stdout + listing.stderr)
    require(listing.returncode == 0, f"{suite} --list failed; see {log}")
    modules = {}
    for line in listing.stdout.splitlines():
        name, sep, kind = line.rpartition(": ")
        if sep and kind in ("test", "benchmark"):
            module, nested, _ = name.partition("::")
            modules.setdefault(module if nested else "<root>", []).append(name)
    require(modules, f"{suite} listed no tests; see {log}")
    return [(f"{suite}/{module}", binary, names, output / f"{suite}.{index}", cli)
            for index, (module, names) in enumerate(modules.items(), start=1)]


def run_shard(name, binary, tests, logs, cli):
    stdout, stderr = Path(f"{logs}.stdout.log"), Path(f"{logs}.stderr.log")
    # Exact names keep root tests and modules with similar names disjoint.
    argv = [binary, "--exact", "--test-threads=2", *tests]
    environment = dict(os.environ, MIOCUBE_TEST_CLI=str(cli))
    set_test_stack_defaults(environment)

    def run():
        with stdout.open("w") as out, stderr.open("w") as err:
            try:
                return run_with_deadline(argv, cwd=ROOT, env=environment, stdout=out, stderr=err,
                                         timeout=INTEGRATION_TIMEOUT)
            except subprocess.TimeoutExpired:
                print(f"{name} timed out after {INTEGRATION_TIMEOUT}s", file=err)
                return 124

    step = timed(name, run)
    if step["exit"] == 124:
        step["timeoutSeconds"] = INTEGRATION_TIMEOUT
    lines = stdout.read_text(errors="replace").splitlines() if stdout.is_file() else []
    # A successful process and aggregate summary cannot account for individual tests.
    reported = Counter()
    failed, ignored = [], []
    for line in lines:
        if not line.startswith("test "):
            continue
        test, _, status = line[5:].partition(" ... ")
        if status == "FAILED":
            failed.append(test)
        elif status == "ignored" or status.startswith("ignored, "):
            ignored.append(test)
        elif status != "ok":
            continue
        reported[test] += 1
    expected = Counter(tests)
    missing = list((expected - reported).elements())
    unexpected = list((reported - expected).elements())
    if failed or missing or unexpected:
        step.update(passed=False, exit=step["exit"] or 1)
    summary = next((line for line in reversed(lines) if line.startswith("test result: ")), "")
    return step | {"summary": summary, "failedTests": failed, "ignoredTests": ignored,
                   "missingTests": missing, "unexpectedTests": unexpected,
                   "stdout": str(stdout), "stderr": str(stderr)}


def l2(args):
    started = time.monotonic()
    if not check_manifests()[0]:
        return 1
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    groups = integration_suites(args.all_targets)
    require(groups, "No integration suites found in tests/")
    with ExitStack() as active:
        output = allocate_receipt_directory(label="verify-l2", active=active)
        output.mkdir(exist_ok=True)
        pins = active.enter_context(temporary_pins(output))

        steps = [timed("browser-wasm", lambda: browser_package(args, "--if-needed", output / "browser-wasm"))]
        binaries = []

        def build(label, suites, features):
            # Each feature graph emits its own CLI at the same mutable Cargo path.
            cli = pins / label / "miocube"
            selection = ["--no-run"]
            if features:
                selection.extend(["--features", ",".join(features)])
            for suite in suites:
                selection.extend(["--test", suite])
            workers = build_executables(args, output / label, "test", selection,
                                        "test", suites, pins / label, cli=cli)
            binaries.extend((suite, binary, cli) for suite, binary in workers.items())
            return 0

        labels = {"rtc-probe": "rtc", "replica-test-hooks": "replica"}
        for features, suites in groups.items():
            label = "-".join(labels[feature] for feature in features) or "regular"
            steps.append(timed(f"build-{label}", lambda: build(label, suites, features)))

        shards = []
        for suite, binary, cli in binaries:
            try:
                shards.extend(integration_shards(suite, binary, output, cli))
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
                status = step["summary"] if step["passed"] and step["summary"] else f"exit {step['exit']}"
                print(f"{step['name']}: {status} ({step['seconds']:.1f}s)", flush=True)
                if not step["passed"]:
                    for name in step["failedTests"]:
                        print(f"  FAILED: {name}")
                    for name in step["missingTests"]:
                        print(f"  MISSING: {name}")
                    for name in step["unexpectedTests"]:
                        print(f"  UNEXPECTED: {name}")
                    print(f"  Logs: {step['stdout']}, {step['stderr']}", flush=True)
            steps.extend(future.result() for future in futures)
        sweep_seconds = round(time.monotonic() - sweep_started, 3)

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


def build_executables(args, output, action, selection, kind, names, pins, *, cli=None):
    ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
    paths = {name: pins / name for name in names}
    destinations = {(kind, name): path for name, path in paths.items()}
    if cli is not None:
        # Match tests/support/cli.rs, not the separate miocube-cli workspace package.
        destinations["bin", "miocube-native"] = cli
    if cargo_run(args, action, selection, label=output.name, output=output,
                 executable_pins=destinations):
        raise RuntimeError(f"build for {', '.join(names)} failed; see {output / 'receipt.json'}")
    return paths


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

    def call(self, op, *, expect_error=None, tolerate_error=None, deadline=None, **fields):
        self.identifier += 1
        request = {"id": self.identifier, "op": op, **fields}
        self.process.stdin.write(json.dumps(request).encode() + b"\n")
        self.process.stdin.flush()
        if deadline is None:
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
        require(expect_error is None, f"{self.name} unexpectedly accepted {op}")
        return reply["result"]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait_file_task(status, task, owner, state='complete'):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        current = next((t for t in status()["tasks"] if t["id"] == task), None)
        if current and current["state"] == state:
            if state == "paused":
                return current
            require(current["receipt"] and not current["error"] and not current.get("can_check_saved"),
                    f"{owner} did not settle the saved receipt")
            return current["receipt"]
        if current and current["state"] in ("failed", "cancelled", "not_sent", "complete"):
            raise RuntimeError(f"{owner} failed the file transfer: {current['error']}")
        time.sleep(0.05)
    raise RuntimeError(f"{owner} did not reach {state}")


def browser_file_receipts(native, joiner, directory, config, peer, browser_id):
    inbox = directory / "inbox"
    inbox.mkdir()
    grant = native.call("service_rule", provider=peer, service="files",
                        rule={"members": False, "guests": True, "allowed": [browser_id], "denied": []})
    native.call("files_enable", directory=str(inbox))
    joiner("sync_services", peer)

    def sender():
        return joiner("file_status")

    def reopen(name, task, remove):
        joiner("reload")
        joiner("file_watch_original", name, remove)
        require(joiner("start", "start", config)["id"] == browser_id, "sender identity changed on reopen")
        joiner("sync_services", peer)
        matches = [t for t in sender()["tasks"] if t["id"] == task]
        require(len(matches) == 1 and matches[0]["direction"] == "send" and matches[0]["attempts"] == 1,
                "reopen lost or replayed the original send")
        return matches[0]

    def check_pending(task, status):
        row = joiner("file_settlement", task)
        require(status["state"] == "result_unconfirmed" and status.get("can_check_saved")
                and not status["receipt"] and row["state"] == "send" and row["commitPossible"]
                and not row["saved"] and row["reads"] == 0,
                "sender did not retain the last durable checkpoint for explicit checking")

    destinations = set()
    for case, phase in (("lookup", "prune checkpoint"), ("direct", "prune checkpoint"),
                        ("write", "persist receipt")):
        name = f"receipt-{case}.bin"
        payload = bytes(i % 251 for i in range(8192))
        joiner("file_make", name, len(payload))
        joiner("file_retain_source_handle", name)
        if case == "lookup":
            native.call("file_drop_reply", name=name, reply="hold_saved")
        else:
            joiner("file_fail_settlement", name, phase)
        task = joiner("file_send_source", peer, name)
        receipt = wait_file_task(lambda: native.call("files_status"), task, "native receiver")
        require(receipt["id"] == task and receipt["saved_name"] == name, "unexpected file receipt")
        if case == "lookup":
            check_pending(task, reopen(name, task, True))
            joiner("file_fail_settlement", name, phase)
            joiner("check_file_result", task)
        require(wait_file_task(sender, task, "browser sender") == receipt, "live save receipt changed")
        row = joiner("file_settlement", task)
        require(row["aborted"] and any(f"{task}: {phase} failed" in w for w in row["warnings"]),
                f"missing sender diagnostic for {phase}")
        if case == "lookup":
            require(row["reads"] == 0, "result check read the removed source")
        if case != "write":
            require(row["saved"] and row["state"] == "sent" and row["handle"] and row["receipt"] == receipt,
                    "prune failure did not leave an evictable terminal sender record")
        restored = reopen(name, task, case != "lookup")
        if case == "write":
            check_pending(task, restored)
            joiner("check_file_result", task)
            require(wait_file_task(sender, task, "explicit lookup") == receipt
                    and joiner("file_settlement", task)["reads"] == 0,
                    "explicit lookup changed the receipt or read the removed source")
            restored = reopen(name, task, False)
        row = joiner("file_settlement", task)
        require(restored["state"] == "complete" and restored["receipt"] == receipt
                and not restored["error"] and not restored.get("can_check_saved")
                and row["state"] == "sent" and row["receipt"] == receipt and row["saved"]
                and not row["handle"] and row["reads"] == 0,
                "reopen did not preserve the terminal receipt and prune the stale handle")
        destinations.add(name)
        require({path.name for path in inbox.iterdir()} == destinations and (inbox / name).read_bytes() == payload,
                "receiver did not save exactly one matching destination per send")
    return grant["revision"]


def browser_file_migration(native, browser, directory, config, relay_url, peer, browser_id, revision):
    def mover(op, *args, **expectation):
        return browser.call(op, actor="mover", args=args, **expectation)

    def target(op, *args):
        return browser.call(op, actor="target", args=args)

    mover("open")
    invitation = directory / "mover.txt"
    native.call("issue_precode", path=str(invitation), seconds=300, max_uses=1)
    source = mover("start", "join", config, invitation.read_text())
    require(mover("request_join", False) == "Complete", "file migration actor did not join A")
    node = source["id"]
    native.call("service_rule", provider=peer, service="files", previous=revision,
                rule={"members": False, "guests": True, "allowed": [browser_id, node], "denied": []})
    native.call("service_rule", provider=node, service="files",
                rule={"members": False, "guests": False, "allowed": [peer], "denied": []})
    mover("enable_files")
    mover("sync_services", peer)

    def status():
        return mover("file_status")

    path = directory / "saved-on-a.bin"
    path.write_bytes(bytes(range(256)) * 32)
    saved = native.call("file_send", address={"id": node, "addrs": [{"Relay": relay_url}]},
                        path=str(path))["task"]
    receipt = wait_file_task(status, saved, "A receiver")
    require(receipt == wait_file_task(lambda: native.call("files_status"), saved, "native sender"),
            "A did not acknowledge the saved destination")
    destination = mover("file_hash", path.name)
    require(destination == {"size": path.stat().st_size, "sha256": receipt["sha256"]},
            "A destination did not match the saved receipt")

    name = "paused-on-a.bin"
    native.call("file_cut_after", name=name, after=65536, permanent=True)
    mover("file_make", name, 8 * 1024 * 1024)
    paused = mover("file_send_source", peer, name)
    wait_file_task(status, paused, "A sender", "paused")

    target("open")
    network = target("start", "create", config)
    target("export_paper_recovery_card", True)
    target("acknowledge_recovery_saved")
    invite = target("precode_invitation", int(time.time()) + 300, 1)
    # A nonempty target distinguishes restoring B from merely clearing all history.
    history = "b1" * 16
    offer = {"id": history, "name": "b-history.bin", **destination}
    sent = {"state": "sent", "identity": {"offer": offer, "peer": network["id"], "attempts": 1},
            "receipt": {"id": history, "saved_name": offer["name"], **destination}, "resumed": 0}
    journal = {history: {"record": json.dumps(sent), "handle": None, "saved": True,
                         "cleared": False, "updated": 1}}
    genesis = network["genesis"]
    require(mover("file_journal", genesis, journal) == journal, "B history was not seeded")

    name = "settling-on-a.bin"
    mover("block_migration_commit", "switch", {"paused": paused, "delayed": name})
    mover("file_make", name, 8192)
    mover("file_retain_source_handle", name)
    delayed = mover("file_send_source", peer, name)
    mover("wait_file_settlement")
    before = status()
    rows = {task["id"]: task for task in before["tasks"]}
    require(before["enabled"] and set(rows) == {saved, paused, delayed}
            and rows[paused]["state"] == "paused" and rows[saved]["receipt"] == receipt
            and mover("file_settlement", delayed)["handle"], "missing A tasks before migration")

    mover("begin_network_migration", invite)
    aborted = mover("migration_abort_status")
    require(not aborted["progress"]["switched"] and aborted["files"] == before
            and aborted["reservation"] == "busy", "aborted switch lost A tasks or task control")
    switched = mover("migration_file_status")
    current = switched["files"]
    require(switched["progress"]["switched"] and switched["status"]["genesis"] == genesis
            and not current["enabled"] and len(current["tasks"]) == 1
            and current["tasks"][0]["id"] == history and current["tasks"][0]["state"] == "complete"
            and current["tasks"][0]["receipt"] == sent["receipt"], "wrong File scope at Switched")

    def check_target():
        for op, task in (("file_continue_source", paused), ("abandon_file", paused),
                         ("clear_file_partial", saved), ("check_file_result", delayed)):
            mover(op, task, expect_error="unknown_task")
        require(status() == current and mover("file_journal", genesis) == journal,
                "A work changed B history, controls or journal")
        require(mover("file_hash", path.name) == destination, "A saved file was lost during migration")

    check_target()
    mover("release_file_settlement")
    deadline = time.monotonic() + 10
    while mover("file_settlement", delayed)["handle"]:
        require(time.monotonic() < deadline, "A receipt continuation did not prune its own handle")
        time.sleep(0.05)
    old = mover("file_journal", source["genesis"])
    require(set(old) == {saved, delayed} and json.loads(old[delayed]["record"])["state"] == "sent"
            and json.loads(old[saved]["record"])["receipt"] == receipt,
            "delayed settlement or queued abandonment did not finish in A")
    check_target()
    mover("reload")
    reopened = mover("start", "start", config)
    require(reopened["id"] == node and reopened["genesis"] == genesis, "did not reopen B")
    check_target()


def browser_migration_rename(native, browser, directory, config, peer):
    def mover(op, *args):
        return browser.call(op, actor="renamer", args=args)

    def target(op, *args):
        return browser.call(op, actor="target", args=args)

    native.call("set_device_display_name", display_name="A-only peer")
    invitation = directory / "renamer.txt"
    native.call("issue_precode", path=str(invitation), seconds=300, max_uses=1)
    mover("open")
    source = mover("start", "join", config, invitation.read_text())
    node = source["id"]
    require(mover("request_join", False) == "Complete", "rename actor did not join A")
    mover("sync_services", peer)
    require(any(m["node"] == peer and m.get("display_name") == "A-only peer"
                for m in mover("state_snapshot")["status"]["members"]), "missing named peer on A")

    mover("set_device_display_name", "Laptop")
    destination = target("status")["genesis"]
    progress = mover("begin_network_migration", target("invitation"))
    request = progress["admission"]["request_id"]
    require(len(node) == 64 and len(request) == 32, "expected full node and request IDs")

    def check_contact(name):
        # Wait for a new exchange even after reopen, when B already has the name.
        require(target("serve_admission", False) == "AwaitingApproval", "expected manual contact on B")
        rows = target("state_snapshot")["pending_admissions"]
        require(len(rows) == 1 and rows[0]["applicant"] == node and rows[0]["request_id"] == request
                and rows[0].get("display_name") == name, f"expected one original request showing {name} on B")

    check_contact("Laptop")
    mover("set_device_display_name", "Studio")
    check_contact("Studio")
    mover("reload")
    reopened = mover("start", "start", config)
    progress = mover("migration_progress")
    require(reopened["id"] == node and reopened["genesis"] == source["genesis"]
            and reopened.get("display_name") == "Studio" and not progress["switched"]
            and progress["admission"]["request_id"] == request, "reopen lost the renamed attempt on A")
    check_contact("Studio")
    target("approve_admission", node, request)
    deadline = time.monotonic() + 30
    while not mover("migration_progress")["switched"]:
        require(time.monotonic() < deadline, "renamed browser did not switch to B")
        time.sleep(0.05)
    switched = mover("state_snapshot")["status"]
    require(switched["id"] == node and switched["genesis"] == destination
            and switched.get("display_name") == "Studio" and switched["admission_attempt"]["request_id"] == request,
            "switch to B lost the renamed identity or request")
    approvals = [row for row in target("admission_requests") if row["applicant"] == node]
    require(len(approvals) == 1 and approvals[0]["request"] == request and approvals[0]["approved"],
            "B did not approve exactly the original request")
    for status in (switched, target("state_snapshot")["status"]):
        members = status["members"]
        require([m.get("display_name") for m in members if m["node"] == node] == ["Studio"],
                "B did not retain the renamed member")
        require(all(m["node"] != peer and m.get("display_name") != "A-only peer" for m in members),
                "B exposed an A-only peer")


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
    status = joiner("state_snapshot")["status"]
    require(status["stage"] == "Complete" and status["authorization_saved"] and status["secret_saved"],
            "browser did not save its authorization and admission secret")

    peer = native_status["node"]
    require(json.loads(joiner("sync_services", peer))["saved_locally"] is True,
            "browser did not synchronize management and service state with native")
    require(json.loads(joiner("ping", peer))["reply"] == "PONG", "native product Ping did not return PONG")
    browser_address = {"id": browser_id, "addrs": [{"Relay": relay_url}]}
    require(native.call("ping", address=browser_address)["reply"] == "PONG",
            "browser did not answer an incoming member Ping")

    revision = browser_file_receipts(native, joiner, directory, config, peer, browser_id)
    browser_file_migration(native, browser, directory, config, relay_url, peer, browser_id, revision)
    browser_migration_rename(native, browser, directory, config, peer)

    member = joiner("state_snapshot")
    removal = native.call("genesis_propose", action="remove-member", target=browser_id)
    applied = native.call("device_execute", operation=removal["operation"]["id"])
    require(applied["effective_locally"] is True, "native administrator did not revoke the browser member")
    if joiner("state_snapshot")["status"]["stage"] != "Removed":
        # Background synchronization may receive the same signed removal first.
        joiner("check_membership_removal", peer,
               tolerate_error="current membership required to request a removal notice")
    # Subscribing after the commit must still return the applied change.
    removed = joiner("observe_state", member["cursor"])
    require(removed["cursor"] != member["cursor"] and removed["status"]["stage"] == "Removed",
            "browser did not publish the signed removal")
    joiner("ping", peer, expect_error="identity or admission rejected")

    def guest(op, *args, **expectation):
        return browser.call(op, actor="guest", args=args, **expectation)

    guest("open")
    ticket = directory / "guest.txt"
    native.call("guest_issue", provider=ready["address"], service="files", path=str(ticket), seconds=15)
    guest("start", "join_guest", config, ticket.read_text())
    redeemed = json.loads(guest("redeem_guest"))
    expires = redeemed["scope"]["expires"]
    active = guest("state_snapshot")
    require(active["status"]["stage"] == "GuestActive", "browser guest did not become active")
    guest("begin_observation", active["cursor"])
    # No writes or reads to drive expiry. Bound the wait by the signed deadline
    # plus two one-second service refresh ticks, not the command timeout.
    remaining = expires - time.time()
    require(remaining > 0, "guest expired before the observation started")
    expired = guest("finish_observation", deadline=time.monotonic() + remaining + 2)
    require(expired["cursor"] != active["cursor"] and expired["status"]["stage"] == "GuestExpired"
            and time.time() >= expires, "idle browser guest did not publish expiry at its deadline")

    guest("begin_observation", expired["cursor"])
    time.sleep(2.1)
    guest("close")
    # An unchanged tick that resolved the promise would mask cancellation here.
    guest("finish_observation", expect_error="browser node disconnected")
    guest("start", "start", config)
    reopened = guest("state_snapshot")
    require(reopened["cursor"] != expired["cursor"] and reopened["status"]["stage"] == "GuestExpired"
            and reopened["status"]["id"] == active["status"]["id"],
            "reopened guest did not start a fresh observation lease with current expiry")

    browser.call("open_file_host", actor="page")
    lifecycle = browser.call("page_lifecycle", actor="page", args=[json.loads(config)])
    require(lifecycle["id"] and lifecycle["id"] == lifecycle["acquired"] == lifecycle["reopened"],
            "second tab or same-page reopen changed the saved identity")
    # Lose the live page without explicit close, independently of the close test.
    require(browser.call("reopen_file_task_view", actor="page") == lifecycle["id"],
            "page loss did not release and restore the saved identity")
    cleanup = browser.call("close", actor="runner")["cleanup"]
    profiles = ("joiner", "mover", "target", "renamer", "guest", "page")
    require(cleanup == [{"actor": name, "closed": True} for name in profiles],
            "Chromium did not close all browser profiles")
    native.call("stop")
    return opened["browserVersion"]


def browser_e2e(args, driver, output, pins, package):
    chromium = chromium_path()
    binaries = build_executables(
        args, output / "browser-build", "build",
        ["--manifest-path", NATIVE_MANIFEST, "--features", "nat-lab-test-hooks",
         "--bin", "miocube-client", "--bin", "browser-probe-native"],
        "bin", ("miocube-client", "browser-probe-native"), pins,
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
            native_argv = [binaries["miocube-client"], "create", directory / "native", resources]
            browser_argv = ["node", driver, package, chromium, profile]
            with owned_process(native_argv, "native client") as native, \
                    owned_process(browser_argv, "Chromium harness") as browser:
                version = browser_admission(native, browser, directory, relay_url)
    print(f"Chromium {version}: native admission, management/service sync, bidirectional Ping, "
          "file receipts, file migration, revocation, guest expiry, same-page close/reopen and page loss passed",
          file=sys.stderr)
    return 0


def cached_build_executables(args, output, action, selection, kind, names, pins, build_cache=None):
    if build_cache is None:
        return build_executables(args, output, action, selection, kind, names, pins)
    lock, cache = build_cache
    key = (action, tuple(selection), kind, tuple(names))
    with lock:
        if key not in cache:
            cache[key] = build_executables(args, output, action, selection, kind, names, pins)
        return dict(cache[key])


def container_smoke(args, name, driver, output, pins, *, build_cache=None):
    docker = shutil.which("docker")
    if not docker:
        raise RuntimeError("Docker is required to run the NAT smoke lab")
    if name != "nat":
        raise ValueError(f"unsupported container L3 driver: {name}")

    image = os.environ.get("MIOCUBE_LAB_IMAGE", DEFAULT_LAB_IMAGE)
    environment = os.environ.copy()
    set_test_stack_defaults(environment)
    groups = (
        ("management_it", "MIOCUBE_NAT_TEST_BIN", "nat",
         tuple(case for case in L3_NAT_CASES if not case.startswith("restricted-"))),
        ("services_it", "MIOCUBE_NAT_SERVICES_TEST_BIN", "nat-restricted",
         tuple(case for case in L3_NAT_CASES if case.startswith("restricted-"))),
    )
    failed = 0
    for suite, worker_var, evidence, cases in groups:
        worker_override = os.environ.get(worker_var)
        if worker_override:
            worker = executable(worker_override, f"{worker_var} must point to an executable {suite} test worker")
        else:
            worker = cached_build_executables(
                args, output / f"{evidence}-build", "test",
                ["--no-run", "--features", "nat-lab-test-hooks", "--test", suite],
                "test", (suite,), pins, build_cache=build_cache)[suite]
        mounts = [
            "--mount", f"type=bind,src={ROOT / 'scripts/labs'},target=/repo/scripts/labs,readonly",
            "--mount", f"type=bind,src={output},target=/evidence",
            "--mount", f"type=bind,src={worker},target=/worker,readonly",
        ]
        case_args = [item for case in cases for item in ("--case", case)]
        runner = """owner=$1; shift; trap 'chown -R -- "$owner" /evidence' EXIT; python3 "$@" """
        container_name = f"miocube-verify-{evidence}-{os.getpid()}-{time.time_ns()}"
        try:
            code = command([docker, "run", "--rm", "--name", container_name,
                            "--pull=never", "--privileged", "--network", "none",
                            "--env", f"RUST_TEST_STACK={environment['RUST_TEST_STACK']}",
                            "--env", f"RUST_MIN_STACK={environment['RUST_MIN_STACK']}",
                            *mounts, "--workdir", "/repo", image, "bash", "-c", runner,
                            "verify-lab", f"{os.getuid()}:{os.getgid()}",
                            f"/repo/{driver.relative_to(ROOT).as_posix()}",
                            "/worker", f"/evidence/{evidence}", *case_args],
                           timeout=NAT_LAB_TIMEOUT)
        except subprocess.TimeoutExpired:
            subprocess.run([docker, "rm", "--force", container_name],
                           cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            raise
        if code and not failed:
            failed = code
    return failed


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
        results = [driver_output / name / "results.json" for name in ("nat", "nat-restricted")]
        if results[0].is_file():
            meta["evidence"] = str(results[0])
        if results[1].is_file():
            meta["restrictedEvidence"] = str(results[1])
        if any(path.is_file() for path in results):
            try:
                meta["completedCells"] = sum(
                    len(json.loads(path.read_text())) for path in results if path.is_file()
                )
            except ValueError:
                pass
        return meta
    return {}


def l3(args):
    started = time.monotonic()
    with ExitStack() as active:
        output = allocate_receipt_directory(label="verify-l3", active=active)
        output.mkdir(exist_ok=True)
        # Keep immutable links outside the NAT container's writable /evidence mount.
        pins = active.enter_context(temporary_pins(output))
        build_cache = (threading.Lock(), {})

        def run_driver(name, driver):
            driver_output = output / name
            details = {}

            def run():
                require(driver.is_file(), f"missing L3 {name} driver: {driver}")
                driver_output.mkdir(exist_ok=True)
                if name == "browser":
                    max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
                    package, identity = active.enter_context(pin_verified_browser_package(
                        ROOT / "browser-probe/pkg", pins, max_cache=max_cache))
                    details.update(identity)
                    return browser_e2e(args, driver, driver_output, pins / name, package)
                return container_smoke(args, name, driver, driver_output, pins / name, build_cache=build_cache)

            return timed(name, run) | details | step_evidence_metadata(name, driver_output)

        selected = [(name, driver) for name, driver in L3_DRIVERS.items() if args.only in (None, name)]
        with ThreadPoolExecutor(max_workers=max(1, len(selected))) as pool:
            futures = [pool.submit(run_driver, name, driver) for name, driver in selected]
            steps = [future.result() for future in futures]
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
                            "The Docker NAT lab builds its workers unless overridden by MIOCUBE_NAT_TEST_BIN or MIOCUBE_NAT_SERVICES_TEST_BIN. "
                            f"MIOCUBE_LAB_IMAGE overrides the local {DEFAULT_LAB_IMAGE} image.")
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
        results = []
        for name in (layers if args.action == "all" else (args.action,)):
            details = {}
            options = {"details": details} if name == "l1" else {}
            results.append(timed(name, lambda: layers[name](args, **options)) | details)
    passed = all(result["passed"] for result in results)
    print(json.dumps({"verify": args.action, "passed": passed, "layers": results,
                      "seconds": round(time.monotonic() - started, 3)}))
    return next((result["exit"] for result in results if not result["passed"]), 0)


if __name__ == "__main__":
    raise SystemExit(main())
