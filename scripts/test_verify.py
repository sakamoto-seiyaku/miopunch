#!/usr/bin/env python3
"""Regression checks for the verification driver."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stderr, redirect_stdout
import fcntl
import io
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_browser_client as builder
import cargo_cache as cache
import verify
from test_browser_delivery import browser_workspace, digest, generate, stamp_package
from test_cargo_cache import selected_packages, workspace_host_packages, write_node_fixture
from verify import ProcessPipe


PROJECT = verify.ROOT
STACK_CASES = (
    (None, None, "16777216", "16777216"),
    ("33554432", None, "33554432", "33554432"),
    ("1048576", None, "1048576", "1048576"),
    (None, "67108864", "16777216", "67108864"),
    ("33554432", "67108864", "33554432", "67108864"),
    ("33554432", "1048576", "33554432", "1048576"),
)


def script(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!{sys.executable} -S\n" + body)
    path.chmod(0o755)
    return path


class TestRunnerTests(unittest.TestCase):
    def args(self, jobs=None):
        return SimpleNamespace(jobs=jobs, max_cache_gib=None, allow_worktree_build=False,
                               all_targets=False)

    def run_l1(self, harness, expected, *, fail_package=None):
        selections = {}

        def run_cargo(command, target, *, label, **kwargs):
            self.assertEqual(command[:3], ["test", "--locked", "--offline"])
            selection = command[3:command.index("--")]
            self.assertNotIn(label, selections)
            selections[label] = selection
            return 101 if "--lib" in selection and fail_package in selected_packages(selection) else 0

        with patch.object(sys, "argv", ["verify.py", "l1"]), patch.dict(os.environ), \
                patch.object(verify, "ensure_worktree_allowed"), patch.object(verify, "run_cargo", run_cargo), \
                patch.object(verify, "HARNESS", harness), \
                redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
            self.assertEqual(verify.main(), expected, err.getvalue())
        workspace = selections.pop("verify-l1")
        vendors = {"iroh", "iroh-relay", "netwatch", "noq", "noq-proto", "portmapper",
                   "swarm-discovery", "p2panda-auth", "p2panda-net", "p2panda-sync"}
        libraries = workspace_host_packages() - {"miocube-native-tools"}
        self.assertCountEqual(selected_packages(workspace), libraries | vendors)
        self.assertIn("--lib", workspace)
        self.assertNotIn("--workspace", workspace)
        self.assertNotIn("--tests", workspace)
        nsh = ["--manifest-path", "platform/nsh-onboarding/Cargo.toml", "--lib"]
        self.assertEqual(selections, {"verify-l1-nsh": nsh, "verify-l1-nsh-ui-pure": [*nsh, "--no-default-features"]})
        report = json.loads(out.getvalue())
        self.assertEqual(report["passed"], expected == 0)
        layer, = report["layers"]
        self.assertEqual(layer["exit"], expected)
        self.assertEqual((layer["passedSteps"], layer["totalSteps"]), (3 if expected else 4, 4))
        return layer["node"]

    def test_l1_propagates_browser_library_failure_with_passing_node_tests(self):
        with TemporaryDirectory() as directory:
            harness = Path(directory) / "browser-probe/harness"
            write_node_fixture(harness)
            node = self.run_l1(harness, expected=101, fail_package="miocube-browser")
            self.assertEqual((node["exit"], node["passed"], node["failed"]), (0, 2, 0))

    def test_l1_runs_both_node_patterns_once_and_reports_per_file(self):
        for fail in (False, True):
            with self.subTest(fail=fail), TemporaryDirectory() as directory:
                harness = Path(directory) / "browser-probe/harness"
                write_node_fixture(harness, fail=fail)
                node = self.run_l1(harness, expected=int(fail))
                self.assertEqual(node["files"], {"test-prefix.mjs": "failed" if fail else "passed",
                                                 "z-suffix.test.mjs": "passed"})
                self.assertCountEqual((harness / "executed").read_text().splitlines(), node["files"])
                self.assertEqual((node["passed"], node["failed"]), (2 - int(fail), int(fail)))
                if fail:
                    failure, = node["failures"]
                    self.assertIn("test-prefix.mjs", failure["name"])
                    self.assertIn("prefix failure", failure["tail"])

    def test_l1_rejects_empty_node_inventory(self):
        with TemporaryDirectory() as directory:
            node = self.run_l1(Path(directory), expected=1)
            self.assertEqual(node["files"], {})
            self.assertIn("No Node unit tests found", node["error"])

    def test_cargo_paths_set_default_stack_and_respect_explicit_values(self):
        for value, minimum, expected_value, expected_minimum in STACK_CASES:
            for use_cargo_test in (False, True):
                with self.subTest(value=value, minimum=minimum, use_cargo_test=use_cargo_test), \
                        patch.dict(os.environ, {"OTHER_SETTING": "preserved"}, clear=True):
                    if value is not None:
                        os.environ["RUST_TEST_STACK"] = value
                    if minimum is not None:
                        os.environ["RUST_MIN_STACK"] = minimum
                    observed = []

                    def run_cargo(*args, **kwargs):
                        observed.append((dict(os.environ), args, kwargs))
                        return 0

                    with patch("verify.run_cargo", side_effect=run_cargo):
                        if use_cargo_test:
                            result = verify.cargo_test(self.args(), ["--lib"], "unit", threads=4)
                        else:
                            result = verify.cargo_run(self.args(), "test", ["--no-run", "--test", "management_it"],
                                                      label="replica")
                    self.assertEqual(result, 0)
                    environment, args, _ = observed[0]
                    self.assertEqual(environment["RUST_TEST_STACK"], expected_value)
                    self.assertEqual(environment["RUST_MIN_STACK"], expected_minimum)
                    self.assertEqual(environment["OTHER_SETTING"], "preserved")
                    self.assertEqual(args[0][0:3], ["test", "--locked", "--offline"])
                    self.assertIn("--test-threads=4" if use_cargo_test else "--no-run", args[0])

    def test_shard_passes_stack_and_preserves_its_test_selection(self):
        for value, minimum, expected_value, expected_minimum in STACK_CASES:
            with self.subTest(value=value, minimum=minimum), TemporaryDirectory() as directory, \
                    patch.dict(os.environ, {"OTHER_SETTING": "preserved"}, clear=True):
                if value is not None:
                    os.environ["RUST_TEST_STACK"] = value
                if minimum is not None:
                    os.environ["RUST_MIN_STACK"] = minimum
                worker = script(Path(directory) / "worker", """
