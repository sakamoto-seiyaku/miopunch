"""Exercise the real Linux packager, substituting only the two input binaries."""
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/build_nsh_linux.py"
GUI = "MioCube-Onboarding"
ARCH = platform.machine()


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs)


class LinuxPackages(unittest.TestCase):
    def setUp(self):
        base = ROOT / ".artifacts"
        base.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=base)
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        for binary in ("miocube", GUI):
            shutil.copyfile("/bin/true", self.work / binary)

    def build(self, label, *options):
        dest = self.work / label
        result = subprocess.run([sys.executable, SCRIPT, "--arch", ARCH, "--package-from", self.work,
                                 "--output", dest, *options], cwd=ROOT, capture_output=True, text=True,
                                env=dict(os.environ, SOURCE_DATE_EPOCH="1700000000"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        receipt = json.loads((dest / "build.json").read_text())
        self.assertEqual(receipt["exit"], 0)
        return {Path(path).name: Path(path) for path in receipt["packages"]}

    def test_desktop_packages(self):
        packages = self.build("first", "--format", "all", "--with-gui")
        version = tomllib.loads((ROOT / "crates/miocube-cli/Cargo.toml").read_text())["package"]["version"]
        deb_arch = {"x86_64": "amd64", "aarch64": "arm64"}[ARCH]
        deb = packages[f"miocube_{version}_{deb_arch}.deb"]
        bundle = packages[f"miocube-linux-{ARCH}.tar.gz"]
        self.assertEqual(len(packages), 2)
        again = self.build("second", "--format", "all", "--with-gui")
        for name, path in packages.items():
            self.assertEqual(path.read_bytes(), again[name].read_bytes(), name)

        metadata = run("dpkg-deb", "-I", deb)
        listing = run("dpkg-deb", "-c", deb)
        for field in ("Package: miocube", f"Version: {version}", f"Architecture: {deb_arch}",
                      "Section: net", "Priority: optional", "Maintainer:", "Description:", "Installed-Size:",
                      "Depends: adduser", "init-system-helpers", "libc6", "Suggests:", "libxfixes3"):
            self.assertIn(field, metadata)
        self.assertNotIn("/usr/local", listing)
        self.assertNotIn("./var/", listing)
        for line in listing.splitlines():
            self.assertIn("root/root", line)
        extracted = self.work / "unpacked"
        run("dpkg-deb", "-R", deb, extracted)
        usr = extracted / "usr"
        for file in extracted.rglob("*"):
            executable = file.is_dir() or file.parent == usr / "bin" or file.name in ("postinst", "prerm", "postrm")
            self.assertEqual(stat.S_IMODE(file.stat().st_mode), 0o755 if executable else 0o644, file)
        for name in ("postinst", "prerm", "postrm"):
            run("sh", "-n", extracted / "DEBIAN" / name)
        for name in ("miocube", GUI):
            self.assertEqual((usr / "bin" / name).read_bytes(), Path("/bin/true").read_bytes())
        desktop = usr / "share/applications/miocube.desktop"
        run("desktop-file-validate", desktop)
        self.assertIn(f"Exec={GUI}\n", desktop.read_text())
        self.assertIn("Icon=miocube\n", desktop.read_text())
        icons = usr / "share/icons/hicolor"
        for n in (16, 24, 32, 48, 64, 128, 256, 512):
            data = (icons / f"{n}x{n}/apps/miocube.png").read_bytes()
            self.assertEqual(data[16:24], n.to_bytes(4, "big") * 2)
        self.assertTrue((icons / "scalable/apps/miocube.svg").is_file())
        self.assertTrue((icons / "symbolic/apps/miocube-symbolic.svg").is_file())
        original = (ROOT / "packaging/systemd/miocube.service").read_text()
        unit = "lib/systemd/system/miocube.service"
        self.assertEqual((usr / unit).read_text(), original.replace("/usr/local/bin/", "/usr/bin/"))
        with tarfile.open(bundle) as tar:
            for info in tar:
                self.assertEqual((info.uid, info.gid, info.mtime), (0, 0, 1700000000))
                executable = info.isdir() or "/bin/" in info.name or info.name.endswith(".sh")
                self.assertEqual(info.mode, 0o755 if executable else 0o644, info.name)
            tar.extractall(self.work, filter="data")
        tree = self.work / f"miocube-linux-{ARCH}"
        self.assertEqual((tree / "payload" / unit).read_text(), original)
        for name in ("install.sh", "uninstall.sh"):
            run("sh", "-n", tree / name)
        for path in usr.rglob("*"):
            if path.is_file() and path != usr / unit:
                self.assertEqual(path.read_bytes(), (tree / "payload" / path.relative_to(usr)).read_bytes())

    def test_headless_tar_preserves_replaced_files(self):
        packages = self.build("node", "--format", "tar")
        with tarfile.open(next(iter(packages.values()))) as tar:
            self.assertFalse(any(GUI in name or name.endswith(".desktop") for name in tar.getnames()))
            tar.extractall(self.work, filter="data")
        tree = self.work / f"miocube-linux-{ARCH}"
        home = self.work / "home"
        env = dict(os.environ, HOME=str(home), XDG_RUNTIME_DIR=str(home / "run"))
        if Path("/usr/bin/miocube").exists() or Path("/usr/bin/MioCube-Onboarding").exists():
            with self.assertRaises(subprocess.CalledProcessError):
                run(tree / "install.sh", "--user", env=env)
            return
        run(tree / "install.sh", "--user", env=env)
        prefix = home / ".local"
        cli = prefix / "bin/miocube"
        self.assertEqual(cli.read_bytes(), Path("/bin/true").read_bytes())
        cli.write_text("user replacement")
        self.assertTrue((prefix / "lib/miocube-tar/manifest").is_file())
        run(tree / "uninstall.sh", "--user", env=env)
        self.assertEqual(cli.read_text(), "user replacement")
        self.assertFalse((prefix / "share/systemd/user/miocube-user.service").exists())

    def test_mismatched_architecture_is_rejected(self):
        other = "aarch64" if ARCH == "x86_64" else "x86_64"
        result = subprocess.run([sys.executable, SCRIPT, "--arch", other, "--package-from", self.work,
                                 "--output", self.work / "bad"], text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"expected a Linux {other} ELF", result.stdout)


if __name__ == "__main__":
    unittest.main()
