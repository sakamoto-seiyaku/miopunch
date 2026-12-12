#!/usr/bin/env python3
"""Regression checks for the build preflight and independent owned cleanup."""
import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_native_client as build
from check_native_client import Runner
from test_browser_delivery import copy_build_scripts, copy_shared_inputs, digest, frozen_cli


class BuildPreflight(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="m112-preflight-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name) / "repo"
        copy_shared_inputs(self.root)
        copy_build_scripts(self.root)
        names = ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", "src/lib.rs",
                 "src/native_client.rs", "src/bin/miocube-client.rs",
                 "scripts/build_native_client.py", "scripts/cargo_cache.py", "scripts/pin_artifact.py",
                 "scripts/frozen_build.py", "scripts/linux-mold-linker.sh", "scripts/windows-lld-linker.sh",
                 "browser-probe/Cargo.toml",
                 "vendor/sdk/Cargo.toml", "vendor/sdk/build.rs", "vendor/sdk/src/lib.rs",
                 "vendor/sdk/data/protocol.bin"]
        self.expected = {}
        for name in names:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if not path.exists():
                path.write_bytes(b"# frozen fixture\n")
            self.expected[name] = digest(path.read_bytes())
        manifest = self.root / "Cargo.toml"
        manifest.write_text('[workspace]\nmembers = ["browser-probe"]\n')
        self.expected["Cargo.toml"] = digest(manifest.read_bytes())
        self.inputs = Path(self.temporary.name) / "inputs.json"
        self.output = Path(self.temporary.name) / "receipt"
        self.root_patch = patch.object(build, "ROOT", self.root)
        self.root_patch.start()
        self.addCleanup(self.root_patch.stop)

    def run_preflight(self):
        self.inputs.write_text(json.dumps(self.expected))
        args = ["build_native_client.py", "--platform", "linux", "--inputs", str(self.inputs),
                "--output", str(self.output), "--validate-only"]
        with patch.object(sys, "argv", args), patch.object(build.frozen_build, "cache_lease", side_effect=AssertionError("Cargo lease invoked")), \
                patch.object(build.subprocess, "check_output", return_value="rustc 1.98.1 test\n"), \
                contextlib.redirect_stdout(io.StringIO()) as stdout:
            build.main()
        return json.loads(stdout.getvalue())

    def test_complete_graph_validates_without_compiling_or_creating_receipt(self):
        self.assertEqual(build.input_paths(), self.expected.keys())
        self.assertFalse(self.run_preflight()["cargoInvoked"])
        self.assertFalse(self.output.exists())

    def test_omitted_sdk_source_or_asset_rejected_before_cargo(self):
        for name in ["src/lib.rs", "vendor/sdk/src/lib.rs", "vendor/sdk/data/protocol.bin", ".cargo/config.toml",
                     "browser-probe/Cargo.toml", "scripts/frozen_build.py", "scripts/linux-mold-linker.sh",
                     "scripts/windows-lld-linker.sh"]:
            digest = self.expected.pop(name)
            with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, "omits"):
                self.run_preflight()
            self.assertFalse(self.output.exists())
            self.expected[name] = digest

    def test_new_module_after_freeze_rejected_before_cargo(self):
        (self.root / "src/new_module.rs").write_text("// added after graph capture\n")
        with self.assertRaisesRegex(RuntimeError, "src/new_module.rs"):
            self.run_preflight()
        self.assertFalse(self.output.exists())

    def test_lock_drift_rejected_before_cargo(self):
        (self.root / "Cargo.lock").write_text("changed graph\n")
        with self.assertRaisesRegex(RuntimeError, "Cargo.lock"):
            self.run_preflight()
        self.assertFalse(self.output.exists())

    def frozen(self, **options):
        self.inputs.write_text(json.dumps(self.expected))
        return frozen_cli(self, "build_native_client", self.output, "--platform", "linux",
                          "--inputs", self.inputs, "--pin-library", **options)

    def test_linker_drift_rejected_before_cargo(self):
        for name in ("scripts/linux-mold-linker.sh", "scripts/windows-lld-linker.sh"):
            with self.subTest(name=name):
                path = self.root / name
                original = path.read_bytes()
                path.write_bytes(b"# changed linker\n")
                self.frozen(preflight_error=f"source precondition failed: {name}")
                path.write_bytes(original)

    def test_post_build_validation_failure(self):
        self.frozen(failure="validation", error="source precondition failed: Cargo.lock")

    def test_executable_pin_failure(self):
        self.frozen(failure="full:miocube-client", error="store budget exceeded")

    def test_sdk_pin_failure_after_executable_pin(self):
        report = self.frozen(failure="full:libmiocube_native.rlib", error="store budget exceeded")
        self.assertEqual(Path(report["pin"]).read_bytes(), b"native executable")

    def test_executable_readback_failure(self):
        self.frozen(failure="corrupt:miocube-client", error="pin checksum mismatch")

    def test_sdk_readback_failure(self):
        self.frozen(failure="corrupt:libmiocube_native.rlib", error="pin checksum mismatch")

    def test_lease_exit_failure(self):
        self.frozen(failure="lease", error="lease exit failed")

    def test_successful_build_pins_executable_and_requested_sdk(self):
        report = self.frozen()
        for pin, expected in ((report, b"native executable"), (report["sdkLibrary"], b"native SDK")):
            self.assertEqual(Path(pin["pin"]).read_bytes(), expected)
            self.assertEqual(pin["sha256"], digest(expected))


