"""Immutable pins must reuse bytes without sharing Cargo's mutable inode."""
from contextlib import ExitStack
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import pin_artifact as pins

from pin_artifact import pin_artifact


class ArtifactPinTests(unittest.TestCase):
    def test_repeated_pins_share_storage_but_mutable_source_does_not(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "cargo-output"
            source.write_bytes(b"first executable")
            source.chmod(0o755)
            first, second = root / "run-one/sdk", root / "run-two/sdk"
            for path in (first, second):
                pin_artifact(source, path, store=root / "store", min_free=0)
            self.assertTrue(first.samefile(second))
            self.assertFalse(first.samefile(source))
            source.write_bytes(b"new build output")
            self.assertEqual(first.read_bytes(), b"first executable")
            self.assertEqual(first.stat().st_mode & 0o777, 0o555)

    def test_existing_destination_and_corrupt_object_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, pin = root / "source", root / "pin"
            source.write_bytes(b"original")
            pin_artifact(source, pin, store=root / "store", min_free=0)
            other = root / "other"
            other.write_bytes(b"keep this")
            with self.assertRaises(FileExistsError):
                pin_artifact(source, other, store=root / "store", min_free=0)
            self.assertEqual(other.read_bytes(), b"keep this")
            pin.chmod(0o644)
            pin.write_bytes(b"corrupt")
            with self.assertRaises(RuntimeError):
                pin_artifact(source, root / "next", store=root / "store", min_free=0)
            self.assertFalse((root / "next").exists())

    def test_changing_source_is_not_installed_as_an_immutable_object(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.write_bytes(b"before")
            copy = pins.shutil.copyfileobj

            def changed(incoming, output):
                copy(incoming, output)
                source.write_bytes(b"after")

            with patch.object(pins.shutil, 'copyfileobj', side_effect=changed), self.assertRaises(RuntimeError):
                pin_artifact(source, root / "pin", store=root / "store", min_free=0)
            self.assertFalse((root / "pin").exists())
            self.assertEqual(list((root / "store/sha256").rglob('.pin-*')), [])

    def test_mutable_target_cannot_be_used_as_a_pin_destination_or_store(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.write_bytes(b"compiled")
            with patch.object(pins, 'ROOT', root):
                with self.assertRaises(RuntimeError):
                    pin_artifact(source, root / 'target/sdk', store=root / 'store', min_free=0)
                with self.assertRaises(RuntimeError):
                    pin_artifact(source, root / 'pin', store=root / 'target/store', min_free=0)

    def test_budget_failure_leaves_no_pin_and_symlink_source_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.write_bytes(b"larger than budget")
            with self.assertRaises(RuntimeError):
                pin_artifact(source, root / "pin", store=root / "store", min_free=0, max_bytes=1)
            self.assertFalse((root / "pin").exists())
            link = root / "symlink"
            link.symlink_to(source)
            with self.assertRaises(RuntimeError):
                pin_artifact(link, root / "pin", store=root / "store", min_free=0)

    def test_runs_retention_keeps_three_newest_runs_and_preserves_tools(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            store = root / "store"
            tool_src = root / "tool-src"
            tool_src.write_bytes(b"wasm-bindgen-tool")
            tool_src.chmod(0o755)
            tool_pin = store / "tools/wasm-bindgen/bin"
            pin_artifact(tool_src, tool_pin, store=store, min_free=0)
            for idx in range(5):
                src = root / f"bin-{idx}"
                src.write_bytes(f"payload-{idx}".encode())
                src.chmod(0o755)
                dst = store / f"runs/run-{idx}/bin"
                pin_artifact(src, dst, store=store, min_free=0, keep_runs=3)
                os.utime(dst.parent, (1000 + idx, 1000 + idx))
            self.assertTrue(tool_pin.exists())
            remaining = sorted(p.name for p in (store / "runs").iterdir())
            self.assertEqual(remaining, ["run-2", "run-3", "run-4"])
            self.assertEqual(pins.prune_runs(store=store, keep_runs=1)["removedRuns"], 2)
            self.assertTrue(tool_pin.exists())

    def test_existing_input_and_first_pin_are_protected_until_last_read(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory)
            source = store / "runs/old/pkg/sdk"
            source.parent.mkdir(parents=True)
            source.write_bytes(b"source")
            dest = store / "runs/new/sdk"
            with ExitStack() as stack:
                pins.hold_run(source, stack, store=store)
                pins.hold_run(dest.parent, stack, store=store, publish=True)
                pin_artifact(source, dest, store=store, min_free=0, keep_runs=1)
                pins.prune_runs(store=store, keep_runs=0)
                self.assertEqual(source.read_bytes(), dest.read_bytes())
            self.assertEqual(pins.prune_runs(store=store, keep_runs=0)["removedRuns"], 2)

    def test_publication_reserves_one_slot_and_skips_other_active_runs(self):
        for mode in ("direct", "first-pin", "bundle"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory, ExitStack() as other:
                store = Path(directory)
                runs = store / "runs"
                pins.create_artifact_directory(runs / "busy", other, store=store)
                (runs / "busy/file").write_text("active")
                source = store / "source"
                for index, name in enumerate("ABCD"):
                    run = runs / name
                    with ExitStack() as active:
                        if mode != "first-pin":
                            pins.create_artifact_directory(run, active, store=store)
                        if mode == "direct":
                            (run / "classes.dex").write_text(name)
                        else:
                            source.write_text(name)
                            pin_artifact(source, run / "bin", store=store, min_free=0)
                    os.utime(run, (index, index))
                    self.assertEqual({p.name for p in runs.iterdir()},
                                     set("ABCD"[max(0, index-2):index+1]) | {"busy"})
                self.assertEqual((runs / "busy/file").read_text(), "active")

    def test_failed_web_app_publication_does_not_evict_a_release(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory)
            for i in range(3):
                with ExitStack() as active, pins.web_app_publication(active, store=store) as (staged, _):
                    staged.mkdir()
                    (staged / "release.json").write_text(str(i))
            before = set((store / "runs").iterdir())
            with self.assertRaisesRegex(RuntimeError, "manifest mismatch"), ExitStack() as active:
                with pins.web_app_publication(active, store=store) as (staged, published):
                    staged.mkdir()
                    (staged / "sdk.js").write_text("unverified")
                    self.assertFalse(published.exists())
                    raise RuntimeError("manifest mismatch")
            self.assertEqual(set((store / "runs").iterdir()), before)

    def test_prune_runs_refuses_symlinked_runs_root(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            external = root / "external-runs"
            for idx in range(5):
                slot = external / f"run-{idx}"
                slot.mkdir(parents=True)
                (slot / "evidence.txt").write_text(f"keep-{idx}")
            store = root / ".artifacts"
            store.mkdir()
            (store / "runs").symlink_to(external, target_is_directory=True)
            report = pins.prune_runs(store=store, keep_runs=1)
            self.assertEqual(report["removedRuns"], 0)
            for idx in range(5):
                self.assertEqual((external / f"run-{idx}/evidence.txt").read_text(), f"keep-{idx}")

    def test_auto_rotation_refuses_symlinked_store_and_nested_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            external_store = root / "external-store"
            for idx in range(5):
                slot = external_store / "runs" / f"run-{idx}"
                slot.mkdir(parents=True)
                (slot / "evidence.txt").write_text(f"keep-{idx}")
            sha_blob = external_store / "sha256/aa/bb"
            sha_blob.parent.mkdir(parents=True)
            sha_blob.write_text("external-blob")
            symlink_store = root / ".artifacts"
            symlink_store.symlink_to(external_store, target_is_directory=True)
            with ExitStack() as active, self.assertRaisesRegex(RuntimeError, "symlink"):
                pins.create_artifact_directory(symlink_store / "runs/new-run", active, store=symlink_store)
            with ExitStack() as active, self.assertRaisesRegex(RuntimeError, "symlink"):
                with pins.web_app_publication(active, store=symlink_store):
                    pass
            for idx in range(5):
                self.assertEqual((external_store / "runs" / f"run-{idx}/evidence.txt").read_text(), f"keep-{idx}")
            self.assertEqual(sha_blob.read_text(), "external-blob")
            # Symlinked web-app/release.json and symlinked .active must not be followed.
            real_store = root / "real-store"
            web_run = real_store / "runs/web-app-100-1"
            (web_run / "web-app").mkdir(parents=True)
            outside_release = root / "outside-release.json"
            outside_release.write_text("{}")
            (web_run / "web-app/release.json").symlink_to(outside_release)
            outside_lock = root / "outside.lock"
            outside_lock.write_text("locked")
            with outside_lock.open("rb") as held:
                import fcntl
                fcntl.flock(held, fcntl.LOCK_EX)
                (web_run / ".active").symlink_to(outside_lock)
                self.assertFalse(pins.directory_is_active(web_run))
                report = pins.prune_runs(store=real_store, keep_runs=3)
            self.assertEqual(report["removedRuns"], 1)
            self.assertFalse(web_run.exists())
            self.assertEqual(outside_release.read_text(), "{}")
            self.assertEqual(outside_lock.read_text(), "locked")
            # Symlinked runs collection must NOT fall through to plain mkdir in create_artifact_directory.
            sym_runs_store = root / "sym-runs-store"
            sym_runs_store.mkdir()
            ext_runs = root / "ext-runs-target"
            ext_runs.mkdir()
            (sym_runs_store / "runs").symlink_to(ext_runs, target_is_directory=True)
            with ExitStack() as active, self.assertRaisesRegex(RuntimeError, "symlink"):
                pins.create_artifact_directory(sym_runs_store / "runs/escaped", active, store=sym_runs_store)
            self.assertFalse((ext_runs / "escaped").exists())
            # hold_run must refuse a symlinked .active marker without writing or locking the target.
            hold_store = root / "hold-store"
            hold_slot = hold_store / "runs/slot-1"
            hold_slot.mkdir(parents=True)
            ext_active = root / "ext-active.txt"
            ext_active.write_text("untouched")
            (hold_slot / ".active").symlink_to(ext_active)
            with ExitStack() as active, self.assertRaisesRegex(RuntimeError, "symlink"):
                pins.hold_run(hold_slot / "sub", active, store=hold_store)
            self.assertEqual(ext_active.read_text(), "untouched")
            # pin_artifact must refuse a symlinked sha256 directory.
            sym_sha_store = root / "sym-sha-store"
            sym_sha_store.mkdir()
            ext_sha = root / "ext-sha"
            ext_sha.mkdir()
            (sym_sha_store / "sha256").symlink_to(ext_sha, target_is_directory=True)
            src = root / "payload.bin"
            src.write_bytes(b"payload")
            with self.assertRaisesRegex(RuntimeError, "symlink"):
                pins.pin_artifact(src, sym_sha_store / "runs/r1/payload.bin", store=sym_sha_store, min_free=0)
            self.assertEqual(list(ext_sha.iterdir()), [])
            # Symlinked destination slot in pin_artifact must fail BEFORE rotating any valid shared/web runs.
            slot_store = root / "slot-store"
            s1 = slot_store / "runs/shared-1"
            s2 = slot_store / "runs/shared-2"
            w1 = slot_store / "runs/web-app-100-1/web-app"
            w2 = slot_store / "runs/web-app-200-1/web-app"
            for d in (s1, s2, w1, w2):
                d.mkdir(parents=True)
            (s1 / "bin").write_bytes(b"s1")
            (s2 / "bin").write_bytes(b"s2")
            (w1 / "release.json").write_text("{}")
            (w2 / "release.json").write_text("{}")
            ext_slot = root / "ext-slot"
            ext_slot.mkdir()
            (slot_store / "runs/slot-x").symlink_to(ext_slot, target_is_directory=True)
            with self.assertRaisesRegex(RuntimeError, "symlink"):
                pins.pin_artifact(src, slot_store / "runs/slot-x/app", store=slot_store, min_free=0, keep_runs=1)
            self.assertTrue(s1.is_dir() and s2.is_dir())
            self.assertTrue(w1.is_dir() and w2.is_dir())
            # Non-regular .active / .pin.lock (directory) must raise cleanly without double-closing fds.
            bad_lock_store = root / "bad-lock-store"
            (bad_lock_store / ".pin.lock").mkdir(parents=True)
            with self.assertRaisesRegex(RuntimeError, "regular file"):
                pins._open_lock_nofollow(bad_lock_store, ".pin.lock")
            bad_active_store = root / "bad-active-store"
            (bad_active_store / "runs/s1/.active").mkdir(parents=True)
            with ExitStack() as active, self.assertRaisesRegex(RuntimeError, "regular file"):
                pins.hold_run(bad_active_store / "runs/s1/sub", active, store=bad_active_store)


if __name__ == "__main__":
    unittest.main()
