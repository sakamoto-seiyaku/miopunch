"""Unit tests for Android build modes and packaging invariants."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
import fcntl
import json
import os
import shutil
import struct
import sys
import tempfile
import unittest
from unittest import mock
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build_nsh_android as build
import cargo_cache as cache


package = build.android_package


def write_elf(path, alignment=16384, address=0):
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    header = struct.pack("<16sHHIQQQIHHHHHH", ident, 3, 183, 1, 0, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    load = struct.pack("<II6Q", 1, 5, 0, address, address, 120, 120, alignment)
    path.write_bytes(header + load)


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.native = self.root / "libnsh.so"
        write_elf(self.native)
        self.argv = [
            "package.py", str(self.root / "out"), "--android-jar", "android.jar",
            "--build-tools", "tools", "--lib", str(self.native), "--aapt2", "aapt2",
        ]

    def run_package(self, *flags):
        dex_files = [self.root / name for name in ("runtime.dex", "app.dex")]
        for file in dex_files:
            file.write_bytes(file.name.encode())

        def run(*args):
            if args[:2] == (Path("aapt2"), "link"):
                with zipfile.ZipFile(args[args.index("-o") + 1], "w") as base:
                    base.writestr("AndroidManifest.xml", b"fixture")
            elif args[3] == "sign":
                shutil.copyfile(args[-1], args[args.index("--out") + 1])
            elif args[3:5] != ("verify", "--verbose"):
                self.fail(f"unexpected subprocess: {args}")

        with (
            mock.patch.object(sys, "argv", [*self.argv, *flags]),
            mock.patch.object(package, "compile_dex", return_value=dex_files),
            mock.patch.object(package, "ensure_debug_keystore"),
            mock.patch.object(package, "jdk_tool", return_value="java"),
            mock.patch.object(package, "build_tools_jar", return_value="apksigner.jar"),
            mock.patch.object(package, "run", side_effect=run) as invoke,
            redirect_stdout(StringIO()),
        ):
            package.main()
        return invoke.call_args_list[0].args, self.root / "out" / package.APK_NAME

    def test_debug_mode_is_passed_to_aapt2_link(self):
        link, apk = self.run_package("--debug-mode")
        self.assertIn("--debug-mode", link)
        with zipfile.ZipFile(apk) as archive:
            self.assertEqual(archive.read("classes.dex"), b"runtime.dex")
            self.assertEqual(archive.read("classes2.dex"), b"app.dex")
            self.assertEqual(archive.getinfo(package.LIB_ENTRY).compress_type, zipfile.ZIP_STORED)
        self.assertEqual(package.verify_native_entry(apk) % 16384, 0)

    def test_aapt2_link_is_not_debuggable_without_opt_in_even_with_d8_debug(self):
        for flags in [(), ("--release",)]:
            with self.subTest(flags=flags):
                link, _ = self.run_package(*flags)
                self.assertNotIn("--debug-mode", link)

    def test_release_and_debug_mode_are_rejected_before_packaging(self):
        with (
            mock.patch.object(sys, "argv", [*self.argv, "--release", "--debug-mode"]),
            mock.patch.object(package, "compile_dex") as compile_dex,
            redirect_stderr(StringIO()) as stderr,
            self.assertRaises(SystemExit) as failure,
        ):
            package.main()
        self.assertEqual(failure.exception.code, 2)
        self.assertIn("--release and --debug-mode are incompatible", stderr.getvalue())
        compile_dex.assert_not_called()

    def test_source_manifest_does_not_set_debuggable(self):
        manifest = package.SOURCE / "AndroidManifest.xml"
        self.assertNotIn("android:debuggable", manifest.read_text(encoding="utf-8"))

    def test_elf_load_requires_16_kib_alignment_and_congruent_offset(self):
        package.check_elf(self.native)
        for alignment, address in [(4096, 0), (16384, 4096)]:
            with self.subTest(alignment=alignment, address=address):
                write_elf(self.native, alignment, address)
                with self.assertRaisesRegex(ValueError, "ELF PT_LOAD is not 16 KiB aligned"):
                    package.check_elf(self.native)

    def test_zip_native_entry_must_be_stored_and_page_aligned(self):
        apk = self.root / "misaligned.apk"
        for compression, alignment in [(zipfile.ZIP_STORED, 4), (zipfile.ZIP_DEFLATED, 16384)]:
            with self.subTest(compression=compression):
                with zipfile.ZipFile(apk, "w") as archive:
                    package.add_path(archive, package.LIB_ENTRY, self.native, compression, alignment)
                with self.assertRaisesRegex(ValueError, "does not start on a 16 KiB ZIP boundary"):
                    package.verify_native_entry(apk)

    def test_javac_output_is_the_only_nsh_jar_for_kotlin_and_both_d8_passes(self):
        args = mock.Mock(
            android_jar=self.root / "android.jar", kotlin_stdlib=self.root / "kotlin-stdlib.jar",
            kotlinc="kotlinc", release=False,
        )
        runtime = self.root / "nsh-dex/classes.dex"
        app = self.root / "app-dex/classes.dex"
        with (
            mock.patch.object(package, "validate_nsh_checkout", return_value=self.root),
            mock.patch.object(package, "jdk_tool", side_effect=lambda name: name),
            mock.patch.object(package, "build_tools_jar", return_value="d8.jar"),
            mock.patch.object(package, "run") as invoke,
            mock.patch.object(package, "dex", side_effect=[[runtime], [app]]) as dex,
        ):
            outputs = package.compile_dex(args, self.root)

        nsh_classes = self.root / "nsh-classes.jar"
        self.assertTrue(nsh_classes.is_file())
        self.assertEqual(outputs, [runtime, app])
        self.assertEqual(dex.call_args_list, [
            mock.call("java", "d8.jar", args.android_jar, runtime.parent, [nsh_classes], False),
            mock.call("java", "d8.jar", args.android_jar, app.parent,
                      [self.root / "kt-classes.jar", args.kotlin_stdlib], False, classpath=nsh_classes),
        ])
        javac, kotlin = [call.args for call in invoke.call_args_list]
        self.assertEqual(javac[javac.index("-d") + 1], self.root / "nsh-classes")
        self.assertEqual(kotlin[kotlin.index("-classpath") + 1].split(os.pathsep),
                         list(map(str, (args.android_jar, nsh_classes, args.kotlin_stdlib))))


class BuildModeTests(unittest.TestCase):
    def test_native_pin_outlives_rotated_receipt_and_mutable_library(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        store, target = root / ".artifacts", root / "target"
        target.mkdir()
        mutable = target / "libmiocube_onboarding.so"
        write_elf(mutable)
        original = mutable.read_bytes()
        record = {"reason": "compiler-artifact", "fresh": True, "target": {"name": "miocube_onboarding"},
                  "filenames": [str(mutable)]}
        compiler = [sys.executable, "-c", f"print({json.dumps(record)!r})", "rustc"]
        self.enterContext(mock.patch.object(build, "ARTIFACTS", store))
        self.enterContext(mock.patch.object(cache, "ARTIFACTS", store))
        self.enterContext(mock.patch.object(cache, "target_directory", return_value=target))
        self.enterContext(mock.patch.object(cache, "cargo_command", return_value=compiler))
        self.enterContext(mock.patch.object(cache, "resolve_sccache", return_value=None))
        self.enterContext(mock.patch.object(cache, "fast_disk_state",
                                            return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}))
        allocate = cache.allocate_receipt_directory
        self.enterContext(mock.patch.object(cache, "allocate_receipt_directory",
                                            wraps=lambda **kw: allocate(artifacts=store, **kw)))
        pin = cache.pin_artifact

        def pin_under_lock(source, destination, **kwargs):
            with (target / ".miocube-build.lock").open() as lock, self.assertRaises(BlockingIOError):
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return pin(source, destination, min_free=0, **kwargs)

        self.enterContext(mock.patch.object(cache, "pin_artifact", pin_under_lock))
        paths = []

        def run(*argv, **kwargs):
            if argv[1] == build.ROOT / "scripts/cargo_cache.py":
                with mock.patch.object(sys, "argv", list(map(str, argv[1:]))), redirect_stdout(StringIO()) as out:
                    self.assertEqual(cache.main(), 0, out.getvalue())
                receipt = Path(json.loads(out.getvalue())["receipt"])
                os.utime(receipt.parent, (1, 1))
                for label in "ABC":
                    allocate(label, artifacts=store).mkdir()
                self.assertFalse(receipt.exists())
                mutable.unlink()
            elif argv[0] == "strip":
                destination, source = argv[-2:]
                self.assertNotEqual(source, destination)
                self.assertEqual(source.read_bytes(), original)
                destination.write_bytes(source.read_bytes())
                paths.extend([source, destination])
            else:
                self.assertEqual(argv[1], build.ANDROID_PACKAGE)
                self.assertEqual(argv[argv.index("--lib") + 1].read_bytes(), original)

        with mock.patch.object(build, "discover", return_value={
                "d8": Path("tools/d8.jar"), "aapt2": "aapt2", "android_jar": "jar", "kotlinc": "kotlinc",
                "kotlin_stdlib": "stdlib", "nsh_java": "java",
                "native": {"clang": "cc", "ar": "ar", "strip": "strip"}}), \
                mock.patch.object(build, "run", side_effect=run), \
                mock.patch.object(sys, "argv", ["build_nsh_android.py"]), redirect_stdout(StringIO()):
            build.main()
        self.assertEqual(len(paths), 2)
        self.assertFalse(any(path.exists() for path in paths))

    def test_cdylib_selection_rejects_missing_or_ambiguous_outputs(self):
        for names in (["only.rlib"], ["a.so", "b.so"]):
            with self.subTest(names=names), self.assertRaisesRegex(cache.CacheError, "exactly one"):
                cache.pin_cdylib([{"target": {"name": "sdk"}, "filenames": names}], "sdk", Path("unused"))

    def test_kotlin_only_publishes_three_latest_dex_runs_without_manual_prune(self):
        store = Path(self.enterContext(tempfile.TemporaryDirectory()))
        tools = {"d8": Path("tools/d8.jar"), "android_jar": "jar", "kotlinc": "kotlinc",
                 "kotlin_stdlib": "stdlib", "nsh_java": "java"}
        published = []

        def dex(*argv):
            self.assertIn("--kotlin-only", argv)
            out = argv[2]
            self.assertTrue(build.pin_artifact.directory_is_active(out))
            (out / "classes.dex").write_bytes(b"dex")
            published.append(out)
            os.utime(out, (len(published), len(published)))

        with mock.patch.object(sys, "argv", ["build_nsh_android.py", "--kotlin-only"]), \
                mock.patch.object(build, "ARTIFACTS", store), mock.patch.object(build, "discover", return_value=tools), \
                mock.patch.object(build, "run", side_effect=dex), redirect_stdout(StringIO()):
            for _ in range(4):
                build.main()
                self.assertCountEqual((store / "runs").iterdir(), published[-3:])

    def test_driver_forwards_debug_flag_only_for_debug_apks(self):
        tools = {
            "d8": Path("tools/lib/d8.jar"), "aapt2": "aapt2", "native": {},
            "android_jar": "android.jar", "kotlinc": "kotlinc", "kotlin_stdlib": "kotlin-stdlib.jar",
            "nsh_java": "nsh-java",
        }
        for flags, debuggable in [((), True), (("--debug",), True), (("--release",), False),
                                  (("--kotlin-only",), False)]:
            with (
                self.subTest(flags=flags),
                tempfile.TemporaryDirectory() as temporary,
                mock.patch.object(sys, "argv", ["build_nsh_android.py", *flags]),
                mock.patch.object(build, "ARTIFACTS", Path(temporary)),
                mock.patch.object(build, "discover", return_value=tools),
                mock.patch.object(build, "build_native"),
                mock.patch.object(build, "run") as invoke,
                redirect_stdout(StringIO()) as stdout,
            ):
                build.main()
                invoke.assert_called_once()
                argv = invoke.call_args.args
                self.assertEqual(argv[1], build.ANDROID_PACKAGE)
                self.assertEqual("--debug-mode" in argv, debuggable)
                self.assertEqual("--release" in argv, "--release" in flags)
                self.assertIn(f"debuggable={str(debuggable).lower()}", stdout.getvalue())


if __name__ == "__main__":
    unittest.main()
