"""Exercise the actual stamp, browser host and harness entry points without building Rust."""
from contextlib import contextmanager, redirect_stderr
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import build_browser_client as builder
import cargo_cache as cache
import package_browser_host as host


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inventory(directory):
    return {path.relative_to(directory).as_posix(): digest(path.read_bytes())
            for path in directory.rglob("*") if path.is_file()}


def package_digest(files):
    return digest(json.dumps(files, sort_keys=True).encode())


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def generate(pkg, stem):
    write(pkg / f"{stem}.js", (
        f'/* @ts-self-types="./{stem}.d.ts" */\n'
        "import './snippets/sdk/src/storage.js';\n"
        "export class BrowserNetwork {}\n"
        f"export default async function init() {{ return new URL('./{stem}_bg.wasm', import.meta.url); }}\n"
    ).encode())
    write(pkg / f"{stem}.d.ts", b"export class BrowserNetwork {}\nexport default function init(): Promise<URL>;\n")
    write(pkg / f"{stem}_bg.wasm", b"\0asm\x01\0\0\0")
    write(pkg / f"{stem}_bg.wasm.d.ts", b"export const memory: WebAssembly.Memory;\n")
    write(pkg / "snippets/sdk/src/storage.js", b"export function storage() {}\n")


def copy_shared_inputs(root):
    for name in ("scripts/linux-mold-linker.sh", "scripts/windows-lld-linker.sh", "scripts/frozen_build.py"):
        write(root / name, (ROOT / name).read_bytes())


def browser_workspace(test, root):
    copy_shared_inputs(root)
    for name in (".cargo/config.toml", "Cargo.toml", "Cargo.lock", "browser-probe/Cargo.toml",
                 "src/lib.rs", "browser-probe/src/lib.rs", "vendor/sdk/Cargo.toml"):
        write(root / name, b"# fixture\n")
    bindgen = root / builder.WASM_BINDGEN.relative_to(ROOT)
    write(bindgen, (f"#!{sys.executable}\nimport sys\nassert sys.argv[1:] == ['--version']\n"
                    f"print('wasm-bindgen {builder.WASM_BINDGEN_VERSION}')\n").encode())
    bindgen.chmod(0o755)
    test.enterContext(patch.object(builder, "ROOT", root))
    test.enterContext(patch.object(builder, "WASM_BINDGEN", bindgen))
    return bindgen


def stamp_package(pkg, bindgen, features=builder.DELIVERY_FEATURES):
    source, version, _ = builder.build_identity(bindgen, None, features)
    stamp = dict(inputDigest=source, bindgen=version, profile="release", features=list(features),
                 **builder.package_checksums(pkg))
    builder.write_stamp(pkg / ".stamp.json", stamp)
    return stamp


def copy_build_scripts(root):
    # Import the drivers, cache and store from the isolated workspace in the child.
    for name in ("build_browser_client", "build_native_client", "cargo_cache", "pin_artifact",
                 "package_browser_host", "test_browser_delivery"):
        path = Path("scripts") / f"{name}.py"
        write(root / path, (ROOT / path).read_bytes())