import json, os, sys
print(json.dumps([sys.argv, dict(os.environ)]))
print("test module::test ... ok")
print("test result: ok. 1 passed")
""")
                result = verify.run_shard("suite/module", worker, ["module::test"],
                                          Path(directory) / "shard", worker)
                argv, environment = json.loads(Path(result["stdout"]).read_text().splitlines()[0])
                self.assertEqual(argv, [str(worker), "--exact", "--test-threads=2", "module::test"])
                self.assertEqual(environment["RUST_TEST_STACK"], expected_value)
                self.assertEqual(environment["RUST_MIN_STACK"], expected_minimum)
                self.assertEqual(environment["OTHER_SETTING"], "preserved")
                self.assertTrue(result["passed"])
                self.assertEqual(result["summary"], "test result: ok. 1 passed")

    def test_shard_timeout_kills_same_group_udp_listener(self):
        with TemporaryDirectory() as directory, patch.object(verify, "INTEGRATION_TIMEOUT", 1):
            root = Path(directory)
            worker = script(root / "worker", """
import os, socket, time
if os.fork() == 0:
    listener = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    listener.bind(("127.0.0.1", 0))
    print("READY", listener.getsockname()[1], flush=True)
time.sleep(10)
""")
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control, ThreadPoolExecutor(1) as pool:
                control.bind(("127.0.0.1", 0))
                control.settimeout(4)
                other = script(root / "other", f"""
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.sendto(b"ready", {control.getsockname()!r})
    assert sock.recv(32) == b"continue"
