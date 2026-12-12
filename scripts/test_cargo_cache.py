#!/usr/bin/env python3
"""Cache isolation and cleanup regressions; no Cargo compilation."""
from contextlib import redirect_stderr, redirect_stdout
import fcntl
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Barrier
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cargo_cache as cache


class CargoCacheTests(unittest.TestCase):
    def test_per_case_target_requires_an_explicit_isolation_reason(self):
        root = Path('/tmp/owned-project')
        self.assertEqual(cache.target_directory(root), root / 'target')
        with self.assertRaises(cache.CacheError):
            cache.target_directory(root, '/tmp/new-target-for-each-case')
        self.assertEqual(cache.target_directory(root, '/tmp/isolated-target', 'different source projection'),
                         Path('/tmp/isolated-target'))

    def test_profile_and_incremental_overrides_cannot_silently_split_the_cache(self):
        for environment in ({'CARGO_PROFILE_DEV_DEBUG': '2'}, {'CARGO_PROFILE_TEST_DEBUG': '0'},
                            {'CARGO_INCREMENTAL': '0'}):
            with self.subTest(environment=environment), self.assertRaises(cache.CacheError):
                cache.build_environment(Path('/tmp/shared'), environment)
        self.assertEqual(cache.build_environment(Path('/tmp/shared'), {})['CARGO_INCREMENTAL'], '1')

    def test_environment_compiler_flags_cannot_silently_split_the_cache(self):
        for name in ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'RUSTC_WRAPPER',
                     'RUSTC_WORKSPACE_WRAPPER', 'CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS'):
            with self.subTest(name=name), self.assertRaises(cache.CacheError):
                cache.build_environment(Path('/tmp/shared'), {name: 'different compiler input'})
        cache.build_environment(Path('/tmp/shared'), {'RUSTFLAGS': ''})

    def test_low_disk_or_oversized_cache_refuses_before_compilation(self):
        self.assertEqual(cache.MAX_CACHE, 150 * cache.GIB)
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, clear=True):
            for state in ({'freeBytes': 1, 'cacheBytes': 0},
                          {'freeBytes': cache.MIN_FREE, 'cacheBytes': cache.MAX_CACHE + 1}):
                entered = False
                with patch.object(cache, 'disk_state', return_value=state), self.assertRaises(cache.CacheError):
                    with cache.cache_lease(Path(directory)):
                        entered = True
                self.assertFalse(entered)

    def test_lease_accepts_run_limit_and_prefers_explicit_limit(self):
        state = {'freeBytes': cache.MIN_FREE, 'cacheBytes': 150 * cache.GIB}
        with tempfile.TemporaryDirectory() as directory, \
                patch.dict(os.environ, clear=True), \
                patch.object(cache, 'fast_disk_state', return_value=state):
            target = Path(directory)
            with cache.cache_lease(target) as before:
                self.assertEqual(before, state)
            os.environ['MIOCUBE_MAX_CACHE_GIB'] = '160'
            state['cacheBytes'] = 160 * cache.GIB
            with cache.cache_lease(target) as before:
                self.assertEqual(before, state)
            with self.assertRaisesRegex(cache.CacheError, 'limit is 96.00 GiB'):
                with cache.cache_lease(target, max_cache=96 * cache.GIB):
                    self.fail('explicit limit must take precedence')

    def test_disk_state_counts_the_shared_cache_through_a_worktree_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shared = root / 'shared'
            shared.mkdir()
            (shared / 'compiled').write_bytes(b'a' * 131072)
            target = root / 'target'
            target.symlink_to(shared, target_is_directory=True)
            self.assertEqual(cache.disk_state(target)['cacheBytes'], cache.disk_state(shared)['cacheBytes'])

    def test_incremental_cleanup_preserves_compiled_artifacts_and_external_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            incremental = target / 'debug/incremental'
            incremental.mkdir(parents=True)
            (incremental / 'scratch').write_text('regenerable IR')
            artifact = target / 'debug/owned-sdk'
            artifact.write_text('retained compiled SDK')
            external = root / 'retained'
            external.mkdir()
            (external / 'proof').write_text('retained evidence')
            cross = target / 'wasm32-unknown-unknown/debug'
            cross.mkdir(parents=True)
            (cross / 'incremental').symlink_to(external, target_is_directory=True)
            with patch.object(cache, 'active_compilers', return_value=[]):
                report = cache.cleanup_incremental(target, root)
            self.assertFalse(incremental.exists())
            self.assertEqual(artifact.read_text(), 'retained compiled SDK')
            self.assertEqual((external / 'proof').read_text(), 'retained evidence')
            self.assertEqual(len(report['removedIncrementalCaches']), 1)

    def test_test_filter_does_not_receive_cargo_json_flag(self):
        target = Path('/tmp/shared')
        command = cache.cargo_command(['test', '--lib', '--', '--exact', 'one_test'], target)
        self.assertLess(command.index('--message-format=json'), command.index('--'))
        with self.assertRaises(cache.CacheError):
            cache.cargo_command(['build', '--target-dir=/tmp/clone'], target)

    def test_fetch_keeps_targets_without_a_compiler_message_format(self):
        target = Path('/tmp/shared')
        args = ['fetch', '--locked', '--manifest-path', 'platform/nsh-onboarding/Cargo.toml',
                '--target', 'x86_64-unknown-linux-gnu', '--target', 'wasm32-unknown-unknown']
        self.assertEqual(cache.cargo_command(args, target), ['rtk', 'proxy', 'cargo', *args])

    def test_incremental_cleanup_does_not_follow_symlinked_profile_ancestors(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            target.mkdir()
            for profile in (target / 'debug', target / 'wasm32-unknown-unknown/debug'):
                with self.subTest(profile=profile):
                    external = root / ('retained-' + profile.parent.name)
                    incremental = external / 'incremental'
                    incremental.mkdir(parents=True)
                    proof = incremental / 'proof'
                    proof.write_text('retained external evidence')
                    profile.parent.mkdir(parents=True, exist_ok=True)
                    profile.symlink_to(external, target_is_directory=True)
                    with patch.object(cache, 'active_compilers', return_value=[]):
                        report = cache.cleanup_incremental(target, root)
                    self.assertEqual(report['removedIncrementalCaches'], [])
                    self.assertEqual(proof.read_text(), 'retained external evidence')
                    profile.unlink()

    def test_prune_retains_newest_versions_and_recent_fingerprints(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            deps = target / 'debug/deps'
            fp = target / 'debug/.fingerprint/libfoo-keepold'
            deps.mkdir(parents=True)
            fp.mkdir(parents=True)
            (fp / 'invoked.timestamp').write_text('recent')
            protected = deps / 'libfoo-keepold.rlib'
            protected.write_bytes(b'protected')
            os.utime(protected, (100, 100))
            for idx in range(4):
                lib = deps / f'libfoo-v{idx}.rlib'
                lib.write_bytes(b'x')
                os.utime(lib, (1000 + idx, 1000 + idx))
                exe = deps / f'mytest-v{idx}'
                exe.write_bytes(b'e')
                exe.chmod(0o755)
                os.utime(exe, (2000 + idx, 2000 + idx))
            with patch.object(cache, 'active_compilers', return_value=[]):
                report = cache.prune_stale_outputs(target, root, keep_versions=2)
            self.assertGreaterEqual(report['removedFiles'], 4)
            self.assertTrue(protected.exists())
            self.assertFalse((deps / 'libfoo-v0.rlib').exists())
            self.assertFalse((deps / 'libfoo-v1.rlib').exists())
            self.assertTrue((deps / 'libfoo-v2.rlib').exists())
            self.assertTrue((deps / 'libfoo-v3.rlib').exists())
            self.assertFalse((deps / 'mytest-v0').exists())
            self.assertTrue((deps / 'mytest-v3').exists())

    def test_rotating_receipts_keep_at_most_three_directories(self):
        with tempfile.TemporaryDirectory() as directory:
            artifacts = Path(directory) / '.artifacts'
            created = []
            for idx in range(5):
                slot = cache.allocate_receipt_directory(f'check-{idx}', artifacts=artifacts, keep=3)
                slot.mkdir(parents=True, exist_ok=False)
                (slot / 'receipt.json').write_text('{}')
                os.utime(slot, (3000 + idx, 3000 + idx))
                created.append(slot.name)
            cache.prune_receipts(artifacts=artifacts, keep=3)
            remaining = sorted(p.name for p in (artifacts / 'receipts').iterdir())
            self.assertEqual(remaining, sorted(created[-3:]))

    def test_bound_profile_executables_protects_current_batch_outputs(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / 'target'
            deps = target / 'debug/deps'
            deps.mkdir(parents=True)
            batch = []
            for idx in range(5):
                exe = deps / f'suite-{idx}'
                exe.write_bytes(b'bin')
                exe.chmod(0o755)
                os.utime(exe, (1000 + idx, 1000 + idx))
                if idx < 4:
                    batch.append(exe)
            stale = deps / 'suite-older'
            stale.write_bytes(b'old')
            stale.chmod(0o755)
            os.utime(stale, (500, 500))
            cache.bound_profile_executables(target, keep_versions=3, protected_paths=batch)
            for exe in batch:
                self.assertTrue(exe.exists())
            self.assertFalse(stale.exists())

    def test_quick_arguments_target_narrow_scopes_and_reject_workspace(self):
        parser = argparse_quick = cache.argparse.Namespace(
            nsh=False, win=False, wasm=False, package=None, features=None, extra=[]
        )
        self.assertEqual(cache.quick_arguments(parser), ['check', '--locked', '--offline', '--lib'])
        argparse_quick.nsh = True
        self.assertIn('platform/nsh-onboarding/Cargo.toml', cache.quick_arguments(argparse_quick))
        argparse_quick.nsh, argparse_quick.win = False, True
        self.assertIn('x86_64-pc-windows-gnu', cache.quick_arguments(argparse_quick))
        argparse_quick.win, argparse_quick.extra = False, ['--workspace']
        with self.assertRaises(cache.CacheError):
            cache.quick_arguments(argparse_quick)

    def test_linked_worktree_is_blocked_unless_explicitly_allowed(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, clear=True):
            root = Path(directory)
            (root / '.git').write_text('gitdir: /main/.git/worktrees/branch\n')
            self.assertTrue(cache.is_linked_worktree(root))
            with self.assertRaises(cache.CacheError):
                cache.ensure_worktree_allowed(root=root, allow_worktree=False)
            cache.ensure_worktree_allowed(root=root, allow_worktree=True)
            with patch.dict(os.environ, {'MIOCUBE_ALLOW_WORKTREE_BUILD': '1'}):
                cache.ensure_worktree_allowed(root=root, allow_worktree=False)

            primary = root / 'primary'
            (primary / '.git').mkdir(parents=True)
            self.assertFalse(cache.is_linked_worktree(primary))
            cache.ensure_worktree_allowed(root=primary, allow_worktree=False)

    def test_summarize_failure_tail_extracts_compiler_and_test_failures(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            err = root / 'cargo.stderr.log'
            jsonl = root / 'cargo.jsonl'
            err.write_text('error: could not compile `demo`\n')
            jsonl.write_text(
                '{"reason":"compiler-message","message":{"level":"error","rendered":"error[E0425]: cannot find value `x`"}}\n'
            )
            summary = cache.summarize_failure_tail(err, jsonl)
            self.assertIn('E0425', summary)
            self.assertIn('could not compile', summary)

    def test_gate_steps_scope_rtc_probe_only_to_matching_tests_and_tools(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'tests').mkdir()
            (root / 'tests/alpha_plain.rs').write_text('fn plain() {}\n')
            (root / 'tests/beta_rtc.rs').write_text('#![cfg(feature = "rtc-probe")]\n')
            (root / 'tests/gamma_helper.rs').write_text('use crate::rtc_probe;\n')
            self.assertEqual(cache.discover_rtc_probe_tests(root), ['beta_rtc', 'gamma_helper'])
            steps = dict(cache.gate_steps(with_windows=True, root=root))
            self.assertIn('--tests', steps['workspace'])
            self.assertIn('--profile', steps['rtc-probe'])
            self.assertIn('--lib', steps['rtc-probe'])
            self.assertIn('beta_rtc', steps['rtc-probe'])
            self.assertIn('gamma_helper', steps['rtc-probe'])
            self.assertNotIn('alpha_plain', steps['rtc-probe'])
            self.assertIn('miocube-native', steps['rtc-probe'])
            self.assertIn('miocube-native-tools', steps['rtc-probe-tools'])
            self.assertIn('miocube-native', steps['windows-lib-tests'])
            self.assertIn('windows-nsh', steps)
            self.assertIn('windows-share-shell', steps)

    def test_fast_disk_state_reuses_recent_stamp_and_invalidates_on_dirty(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / 'target'
            target.mkdir()
            (target / 'blob').write_bytes(b'x' * 4096)
            first = cache.disk_state(target)
            with patch.object(cache, 'directory_bytes', side_effect=AssertionError('must not re-walk when fresh')):
                second = cache.fast_disk_state(target, ttl_seconds=60.0)
            self.assertEqual(second['cacheBytes'], first['cacheBytes'])
            self.assertTrue(second.get('cached'))
            cache._invalidate_cache_size_stamp(target)
            third = cache.fast_disk_state(target, ttl_seconds=60.0)
            self.assertFalse(third.get('cached', False))
            self.assertEqual(third['cacheBytes'], first['cacheBytes'])


class FastTestTests(unittest.TestCase):
    def run_fast(self, *args, nextest=True, build_errors=(), test_errors=(), barrier=None):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        output = Path(temporary.name)
        target = output / "target"
        calls = []

        def run(command, *, cwd, env, stdout, stderr):
            name, phase, _ = Path(stdout.name).name.split(".")
            calls.append((name, phase))
            with (target / ".miocube-build.lock").open("a") as lock:
                if phase == "build":
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if name in build_errors:
                        stderr.write(f"error: cannot compile {name}\n")
                        return subprocess.CompletedProcess(command, 101)
                    return subprocess.CompletedProcess(command, 0)
                fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
            if barrier and name != "nsh-onboarding":
                barrier.wait(timeout=5)
            failed = name in test_errors
            if name == "python":
                stderr.write("...\nRan 3 tests in 0.1s\n\nOK (skipped=1)\n")
            elif name == "node":
                stdout.write('<testsuites><testcase name="node test"/></testsuites>')
            elif nextest:
                self.assertEqual(env["NEXTEST_EXPERIMENTAL_LIBTEST_JSON"], "1")
                stdout.write('{"type":"test","event":"ok","name":"ok"}\n')
                if failed:
                    for test in ("first", "second"):
                        stdout.write(json.dumps({"type": "test", "event": "failed", "name": test,
                                                 "stdout": f"panic: {test}"}) + "\n")
                stderr.write("Summary [   0.005s] 1 test run: 1 passed, 2 skipped\n")
            else:
                stdout.write("running 2 tests\ntest example ... ok\ntest optional ... ignored\n"
                             "test result: ok. 1 passed; 0 failed; 1 ignored\n")
            return subprocess.CompletedProcess(command, int(failed))

        stderr = io.StringIO()
        with patch.object(sys, "argv", ["cargo_cache.py", "fast-test", *args]), \
                patch.object(cache, "allocate_receipt_directory", return_value=output), \
                patch.object(cache, "target_directory", return_value=target), \
                patch.object(cache, "fast_disk_state", return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}), \
                patch.object(cache.shutil, "which", return_value="cargo-nextest" if nextest else None), \
                patch.object(cache.subprocess, "run", side_effect=run), \
                redirect_stdout(io.StringIO()), redirect_stderr(stderr):
            code = cache.main()
        report = json.loads((output / "summary.json").read_text())
        self.assertEqual(code, report["exit"])
        self.calls = calls
        self.diagnostics = stderr.getvalue()
        self.failures = (output / "failures.txt").read_text()
        return report

    def test_default_builds_under_one_lease_then_overlaps_suites_and_collects_all_failures(self):
        report = self.run_fast(test_errors=("workspace", "nsh-onboarding"), barrier=Barrier(3))
        self.assertEqual(report["exit"], 1)
        self.assertEqual(self.calls[:2], [("workspace", "build"), ("nsh-onboarding", "build")])
        self.assertEqual(self.calls[-1], ("nsh-onboarding", "test"))
        groups = report["groups"]
        self.assertEqual(set(groups), {"workspace", "nsh-onboarding", "python", "node"})
        self.assertEqual(groups["python"]["passed"], 2)
        self.assertEqual(groups["node"]["passed"], 1)
        for name in ("workspace", "nsh-onboarding"):
            build = report["builds"][name]["command"]
            command = groups[name]["command"]
            self.assertIn("--no-run", build)
            self.assertNotIn("--no-run", command)
            scope = (["--lib", "--tests"] if name == "workspace" else
                     ["--manifest-path", "platform/nsh-onboarding/Cargo.toml", "--lib"])
            for flag in ["--locked", "--offline", *scope]:
                self.assertIn(flag, build)
                self.assertIn(flag, command)
            self.assertIn("--no-fail-fast", command)
            self.assertIn("--test-threads=num-cpus", command)
            self.assertIn("--retries=0", command)
            self.assertEqual(groups[name]["failed"], 2)
            self.assertEqual(groups[name]["skipped"], 2)
            for test in ("first", "second"):
                self.assertIn(f"[{name}] {test}\npanic: {test}", self.failures)

    def test_default_selects_only_miocube_host_packages(self):
        root = tomllib.loads((cache.ROOT / "Cargo.toml").read_text())
        packages = [root["package"]["name"]]
        for member in root["workspace"]["members"]:
            if member.startswith("vendor/") or member == "platform/windows-media":
                continue
            manifest = tomllib.loads((cache.ROOT / member / "Cargo.toml").read_text())
            packages.append(manifest["package"]["name"])
        self.assertCountEqual(cache.MIOCUBE_FAST_TEST_PACKAGES, packages)

        report = self.run_fast("--rust-only", "--no-nsh")
        for phase in ("builds", "groups"):
            command = report[phase]["workspace"]["command"]
            self.assertNotIn("--workspace", command)
            selected = [command[i + 1] for i, flag in enumerate(command) if flag == "-p"]
            self.assertCountEqual(selected, packages)

    def test_include_vendor_selects_the_full_workspace(self):
        report = self.run_fast("--include-vendor", "--rust-only", "--no-nsh")
        for phase in ("builds", "groups"):
            command = report[phase]["workspace"]["command"]
            self.assertIn("--workspace", command)
            self.assertNotIn("-p", command)

    def test_explicit_packages_override_include_vendor(self):
        report = self.run_fast("--include-vendor", "-p", "miocube-core", "--package", "miocube-types",
                               "--rust-only", "--no-nsh")
        for phase in ("builds", "groups"):
            command = report[phase]["workspace"]["command"]
            self.assertNotIn("--workspace", command)
            selected = [command[i + 1] for i, flag in enumerate(command) if flag == "-p"]
            self.assertEqual(selected, ["miocube-core", "miocube-types"])

    def test_both_build_errors_reported_and_independent_tests_still_run(self):
        report = self.run_fast(build_errors=("workspace", "nsh-onboarding"))
        self.assertEqual(report["exit"], 1)
        self.assertCountEqual(self.calls[2:], [("python", "test"), ("node", "test")])
        for name in ("workspace", "nsh-onboarding"):
            self.assertIn(f"cannot compile {name}", self.failures)

    def test_one_failed_build_does_not_block_the_other_rust_suite(self):
        report = self.run_fast("--rust-only", build_errors=("workspace",))
        self.assertEqual(report["exit"], 1)
        self.assertEqual(self.calls[2:], [("nsh-onboarding", "test")])
        self.assertEqual(report["groups"]["nsh-onboarding"]["passed"], 1)

    def test_selection_and_filters_do_not_expand_the_build(self):
        report = self.run_fast("--rust-only", "--no-nsh", "-p", "miocube-native", "--features", "rtc-probe",
                               "--test", "services_it", "--test", "management_it", "-j", "4", "--", "-E", "test(sync)")
        self.assertEqual(report["exit"], 0)
        self.assertEqual(self.failures, "")
        self.assertEqual(self.calls, [("workspace", "build"), ("workspace", "test")])
        build = report["builds"]["workspace"]["command"]
        run = report["groups"]["workspace"]["command"]
        for command in (build, run):
            self.assertEqual(command.count("-p"), 1)
            for flag in ("--workspace", "--lib", "--tests"):
                self.assertNotIn(flag, command)
            for value in ("miocube-native", "rtc-probe", "services_it", "management_it"):
                self.assertIn(value, command)
        self.assertNotIn("-E", build)
        self.assertEqual(run[-2:], ["-E", "test(sync)"])
        self.assertIn("--test-threads=4", run)

    def test_missing_nextest_falls_back_to_libtest_without_fail_fast(self):
        report = self.run_fast("--rust-only", "--no-it", "--no-nsh", "--jobs", "3", "--", "sync", nextest=False)
        self.assertIn("cargo-nextest not found", self.diagnostics)
        workspace = report["groups"]["workspace"]
        self.assertEqual((workspace["passed"], workspace["skipped"]), (1, 1))
        command = workspace["command"]
        self.assertIn("--lib", command)
        self.assertNotIn("--tests", command)
        self.assertEqual(command[-4:], ["--no-fail-fast", "--", "--test-threads=3", "sync"])

    def test_failure_reports_keep_individual_names_and_diagnostics(self):
        rust = ("running 2 tests\ntest a ... FAILED\ntest b ... FAILED\nfailures:\n"
                "---- a stdout ----\na panic\n---- b stdout ----\nb panic\nfailures:\n"
                "test result: FAILED. 0 passed; 2 failed; 0 ignored\n")
        self.assertEqual(cache.libtest_results(rust, "")[2],
                         [{"name": "a", "tail": "a panic"}, {"name": "b", "tail": "b panic"}])
        python = ("=" * 70 + "\nFAIL: test_one (Tests)\nAssertionError: mismatch\n" +
                  "-" * 70 + "\nRan 2 tests in 0.1s\nFAILED (failures=1)\n")
        self.assertEqual(cache.unittest_results("", python),
                         (1, 0, [{"name": "test_one (Tests)", "tail": "AssertionError: mismatch"}]))
        node = ('<testsuites><testcase name="a"><skipped/></testcase>'
                '<testcase name="b"><failure>broken</failure></testcase></testsuites>')
        self.assertEqual(cache.node_results(node, ""), (0, 1, [{"name": "b", "tail": "broken"}]))


if __name__ == '__main__':
    unittest.main()