def exercise_frozen():
    """Run the actual __main__ with controlled tool output and a real local pin store."""
    import frozen_build
    import pin_artifact

    assert ROOT == Path.cwd()
    failure = sys.argv.pop(1)
    script = sys.argv.pop(1)
    state = {"freeBytes": cache.MIN_FREE, "cacheBytes": 0}
    store_pin = pin_artifact.pin_artifact

    def version(command, **kwargs):
        if command == ["rtk", "proxy", "rustc", "-Vv"]:
            return "rustc 1.98.1 fixture\n"
        assert command == ["rtk", "proxy", str(builder.WASM_BINDGEN), "--version"]
        return "wasm-bindgen 0.2.129\n"

    def compile_or_bind(command, *, stdout, **kwargs):
        if command[:3] == ["rtk", "proxy", "cargo"]:
            target = ROOT / "target"
            if builder.WASM_TARGET in command:
                binary = target / builder.WASM_TARGET / "debug/miocube_browser.wasm"
                write(binary, b"compiled wasm")
            else:
                binary = target / "debug/miocube-client"
                write(binary, b"native executable")
                binary.chmod(0o755)
                library = target / "debug/deps/libmiocube_native-fixture.rlib"
                write(library, b"native SDK")
                print(json.dumps(dict(reason="compiler-artifact", fresh=True, target={"name": "miocube_native"},
                                      filenames=[str(library)])), file=stdout)
            binary.with_suffix(".d").write_text(f"{binary}: src/lib.rs\n")
            print(json.dumps(dict(reason="compiler-artifact", fresh=False, target={"name": binary.stem},
                                  filenames=[str(binary)])), file=stdout)
            if failure == "validation":
                (ROOT / "Cargo.lock").write_text("changed during build")
        else:
            assert command[:3] == ["rtk", "proxy", str(builder.WASM_BINDGEN)]
            assert Path(command[-1]).is_file()
            generate(Path(command[command.index("--out-dir") + 1]), "compiled")
        return subprocess.CompletedProcess(command, 0)

    def pin(source, destination):
        limits = {"max_bytes": 0} if failure == f"full:{destination.name}" else {}
        path = store_pin(source, destination, min_free=0, **limits)
        if failure == f"corrupt:{destination.name}":
            path.unlink()  # Never write through the store hardlink.
            path.write_bytes(b"wrong pin")
        return path

    @contextmanager
    def lease(target):
        with cache.cache_lease(target) as before:
            yield before
        if failure == "lease":
            raise RuntimeError("lease exit failed")

    with patch.dict(os.environ, MIOCUBE_NO_SCCACHE="1"), \
            patch.object(subprocess, "check_output", version), patch.object(subprocess, "run", compile_or_bind), \
            patch.object(cache, "fast_disk_state", return_value=state), \
            patch.object(frozen_build, "disk_state", return_value=state), \
            patch.object(frozen_build, "cache_lease", lease), patch.object(pin_artifact, "pin_artifact", pin):
        runpy.run_path(script, run_name="__main__")


def frozen_cli(test, script, output, *args, failure="", error=None, preflight_error=None):
    child = "import sys; sys.path.insert(0, 'scripts'); from test_browser_delivery import exercise_frozen; exercise_frozen()"
    result = subprocess.run([sys.executable, "-B", "-c", child, failure, f"scripts/{script}.py",
                             "--output", output, *args], cwd=test.root, capture_output=True, text=True)
    test.assertEqual(result.returncode, 1 if error or preflight_error else 0, result.stdout + result.stderr)
    if preflight_error:
        test.assertIn(preflight_error, result.stderr + result.stdout)
        test.assertFalse(output.exists())
        test.assertFalse((test.root / "target").exists())
        return
    report = json.loads((output / "build.json").read_bytes())
    test.assertEqual(report, json.loads(result.stdout))
    test.assertEqual(report["cargoExit"], 0)
    test.assertEqual(report["exit"], result.returncode)
    if error:
        test.assertIn(error, report["reason"])
    return report


class RecoveryWorkerDeliveryTests(unittest.TestCase):
    def test_worker_is_frozen_and_packaged_beside_host(self):
        root = Path(self.enterContext(TemporaryDirectory(dir=ROOT / "scripts")))
        self.enterContext(patch.object(builder, "ROOT", root))
        self.enterContext(patch.object(builder, "input_paths", return_value=set()))
        web = builder.NSH / "web"
        worker = web / "miocube_recovery_worker.js"
        shutil.copytree(ROOT / web, root / web)
        write(root / web / "miocube_web_host.js",
              b"new Worker(new URL('./miocube_recovery_worker.js', import.meta.url), {type:'module'});")
        self.assertIn(worker.as_posix(), builder.web_inputs())
        write(root / worker, b"import init from './pkg/miocube_browser.js';\n")
        ui, sdk, player = root / "ui", root / "sdk", root / "player.js"
        generate(ui, builder.UI_STEM)
        generate(sdk, builder.WASM_STEM)
        write(ui / "miocube_ui.js", b"function __wbg_get_imports() {}\nfunction __wbg_finalize_init() {}")
        write(player, b"export function createPlayer() {}")
        stamp = dict(bindgen=f"wasm-bindgen {builder.WASM_BINDGEN_VERSION}", profile="release",
                     features=list(builder.DELIVERY_FEATURES), **builder.package_checksums(sdk))
        site = root / "web-app"
        release = builder.assemble_web_app(site, ui, player, sdk, stamp, "release")
        self.assertEqual((site / worker.name).read_bytes(), (root / worker).read_bytes())
        self.assertIn(worker.name, release["artifacts"])
        self.assertEqual(release["mime"][worker.name], "text/javascript")


class BrowserDeliveryTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        copy_build_scripts(self.root)
        harness = "browser-probe/harness/wasm-package.mjs"
        write(self.root / harness, (ROOT / harness).read_bytes())
        shutil.copytree(ROOT / "platform/browser", self.root / "platform/browser")
        self.bindgen = browser_workspace(self, self.root)
        self.pkg = self.root / "incremental"
        self.output = self.root / ".artifacts/runs/host"
        generate(self.pkg, "miocube_browser")

    def stamp(self, features=builder.DELIVERY_FEATURES):
        return stamp_package(self.pkg, self.bindgen, features)

    def test_web_app_inventory_and_player_glue(self):
        source = builder.NSH / "web"
        shutil.copytree(ROOT / source, self.root / source)
        owner = "miocube_node_owner.js"
        write(self.root / "platform/browser" / owner, b"export class NodeOwner {}")
        write(self.root / source / "miocube_web_host.js", b"import './miocube_node_owner.js';")
        self.assertIn("platform/browser/" + owner, builder.web_inputs())
        ui = self.root / "ui"
        generate(ui, builder.UI_STEM)
        glue = (b'import * as import1 from "nsh"\n'
                b"import * as import2 from 'env';\n"
                b"import { dispatch } from './miocube_web_host.js';\n"
                b"function __wbg_get_imports() {}\nfunction __wbg_finalize_init(instance, module) {}\n")
        write(ui / "miocube_ui.js", glue)
        player = self.root / "nsh.js"
        write(player, b"export function createPlayer() {}\n")
        site = self.output / "web-app"
        self.output.mkdir(parents=True)
        stamp = self.stamp()
        builder.assemble_web_app(site, ui, player, self.pkg, stamp, "release")
        release = json.loads((site / "release.json").read_text())
        files = inventory(site)
        self.assertEqual(set(files), set(release["mime"]))
        files.pop("release.json")
        self.assertEqual(files, release["artifacts"])
        self.assertEqual(package_digest(files), release["version"])
        self.assertEqual((site / owner).read_bytes(), b"export class NodeOwner {}")
        self.assertEqual(release["mime"][owner], "text/javascript")
        expected = {"index.html", "manifest.webmanifest", "miocube_web_host.js", "nsh.js", owner,
                    *inventory(ui), *("pkg/" + name for name in stamp["artifacts"])}
        if (self.root / source / "miocube_recovery_worker.js").is_file():
            expected.add("miocube_recovery_worker.js")
        self.assertEqual(set(files), expected)
        self.assertEqual(inventory(site / "pkg"), stamp["artifacts"])
        self.assertEqual(release["sdkSHA256"], stamp["packageSHA256"])
        self.assertEqual(release["mime"]["manifest.webmanifest"], "application/manifest+json")
        for name in ("miocube_ui_bg.wasm", "pkg/miocube_browser_bg.wasm"):
            self.assertEqual(release["mime"][name], "application/wasm")
        for name in ("miocube_web_host.js", "miocube_ui.js", "nsh.js", "pkg/snippets/sdk/src/storage.js"):
            self.assertEqual(release["mime"][name], "text/javascript")
        adapted = (site / "miocube_ui.js").read_text()
        for part in ("const import1 = {};", "const import2 = {};", "./miocube_web_host.js",
                     "__wbg_get_imports as __nsh_imports", "__wbg_finalize_init as __nsh_finalize"):
            self.assertIn(part, adapted)
        for bad in ("", "import { x } from 'bare';\n" + glue.decode()):
            with self.assertRaises(RuntimeError):
                builder.adapt_nsh_glue(bad)

    def test_web_app_requires_one_bindgen_version_and_delivery_profile(self):
        for path in (Path("Cargo.lock"), builder.NSH / "Cargo.lock"):
            write(self.root / path, (ROOT / path).read_bytes())
        builder.check_web_versions()
        write(self.root / builder.NSH / "Cargo.lock", b'[[package]]\nname="wasm-bindgen"\nversion="0.2.128"\n')
        with self.assertRaisesRegex(RuntimeError, "wasm-bindgen"):
            builder.check_web_versions()
        stamp = self.stamp()
        for mismatch in ({"bindgen": "wasm-bindgen 0.2.128"}, {"profile": "debug"},
                         {"features": list(builder.PROBE_DEMO_FEATURES)}):
            with self.assertRaisesRegex(RuntimeError, "delivery versions"):
                builder.assemble_web_app(self.output, self.root, self.root, self.pkg, stamp | mismatch, "release")

    def freeze_inputs(self):
        names = builder.input_paths()
        self.assertTrue({"scripts/frozen_build.py", "scripts/linux-mold-linker.sh",
                         "scripts/windows-lld-linker.sh"} <= names)
        inputs = self.root / "inputs.json"
        inputs.write_text(json.dumps({name: digest((self.root / name).read_bytes()) for name in names}))
        return inputs

    def frozen(self, inputs=None, **options):
        output = self.root / ".artifacts/runs/frozen"
        frozen_cli(self, "build_browser_client", output, "--inputs", inputs or self.freeze_inputs(),
                   "--wasm-bindgen-sha", digest(self.bindgen.read_bytes()), **options)
        return output / "build.json"

    def cli(self, script, *args, error=None):
        result = subprocess.run([sys.executable, "-B", f"scripts/{script}.py", *args],
                                cwd=self.root, capture_output=True, text=True)
        self.assertEqual(result.returncode, 1 if error else 0, result.stdout + result.stderr)
        report = json.loads(result.stderr or result.stdout)
        if error:
            self.assertIn(error, report["reason"])
        return report

    def check(self, *args, error=None):
        result = self.cli("build_browser_client", "--check-stamp", "--pkg", self.pkg, *args, error=error)
        self.assertEqual(result["fresh"], error is None)
        return result

    def test_build_inputs_invalidate_frozen_build_and_applicable_stamp(self):
        inputs = self.freeze_inputs()
        self.stamp()
        self.check()
        for name in ("linux-mold-linker.sh", "windows-lld-linker.sh", "frozen_build.py"):
            with self.subTest(name=name):
                path = self.root / "scripts" / name
                original = path.read_bytes()
                path.write_bytes(original + b"\n# changed\n")
                self.frozen(inputs, preflight_error=f"source precondition failed: scripts/{name}")
                self.check(error=None if name == "windows-lld-linker.sh" else "workspace source")
                path.write_bytes(original)

    def test_frozen_post_build_validation_failure(self):
        self.frozen(failure="validation", error="source precondition failed: Cargo.lock")

    def test_frozen_compiled_pin_failure(self):
        self.frozen(failure="full:compiled.wasm", error="store budget exceeded")

    def test_frozen_compiled_readback_failure(self):
        self.frozen(failure="corrupt:compiled.wasm", error="pin checksum mismatch")

    def test_frozen_package_readback_failure(self):
        self.frozen(failure="corrupt:compiled.d.ts", error="checksum mismatch: compiled.d.ts")

    def test_frozen_lease_exit_failure(self):
        self.frozen(failure="lease", error="lease exit failed")

    def package(self, receipt=None, error=None):
        source = ("--wasm-receipt", receipt) if receipt else ("--pkg", self.pkg, "--release")
        result = self.cli("package_browser_host", *source, "--output", self.output, error=error)
        if error:
            self.assertFalse((self.output / "miocube-browser.tar.gz").exists())
            self.assertFalse((self.output / "site").exists())
        return result

    def test_snapshot_releases_publication_lease_before_use_and_retires_on_exit(self):
        stamp = self.stamp()
        original = inventory(self.pkg)
        lock_path = self.root / "target/.miocube-build.lock"
        copy = shutil.copyfile

        def copy_under_lease(source, destination):
            with lock_path.open() as lock, self.assertRaises(BlockingIOError):
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return copy(source, destination)

        with patch.object(cache, "fast_disk_state", return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}), \
                patch.object(shutil, "copyfile", copy_under_lease):
            with builder.pin_verified_browser_package(self.pkg, self.root) as (snapshot, identity):
                with lock_path.open() as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    (self.pkg / "miocube_browser_bg.wasm").write_bytes(b"changed")
                self.assertEqual(inventory(snapshot), original)
                self.assertEqual(identity["packageSHA256"], stamp["packageSHA256"])
                self.assertEqual(identity["stampSHA256"], original[".stamp.json"])
            self.assertFalse(snapshot.exists())

    def test_snapshot_rejects_corruption_during_copy_and_removes_partial_pin(self):
        self.stamp()
        copy = shutil.copyfile

        def corrupt(source, destination):
            copy(source, destination)
            if source == self.pkg / name:
                destination.write_bytes(b"changed")

        pins = self.root / "pins"
        pins.mkdir()
        for name, error in (("snippets/sdk/src/storage.js", "checksum mismatch"), (".stamp.json", "stamp changed")):
            with self.subTest(name=name), patch.object(shutil, "copyfile", corrupt), \
                    patch.object(cache, "fast_disk_state", return_value={"freeBytes": cache.MIN_FREE, "cacheBytes": 0}):
                with self.assertRaisesRegex(RuntimeError, error):
                    with builder.pin_verified_browser_package(self.pkg, pins):
                        self.fail("corrupt snapshot reached consumer")
                self.assertEqual(list(pins.iterdir()), [])

    def test_incremental_rejects_changes_before_pinning(self):
        self.stamp()
        self.check()
        for name in ("miocube_browser.d.ts", "miocube_browser_bg.wasm.d.ts", "miocube_browser.js",
                     "miocube_browser_bg.wasm", "snippets/sdk/src/storage.js", "snippets/extra.js",
                     "compiled.js", "compiled.d.ts", "stray.txt"):
            with self.subTest(name=name):
                path = self.pkg / name
                original = path.read_bytes() if path.exists() else None
                path.write_bytes(b"changed")
                self.check(error=name)
                self.package(error=name)
                path.unlink()
                if original is not None:
                    path.write_bytes(original)
        (self.pkg / "miocube_browser.d.ts").unlink()
        self.check(error="miocube_browser.d.ts")
        self.package(error="miocube_browser.d.ts")

    def test_legacy_partial_stamp_requires_refresh(self):
        stamp = self.stamp()
        stamp.pop("artifacts")
        builder.write_stamp(self.pkg / ".stamp.json", stamp)
        self.check(error="manifest")
        self.package(error="manifest")

    def test_shared_owner_is_required_and_covered_by_the_archive(self):
        source = self.root / "platform/browser"
        owner = "miocube_node_owner.js"
        (source / "entry.js").write_text("import './miocube_node_owner.js';")
        (source / owner).write_text("export class NodeOwner {}")
        self.stamp()
        report = self.package()
        with tarfile.open(report["archive"]) as archive:
            release = json.load(archive.extractfile("release.json"))
            self.assertEqual(digest(archive.extractfile(owner).read()), release["files"][owner])
        self.output = self.output.with_name("missing")
        (source / owner).unlink()
        self.package(error=owner)

    def test_changed_lock_rejects_both_sources_and_restoring_it_allows_delivery(self):
        receipt = self.frozen()
        self.stamp()
        lock = self.root / "Cargo.lock"
        original = lock.read_bytes()
        lock.write_text("changed")
        self.package(receipt, error="Cargo.lock")
        self.package(error="workspace source")
        lock.write_bytes(original)
        self.package(receipt)
        release = json.loads((self.output / "site/release.json").read_text())
        self.assertTrue(release["source_current"])
        self.assertEqual(release["source_verification"], "frozen-inputs")
        self.assertEqual(release["frozen_inputs_sha256"], digest(receipt.with_name("inputs.json").read_bytes()))
        self.output = self.output.with_name("incremental")
        self.package()
        release = json.loads((self.output / "site/release.json").read_text())
        self.assertTrue(release["source_current"])
        self.assertEqual(release["source_verification"], "workspace-stamp")

    def test_changed_source_and_rewritten_inventory_cannot_bless_old_wasm(self):
        receipt = self.frozen()
        path = self.root / "src/lib.rs"
        path.write_text("changed")
        self.package(receipt, error="src/lib.rs")
        inputs = receipt.with_name("inputs.json")
        data = json.loads(inputs.read_text())
        data["src/lib.rs"] = digest(path.read_bytes())
        inputs.write_text(json.dumps(data))
        self.package(receipt, error="unverified frozen inventory")

    def test_frozen_inventory_is_exact(self):
        receipt = self.frozen()
        pkg = receipt.parent / "pkg"
        extra = pkg / "snippets/extra.js"
        extra.write_bytes(b"extra")
        self.package(receipt, error=extra.name)
        extra.unlink()
        (pkg / "compiled.d.ts").unlink()
        (pkg / "compiled.d.ts").write_bytes(b"changed")
        self.package(receipt, error="compiled.d.ts")

    def test_probe_demo_is_not_a_delivery(self):
        self.stamp(builder.PROBE_DEMO_FEATURES)
        self.check("--probe-demo")
        self.package(error="probe-demo")
        receipt = self.frozen()
        receipt.write_text(json.dumps(json.loads(receipt.read_bytes()) | {"features": builder.PROBE_DEMO_FEATURES}))
        self.package(receipt, error="probe-demo")
        (self.pkg / "miocube_browser.js").write_bytes(b"export class BrowserNode {}")
        self.stamp()
        self.package(error="BrowserNode")

    def assert_delivery(self, report, sdk, stem):
        site = self.output / "site"
        release = json.loads((site / "release.json").read_bytes())
        expected = {f"pkg/{name}": checksum for name, checksum in sdk.items()}
        for name in ("index.html", "entry.js", "manifest.webmanifest"):
            expected[name] = digest((self.root / "platform/browser" / name).read_bytes())
        if "miocube_node_owner.js" in (self.root / "platform/browser/entry.js").read_text():
            expected["miocube_node_owner.js"] = digest((self.root / "platform/browser/miocube_node_owner.js").read_bytes())
        self.assertEqual(release["files"], expected)
        self.assertEqual(release["wasm_package_sha256"], package_digest(sdk))
        self.assertEqual(report["SDK_package_sha256"], package_digest(sdk))
        expected["release.json"] = report["release_sha256"]
        self.assertEqual(inventory(site), expected)
        pin = self.output / "miocube-browser.tar.gz"
        self.assertEqual(digest(pin.read_bytes()), digest((self.output / "package.tar.gz").read_bytes()))
        with tarfile.open(pin) as archive:
            self.assertCountEqual(archive.getnames(), expected)
            for member in archive:
                self.assertEqual(digest(archive.extractfile(member).read()), expected[member.name])
        pkg = site / "pkg"
        for entry in {"compiled", stem}:
            js = (pkg / f"{entry}.js").read_text()
            self.assertIn(f'@ts-self-types="./{entry}.d.ts"', js)
            types = (pkg / f"{entry}.d.ts").read_text()
            if entry != stem:
                self.assertIn(f"from './{stem}.js'", types)
                types = (pkg / f"{stem}.d.ts").read_text()
            self.assertIn("export default function", types)
            self.assertIn("export class BrowserNetwork", types)

    def test_incremental_delivery(self):
        files = inventory(self.pkg)
        self.stamp()
        self.assertEqual(self.check()["artifacts"], files)
        exports = b"export * from './miocube_browser.js';\nexport { default } from './miocube_browser.js';\n"
        files["compiled.js"] = digest(b'/* @ts-self-types="./compiled.d.ts" */\n' + exports)
        files["compiled.d.ts"] = digest(exports)
        self.assert_delivery(self.package(), files, "miocube_browser")

    def test_frozen_delivery_preserves_bindgen_entries(self):
        receipt = self.frozen()
        report = json.loads(receipt.read_bytes())
        self.assertEqual(report["bindgenExit"], 0)
        self.assertEqual(Path(report["compiledPin"]).read_bytes(), b"compiled wasm")
        self.assertEqual(report["compiledSHA256"], digest(b"compiled wasm"))
        # The frozen input would otherwise be evicted by the new run.
        os.utime(receipt.parent, (1, 1))
        for name in ("recent-1", "recent-2"):
            write(receipt.parent.parent / name / "bin", b"newer output")
        files = inventory(receipt.parent / "pkg")
        self.assertEqual(files, report["artifacts"])
        self.assertEqual(package_digest(files), report["packageSHA256"])
        self.assert_delivery(self.package(receipt), files, "compiled")

    def assert_corrupt_output_rejected(self):
        self.stamp()
        args = ["package_browser_host.py", "--pkg", str(self.pkg), "--output", str(self.output),
                "--wasm-bindgen", str(self.bindgen)]
        with patch.object(host, "ROOT", self.root), patch.object(sys, "argv", args), \
                patch.object(host, "pin_artifact") as pin, redirect_stderr(io.StringIO()) as stderr:
            self.assertEqual(host.main(), 1)
            self.assertIn("compiled.d.ts", json.loads(stderr.getvalue())["reason"])
            pin.assert_not_called()
        self.assertFalse((self.output / "site").exists())
        self.assertFalse((self.output / "package.tar.gz").exists())

    def test_staged_bytes_cannot_redefine_the_manifest(self):
        copy_site = host.copy_static_site

        def corrupt(site):
            copy_site(site)
            path = site / "pkg/compiled.d.ts"
            path.unlink()
            path.write_bytes(b"wrong declaration")

        with patch.object(host, "copy_static_site", corrupt):
            self.assert_corrupt_output_rejected()

    def test_wrong_archive_bytes_fail_even_when_site_is_correct(self):
        add = tarfile.TarFile.add

        def substitute(tar, path, *, arcname, recursive):
            if arcname == "pkg/compiled.d.ts":
                path = path.with_name("miocube_browser.d.ts")
            add(tar, path, arcname=arcname, recursive=recursive)

        with patch.object(tarfile.TarFile, "add", substitute):
            self.assert_corrupt_output_rejected()

    @unittest.skipUnless(shutil.which("node"), "Node unavailable")
    def test_harness_delegates_custom_stamped_packages(self):
        script = """
            import { checkWasmPackage } from './browser-probe/harness/wasm-package.mjs';
            console.log(checkWasmPackage('incremental'));
        """

        def node():
            return subprocess.run(["node", "--input-type=module", "-e", script],
                                  cwd=self.root, capture_output=True, text=True)

        self.assertEqual(node().stdout.strip(), "undefined")
        stamp = self.stamp()
        result = node()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "miocube_browser.js")
        builder.write_stamp(self.pkg / ".stamp.json", stamp | {"inputDigest": "stale"})
        self.assertIn("workspace source", node().stderr)
        builder.write_stamp(self.pkg / ".stamp.json", stamp)
        (self.pkg / "miocube_browser.d.ts").write_bytes(b"changed")
        result = node()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("miocube_browser.d.ts", result.stderr)

    @unittest.skipUnless((ROOT / "browser-probe/pkg").is_dir(), "no local bindgen output")
    def test_real_bindgen_output_in_isolated_workspace(self):
        self.pkg = self.root / "browser-probe/pkg"
        shutil.copytree(ROOT / "browser-probe/pkg", self.pkg, ignore=shutil.ignore_patterns(".stamp.json"))
        self.stamp()
        self.check()
        (self.pkg / "miocube_browser.d.ts").write_bytes(b"changed")
        self.check(error="miocube_browser.d.ts")
        self.package(error="miocube_browser.d.ts")


if __name__ == "__main__":
    unittest.main()