print("test other ... ok")
""")
                with patch.object(verify, "INTEGRATION_TIMEOUT", 6):
                    independent = pool.submit(verify.run_shard, "other", other, ["other"], root / "ok", other)
                    ready, address = control.recvfrom(32)
                    self.assertEqual(ready, b"ready")
                try:
                    result = verify.run_shard("slow", worker, ["slow"], root / "slow", worker)
                finally:
                    control.sendto(b"continue", address)
                self.assertTrue(independent.result()["passed"])
            self.assertEqual((result["exit"], result["timeoutSeconds"]), (124, 1))
            self.assertIn("timed out after 1s", Path(result["stderr"]).read_text())
            ready, port = Path(result["stdout"]).read_text().split()
            self.assertEqual(ready, "READY")
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as listener:
                listener.bind(("127.0.0.1", int(port)))


GRAPHS = ("regular", "rtc-probe", "replica-test-hooks", "replica-test-hooks,rtc-probe")
MIGRATION = "part_c::network_migration::process_death_at_each_durable_boundary_keeps_identity_progress_and_one_redemption"
RECOVERY = "part_b::management_recovery::process_exit_before_and_after_ordinary_binding_publication_reopens_fresh_rejoin"
ROTATION = "part_c::admission_rotation::receiver_switch_commit_before_material_publication_recovers_after_actual_exit"
EXPLORATION = "part_d::network_maintenance::a_full_neighbor_budget_still_explores_a_new_source_without_requiring_full_mesh"
OFFLINE = "part_c::offline_replica::process_exit_after_record_commit_replays_and_still_serves"
ORDINARY = "part_c::offline_replica::replica_provider_consumes_the_original_caller_remainder_without_a_fresh_wait"
IGNORED = "part_d::network_maintenance::losing_the_tcp_source_releases_a_round_waiting_for_peer_ready"


# Stand in for Cargo. The real runner owns the lease, reads this
# process's JSON lines, selects the requested outputs and creates immutable pins.
COMPILER = """
import json, os, shutil, sys
from pathlib import Path
args = sys.argv[1:]
target = Path(os.environ["CARGO_TARGET_DIR"])
features = args[args.index("--features") + 1].split(",") if "--features" in args else []
graph = ",".join(sorted(features)) or "regular"
targets = [(flag[2:], args[i+1]) for i, flag in enumerate(args) if flag in ("--test", "--bin")]
if args[0] == "test":
    assert "--no-run" in args and "--" not in args
    targets.append(("bin", "miocube-native"))
targets.append(("bin", "unrelated"))
for kind, name in targets:
    src = Path("fixtures") / name
    if not src.is_file():
        src = src.parent / graph / name
    path = target / name
    shutil.copy(src, path)
    print(json.dumps({"reason": "compiler-artifact", "fresh": True, "executable": str(path),
                      "target": {"kind": [kind], "name": name}}))
"""

WORKER = """
import json, os, subprocess, sys
cli = os.environ["MIOCUBE_TEST_CLI"]
identity = subprocess.check_output([cli], text=True).strip()
if identity != graph:
    sys.exit(31)
if sys.argv[1:] == ["--list"]:
    for name in inventory:
        print(name + ": test")
else:
    assert sys.argv[1:3] == ["--exact", "--test-threads=2"]
    print(json.dumps([graph, sys.argv, cli, identity]))
    for name in sys.argv[3:]:
        assert name in inventory
        if name != os.environ.get("SUPPRESS_RESULT"):
            print("test", name, "...", inventory[name])
    print("test result: ok")
"""

DOCKER = """
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
if args[0] == "rm":
    Path("removed.json").write_text(json.dumps(args))
    sys.exit(0)
