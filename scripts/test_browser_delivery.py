"""Exercise the actual stamp, browser host and harness entry points without building Rust."""
from contextlib import redirect_stderr
import fcntl
import hashlib
import io
import json
from pathlib import Path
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


def browser_workspace(test, root):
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


class BrowserDeliveryTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        # The scripts locate both the workspace and the pin store relative to __file__.
        for name in ("scripts/build_browser_client.py", "scripts/package_browser_host.py",
                     "scripts/cargo_cache.py", "scripts/pin_artifact.py",
                     "browser-probe/harness/wasm-package.mjs"):
            write(self.root / name, (ROOT / name).read_bytes())
        shutil.copytree(ROOT / "platform/browser", self.root / "platform/browser")
        self.bindgen = browser_workspace(self, self.root)
        self.pkg = self.root / "incremental"
        self.output = self.root / ".artifacts/runs/host"
        generate(self.pkg, "miocube_browser")

    def stamp(self, features=builder.DELIVERY_FEATURES):
        return stamp_package(self.pkg, self.bindgen, features)

    def frozen(self, features=("rtc-probe",)):
        receipt = self.root / "frozen/build.json"
        pkg = receipt.parent / "pkg"
        generate(pkg, "compiled")
        files = inventory(pkg)
        receipt.write_text(json.dumps(dict(exit=0, bindgenExit=0, features=features,
                                           artifacts=files, packageSHA256=package_digest(files))))
        selected = {"src/lib.rs": digest((self.root / "src/lib.rs").read_bytes())}
        receipt.with_name("selected-dependency-inputs.json").write_text(
            json.dumps({"selectedRepositoryInputs": selected}))
        return receipt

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

    def test_frozen_inventory_is_exact(self):
        receipt = self.frozen()
        pkg = receipt.parent / "pkg"
        extra = pkg / "snippets/extra.js"
        extra.write_bytes(b"extra")
        self.package(receipt, error=extra.name)
        extra.unlink()
        (pkg / "compiled.d.ts").write_bytes(b"changed")
        self.package(receipt, error="compiled.d.ts")

    def test_probe_demo_is_not_a_delivery(self):
        self.stamp(builder.PROBE_DEMO_FEATURES)
        self.check("--probe-demo")
        self.package(error="probe-demo")
        self.package(self.frozen(builder.PROBE_DEMO_FEATURES), error="probe-demo")
        (self.pkg / "miocube_browser.js").write_bytes(b"export class BrowserNode {}")
        self.stamp()
        self.package(error="BrowserNode")

    def assert_delivery(self, report, sdk, stem):
        site = self.output / "site"
        release = json.loads((site / "release.json").read_bytes())
        expected = {f"pkg/{name}": checksum for name, checksum in sdk.items()}
        for name in ("index.html", "entry.js", "manifest.webmanifest"):
            expected[name] = digest((self.root / "platform/browser" / name).read_bytes())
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
        files = inventory(receipt.parent / "pkg")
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
