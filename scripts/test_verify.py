#!/usr/bin/env python3
"""Regression checks for the verification driver."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify
from verify import ProcessPipe


STACK_CASES = (
    (None, None, "16777216", "16777216"),
    ("33554432", None, "33554432", "33554432"),
    ("1048576", None, "1048576", "1048576"),
    (None, "67108864", "16777216", "67108864"),
    ("33554432", "67108864", "33554432", "67108864"),
    ("33554432", "1048576", "33554432", "1048576"),
)


class TestRunnerTests(unittest.TestCase):
    def args(self, jobs=None):
        return SimpleNamespace(jobs=jobs, max_cache_gib=None, allow_worktree_build=False,
                               all_targets=False)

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
                            result = verify.cargo_run(self.args(), "test", ["--test", "management_it"],
                                                      label="replica", test_args=["offline_replica"])
                    self.assertEqual(result, 0)
                    environment, args, _ = observed[0]
                    self.assertEqual(environment["RUST_TEST_STACK"], expected_value)
                    self.assertEqual(environment["RUST_MIN_STACK"], expected_minimum)
                    self.assertEqual(environment["OTHER_SETTING"], "preserved")
                    self.assertEqual(args[0][0:3], ["test", "--locked", "--offline"])
                    self.assertIn("--test-threads=4" if use_cargo_test else "offline_replica", args[0])

    def test_shard_passes_stack_and_preserves_its_test_selection(self):
        for value, minimum, expected_value, expected_minimum in STACK_CASES:
            with self.subTest(value=value, minimum=minimum), TemporaryDirectory() as directory, \
                    patch.dict(os.environ, {"OTHER_SETTING": "preserved"}, clear=True):
                if value is not None:
                    os.environ["RUST_TEST_STACK"] = value
                if minimum is not None:
                    os.environ["RUST_MIN_STACK"] = minimum
                observed = []

                def run(argv, **kwargs):
                    observed.append((argv, kwargs["env"]))
                    kwargs["stdout"].write("test result: ok. 1 passed\n")
                    return SimpleNamespace(returncode=0)

                with patch("verify.subprocess.run", side_effect=run):
                    result = verify.run_shard("suite/module", "/worker", ["module::test"],
                                              Path(directory) / "shard")
                argv, environment = observed[0]
                self.assertEqual(argv, ["/worker", "--exact", "--test-threads=2", "module::test"])
                self.assertEqual(environment["RUST_TEST_STACK"], expected_value)
                self.assertEqual(environment["RUST_MIN_STACK"], expected_minimum)
                self.assertEqual(environment["OTHER_SETTING"], "preserved")
                self.assertTrue(result["passed"])
                self.assertEqual(result["summary"], "test result: ok. 1 passed")

    def test_l2_worker_count_uses_headroom_unless_jobs_is_explicit(self):
        cases = ((None, None, 1), (1, None, 1), (5, None, 1), (6, None, 1),
                 (12, None, 2), (18, None, 3), (72, None, 4), (12, 1, 1), (12, 20, 20))
        for cpus, jobs, expected in cases:
            with self.subTest(cpus=cpus, jobs=jobs), TemporaryDirectory() as directory, \
                    patch("verify.os.cpu_count", return_value=cpus), \
                    patch("verify.check_manifests", return_value=(True, {})), \
                    patch("verify.ensure_worktree_allowed"), \
                    patch("verify.integration_suites", return_value=(["--test", "suite"], [])), \
                    patch("verify.allocate_receipt_directory", return_value=Path(directory) / "receipt"), \
                    patch("verify.browser_package", return_value=0), \
                    patch("verify.build_executables", return_value={}), \
                    patch("verify.cargo_run", return_value=0), \
                    patch("verify.ThreadPoolExecutor") as pool, redirect_stdout(io.StringIO()):
                self.assertEqual(verify.l2(self.args(jobs)), 0)
                pool.assert_called_once_with(max_workers=expected)

    def test_container_smoke_selects_the_worker_and_passes_stack(self):
        name = "nat"
        groups = (
            ("management_it", "nat", ("nat3-auto", "fixed-auto", "fixed-blocked",
                                      "standby-retry", "random-auto")),
            ("services_it", "nat-restricted", ("restricted-fixed", "restricted-fixed-blocked")),
        )
        self.assertEqual(tuple(case for _, _, cases in groups for case in cases), verify.L3_NAT_CASES)
        for value, minimum, expected_value, expected_minimum in STACK_CASES:
            with self.subTest(value=value, minimum=minimum), patch.dict(os.environ, {}, clear=True):
                if value is not None:
                    os.environ["RUST_TEST_STACK"] = value
                if minimum is not None:
                    os.environ["RUST_MIN_STACK"] = minimum
                builds = []

                def build(args, output, action, selection, kind, names):
                    builds.append((action, selection, kind, names))
                    return {target: Path("/worker-bin") / target for target in names}

                with patch("verify.shutil.which", return_value="/usr/bin/docker"), \
                        patch("verify.build_executables", side_effect=build), \
                        patch("verify.command", return_value=0) as command:
                    self.assertEqual(verify.container_smoke(self.args(), name, verify.L3_DRIVERS[name],
                                                            Path("/receipt")), 0)
                self.assertEqual(builds, [
                    ("test", ["--no-run", "--features", "nat-lab-test-hooks", "--test", suite],
                     "test", (suite,))
                    for suite, _, _ in groups
                ])
                self.assertEqual(command.call_count, len(groups))
                for call, (suite, evidence, cases) in zip(command.call_args_list, groups):
                    argv = call.args[0]
                    self.assertTrue(argv[argv.index("--name") + 1].startswith(f"miocube-verify-{evidence}-"))
                    self.assertIn(verify.DEFAULT_LAB_IMAGE, argv)
                    self.assertIn("--pull=never", argv)
                    env_args = [argv[index + 1] for index, value in enumerate(argv) if value == "--env"]
                    self.assertEqual(env_args, [f"RUST_TEST_STACK={expected_value}",
                                                f"RUST_MIN_STACK={expected_minimum}"])
                    self.assertIn(f"type=bind,src=/worker-bin/{suite},target=/worker,readonly", argv)
                    expected_args = (["/worker", f"/evidence/{evidence}"]
                                     + [arg for case in cases for arg in ("--case", case)])
                    self.assertEqual(argv[-len(expected_args):], expected_args)
                    self.assertEqual(argv[-len(expected_args) - 1],
                                     f"/repo/{verify.L3_DRIVERS[name].relative_to(verify.ROOT).as_posix()}")

    def test_l3_runs_selected_active_drivers_and_records_results(self):
        self.assertEqual(set(verify.L3_DRIVERS), {"browser", "nat"})
        for selected, expected in ((None, ("browser", "nat")), ("browser", ("browser",)),
                                   ("nat", ("nat",))):
            with self.subTest(selected=selected), TemporaryDirectory() as directory:
                output = Path(directory) / "receipt"
                args = self.args()
                args.only = selected
                drivers = set(verify.L3_DRIVERS.values())
                with patch("verify.allocate_receipt_directory", return_value=output), \
                        patch.object(Path, "is_file", lambda path: path in drivers), \
                        patch("verify.browser_e2e", return_value=0) as browser, \
                        patch("verify.container_smoke", return_value=0) as container, \
                        redirect_stdout(io.StringIO()):
                    self.assertEqual(verify.l3(args), 0)
                report = json.loads((output / "receipt.json").read_text())
                self.assertEqual([step["name"] for step in report["steps"]], list(expected))
                self.assertTrue(all(step["passed"] for step in report["steps"]))
                if "browser" in expected:
                    browser.assert_called_once_with(args, verify.L3_DRIVERS["browser"], output / "browser")
                else:
                    browser.assert_not_called()
                if "nat" in expected:
                    container.assert_called_once()
                    call = container.call_args
                    self.assertEqual(call.args, (args, "nat", verify.L3_DRIVERS["nat"], output / "nat"))
                    self.assertIn("build_cache", call.kwargs)
                    nat_step = next(step for step in report["steps"] if step["name"] == "nat")
                    self.assertEqual(nat_step["cases"], list(verify.L3_NAT_CASES))
                else:
                    container.assert_not_called()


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