mount = next(arg for arg in args if arg.endswith(",target=/worker,readonly"))
worker = mount.split("src=")[1].split(",")[0]
evidence = args[args.index("/worker") + 1]
Path(Path(evidence).name + ".json").write_text(json.dumps(args))
os.execv(worker, [worker, evidence])
"""


class VerificationTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.store = self.root / ".artifacts"
        self.target = self.root / "target"
        self.fixtures = self.root / "fixtures"
        self.enterContext(patch.dict(os.environ, {"PATH": str(self.root)}, clear=True))
        self.enterContext(patch.object(verify, "ROOT", self.root))
        self.enterContext(patch.object(cache, "ROOT", self.root))
        self.enterContext(patch.object(cache, "ARTIFACTS", self.store))

        def receipt(label, active):
            self.output = cache.allocate_receipt_directory(label, artifacts=self.store, active=active)
            return self.output

        self.enterContext(patch.object(verify, "allocate_receipt_directory", receipt))
        self.enterContext(patch.object(cache, "fast_disk_state",
                                       return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}))
        self.enterContext(patch.object(cache, "cargo_command",
                                       lambda args, target: [sys.executable, "-c", COMPILER, *args]))
        self.enterContext(patch.object(verify, "check_manifests", return_value=(True, {})))
        self.enterContext(patch.object(verify, "ensure_worktree_allowed"))
        self.pinned = []
        pin = cache.pin_artifact

        def pin_under_lock(source, destination, **kwargs):
            with (self.target / ".miocube-build.lock").open() as lock, self.assertRaises(BlockingIOError):
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = pin(source, destination, min_free=0, **kwargs)
            self.pinned.append(result)
            return result

        self.enterContext(patch.object(cache, "pin_artifact", pin_under_lock))
        script(self.root / "scripts/build_browser_client.py", 'import sys; assert sys.argv[1] == "--if-needed"')
        script(self.fixtures / "unrelated", "raise SystemExit(90)")
        for graph in (*GRAPHS, "nat-lab-test-hooks"):
            script(self.fixtures / graph / "miocube-native", f"print({graph!r})")
        self.enterContext(redirect_stdout(io.StringIO()))
        self.stderr = self.enterContext((self.root / "stderr").open("w+"))
        self.enterContext(redirect_stderr(self.stderr))

    def diagnostics(self):
        self.stderr.flush()
        return (self.root / "stderr").read_text()

    def run_layer(self, *args, expected=0):
        with patch.object(sys, "argv", ["verify.py", *args]):
            self.assertEqual(verify.main(), expected, self.diagnostics())
        receipt = self.output / "receipt.json"
        self.assertFalse(list(receipt.parent.glob("pins-*")))
        self.assertFalse(any(path.is_file() for path in self.store.glob("sha256/*/*")))
        report = json.loads(receipt.read_text())
        self.assertEqual(report["exit"], expected)
        return report["steps"]

    def add_suite(self, name, *, rtc=False):
        tests = self.root / "tests"
        tests.mkdir(exist_ok=True)
        (tests / f"{name}.rs").write_text("use crate::rtc_probe;" if rtc else "")
        for graph in GRAPHS:
            inventory = {"shared::one": "ok", "shared::two": "ok", "root": "ok"}
            if name == "management_it":
                inventory[ORDINARY] = "ok"
            if name == "transport_it":
                inventory[IGNORED] = "ignored, requires a disposable network namespace"
            if "rtc-probe" in graph:
                inventory["rtc::probe"] = "ok"
            if "replica-test-hooks" in graph:
                cases = {"management_it": [MIGRATION, RECOVERY, OFFLINE],
                         "admission_it": [ROTATION], "transport_it": [EXPLORATION]}
                inventory.update(dict.fromkeys(cases.get(name, []), "ok"))
            script(self.fixtures / graph / name, f"graph = {graph!r}\ninventory = {inventory!r}\n" + WORKER)

    def test_l2_lists_and_runs_the_same_workers_with_their_own_cli(self):
        suites = {
            "normal_it": ("regular", []),
            "rtc_it": ("rtc-probe", ["rtc::probe"]),
            "admission_it": ("replica-test-hooks", [ROTATION]),
            "management_it": ("replica-test-hooks", [ORDINARY, MIGRATION, RECOVERY, OFFLINE]),
            "transport_it": ("replica-test-hooks,rtc-probe", [IGNORED, "rtc::probe", EXPLORATION]),
        }
        for name in suites:
            self.add_suite(name, rtc=name in ("rtc_it", "transport_it"))
        os.environ["MIOCUBE_TEST_CLI"] = "stale"
        listing = verify.integration_shards
        planned = {}

        def replace_after_listing(suite, binary, output, cli):
            with (self.target / ".miocube-build.lock").open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            shards = listing(suite, binary, output, cli)
            for name, *_ in shards:
                self.assertNotIn(name, planned)
                planned[name] = (binary, cli)
            script(self.target / suite, "raise SystemExit(41)")
            script(self.target / "miocube-native", "raise SystemExit(42)")
            return shards

        with patch.object(verify, "integration_shards", replace_after_listing):
            steps = self.run_layer("l2", "--jobs", "2")
        self.assertEqual(os.environ["MIOCUBE_TEST_CLI"], "stale")
        self.assertCountEqual([path.name for path in self.pinned], [*suites, *(["miocube"] * len(GRAPHS))])
        shards = [step for step in steps if "stdout" in step]
        self.assertCountEqual([step["name"] for step in shards], planned)
        self.assertEqual([name for step in shards for name in step["ignoredTests"]], [IGNORED])
        executed = {suite: [] for suite in suites}
        for step in shards:
            suite, module = step["name"].split("/")
            graph, _ = suites[suite]
            self.assertEqual((step["exit"], step["summary"]), (0, "test result: ok"))
            worker, argv, cli, identity = json.loads(Path(step["stdout"]).read_text().splitlines()[0])
            self.assertEqual((worker, identity), (graph, graph))
            self.assertEqual(argv[1:3], ["--exact", "--test-threads=2"])
            for test in argv[3:]:
                self.assertEqual(module, test.split("::")[0] if "::" in test else "<root>")
                executed[suite].append(test)
            self.assertEqual((Path(argv[0]), Path(cli)), planned[step["name"]])
            self.assertIn(Path(argv[0]), self.pinned)
            self.assertIn(Path(cli), self.pinned)
            self.assertEqual(Path(cli).parent, Path(argv[0]).parent)
        for suite, (_, extra) in suites.items():
            expected = ["shared::one", "shared::two", "root", *extra]
            listing = (self.output / f"{suite}.list.log").read_text().splitlines()
            self.assertCountEqual(listing, [f"{test}: test" for test in expected])
            self.assertCountEqual(executed[suite], expected)

    def test_l2_rejects_successful_shard_missing_a_listed_result(self):
        self.add_suite("management_it")
        os.environ["SUPPRESS_RESULT"] = MIGRATION
        steps = self.run_layer("l2", expected=1)
        failure, = [step for step in steps if not step["passed"]]
        self.assertEqual(failure["name"], "management_it/part_c")
        self.assertEqual(failure["summary"], "test result: ok")
        self.assertEqual(failure["missingTests"], [MIGRATION])
        self.assertIn(MIGRATION, self.diagnostics())

    def test_l2_pin_failure_does_not_run_the_unpaired_worker(self):
        self.add_suite("normal_it")
        (self.fixtures / "regular/miocube-native").chmod(0o644)
        steps = self.run_layer("l2", expected=1)
        self.assertEqual([step["name"] for step in steps if not step["passed"]], ["build-regular"])
        self.assertIn("Cargo did not emit an executable for bin miocube-native", self.diagnostics())
        self.assertFalse(list(self.store.rglob("*.list.log")))

    def test_l2_worker_count_uses_headroom_unless_jobs_is_explicit(self):
        self.add_suite("normal_it")
        cases = ((None, None, 1), (1, None, 1), (5, None, 1), (6, None, 1),
                 (12, None, 2), (18, None, 3), (72, None, 4), (12, 1, 1), (12, 20, 20))
        for cpus, jobs, expected in cases:
            with self.subTest(cpus=cpus, jobs=jobs), patch.object(os, "cpu_count", return_value=cpus), \
                    patch("verify.ThreadPoolExecutor", wraps=verify.ThreadPoolExecutor) as pool:
                self.run_layer("l2", *(["--jobs", str(jobs)] if jobs else []))
                pool.assert_called_once_with(max_workers=expected)

    def prepare_l3(self, *, after_js=None):
        drivers = {name: self.root / path.relative_to(PROJECT) for name, path in verify.L3_DRIVERS.items()}
        for driver in drivers.values():
            driver.parent.mkdir(parents=True, exist_ok=True)
            driver.touch()
        self.enterContext(patch.object(verify, "L3_DRIVERS", drivers))
        self.bindgen = browser_workspace(self, self.root)
        self.pkg = self.root / "browser-probe/pkg"
        generate(self.pkg, builder.WASM_STEM)
        self.stamp = stamp_package(self.pkg, self.bindgen)
        self.stamp_sha = digest((self.pkg / ".stamp.json").read_bytes())
        script(self.root / "docker", DOCKER)
        for suite in ("management_it", "services_it"):
            script(self.fixtures / suite, f"""