class CleanupIsolation(unittest.TestCase):
    def test_failed_scenario_and_local_stop_still_check_remote_and_publish_result(self):
        with tempfile.TemporaryDirectory(prefix="m112-cleanup-") as temporary:
            output = Path(temporary)
            state = output / "private-state"
            state.mkdir()
            invitation = output / "test-invite.json"
            invitation.write_text("private fixture")
            process = subprocess.Popen([sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE)
            self.addCleanup(lambda: process.kill() if process.poll() is None else None)
            stderr = (output / "stderr").open("w")

            class FailedHost:
                label = "owned-test-child"

                def stop(self):
                    raise RuntimeError("injected stop failure")

            host = FailedHost()
            host.process, host.stderr = process, stderr
            runner = Runner.__new__(Runner)
            runner.output, runner.hosts, runner.events = output, [host], []
            runner.remote_owned = True
            runner.remote_root = "C:/owned-fixture"
            runner.remote_binary = runner.remote_root + "/client.exe"
            calls = []

            def remote(script):
                calls.append(script)
                return '{"forced":0,"remaining":0}' if "ConvertTo-Json" in script else ""

            runner.remote = remote
            runner.local_only = True
            runner.deploy = lambda: None

            def fail_scenario(_remote):
                raise RuntimeError("injected scenario failure")

            runner.invalid_invitation = fail_scenario
            with self.assertRaisesRegex(RuntimeError, "scenario failure"):
                runner.run()
            report = json.loads((output / "result.json").read_text())
            self.assertFalse(report["passed"])
            results = report["cleanup"]
            self.assertIsNotNone(process.poll())
            process.stdin.close()
            self.assertEqual(len(calls), 2, "remote check and deployment removal must both run")
            self.assertTrue(any(entry.get("action") == "owned_process_check" for entry in results))
            self.assertTrue(any(entry.get("error") == "RuntimeError" for entry in results))
            self.assertFalse(invitation.exists())
            self.assertTrue(state.exists(), "private diagnosis state must be retained")

    def test_cleanup_never_touches_remote_directory_without_ownership(self):
        with tempfile.TemporaryDirectory(prefix="m112-cleanup-") as temporary:
            runner = Runner.__new__(Runner)
            runner.output, runner.hosts, runner.events = Path(temporary), [], []
            runner.remote_owned = False

            def remote(_script):
                raise AssertionError("unowned remote directory touched")

            runner.remote = remote
            self.assertEqual(runner.cleanup(), [])

    def test_remote_check_failure_does_not_skip_deployment_removal(self):
        with tempfile.TemporaryDirectory(prefix="m112-cleanup-") as temporary:
            runner = Runner.__new__(Runner)
            runner.output, runner.hosts, runner.events = Path(temporary), [], []
            runner.remote_owned, runner.remote_root, runner.remote_binary = True, "C:/owned", "C:/owned/client.exe"
            calls = []

            def remote(script):
                calls.append(script)
                if len(calls) == 1:
                    raise subprocess.CalledProcessError(1, "injected remote check")
                return ""

            runner.remote = remote
            results = runner.cleanup()
            self.assertEqual(len(calls), 2)
            self.assertEqual(results[0]["action"], "owned_process_check")
            self.assertEqual(results[0]["error"], "CalledProcessError")


if __name__ == "__main__":
    unittest.main()
