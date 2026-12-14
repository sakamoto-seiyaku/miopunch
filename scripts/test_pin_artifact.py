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


if __name__ == "__main__":
    unittest.main()