from pathlib import Path
import sys
Path("{suite}.ran").write_text(sys.argv[0])
""")
        script(self.fixtures / "browser-probe-native", """
from pathlib import Path
import signal, sys
assert sys.argv[1:] == ["relay", "0"]
signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
Path("relay.ran").write_text(sys.argv[0])
print("RELAY 127.0.0.1:1234", flush=True)
signal.pause()
""")
        script(self.fixtures / "miocube-client", """
import sys
assert sys.argv[1] == "create"
print(sys.argv[0], flush=True)
sys.stdin.read()
""")
        script(self.root / "node", """
import os, sys
driver, package, chromium, profile = sys.argv[1:]
assert driver.endswith("client-onboarding.mjs")
os.execv(chromium, [chromium, package, profile])
""")
        chromium = script(self.root / "chromium", """
import json, sys
from pathlib import Path
executable, package, profile = sys.argv
pkg = Path(package)
entry = (pkg / "miocube_browser.js").read_text()
print(json.dumps(dict(executable=executable, package=package, profile=profile, entry=entry)), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    assert request["op"] == "load"
    files = {name: (pkg / name).read_bytes().hex() for name in request["files"]}
    print(json.dumps(dict(id=request["id"], ok=True, result=files)), flush=True)
""")
        os.environ["PLAYWRIGHT_CHROMIUM_EXECUTABLE"] = str(chromium)

        def admission(native, browser, directory, relay_url):
            self.assertEqual(relay_url, "http://127.0.0.1:1234/")
            startup = browser.json_message("startup")
            self.assertEqual(startup["executable"], str(chromium))
            self.assertEqual(Path(startup["profile"]), directory / "profiles")
            self.browser_pin = Path(startup["package"])
            self.assertTrue(self.browser_pin.is_relative_to(self.output))
            self.assertNotEqual(self.browser_pin.resolve(), self.pkg.resolve())
            self.assertEqual(digest((self.browser_pin / ".stamp.json").read_bytes()), self.stamp_sha)
            self.assertEqual(digest(startup["entry"].encode()), self.stamp["artifacts"]["miocube_browser.js"])
            self.assertIn(Path(native.receive("startup").decode()), self.pinned)
            self.assertIn(Path((self.root / "relay.ran").read_text()), self.pinned)
            if after_js:
                after_js()
            files = ["miocube_browser_bg.wasm", "snippets/sdk/src/storage.js"]
            loaded = browser.call("load", files=files)
            for name in files:
                self.assertEqual(digest(bytes.fromhex(loaded[name])), self.stamp["artifacts"][name])
            return "fixture"

        self.enterContext(patch.object(verify, "browser_admission", admission))

        def remove_after_build(*args, **kwargs):
            result = cache.run_cargo(*args, **kwargs)
            for _, name in kwargs["executable_pins"]:
                (self.target / name).unlink()
            return result

        self.enterContext(patch.object(verify, "run_cargo", remove_after_build))

    def assert_browser_receipt(self, step):
        self.assertFalse(self.browser_pin.exists())
        self.assertEqual(step["stampSHA256"], self.stamp_sha)
        for key in ("packageSHA256", "inputDigest", "profile", "features"):
            self.assertEqual(step[key], self.stamp[key])

    def test_l3_republish_between_js_and_wasm_keeps_original_package_and_receipt(self):
        def republish():
            with (self.target / ".miocube-build.lock").open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                staged = self.root / "staged"
                generate(staged, builder.WASM_STEM)
                (staged / "miocube_browser_bg.wasm").write_bytes(b"build B")
                (staged / "snippets/sdk/src/storage.js").write_bytes(b"// build B")
                stamp_package(staged, self.bindgen)
                builder.publish_package(staged, self.pkg)

        self.prepare_l3(after_js=republish)
        step, = self.run_layer("l3", "--only", "browser")
        self.assertEqual((self.pkg / "miocube_browser_bg.wasm").read_bytes(), b"build B")
        self.assert_browser_receipt(step)

    def test_l3_missing_stamped_snippet_prevents_launch(self):
        self.prepare_l3()
        (self.pkg / "snippets/sdk/src/storage.js").unlink()
        with patch.object(verify, "owned_process") as launch:
            step, = self.run_layer("l3", "--only", "browser", expected=1)
            launch.assert_not_called()
        self.assertIn("missing file: snippets/sdk/src/storage.js", step["error"])

    def test_l3_failed_browser_retires_pin_and_keeps_identity(self):
        def fail():
            raise RuntimeError("browser admission failed")

        self.prepare_l3(after_js=fail)
        step, = self.run_layer("l3", "--only", "browser", expected=1)
        self.assertEqual(step["error"], "browser admission failed")
        self.assert_browser_receipt(step)

    def test_l3_runs_selected_drivers_with_pinned_launch_and_mount_paths(self):
        self.prepare_l3()
        self.assertEqual(set(verify.L3_DRIVERS), {"browser", "nat"})
        for selected, expected in ((None, ["browser", "nat"]), ("browser", ["browser"]), ("nat", ["nat"])):
            with self.subTest(selected=selected):
                self.pinned.clear()
                steps = self.run_layer("l3", *(["--only", selected] if selected else []))
                self.assertEqual([step["name"] for step in steps], expected)
                self.assertTrue(all(step["passed"] for step in steps))
                names = []
                if "browser" in expected:
                    names.extend(["miocube-client", "browser-probe-native"])
                    self.assert_browser_receipt(steps[0])
                    self.assertFalse(list(self.output.glob("browser/browser-state-*")))
                if "nat" in expected:
                    names.extend(["management_it", "services_it"])
                    self.assertEqual(steps[-1]["cases"], list(verify.L3_NAT_CASES))
                    for suite in ("management_it", "services_it"):
                        worker = Path((self.root / f"{suite}.ran").read_text())
                        self.assertIn(worker, self.pinned)
                        self.assertFalse(worker.is_relative_to(self.output / "nat"))
                self.assertCountEqual([path.name for path in self.pinned], names)

    def test_container_smoke_selects_the_worker_and_passes_stack(self):
        self.prepare_l3()
        groups = (
            ("management_it", "nat", ("nat3-auto", "fixed-auto", "fixed-blocked",
                                      "standby-retry", "random-auto")),
            ("services_it", "nat-restricted", ("restricted-fixed", "restricted-fixed-blocked")),
        )
        self.assertEqual(tuple(case for _, _, cases in groups for case in cases), verify.L3_NAT_CASES)
        for value, minimum, expected_value, expected_minimum in STACK_CASES:
            with self.subTest(value=value, minimum=minimum), patch.dict(os.environ):
                if value is not None:
                    os.environ["RUST_TEST_STACK"] = value
                if minimum is not None:
                    os.environ["RUST_MIN_STACK"] = minimum
                self.run_layer("l3", "--only", "nat")
                for suite, evidence, cases in groups:
                    report = self.output / "nat" / f"{evidence}-build/receipt.json"
                    command = json.loads(report.read_text())["command"]
                    self.assertEqual(command[3:], ["test", "--locked", "--offline", "--no-run", "--features",
                                                   "nat-lab-test-hooks", "--test", suite])
                    argv = json.loads((self.root / f"{evidence}.json").read_text())
                    self.assertTrue(argv[argv.index("--name") + 1].startswith(f"miocube-verify-{evidence}-"))
                    self.assertIn(verify.DEFAULT_LAB_IMAGE, argv)
                    self.assertIn("--pull=never", argv)
                    env_args = [argv[index + 1] for index, value in enumerate(argv) if value == "--env"]
                    self.assertEqual(env_args, [f"RUST_TEST_STACK={expected_value}",
                                                f"RUST_MIN_STACK={expected_minimum}"])
                    worker = (self.root / f"{suite}.ran").read_text()
                    self.assertIn(f"type=bind,src={worker},target=/worker,readonly", argv)
                    expected_args = (["/worker", f"/evidence/{evidence}"]
                                     + [arg for case in cases for arg in ("--case", case)])
                    self.assertEqual(argv[-len(expected_args):], expected_args)
                    self.assertEqual(argv[-len(expected_args) - 1],
                                     f"/repo/{verify.L3_DRIVERS['nat'].relative_to(verify.ROOT).as_posix()}")

    def test_external_workers_take_precedence_without_building(self):
        self.prepare_l3()
        for var, name in (("MIOCUBE_NAT_TEST_BIN", "nat"), ("MIOCUBE_NAT_SERVICES_TEST_BIN", "nat-restricted")):
            worker = script(self.root / name, f"""
from pathlib import Path
import sys
assert sys.argv[1] == "/evidence/{name}"
Path("{name}.external").write_text(sys.argv[0])
""")
            os.environ[var] = str(worker)
        self.run_layer("l3", "--only", "nat")
        self.assertFalse(self.target.exists())
        for name in ("nat", "nat-restricted"):
            self.assertEqual((self.root / f"{name}.external").read_text(), str(self.root / name))

    def test_nat_timeout_removes_owned_container(self):
        self.prepare_l3()

        def timeout(argv, *, timeout):
            self.assertEqual(timeout, verify.NAT_LAB_TIMEOUT)
            self.container_name = argv[argv.index("--name") + 1]
            raise subprocess.TimeoutExpired(argv, timeout)

        with patch.object(verify, "command", timeout):
            self.run_layer("l3", "--only", "nat", expected=1)
        self.assertEqual(json.loads((self.root / "removed.json").read_text()),
                         ["rm", "--force", self.container_name])


class ProcessPipeTests(unittest.TestCase):
    def pipe(self, *messages):
        process = SimpleNamespace(stdin=io.BytesIO())
        pipe = ProcessPipe(process, "native client")
        pipe.pending.extend(b"".join(json.dumps(message).encode() + b"\n" for message in messages))
        return pipe

    def test_async_events_do_not_replace_command_reply(self):
        pipe = self.pipe(
            {"event": "unified-control-ready", "restricted": True},
            {"event": "unified-path-ready"},
            {"id": 1, "ok": True, "result": {"requests": []}},
        )
        self.assertEqual(pipe.call("requests"), {"requests": []})
        self.assertEqual(json.loads(pipe.process.stdin.getvalue()), {"id": 1, "op": "requests"})

    def test_reply_id_is_still_checked_after_an_event(self):
        pipe = self.pipe({"event": "unified-control-ready"}, {"id": 2, "ok": True, "result": {}})
        with self.assertRaisesRegex(RuntimeError, "wrong reply for requests"):
            pipe.call("requests")

    def test_unexpected_ready_or_reply_with_event_is_not_discarded(self):
        for message in ({"event": "ready"}, {"id": 2, "event": "diagnostic", "ok": True}):
            with self.subTest(message=message):
                pipe = self.pipe(message)
                with self.assertRaisesRegex(RuntimeError, "wrong reply for requests"):
                    pipe.call("requests")

    def test_events_do_not_extend_the_command_deadline(self):
        pipe = self.pipe({"event": "unified-control-ready"}, {"event": "unified-path-ready"})
        with patch("verify.time.monotonic", side_effect=[100, 100, 160]):
            with self.assertRaisesRegex(RuntimeError, "timed out during requests"):
                pipe.call("requests")


if __name__ == "__main__":
    unittest.main()
