#!/usr/bin/env python3
"""Cache isolation and cleanup regressions; no Cargo compilation."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stderr, redirect_stdout
import fcntl
from functools import partial
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Barrier, Event
import time
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cargo_cache as cache


class CargoCacheTests(unittest.TestCase):
    def setUp(self):
        # These tests must never start the developer's installed daemon.
        self.enterContext(patch.object(cache, 'resolve_sccache', return_value=None))

    def test_dev_profile_optimizes_vendor_members_and_hot_libraries(self):
        manifest = tomllib.loads((cache.ROOT / 'Cargo.toml').read_text())
        vendor = {Path(path).name for path in manifest['workspace']['members'] if path.startswith('vendor/')}
        config = tomllib.loads((cache.ROOT / '.cargo/config.toml').read_text())
        packages = config['profile']['dev']['package']
        self.assertEqual(set(packages), vendor | {'*', 'miocube-core', 'miocube-types'})
        for profile in ('dev', 'test'):
            self.assertEqual(config['profile'][profile]['debug'], 'line-tables-only')
            self.assertIs(config['profile'][profile]['incremental'], True)
        for name, package in packages.items():
            self.assertEqual(package['opt-level'], 2)
            self.assertEqual(package['debug'], 0 if name in vendor | {'*'} else 'line-tables-only', name)

    def test_nextest_schedules_long_cases_without_retry_or_fail_fast(self):
        profile = tomllib.loads((cache.ROOT / '.config/nextest.toml').read_text())['profile']['default']
        self.assertFalse(profile['fail-fast'])
        self.assertEqual(profile['retries'], 0)
        for name in ('rotation_confirmation_outlives_sixty_seconds', 'paged_history_tests',
                     'confirmed_rotation_can_commit_after_more_than_sixty_seconds',
                     'paged_rotation_tests', 'file_transfer_lifecycle'):
            self.assertTrue(any(f'test({name})' in rule['filter'] and 0 < rule['priority'] <= 100
                                for rule in profile['overrides']), name)

    def test_per_case_target_requires_an_explicit_isolation_reason(self):
        root = Path('/tmp/owned-project')
        self.assertEqual(cache.target_directory(root), root / 'target')
        with self.assertRaises(cache.CacheError):
            cache.target_directory(root, '/tmp/new-target-for-each-case')
        self.assertEqual(cache.target_directory(root, '/tmp/isolated-target', 'different source projection'),
                         Path('/tmp/isolated-target'))

    def test_profile_and_incremental_overrides_cannot_silently_split_the_cache(self):
        for environment in ({'CARGO_PROFILE_DEV_DEBUG': '2'}, {'CARGO_PROFILE_TEST_DEBUG': '0'},
                            {'CARGO_PROFILE_RELEASE_LTO': 'off'}, {'CARGO_PROFILE_RELEASE_OPT_LEVEL': '3'},
                            {'CARGO_INCREMENTAL': '0'}):
            with self.subTest(environment=environment), self.assertRaises(cache.CacheError):
                cache.build_environment(Path('/tmp/shared'), environment)
        for environment in ({'CARGO_PROFILE_RELEASE_LTO': 'fat'}, {'CARGO_PROFILE_DEV_OPT_LEVEL': '0'}):
            with self.subTest(release_env=environment), self.assertRaises(cache.CacheError):
                cache.build_environment(Path('/tmp/shared'), environment, incremental=False)
        self.assertEqual(cache.build_environment(Path('/tmp/shared'), {})['CARGO_INCREMENTAL'], '1')
        self.assertEqual(
            cache.build_environment(Path('/tmp/shared'), {}, incremental=False)['CARGO_INCREMENTAL'],
            '0',
        )

    def test_release_cargo_argument_detection_handles_profile_forms_and_separator(self):
        for args in (
            ['build', '--release'],
            ['build', '--profile', 'release'],
            ['build', '--profile=release'],
            ['test', '--profile', 'release', '--', '--nocapture'],
        ):
            with self.subTest(release=args):
                self.assertTrue(cache.is_release_cargo_args(args))
        for args in (
            ['build'],
            ['build', '--profile', 'dev'],
            ['build', '--profile=test'],
            ['test', '--', '--release'],
            ['test', '--', '--profile', 'release'],
            ['test', '--', '--profile=release'],
        ):
            with self.subTest(non_release=args):
                self.assertFalse(cache.is_release_cargo_args(args))

    def test_environment_compiler_flags_cannot_silently_split_the_cache(self):
        for name in ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS',
                     'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER',
                     'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER',
                     'CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS'):
            with self.subTest(name=name), self.assertRaises(cache.CacheError):
                cache.build_environment(Path('/tmp/shared'), {name: 'different compiler input'})
        cache.build_environment(Path('/tmp/shared'), {'RUSTFLAGS': ''})

    def test_low_disk_or_oversized_cache_refuses_before_compilation(self):
        self.assertEqual(cache.MAX_CACHE, 200 * cache.GIB)
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, clear=True):
            for state in ({'freeBytes': 1, 'cacheBytes': 0},
                          {'freeBytes': cache.MIN_FREE, 'cacheBytes': cache.MAX_CACHE + 1}):
                entered = False
                with patch.object(cache, 'disk_state', return_value=state), self.assertRaises(cache.CacheError):
                    with cache.cache_lease(Path(directory) / str(state['cacheBytes'])):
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

    def test_lane_leases_are_independent_but_charge_the_whole_cache(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            lane = target / 'lanes/win'
            self.assertEqual(cache.target_directory(root, lane), lane)
            self.assertEqual(cache.build_environment(lane, {})['CARGO_TARGET_DIR'], str(lane))
            for name in (None, 'workspace'):
                self.assertEqual(cache.lane_target_directory(target, name), target)
            with self.assertRaises(cache.CacheError):
                cache.target_directory(root, target / 'lanes/unknown')
            with self.assertRaises(cache.CacheError):
                cache.lane_target_directory(target, '../escape')
            state = {'freeBytes': cache.MIN_FREE, 'cacheBytes': cache.MAX_CACHE}
            with patch.object(cache, 'fast_disk_state', return_value=state) as measure:
                with cache.cache_lease(target), cache.cache_lease(lane):
                    for path in (target, lane):
                        with (path / '.miocube-build.lock').open() as lock, self.assertRaises(BlockingIOError):
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assertEqual([call.args for call in measure.call_args_list], [(target,), (target,)])
            (target / 'blob').write_bytes(b'x' * 131072)
            self.assertEqual(cache.disk_state(lane)['cacheBytes'], cache.directory_bytes(target))

    def test_cleanup_visits_lanes_and_triples_but_preserves_active_outputs(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(cache, 'active_compilers', return_value=[]):
            root = Path(directory)
            target = root / 'target'
            lane = target / 'lanes/win'
            profiles = [target / 'debug', lane / 'x86_64-pc-windows-gnu/debug', target / 'lanes/nsh/release']
            for profile in profiles:
                (profile / 'deps').mkdir(parents=True)
                (profile / 'incremental').mkdir()
                for version in (1, 2):
                    for name in ('suite', 'libx'):
                        suffix = '.exe' if name == 'suite' else '.rlib'
                        path = profile / 'deps' / f'{name}-{version}{suffix}'
                        path.write_bytes(b'compiled')
                        os.utime(path, (version, version))
            external = root / 'outside/debug/incremental'
            external.mkdir(parents=True)
            (target / 'lanes/wasm').symlink_to(root / 'outside', target_is_directory=True)
            for marker in ('.miocube-build.lock', '.miocube-tests.lock'):
                with (lane / marker).open('a') as lock:
                    fcntl.flock(lock, fcntl.LOCK_SH)
                    for cleanup in (cache.cleanup_incremental, cache.prune_stale_outputs):
                        with self.assertRaisesRegex(cache.CacheError, 'in use'):
                            cleanup(target, root)
                    cache.bound_profile_executables(target, keep_versions=1)
                    self.assertTrue((profiles[1] / 'deps/suite-1.exe').exists())
                    self.assertTrue((lane / marker).exists())
            self.assertFalse((profiles[2] / 'deps/suite-1.exe').exists())
            prune_report = cache.prune_stale_outputs(target, root, keep_versions=1, keep_libs=1)
            self.assertEqual(prune_report['removedIncrementalDirs'], 1)
            self.assertFalse((profiles[2] / 'incremental').exists())
            report = cache.cleanup_incremental(target, root)
            self.assertEqual(len(report['removedIncrementalCaches']), 2)
            for profile in profiles:
                self.assertFalse((profile / 'incremental').exists())
                self.assertEqual(sorted(p.name for p in (profile / 'deps').iterdir()), ['libx-2.rlib', 'suite-2.exe'])
            self.assertTrue(external.exists())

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

    def test_run_cargo_reports_pin_budget_failure_and_skips_failed_builds(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            target.mkdir()
            binary = target / 'worker'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o755)
            artifact = json.dumps({'reason': 'compiler-artifact', 'fresh': True,
                                   'target': {'kind': ['test'], 'name': 'worker'},
                                   'executable': str(binary)})
            pin = root / 'pins/worker'
            limited = partial(cache.pin_artifact, min_free=0, max_bytes=1)
            for status, expected in ((0, 1), (101, 101)):
                output = root / str(status)
                command = [sys.executable, '-c', f'print({artifact!r}); raise SystemExit({status})', 'test']
                with self.subTest(status=status), patch.dict(os.environ, clear=True), \
                        patch.object(cache, 'ARTIFACTS', root / '.artifacts'), \
                        patch.object(cache, 'cargo_command', return_value=command), \
                        patch.object(cache, 'fast_disk_state', return_value={'freeBytes': cache.MIN_FREE, 'cacheBytes': 0}), \
                        patch.object(cache, 'pin_artifact', wraps=limited) as pin_artifact, \
                        redirect_stdout(io.StringIO()):
                    result = cache.run_cargo(['test', '--no-run'], target, output=output,
                                             executable_pins={('test', 'worker'): pin})
                    report = json.loads((output / 'receipt.json').read_text())
                    self.assertEqual((result, report['exit'], report['cargoExit']), (expected, expected, status))
                    self.assertFalse(pin.exists())
                    if status:
                        pin_artifact.assert_not_called()
                    else:
                        self.assertIn('artifact store budget exceeded', report['failure'])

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
            now = time.time()
            fp_recent = target / 'debug/.fingerprint/libfoo-keepold'
            fp_stale = target / 'debug/.fingerprint/libfoo-stale50h'
            fp_fresh_used = target / 'debug/.fingerprint/libfoo-freshused100h'
            deps.mkdir(parents=True)
            for fp_dir, age_hours in ((fp_recent, 11), (fp_stale, 50), (fp_fresh_used, 100)):
                fp_dir.mkdir(parents=True)
                ts = fp_dir / 'invoked.timestamp'
                ts.write_text('stamp')
                os.utime(ts, (now - age_hours * 3600, now - age_hours * 3600))
            protected = deps / 'libfoo-keepold.rlib'
            protected.write_bytes(b'protected')
            os.utime(protected, (100, 100))
            expired = deps / 'libfoo-stale50h.rlib'
            expired.write_bytes(b'expired')
            os.utime(expired, (200, 200))
            # A unit compiled 100h ago but recently reused as fresh: true must stay protected as an atomic pair.
            fresh_rlib = deps / 'libfoo-freshused100h.rlib'
            fresh_rmeta = deps / 'libfoo-freshused100h.rmeta'
            fresh_rlib.write_bytes(b'fresh-rlib')
            fresh_rmeta.write_bytes(b'fresh-rmeta')
            os.utime(fresh_rlib, (50, 50))
            os.utime(fresh_rmeta, (50, 50))
            cache.record_used_artifact_units(
                target,
                [{'reason': 'compiler-artifact', 'fresh': True, 'filenames': [str(fresh_rlib), str(fresh_rmeta)]}],
                now=now - 60,
            )
            # Mismatched rlib/rmeta mtimes: v1 has oldest rlib (500) but newest rmeta (5000).
            # Atomic per-unit grouping ranks v1 (5000) and v3 (3000) ahead of v2 (2000) and v0 (1000),
            # whereas per-suffix ranking would have deleted v1.rlib while keeping v1.rmeta.
            unit_mtimes = [
                (0, 1000, 1000),
                (1, 500, 5000),
                (2, 2000, 2000),
                (3, 3000, 3000),
            ]
            for idx, rlib_ts, rmeta_ts in unit_mtimes:
                rlib = deps / f'libfoo-v{idx}.rlib'
                rmeta = deps / f'libfoo-v{idx}.rmeta'
                rlib.write_bytes(b'x')
                rmeta.write_bytes(b'm')
                os.utime(rlib, (rlib_ts, rlib_ts))
                os.utime(rmeta, (rmeta_ts, rmeta_ts))
                exe = deps / f'mytest-v{idx}'
                exe.write_bytes(b'e')
                exe.chmod(0o755)
                os.utime(exe, (2000 + idx, 2000 + idx))
            # Windows .dll and lib*.dll.a share one compilation unit hash and protect together.
            for h, ts in (('140520cf35d2b2b1', 100), ('2222222222222222', 2000), ('3333333333333333', 3000)):
                dll = deps / f'iroh-{h}.dll'
                imp = deps / f'libiroh-{h}.dll.a'
                dll.write_bytes(b'd')
                imp.write_bytes(b'a')
                os.utime(dll, (ts, ts))
                os.utime(imp, (ts, ts))
            cache.record_used_artifact_units(
                target,
                [{
                    'reason': 'compiler-artifact',
                    'fresh': True,
                    'filenames': [str(deps / 'libiroh-140520cf35d2b2b1.dll.a')],
                }],
                now=now - 60,
            )
            # Unprotected opposite-order .dll + lib*.dll.a: aaaa has oldest .dll (100) and newest .dll.a (9000).
            # Shared family+unit ranking keeps aaaa (9000) and cccc (3000) intact and prunes bbbb (2000) atomically.
            for h, dll_ts, imp_ts in (
                ('aaaa111111111111', 100, 9000),
                ('bbbb222222222222', 2000, 2000),
                ('cccc333333333333', 3000, 3000),
            ):
                dll = deps / f'ring-{h}.dll'
                imp = deps / f'libring-{h}.dll.a'
                dll.write_bytes(b'd')
                imp.write_bytes(b'a')
                os.utime(dll, (dll_ts, dll_ts))
                os.utime(imp, (imp_ts, imp_ts))
            # deps/*.wasm follows keep_versions (executable quota), not keep_libs.
            for idx in range(5):
                wasm = deps / f'miocube_browser-v{idx}.wasm'
                wasm.write_bytes(b'wasm')
                os.utime(wasm, (3000 + idx, 3000 + idx))
            with patch.object(cache, 'active_compilers', return_value=[]):
                report = cache.prune_stale_outputs(target, root, keep_versions=3, keep_libs=2)
            self.assertGreaterEqual(report['removedFiles'], 9)
            self.assertTrue(protected.exists())
            self.assertTrue(fresh_rlib.exists())
            self.assertTrue(fresh_rmeta.exists())
            self.assertFalse(expired.exists())
            for stale_idx in (0, 2):
                self.assertFalse((deps / f'libfoo-v{stale_idx}.rlib').exists())
                self.assertFalse((deps / f'libfoo-v{stale_idx}.rmeta').exists())
            for kept_idx in (1, 3):
                self.assertTrue((deps / f'libfoo-v{kept_idx}.rlib').exists())
                self.assertTrue((deps / f'libfoo-v{kept_idx}.rmeta').exists())
            # Both .dll and .dll.a for the recorded hash stay protected together.
            self.assertTrue((deps / 'iroh-140520cf35d2b2b1.dll').exists())
            self.assertTrue((deps / 'libiroh-140520cf35d2b2b1.dll.a').exists())
            # Unprotected opposite-order ring .dll + .dll.a prune/keep strictly by unit.
            self.assertTrue((deps / 'ring-aaaa111111111111.dll').exists())
            self.assertTrue((deps / 'libring-aaaa111111111111.dll.a').exists())
            self.assertFalse((deps / 'ring-bbbb222222222222.dll').exists())
            self.assertFalse((deps / 'libring-bbbb222222222222.dll.a').exists())
            self.assertTrue((deps / 'ring-cccc333333333333.dll').exists())
            self.assertTrue((deps / 'libring-cccc333333333333.dll.a').exists())
            self.assertFalse((deps / 'mytest-v0').exists())
            self.assertTrue((deps / 'mytest-v1').exists())
            self.assertTrue((deps / 'mytest-v3').exists())
            self.assertFalse((deps / 'miocube_browser-v0.wasm').exists())
            self.assertFalse((deps / 'miocube_browser-v1.wasm').exists())
            for kept_wasm in (2, 3, 4):
                self.assertTrue((deps / f'miocube_browser-v{kept_wasm}.wasm').exists())
            # Post-build bound_profile_executables protects fresh .wasm emitted only in filenames (executable=None).
            older_fresh_wasm = deps / 'miocube_browser-freshonly.wasm'
            older_fresh_wasm.write_bytes(b'fresh-wasm')
            os.utime(older_fresh_wasm, (100, 100))
            emitted = cache.emitted_executable_paths([{
                'reason': 'compiler-artifact',
                'fresh': True,
                'executable': None,
                'filenames': [str(older_fresh_wasm)],
            }])
            cache.bound_profile_executables(target, keep_versions=3, protected_paths=emitted)
            self.assertTrue(older_fresh_wasm.exists())
            # Hardlinked top-level .exe protects its older deps/*.exe and depfile via inode identity.
            old_dep_exe = deps / 'MioCube_Onboarding-oldhash.exe'
            old_dep_d = deps / 'MioCube_Onboarding-oldhash.d'
            old_dep_exe.write_bytes(b'pe-old')
            old_dep_d.write_text('deps')
            os.utime(old_dep_exe, (100, 100))
            top_exe = target / 'debug/MioCube-Onboarding.exe'
            os.link(old_dep_exe, top_exe)
            for idx in range(3):
                newer_exe = deps / f'MioCube_Onboarding-new{idx}.exe'
                newer_exe.write_bytes(b'pe-new')
                os.utime(newer_exe, (4000 + idx, 4000 + idx))
            cache.bound_profile_executables(target, keep_versions=3, protected_paths=[top_exe])
            self.assertTrue(top_exe.exists())
            self.assertTrue(old_dep_exe.exists())
            self.assertTrue(old_dep_d.exists())
            # Even with protected_paths=(), kept top-level executables protect their hardlinked deps/*.exe.
            cache.bound_profile_executables(target, keep_versions=3, protected_paths=())
            self.assertTrue(top_exe.exists())
            self.assertTrue(old_dep_exe.exists())
            self.assertTrue(old_dep_d.exists())

    def test_prune_removes_release_incremental_bounds_debug_incremental_and_validates_args(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / 'target'
            debug_inc = target / 'debug/incremental'
            debug_inc.mkdir(parents=True)
            for idx in range(3):
                session = debug_inc / f'miocube_native-s{idx}'
                session.mkdir()
                (session / 'dep-graph.bin').write_bytes(b'ir')
                os.utime(session, (1000 + idx, 1000 + idx))
            external_dir = root / 'external-inc'
            external_dir.mkdir()
            (external_dir / 'keep').write_text('do not delete')
            (debug_inc / 'miocube_native-symlinked').symlink_to(external_dir, target_is_directory=True)
            # Dead release/incremental inside a managed target triple without deps/ is cleaned up.
            dead_rel = target / 'x86_64-pc-windows-gnu/release/incremental'
            dead_rel.mkdir(parents=True)
            (dead_rel / 'old-session').write_bytes(b'legacy')
            # Recorded non-default targets (2-segment and dotted triples) are cleaned up too.
            wasi_rel = target / 'wasm32-wasip1/release/incremental'
            wasi_rel.mkdir(parents=True)
            (wasi_rel / 'old-wasi').write_bytes(b'wasi')
            thumb_rel = target / 'thumbv8m.main-none-eabi/release/incremental'
            thumb_rel.mkdir(parents=True)
            (thumb_rel / 'old-thumb').write_bytes(b'thumb')
            cache.record_used_artifact_units(
                target,
                [{
                    'reason': 'compiler-artifact',
                    'fresh': True,
                    'filenames': [
                        str(target / 'wasm32-wasip1/release/deps/liba-1111111111111111.rlib'),
                        str(target / 'thumbv8m.main-none-eabi/release/deps/libb-2222222222222222.rlib'),
                    ],
                }],
            )
            # Three-segment non-Cargo directory under target/ (even with empty deps/ and .fingerprint/)
            # must NEVER be deleted without Cargo ownership metadata (.cargo-lock).
            unrelated_rel = target / 'old-build-backup/release/incremental'
            unrelated_rel.mkdir(parents=True)
            (unrelated_rel / 'keep.txt').write_text('unrelated')
            (target / 'old-build-backup/release/deps').mkdir(parents=True)
            (target / 'old-build-backup/release/.fingerprint').mkdir(parents=True)
            sym_rel = target / 'release'
            sym_rel.mkdir(parents=True)
            (sym_rel / 'incremental').symlink_to(external_dir, target_is_directory=True)
            # Explicit keep_libs=1 with paired rlib+rmeta keeps only the newest unit.
            deps = target / 'debug/deps'
            deps.mkdir(parents=True)
            for idx in range(3):
                lib = deps / f'libbar-v{idx}.rlib'
                meta = deps / f'libbar-v{idx}.rmeta'
                depfile = deps / f'bar-v{idx}.d'
                lib.write_bytes(b'b')
                meta.write_bytes(b'm')
                depfile.write_text('d')
                os.utime(lib, (1000 + idx, 1000 + idx))
                os.utime(meta, (1000 + idx, 1000 + idx))
                os.utime(depfile, (1000 + idx, 1000 + idx))
            with patch.object(cache, 'active_compilers', return_value=[]):
                report = cache.prune_stale_outputs(target, root, keep_versions=3, keep_libs=1, keep_incremental=1)
                self.assertEqual(report['removedIncrementalDirs'], 5)
                self.assertFalse(dead_rel.exists())
                self.assertFalse(wasi_rel.exists())
                self.assertFalse(thumb_rel.exists())
                self.assertTrue((unrelated_rel / 'keep.txt').exists())
                self.assertTrue((external_dir / 'keep').exists())
                self.assertTrue((debug_inc / 'miocube_native-symlinked').is_symlink())
                self.assertFalse((debug_inc / 'miocube_native-s0').exists())
                self.assertFalse((debug_inc / 'miocube_native-s1').exists())
                self.assertTrue((debug_inc / 'miocube_native-s2').exists())
                self.assertFalse((deps / 'libbar-v0.rlib').exists())
                self.assertFalse((deps / 'libbar-v0.rmeta').exists())
                self.assertFalse((deps / 'bar-v0.d').exists())
                self.assertFalse((deps / 'libbar-v1.rlib').exists())
                self.assertFalse((deps / 'libbar-v1.rmeta').exists())
                self.assertFalse((deps / 'bar-v1.d').exists())
                self.assertTrue((deps / 'libbar-v2.rlib').exists())
                self.assertTrue((deps / 'libbar-v2.rmeta').exists())
                self.assertTrue((deps / 'bar-v2.d').exists())
                # keep_incremental=0 clears the remaining debug/incremental directory.
                (debug_inc / 'miocube_native-symlinked').unlink()
                zero_report = cache.prune_stale_outputs(target, root, keep_incremental=0)
                self.assertEqual(zero_report['removedIncrementalDirs'], 1)
                self.assertFalse(debug_inc.exists())
                # Corrupt active-units index must refuse both overwrite and library pruning.
                (target / cache.ACTIVE_UNITS_FILE).write_text('{corrupt-json')
                with self.assertRaises(cache.CacheError):
                    cache.record_used_artifact_units(
                        target,
                        [{'reason': 'compiler-artifact', 'fresh': True, 'filenames': [str(deps / 'libbar-v2.rlib')]}],
                    )
                with self.assertRaises(cache.CacheError):
                    cache.prune_stale_outputs(target, root)
                self.assertTrue((deps / 'libbar-v2.rlib').exists())
                # Failed atomic replace leaves .incomplete marker so subsequent prune refuses eviction.
                (target / cache.ACTIVE_UNITS_FILE).unlink()
                with patch.object(os, 'replace', side_effect=OSError('ENOSPC')):
                    with self.assertRaises(cache.CacheError):
                        cache.record_used_artifact_units(
                            target,
                            [{'reason': 'compiler-artifact', 'fresh': True, 'filenames': [str(deps / 'libbar-v2.rlib')]}],
                        )
                self.assertTrue((target / cache.ACTIVE_UNITS_INCOMPLETE_FILE).is_file())
                # A subsequent successful build must NOT erase a pre-existing incomplete marker.
                cache.record_used_artifact_units(
                    target,
                    [{'reason': 'compiler-artifact', 'fresh': True, 'filenames': [str(deps / 'libbar-v2.rlib')]}],
                )
                self.assertTrue((target / cache.ACTIVE_UNITS_INCOMPLETE_FILE).is_file())
                with self.assertRaises(cache.CacheError):
                    cache.prune_stale_outputs(target, root)
                (target / cache.ACTIVE_UNITS_INCOMPLETE_FILE).unlink()
                # Symlinked active-units index must fail loudly on update.
                (target / cache.ACTIVE_UNITS_FILE).unlink(missing_ok=True)
                (target / cache.ACTIVE_UNITS_FILE).symlink_to(root / 'outside-index.json')
                with self.assertRaises(cache.CacheError):
                    cache.record_used_artifact_units(
                        target,
                        [{'reason': 'compiler-artifact', 'fresh': True, 'filenames': [str(deps / 'libbar-v2.rlib')]}],
                    )
                (target / cache.ACTIVE_UNITS_FILE).unlink()
                # An expired incomplete marker (> protect_hours) clears cleanly instead of deadlocking forever.
                cache._mark_active_units_incomplete(target, now=time.time() - 72 * 3600)
                expired_marker_report = cache.prune_stale_outputs(target, root, protect_hours=48)
                self.assertFalse((target / cache.ACTIVE_UNITS_INCOMPLETE_FILE).exists())
                self.assertIn('removedFiles', expired_marker_report)
                for bad in (
                    {'keep_versions': 0},
                    {'keep_libs': 0},
                    {'keep_incremental': -1},
                    {'protect_hours': -0.5},
                    {'protect_hours': float('nan')},
                    {'protect_hours': float('inf')},
                ):
                    with self.subTest(bad=bad), self.assertRaises(cache.CacheError):
                        cache.prune_stale_outputs(target, root, **bad)

    def test_prune_receipts_refuses_symlinked_root_and_children(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            external = root / 'external-receipts'
            for idx in range(5):
                slot = external / f'r-{idx}'
                slot.mkdir(parents=True)
                (slot / 'keep.txt').write_text(f'keep-{idx}')
            artifacts = root / '.artifacts'
            artifacts.mkdir()
            (artifacts / 'receipts').symlink_to(external, target_is_directory=True)
            self.assertEqual(cache.prune_receipts(artifacts=artifacts, keep=1), 0)
            with self.assertRaises(cache.CacheError):
                cache.allocate_receipt_directory('test', artifacts=artifacts, keep=1)
            for idx in range(5):
                self.assertEqual((external / f'r-{idx}/keep.txt').read_text(), f'keep-{idx}')
            # Symlinked child inside a real receipts directory must never be removed.
            (artifacts / 'receipts').unlink()
            (artifacts / 'receipts').mkdir()
            (artifacts / 'receipts/sym-child').symlink_to(external / 'r-0', target_is_directory=True)
            for idx in range(2):
                slot = artifacts / f'receipts/real-{idx}'
                slot.mkdir()
                os.utime(slot, (1000 + idx, 1000 + idx))
            self.assertEqual(cache.prune_receipts(artifacts=artifacts, keep=1), 1)
            self.assertTrue((artifacts / 'receipts/sym-child').is_symlink())
            self.assertEqual((external / 'r-0/keep.txt').read_text(), 'keep-0')
            # allocate_receipt_directory must refuse a symlinked .receipts.lock without touching target.
            lock_store = root / 'lock-store'
            lock_store.mkdir()
            ext_lock = root / 'ext-receipts.lock'
            (lock_store / '.receipts.lock').symlink_to(ext_lock)
            with self.assertRaises(cache.CacheError):
                cache.allocate_receipt_directory('test', artifacts=lock_store)
            self.assertFalse(ext_lock.exists())
            # run_cargo must reject unresolved output pointing through a symlinked receipts collection.
            sym_artifacts = root / 'sym-artifacts'
            sym_artifacts.mkdir()
            (sym_artifacts / 'receipts').symlink_to(external, target_is_directory=True)
            with patch.object(cache, 'ARTIFACTS', sym_artifacts):
                with self.assertRaisesRegex(RuntimeError, 'symlink'):
                    cache.run_cargo(['check'], root / 'target', sym_artifacts / 'receipts/escaped')
            self.assertFalse((external / 'escaped').exists())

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

    def test_quick_routes_to_platform_or_feature_lane(self):
        target = Path('/project/target')
        for args, lane in [([], None), (['--nsh'], 'nsh'), (['--win'], 'win'), (['--wasm'], 'wasm'),
                           (['--features', 'other,miocube-native/rtc-probe'], 'rtc'),
                           (['--features', 'other rtc-probe'], 'rtc'),
                           (['--features', 'not-rtc-probe'], None),
                           (['--wasm', '--features', 'rtc-probe'], 'wasm')]:
            with self.subTest(args=args), patch.object(sys, 'argv', ['cargo_cache.py', 'quick', *args]), \
                    patch.object(cache, 'target_directory', return_value=target), \
                    patch.object(cache, 'run_cargo', return_value=0) as run:
                self.assertEqual(cache.main(), 0)
                expected = target / 'lanes' / lane if lane else target
                self.assertEqual(run.call_args.args[1], expected)
                if lane == 'win':
                    self.assertEqual(run.call_args.args[0][-3:], ['--bins', '--lib', '--tests'])

    def test_gate_overlaps_lanes_keeps_order_and_reports_failure(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        target = root / 'target'
        expected = {target: ['workspace', 'miocube-cli'],
                    target / 'lanes/nsh': ['nsh-host', 'nsh-ui-pure', 'nsh-linux-gui'],
                    target / 'lanes/wasm': ['browser-wasm', 'browser-wasm-rtc-probe'],
                    target / 'lanes/rtc': ['rtc-probe', 'rtc-probe-tools'],
                    target / 'lanes/win': ['windows-nsh', 'windows-lib-tests', 'windows-share-shell']}
        seen = {}
        jobs = {}
        barrier = Barrier(len(expected))

        def receipt(label, active):
            output = root / label
            output.mkdir()
            return output

        def run(command, *, cwd, env, stdout, stderr):
            path = Path(env['CARGO_TARGET_DIR'])
            label = Path(stdout.name).parent.name
            count = int(env['CARGO_BUILD_JOBS'])
            self.assertEqual(jobs.setdefault(path, count), count)
            if os.name == 'posix':
                self.assertIn(cache.NICE_EXEC, command)
            steps = seen.setdefault(path, [])
            steps.append(label.removeprefix('gate-'))
            if len(steps) == 1:
                barrier.wait(timeout=5)
            return subprocess.CompletedProcess(command, 101 if '--features' in command and 'linux-gui' in command else 0)

        with patch.dict(os.environ, clear=True), patch.object(os, 'cpu_count', return_value=12), \
                patch('verify.check_manifests', return_value=(True, {})), \
                patch.object(cache, 'linux_gui_unavailable', return_value=None), \
                patch.object(cache, 'allocate_receipt_directory', side_effect=receipt), \
                patch.object(cache, 'fast_disk_state', return_value={'freeBytes': cache.MIN_FREE, 'cacheBytes': 0}), \
                patch.object(cache.subprocess, 'run', side_effect=run), redirect_stdout(io.StringIO()) as out:
            self.assertEqual(cache.run_gate(target, with_windows=True), 101)
        self.assertEqual(seen, expected)
        self.assertEqual(jobs, {path: 3 if path == target else 2 for path in expected})
        self.assertEqual(sum(jobs.values()), 11)
        summary = json.loads(out.getvalue().splitlines()[-1])
        self.assertGreaterEqual(summary.pop('seconds'), 0)
        self.assertEqual(summary, {'check': 'gate', 'exit': 101, 'passedSteps': 11, 'totalSteps': 12, 'uncovered': {}})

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

    def test_gate_reports_missing_gtk_as_uncovered(self):
        with patch("verify.check_manifests", return_value=(True, {})), \
                patch.object(cache, "linux_gui_unavailable", return_value="missing GTK"), \
                patch.object(cache, "run_cargo", return_value=0) as run, \
                redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()):
            self.assertEqual(cache.run_gate(Path("target")), 0)
        summary = json.loads(out.getvalue())
        self.assertEqual(summary["uncovered"], {"nsh-linux-gui": "missing GTK"})
        self.assertEqual(summary["passedSteps"], summary["totalSteps"] - 1)
        self.assertFalse(any("linux-gui" in call.args[0] for call in run.call_args_list))

    def test_only_read_leases_can_reuse_a_recent_shared_measurement(self):
        for failure in (False, True):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                target = Path(directory)
                lane = cache.lane_target_directory(target, "win")
                lane.mkdir(parents=True)
                with cache.cache_lease(target, min_free=0, read_only=True) as first:
                    limit = first["cacheBytes"] + 65536
                with patch.object(cache, "directory_bytes", side_effect=AssertionError("unexpected du")):
                    with cache.cache_lease(lane, min_free=0, read_only=True) as second:
                        self.assertTrue(second["cached"])
                    try:
                        with cache.cache_lease(target, min_free=0, max_cache=limit):
                            (target / "new").write_bytes(b"x" * 131072)
                            if failure:
                                raise ValueError("aborted")
                    except ValueError:
                        self.assertTrue(failure)
                with self.assertRaisesRegex(cache.CacheError, "limit"):
                    with cache.cache_lease(lane, min_free=0, max_cache=limit):
                        self.fail("admitted using the pre-build size")

    def test_late_diagnostic_scan_cannot_publish_over_a_writer(self):
        with tempfile.TemporaryDirectory() as directory, ThreadPoolExecutor(1) as pool:
            target = Path(directory)
            scanned, resume = Event(), Event()
            measure = cache.directory_bytes

            def delayed(path):
                old = measure(path)
                scanned.set()
                self.assertTrue(resume.wait(5))
                return old

            with cache.cache_lease(target, min_free=0):
                with patch.object(cache, "directory_bytes", side_effect=delayed):
                    late = pool.submit(cache.disk_state, target)
                    self.assertTrue(scanned.wait(5))
                    (target / "new").write_bytes(b"x" * 131072)
            resume.set()
            old = late.result()["cacheBytes"]
            self.assertGreater(cache.fast_disk_state(target)["cacheBytes"], old)


class SccacheTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.target = self.root / 'target'
        self.directory = self.target / '.sccache'
        self.address = self.directory / 'server.sock'
        self.binary = self.root / 'bin/sccache'
        self.binary.parent.mkdir()
        self.binary.touch(mode=0o755)
        self.env = {'PATH': str(self.binary.parent)}
        self.enterContext(patch.object(Path, 'home', return_value=self.root))
        self.enterContext(patch.object(cache, 'active_compilers', return_value=[]))
        self.enterContext(patch.dict(os.environ, {'SCCACHE_CACHE_SIZE': '30G', 'MIOCUBE_MAX_CACHE_GIB': '200'}))

    def test_discovery_prefers_path_then_executable_local_install(self):
        local = self.root / '.local/bin/sccache'
        local.parent.mkdir(parents=True)
        local.touch(mode=0o755)
        self.assertEqual(cache.resolve_sccache(self.env), self.binary)
        self.binary.unlink()
        self.assertEqual(cache.resolve_sccache(self.env), local)
        local.chmod(0o644)
        with patch.object(cache.subprocess, 'run') as probe:
            self.assertNotIn('RUSTC_WRAPPER', cache.build_environment(self.target, self.env))
            probe.assert_not_called()

    def test_opt_out_and_external_wrapper_guard_precede_discovery(self):
        with patch.object(cache.shutil, 'which') as which:
            disabled = self.env | {'MIOCUBE_NO_SCCACHE': '1'}
            result = cache.build_environment(self.target, disabled)
            self.assertNotIn('RUSTC_WRAPPER', result)
            self.assertNotIn('SCCACHE_DIR', result)
            for name in ('RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER'):
                with self.assertRaisesRegex(cache.CacheError, name):
                    cache.build_environment(self.target, self.env | {name: str(self.binary)})
            which.assert_not_called()
        self.assertFalse(self.directory.exists())

    def probe(self, command, *, env, check, timeout, **kwargs):
        self.assertEqual(command[0], str(self.binary))
        self.assertTrue(check)
        self.assertLessEqual(timeout, 2)
        self.assertEqual(env['SCCACHE_DIR'], str(self.directory))
        self.assertEqual(env['SCCACHE_SERVER_UDS'], str(self.address))
        self.assertNotIn('SCCACHE_SERVER_PORT', env)
        self.assertNotIn('SCCACHE_BUCKET', env)
        if command[1] == '--version':
            stdout = 'sccache 0.21.0\n'
        elif command[1] == '--start-server':
            stdout = ''
        else:
            self.assertEqual(command[1:], ['--show-stats', '--stats-format=json'])
            stdout = json.dumps({'effective_cache_mode': 'ReadWrite',
                                 'cache_location': f'Local disk: "{self.directory}"'})
        return subprocess.CompletedProcess(command, 0, stdout)

    def test_shared_local_server_and_incremental_policy_across_lanes(self):
        env = self.env | {'SCCACHE_SERVER_PORT': '4226', 'SCCACHE_BUCKET': 'remote', 'SCCACHE_DIR': '/elsewhere'}
        with patch.object(cache.subprocess, 'run', side_effect=self.probe) as run, \
                patch.object(cache, 'sccache_listening', side_effect=[False] + [True] * len(cache.LANES)):
            for lane in ('workspace', *cache.LANES):
                target = cache.lane_target_directory(self.target, lane)
                options = env if lane == 'workspace' else env | {'SCCACHE_CACHE_SIZE': '12G'}
                result = cache.build_environment(target, options)
                self.assertEqual(result['RUSTC_WRAPPER'], str(self.binary))
                self.assertEqual(result['CARGO_TARGET_DIR'], str(target))
                self.assertEqual(result['CARGO_INCREMENTAL'], '1')
                self.assertEqual(result['SCCACHE_ALLOW_INCREMENTAL'], '1')
                self.assertEqual(result['SCCACHE_IGNORE_SERVER_IO_ERROR'], '1')
                self.assertEqual(result['SCCACHE_CLIENT_SIDE'], '1')
                self.assertEqual(result['SCCACHE_DIR'], str(self.directory))
                self.assertEqual(result['SCCACHE_SERVER_UDS'], str(self.address))
                self.assertEqual(result['SCCACHE_CACHE_SIZE'], options.get('SCCACHE_CACHE_SIZE', '30G'))
        self.assertEqual(sum(call.args[0][1] == '--start-server' for call in run.call_args_list), 1)
        self.assertNotIn('RUSTC_WRAPPER', env)

    def test_failed_or_incompatible_probe_leaves_cargo_unwrapped(self):
        version = subprocess.CompletedProcess([], 0, 'sccache 0.21.0')
        started = subprocess.CompletedProcess([], 0, '')
        for responses in ([PermissionError()], [subprocess.CompletedProcess([], 0, 'sccache 0.20.0')],
                          [version, subprocess.CalledProcessError(1, 'sccache')],
                          [version, subprocess.TimeoutExpired('sccache', 2)],
                          [version, started, subprocess.CompletedProcess([], 0, 'bad json')],
                          [version, started, subprocess.CompletedProcess([], 0, '{"effective_cache_mode":null}')],
                          [version, started, subprocess.CompletedProcess([], 0, '{"effective_cache_mode":"ReadWrite",'
                                                                                '"cache_location":"other"}')]):
            with self.subTest(responses=responses), patch.object(cache.subprocess, 'run', side_effect=responses):
                result = cache.build_environment(self.target, self.env)
                self.assertNotIn('RUSTC_WRAPPER', result)
                self.assertNotIn('SCCACHE_SERVER_UDS', result)
                self.assertEqual(result['CARGO_INCREMENTAL'], '1')

    def test_socket_length_counts_bytes_and_symlinks_are_not_followed(self):
        long_target = self.root / ('長' * 30)
        with patch.object(cache.subprocess, 'run') as run:
            self.assertNotIn('RUSTC_WRAPPER', cache.build_environment(long_target, self.env))
            run.assert_not_called()
        self.target.mkdir()
        other = self.root / 'other'
        other.mkdir()
        self.directory.symlink_to(other, target_is_directory=True)
        with patch.object(cache.subprocess, 'run', side_effect=self.probe) as run:
            self.assertNotIn('RUSTC_WRAPPER', cache.build_environment(self.target, self.env))
            self.assertEqual(run.call_count, 1)
        self.assertEqual(list(other.iterdir()), [])
        self.assertEqual(cache.prune_stale_outputs(self.target)['diskAfter']['sccacheBytes'], 0)

    def entries(self):
        bucket = self.directory / 'a/b'
        bucket.mkdir(parents=True)
        paths = []
        for i in (1, 2):
            entry = bucket / ('ab' + str(i) * 62)
            entry.write_bytes(b'x' * 131072)
            os.utime(entry, (i, i))
            paths.append(entry)
        return paths

    def test_inspect_counts_once_and_normal_maintenance_preserves_sccache(self):
        entries = self.entries()
        nested = self.directory / 'debug/incremental'
        nested.mkdir(parents=True)
        with patch.object(cache, 'target_directory', return_value=self.target), \
                patch.object(cache, 'ARTIFACTS', self.root / '.artifacts'), \
                patch.object(sys, 'argv', ['cargo_cache.py', 'inspect']), redirect_stdout(io.StringIO()) as out:
            self.assertEqual(cache.main(), 0)
        info = json.loads(out.getvalue())
        self.assertGreaterEqual(info['sccacheBytes'], 262144)
        self.assertEqual(info['sccacheBytes'], cache.directory_bytes(self.directory))
        self.assertEqual(info['cacheBytes'], cache.directory_bytes(self.target))
        self.assertEqual(info['totalManagedBytes'], info['cacheBytes'])
        self.assertEqual(cache.cache_inventory(self.target / 'lanes/win')['sccacheBytes'], info['sccacheBytes'])
        report = cache.prune_stale_outputs(self.target, keep_versions=1)
        self.assertEqual(report['removedFiles'], 0)
        self.assertEqual(report['diskAfter']['sccacheBytes'], info['sccacheBytes'])
        cache.cleanup_incremental(self.target)
        self.assertTrue(nested.is_dir())
        self.assertTrue(all(entry.exists() for entry in entries))

    def test_over_budget_prune_defers_live_server_then_trims_only_old_disk_keys(self):
        old, fresh = self.entries()
        tag = self.directory / 'CACHEDIR.TAG'
        tag.write_text('metadata')
        (self.directory / 'f').symlink_to(self.root, target_is_directory=True)
        (old.parent / ('ab' + '0' * 62)).symlink_to(tag)
        with patch.dict(os.environ, {'SCCACHE_CACHE_SIZE': '200K'}), \
                patch.object(cache, 'sccache_listening', return_value=True):
            self.assertIn('sccacheDeferred', cache.prune_stale_outputs(self.target))
            self.assertTrue(old.exists())
        with patch.object(cache, 'MAX_CACHE', cache.GIB), \
                patch.dict(os.environ, {'MIOCUBE_MAX_CACHE_GIB': str(200 * 1024 / cache.GIB)}):
            report = cache.prune_stale_outputs(self.target)
        self.assertEqual(report['removedSccacheEntries'], [str(old)])
        self.assertLess(report['diskAfter']['sccacheBytes'], report['diskBefore']['sccacheBytes'])
        self.assertFalse(old.exists())
        self.assertTrue(fresh.exists())
        self.assertEqual(tag.read_text(), 'metadata')


def workspace_host_packages():
    root = tomllib.loads((cache.ROOT / "Cargo.toml").read_text())
    packages = {root["package"]["name"]}
    for member in root["workspace"]["members"]:
        if member.startswith("vendor/") or member == "platform/windows-media":
            continue
        manifest = tomllib.loads((cache.ROOT / member / "Cargo.toml").read_text())
        packages.add(manifest["package"]["name"])
    return packages


def selected_packages(command):
    return [command[i + 1] for i, flag in enumerate(command) if flag == "-p"]


def write_node_fixture(harness, *, fail=False):
    harness.mkdir(parents=True)
    record = """import { appendFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
appendFileSync(new URL('./executed', import.meta.url), import.meta.url.split('/').pop() + '\\n');
"""
    failure = "throw new Error('prefix failure');" if fail else ""
    (harness / "test-prefix.mjs").write_text(record + f"""
test('local check', () => {{
    new vm.SourceTextModule('export default 1');
    {failure}
}});
""")
    (harness / "z-suffix.test.mjs").write_text(record + "test('local check', () => {});")
    (harness / "run.mjs").write_text(record + "throw new Error('not a unit test');")


class FastTestTests(unittest.TestCase):
    def test_phase_wall_time_counts_overlaps_once_and_excludes_idle_gaps(self):
        steps = [{"start": 10, "finish": 15}, {"start": 9, "finish": 12},
                 {"start": 11, "finish": 12}, {"start": 20, "finish": 23}]
        self.assertEqual(cache.phase_seconds(steps), 9)

    def test_android_discovery_uses_the_builders_sdk_and_kotlin_paths(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(cache, "ROOT", Path(directory)):
            self.assertIn("build_nsh_android.py", cache.android_skip_reason())
        with patch("build_nsh_android.executable", return_value=False):
            self.assertIn("kotlinc", cache.android_skip_reason())
        with patch("build_nsh_android.executable", return_value=True), \
                patch("build_nsh_android.find_sdk_jar", side_effect=ValueError("android.jar missing")):
            self.assertEqual(cache.android_skip_reason(), "android.jar missing")

    def run_fast(self, *args, nextest=True, build_errors=(), test_errors=(), fail_package=None, barrier=None,
                 action="fast-test", android_skip=None, cpus=12, environment=None, node_fixture="pass",
                 rust_output=None):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        output = Path(temporary.name)
        target = output / "target"
        calls = []
        targets = {}
        self.build_jobs = {}
        self.test_workers = {}
        self.niced = set()
        self.harness = output / "browser-probe/harness"
        if node_fixture == "empty":
            self.harness.mkdir(parents=True)
        elif action == "fast-test" and "--rust-only" not in args:
            write_node_fixture(self.harness, fail=node_fixture == "fail")
        real_run = subprocess.run

        def run(command, *, cwd, env, stdout, stderr):
            name, phase, _ = Path(stdout.name).name.split(".")
            calls.append((name, phase))
            if env is not None:
                path = Path(env["CARGO_TARGET_DIR"])
                targets[name, phase] = path.relative_to(target)
                if cache.NICE_EXEC in command:
                    self.niced.add((name, phase))
                if phase == "build":
                    self.build_jobs[name] = env.get("CARGO_BUILD_JOBS")
                    with (path / ".miocube-build.lock").open() as lock, self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                else:
                    self.test_workers[name] = env["TOKIO_WORKER_THREADS"]
                    for build_lock in target.rglob(".miocube-build.lock"):
                        with build_lock.open() as lock:
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    with (path / ".miocube-tests.lock").open() as marker, self.assertRaises(BlockingIOError):
                        fcntl.flock(marker, fcntl.LOCK_EX | fcntl.LOCK_NB)
            if barrier and (phase == "build" or env is None) and name != "nsh-ui-pure":
                barrier.wait(timeout=5)
            if phase == "build":
                if name in build_errors:
                    stderr.write(f"error: cannot compile {name}\n")
                    return subprocess.CompletedProcess(command, 101)
                return subprocess.CompletedProcess(command, 0)
            package_failed = "--lib" in command and fail_package in selected_packages(command)
            failed = name in test_errors or package_failed
            if name == "python":
                stderr.write("...\nRan 3 tests in 0.1s\n\nOK (skipped=1)\n")
            elif name == "node":
                self.assertEqual(command[0], "node")
                return real_run(command, cwd=cwd, env=env, stdout=stdout, stderr=stderr)
            elif rust_output and name in rust_output:
                out, err, code = rust_output[name]
                stdout.write(out)
                stderr.write(err)
                return subprocess.CompletedProcess(command, code)
            elif nextest:
                self.assertEqual(env["NEXTEST_EXPERIMENTAL_LIBTEST_JSON"], "1")
                stdout.write('{"type":"test","event":"ok","name":"ok"}\n')
                if package_failed:
                    stdout.write(json.dumps({"type": "test", "event": "failed", "name": fail_package}) + "\n")
                elif failed:
                    for test in ("first", "second"):
                        stdout.write(json.dumps({"type": "test", "event": "failed", "name": test,
                                                 "stdout": f"panic: {test}"}) + "\n")
                stderr.write("Summary [   0.005s] 1 test run: 1 passed, 2 skipped\n")
            else:
                stdout.write("running 2 tests\ntest example ... ok\ntest optional ... ignored\n"
                             "test result: ok. 1 passed; 0 failed; 1 ignored\n")
            return subprocess.CompletedProcess(command, int(failed))

        stderr = io.StringIO()
        with patch.object(sys, "argv", ["cargo_cache.py", action, *args]), \
                patch.dict(os.environ, {"PATH": os.environ["PATH"], **(environment or {})}, clear=True), \
                patch.object(os, "cpu_count", return_value=cpus), patch.object(cache, "NODE_HARNESS", self.harness), \
                patch.object(cache, "allocate_receipt_directory", return_value=output), \
                patch.object(cache, "target_directory", return_value=target), \
                patch.object(cache, "android_skip_reason", return_value=android_skip), \
                patch.object(cache, "fast_disk_state", return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}), \
                patch.object(cache.shutil, "which", return_value="cargo-nextest" if nextest else None), \
                patch.object(cache, "resolve_sccache", return_value=None), \
                patch.object(cache.subprocess, "run", side_effect=run), \
                redirect_stdout(io.StringIO()) as out, redirect_stderr(stderr):
            code = cache.main()
        report = json.loads((output / "summary.json").read_text())
        self.assertEqual(code, report["exit"])
        self.last_target = target
        self.calls = calls
        self.targets = targets
        self.stdout = out.getvalue()
        self.diagnostics = stderr.getvalue()
        self.failures = (output / "failures.txt").read_text()
        return report

    def test_parallel_builds_then_sequential_rust_tests_collect_all_failures(self):
        report = self.run_fast(test_errors=("workspace", "nsh-onboarding"), barrier=Barrier(4))
        self.assertEqual(report["exit"], 1)
        self.assertEqual(self.calls[-2:], [("workspace", "test"), ("nsh-onboarding", "test")])
        self.assertEqual(self.build_jobs, {"workspace": "6", "nsh-onboarding": "5"})
        self.assertEqual(self.test_workers, {"workspace": "2", "nsh-onboarding": "2"})
        for phase in ("build", "test"):
            self.assertEqual(self.targets["workspace", phase], Path("."))
            self.assertEqual(self.targets["nsh-onboarding", phase], Path("lanes/nsh"))
        groups = report["groups"]
        self.assertEqual(set(groups), {"workspace", "nsh-onboarding", "python", "node"})
        self.assertEqual(groups["python"]["passed"], 2)
        node = groups["node"]
        self.assertEqual((node["exit"], node["passed"]), (0, 2))
        self.assertEqual(node["files"], {"test-prefix.mjs": "passed", "z-suffix.test.mjs": "passed"})
        self.assertCountEqual((self.harness / "executed").read_text().splitlines(), node["files"])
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
            self.assertIn("--test-threads=16", command)
            self.assertIn("--retries=0", command)
            self.assertEqual(groups[name]["failed"], 2)
            self.assertEqual(groups[name]["skipped"], 2)
            for test in ("first", "second"):
                self.assertIn(f"[{name}] {test}\npanic: {test}", self.failures)

    def test_node_failure_names_the_file_and_keeps_the_passing_result(self):
        report = self.run_fast(node_fixture="fail")
        node = report["groups"]["node"]
        self.assertEqual((report["exit"], node["passed"], node["failed"]), (1, 1, 1))
        self.assertEqual(node["files"], {"test-prefix.mjs": "failed", "z-suffix.test.mjs": "passed"})
        self.assertCountEqual((self.harness / "executed").read_text().splitlines(), node["files"])
        self.assertIn("test-prefix.mjs: local check", self.failures)
        self.assertIn("prefix failure", self.failures)
        self.assertIn("z-suffix.test.mjs: passed", self.stdout)

    def test_empty_node_selection_fails_without_implicit_node_discovery(self):
        report = self.run_fast(node_fixture="empty")
        self.assertEqual(report["exit"], 1)
        self.assertIn("No Node unit tests found", report["groups"]["node"]["error"])
        self.assertNotIn(("node", "test"), self.calls)

    def test_node_inventory_selects_only_local_harness_tests(self):
        tests, command = cache.node_test_command(cache.ROOT / "browser-probe/harness")
        self.assertEqual([path.name for path in tests], [
            "file-storage.test.mjs", "notifications-sync.test.mjs", "storage-journal.test.mjs",
            "test-android-pair-page.mjs", "test-relay-cdp-observer.mjs", "test-rtc-capability.mjs",
        ])
        self.assertEqual([arg for arg in command if arg.endswith(".mjs")], list(map(str, tests)))

    def test_explicit_jobs_and_environment_override_defaults(self):
        report = self.run_fast("--rust-only", "-j", "24",
                               environment={"CARGO_BUILD_JOBS": "8", "TOKIO_WORKER_THREADS": "3"})
        self.assertEqual(self.build_jobs, {"workspace": "8", "nsh-onboarding": "8"})
        self.assertEqual(self.test_workers, {"workspace": "3", "nsh-onboarding": "3"})
        for group in report["groups"].values():
            self.assertIn("--test-threads=24", group["command"])
        if os.name == "posix":
            self.assertEqual(self.niced, {("workspace", "build"), ("nsh-onboarding", "build")})

    def test_small_hosts_queue_excess_lanes_and_bound_quiet_phase_threads(self):
        for cpus, workers, threads in ((None, 1, 8), (2, 2, 8), (3, 3, 8), (4, 3, 8), (5, 4, 9)):
            with self.subTest(cpus=cpus), patch.object(os, "cpu_count", return_value=cpus):
                count, jobs = cache.build_lane_plan(["workspace", "nsh", "win", "wasm"])
                self.assertEqual(count, workers)
                self.assertEqual(set(jobs.values()), {1})
                report = self.run_fast("--with-cross", "--rust-only", "--no-android", cpus=cpus)
                self.assertEqual(report["exit"], 0)
                self.assertIn(f"--test-threads={threads}", report["groups"]["workspace"]["command"])

    def test_quiet_phase_default_caps_at_twenty(self):
        report = self.run_fast("--rust-only", cpus=64)
        for group in report["groups"].values():
            self.assertIn("--test-threads=20", group["command"])

    def test_fast_test_run_phase_compile_marks_incomplete_even_when_over_budget(self):
        # Even if cache exceeds MAX_CACHE after compilation, the run-phase ANSI-colored Compiling
        # warning must still write .miocube-active-units.incomplete and finish writing summary.json.
        over_budget = {"freeBytes": cache.MIN_FREE, "cacheBytes": 0}
        def dynamic_disk_state(_root):
            return dict(over_budget)
        def trigger_over_budget_on_run(command, *, cwd, env, stdout, stderr):
            name, phase, _ = Path(stdout.name).name.split(".")
            if phase == "test" and name == "workspace":
                over_budget["cacheBytes"] = cache.MAX_CACHE + cache.GIB
                stdout.write('{"type":"test","event":"ok","name":"ok"}\n')
                stderr.write("\x1b[1;32m   Compiling\x1b[0m miocube-core v0.1.0\n")
                return subprocess.CompletedProcess(command, 0)
            if phase == "test":
                stdout.write('{"type":"test","event":"ok","name":"ok"}\n')
            return subprocess.CompletedProcess(command, 0)
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            target = output / "target"
            with patch.object(sys, "argv", ["cargo_cache.py", "fast-test", "--rust-only", "--no-nsh"]), \
                    patch.dict(os.environ, {"PATH": os.environ["PATH"]}, clear=True), \
                    patch.object(cache, "allocate_receipt_directory", return_value=output), \
                    patch.object(cache, "target_directory", return_value=target), \
                    patch.object(cache, "fast_disk_state", side_effect=dynamic_disk_state), \
                    patch.object(cache.shutil, "which", return_value="cargo-nextest"), \
                    patch.object(cache, "resolve_sccache", return_value=None), \
                    patch.object(cache.subprocess, "run", side_effect=trigger_over_budget_on_run), \
                    redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                code = cache.main()
            self.assertEqual(code, 0)
            self.assertTrue((output / "summary.json").is_file())
            self.assertTrue((target / cache.ACTIVE_UNITS_INCOMPLETE_FILE).is_file())
            with patch.object(cache, "active_compilers", return_value=[]):
                with self.assertRaises(cache.CacheError):
                    cache.prune_stale_outputs(target, output)

    def test_host_inventory_and_fast_test_propagate_browser_library_failure(self):
        packages = workspace_host_packages()
        self.assertIn("miocube-native-tools", packages)
        for options in ((), ("--no-it",)):
            with self.subTest(options=options):
                expected = packages - {"miocube-native-tools"} if options else packages
                self.assertCountEqual(cache.host_test_packages(cache.ROOT, libraries_only=bool(options)), expected)
                report = self.run_fast("--rust-only", "--no-nsh", *options, fail_package="miocube-browser")
                self.assertEqual(report["exit"], 1)
                failure, = report["groups"]["workspace"]["failures"]
                self.assertEqual(failure["name"], "miocube-browser")
                self.assertEqual(self.build_jobs, {"workspace": None})
                self.assertFalse(self.niced)
                for phase in ("builds", "groups"):
                    command = report[phase]["workspace"]["command"]
                    self.assertNotIn("--workspace", command)
                    self.assertIn("--lib", command)
                    self.assertEqual("--tests" in command, not options)
                    self.assertCountEqual(selected_packages(command), expected)

    def test_include_vendor_selects_the_full_workspace(self):
        report = self.run_fast("--include-vendor", "--rust-only", "--no-nsh")
        for phase in ("builds", "groups"):
            command = report[phase]["workspace"]["command"]
            self.assertIn("--workspace", command)
            self.assertNotIn("-p", command)

    def test_explicit_packages_override_include_vendor(self):
        report = self.run_fast("--include-vendor", "-p", "miocube-core", "--package", "miocube-types",
                               "--rust-only", "--no-nsh", fail_package="miocube-browser")
        self.assertEqual(report["exit"], 0)
        for phase in ("builds", "groups"):
            command = report[phase]["workspace"]["command"]
            self.assertNotIn("--workspace", command)
            self.assertEqual(selected_packages(command), ["miocube-core", "miocube-types"])

    def test_both_build_errors_reported_and_independent_tests_still_run(self):
        report = self.run_fast(build_errors=("workspace", "nsh-onboarding"))
        self.assertEqual(report["exit"], 1)
        self.assertEqual(report["rustExecuted"], 0)
        self.assertCountEqual(self.calls, [("workspace", "build"), ("nsh-onboarding", "build"),
                                           ("python", "test"), ("node", "test")])
        for name in ("workspace", "nsh-onboarding"):
            self.assertIn(f"cannot compile {name}", self.failures)

    def test_one_failed_build_does_not_block_the_other_rust_suite(self):
        report = self.run_fast("--rust-only", build_errors=("workspace",))
        self.assertEqual(report["exit"], 1)
        self.assertCountEqual(self.calls, [("workspace", "build"), ("nsh-onboarding", "build"),
                                           ("nsh-onboarding", "test")])
        self.assertEqual(report["groups"]["nsh-onboarding"]["passed"], 1)

    def test_filtered_rerun_requires_execution_across_rust_suites(self):
        case = "paged_history_tests::manual_and_precode_deliver_full_paged_signed_history_before_material_receipts"
        for nextest in (True, False):
            if nextest:
                filters = ["-E", "test(paged_history_tests)"]
                empty = ("", "Summary [   0.005s] 0 tests run: 0 passed, 2 skipped\n", 0)
                ignored = ('{"type":"test","event":"ignored","name":"optional"}\n', "", 0)
                passed = (json.dumps({"type": "test", "event": "ok", "name": case}), "", 0)
                failed = (json.dumps({"type": "test", "event": "failed", "name": case}), "", 1)
            else:
                filters = ["paged_history_tests"]
                empty = ("running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 2 filtered out\n", "", 0)
                ignored = ("running 1 test\ntest optional ... ignored\n"
                           "test result: ok. 0 passed; 0 failed; 1 ignored\n", "", 0)
                passed = (f"running 1 test\ntest {case} ... ok\n"
                          "test result: ok. 1 passed; 0 failed; 0 ignored\n", "", 0)
                failed = (f"running 1 test\ntest {case} ... FAILED\n"
                          "test result: FAILED. 0 passed; 1 failed; 0 ignored\n", "", 101)

            for args, pattern, result in (
                (("--rust-only", "--no-nsh"), "typo", empty),
                (("--with-cross",), "typo", empty),
                (("--rust-only",), "optional", ignored),
            ):
                with self.subTest(nextest=nextest, args=args, pattern=pattern):
                    report = self.run_fast(*args, "--", pattern, nextest=nextest,
                                           rust_output={"workspace": result, "nsh-onboarding": result})
                    if "--with-cross" in args:
                        for name in ("python", "node", "win"):
                            self.assertGreater(report["groups"][name]["passed"], 0)
                    if pattern == "optional":
                        self.assertEqual(report["groups"]["workspace"]["skipped"], 1)
                    self.assertEqual(report["exit"], 1)
                    self.assertEqual(report["rustExecuted"], 0)
                    for diagnostic in (report["error"], self.failures, self.stdout):
                        self.assertIn("empty Rust test selection", diagnostic)

            baseline = self.run_fast("--rust-only", nextest=nextest)
            self.assertEqual(baseline["rustExecuted"], 2)
            for result, exit_code, counts in ((passed, 0, (1, 0)), (failed, 1, (0, 1))):
                with self.subTest(nextest=nextest, exit_code=exit_code):
                    report = self.run_fast("--rust-only", "--", *filters, nextest=nextest,
                                           rust_output={"workspace": result, "nsh-onboarding": empty})
                    self.assertEqual(report["exit"], exit_code)
                    self.assertEqual(report["rustExecuted"], 1)
                    self.assertNotIn("empty Rust test selection", self.failures)
                    if nextest:
                        self.assertIn("--no-tests=warn", report["groups"]["nsh-onboarding"]["command"])
                    for name in ("workspace", "nsh-onboarding"):
                        group = report["groups"][name]
                        self.assertEqual(report["builds"][name]["command"], baseline["builds"][name]["command"])
                        self.assertEqual(group["command"], baseline["groups"][name]["command"] + filters)
                        expected = counts if name == "workspace" else (0, 0)
                        self.assertEqual((group["passed"], group["failed"]), expected)

    def test_cross_check_constructs_the_full_matrix_and_reports_failures(self):
        report = self.run_fast(action="cross-check", build_errors=("win", "android-kotlin"))
        self.assertEqual(report["exit"], 1)
        self.assertEqual(self.build_jobs, {"nsh-ui-pure": "4", "win": "4", "wasm": "3"})
        self.assertEqual(sum(map(int, self.build_jobs.values())), 11)
        groups = report["groups"]
        self.assertEqual(set(groups), {"nsh-ui-pure", "win", "wasm", "android-kotlin"})
        self.assertEqual(groups["android-kotlin"]["command"],
                         [sys.executable, "scripts/build_nsh_android.py", "--kotlin-only"])
        for name, lane, args in (
            ("nsh-ui-pure", "nsh", ["platform/nsh-onboarding/Cargo.toml", "--lib", "--no-default-features"]),
            ("win", "win", ["platform/nsh-onboarding/Cargo.toml", "--target", "x86_64-pc-windows-gnu",
                            "--bins", "--lib", "--tests"]),
            ("wasm", "wasm", ["browser-probe/Cargo.toml", "--target", "wasm32-unknown-unknown"]),
        ):
            self.assertEqual(self.targets[name, "build"], Path("lanes") / lane)
            self.assertEqual(groups[name]["command"], ["rtk", "proxy", "cargo", "check", "--locked", "--offline",
                                                       "--manifest-path", *args, "--message-format=json"])
        for name in ("win", "android-kotlin"):
            self.assertEqual(groups[name]["exit"], 101)
            self.assertIn(f"[{name}] build exit 101", self.failures)
            self.assertIn(f"{name}: 0 passed, 1 failed", self.stdout)
        self.assertEqual(groups["wasm"]["passed"], 1)

    def test_with_cross_finishes_all_builds_and_lightweight_work_before_rust_tests(self):
        report = self.run_fast("--with-cross", barrier=Barrier(7), build_errors=("wasm",))
        self.assertEqual(report["exit"], 1)
        self.assertIn("[wasm] build exit 101", self.failures)
        self.assertEqual(report["groups"]["android-kotlin"]["passed"], 1)
        self.assertEqual(self.build_jobs, {"workspace": "3", "nsh-onboarding": "3", "nsh-ui-pure": "3",
                                           "win": "3", "wasm": "2"})
        per_lane = {self.targets[name, "build"]: int(jobs) for name, jobs in self.build_jobs.items()}
        self.assertEqual(sum(per_lane.values()), 11)
        if os.name == "posix":
            self.assertEqual(self.niced, {(name, "build") for name in self.build_jobs})
        builds, groups = report["builds"], report["groups"]
        self.assertGreaterEqual(builds["nsh-ui-pure"]["start"], builds["nsh-onboarding"]["finish"])
        first_phase = [*builds.values(), groups["python"], groups["node"]]
        self.assertGreaterEqual(groups["workspace"]["start"], max(step["finish"] for step in first_phase))
        self.assertGreaterEqual(groups["nsh-onboarding"]["start"], groups["workspace"]["finish"])
        self.assertEqual(self.calls[-2:], [("workspace", "test"), ("nsh-onboarding", "test")])

    def test_cross_check_skips_unavailable_android_and_respects_opt_out(self):
        report = self.run_fast(action="cross-check", android_skip="kotlinc not installed")
        self.assertEqual(report["exit"], 0)
        self.assertNotIn("rustExecuted", report)
        self.assertEqual(self.failures, "")
        self.assertEqual(report["groups"]["android-kotlin"]["skipped"], 1)
        self.assertIn("kotlinc not installed", self.stdout)
        self.assertNotIn(("android-kotlin", "build"), self.calls)
        for action, args in (("fast-test", ["--with-cross"]), ("cross-check", [])):
            report = self.run_fast(*args, "--no-android", action=action)
            self.assertNotIn("android-kotlin", report["groups"])

    def test_selection_and_filters_do_not_expand_the_build(self):
        report = self.run_fast("--rust-only", "--no-nsh", "-p", "miocube-native", "--features", "rtc-probe",
                               "--test", "services_it", "--test", "management_it", "-j", "4", "--", "-E", "test(sync)")
        self.assertEqual(report["exit"], 0)
        self.assertEqual(self.failures, "")
        self.assertEqual(self.calls, [("workspace", "build"), ("workspace", "test")])
        self.assertEqual(self.targets["workspace", "build"], Path("lanes/rtc"))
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
        self.assertEqual(command[-5:], ["--no-fail-fast", "--color=never", "--", "--test-threads=3", "sync"])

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
        node = ('<testsuites><testcase file="test-a.mjs" name="a"><skipped/></testcase>'
                '<testcase file="test-a.mjs" name="b"><failure>broken</failure></testcase></testsuites>')
        files = {"test-a.mjs": "unreported"}
        self.assertEqual(cache.node_results(node, files), (0, 1, [{"name": "test-a.mjs: b", "tail": "broken"}]))
        self.assertEqual(files, {"test-a.mjs": "failed"})


if __name__ == '__main__':
    unittest.main()
