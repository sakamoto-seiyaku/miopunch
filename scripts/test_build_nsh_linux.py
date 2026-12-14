"""Run offline packaging from a minimal source tree, independent of local artwork."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
ICONS = {"assets/icons/" + name for name in
         ("light/master.svg", "light/16.svg", "light/24.svg", "mono/mark-24.svg")}
GUI = "MioCube-Onboarding"
ARCH = platform.machine()


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs)


class LinuxDeliveryTargets(unittest.TestCase):
    def test_gate_checks_the_shipped_linux_entry(self):
        with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
            import build_nsh_linux as linux

        plan = linux.cache.linux_delivery_targets
        self.assertEqual(set(plan("debug", False)), {"miocube"})
        self.assertIn("miocube-cli", plan("debug", False)["miocube"])
        with self.assertRaisesRegex(ValueError, "requires miocube"):
            linux.stage(None, {"miocube-client": Path("offline")}, ARCH)
        self.assertEqual(set(plan("debug", True)), {"miocube", GUI})
        gate = dict(linux.cache.gate_steps())["nsh-linux-gui"]
        self.assertEqual(gate, plan("check", True)[GUI])
        self.assertIn("linux-gui", gate)
        self.assertIn("--lib", gate)
        self.assertNotIn("--bins", gate)
        self.assertEqual(plan("debug", True)[GUI], ["rustc", "--crate-type", "bin", *gate[1:]])


class LinuxPackageHostOwnership(unittest.TestCase):
    """Run the shipped entry points against an isolated manager and proc view."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.deb = self.root / "deb/bin/miocube"
        self.tar = self.root / "tar/bin/miocube"
        self.deb_unit = self.root / "deb/lib/systemd/system/miocube.service"
        self.tar_unit = self.root / "tar/lib/systemd/system/miocube.service"
        self.localapi = self.root / "run/miocube/localapi.sock"
        self.process = self.root / "proc/42"
        self.commands = self.root / "commands"
        self.commands.touch()
        self.manager = self.root / "manager"
        self.manager.mkdir()
        for directory in ("proc/1", "proc/net", "proc/42/fd", "run/systemd/system",
                          "run/miocube", "var/lib", "tar/bin", "etc/systemd/system"):
            (self.root / directory).mkdir(parents=True)
        (self.root / "proc/1/comm").write_text("systemd\n")
        (self.root / "proc/ping_group_range").write_text("0 2147483647\n")
        # LocalAPI status exits 3 for a reachable but unconfigured daemon.
        self.script(self.deb, """echo status >>"$CASE/commands"
printf '{"status":"unconfigured","host_mode":"unix_daemon"}\n'
exit 3
""")
        self.deb_unit.parent.mkdir(parents=True)
        self.deb_unit.write_text("[Unit]\nDescription=Debian host\n")
        (self.root / "legacy").symlink_to(self.root / "deb/lib")
        # A regular fixture stands in for the filesystem socket entry; the
        # test controls the listener inode and proc FD link independently.
        self.localapi.touch()
        self.set_unit(self.deb_unit, self.deb)
        self.set_process(self.deb, owns_socket=True)

        # Redirect only fixed paths in the copied scripts, never on the host.
        paths = {
            "/usr/local": "tar", "/usr/bin/miocube": "deb/bin/miocube",
            "/usr/bin/MioCube-Onboarding": "deb/bin/MioCube-Onboarding",
            "/usr/lib/systemd": "deb/lib/systemd", "/lib/systemd/system": "legacy/systemd/system",
            "/etc/systemd/system": "etc/systemd/system", "/var/lib/miocube": "var/lib/miocube",
            "/run/miocube": "run/miocube", "/run/systemd": "run/systemd",
            "/proc/net/unix": "proc/net/unix", "/proc/1/comm": "proc/1/comm", "/proc/$pid": "proc/$pid",
            "/proc/sys/net/ipv4/ping_group_range": "proc/ping_group_range",
        }
        # The fixed /lib path is distinct from a suffix of $prefix or /usr/local.
        pattern = re.compile(r"(?<![\w/])(?:" + "|".join(map(re.escape, paths)) + ")")
        pack = ROOT / "packaging/linux"
        for name in ("debian/postinst", "debian/prerm", "debian/postrm", "install.sh", "uninstall.sh"):
            path = self.root / Path(name).name
            source = (pack / name).read_text().removeprefix("#!/bin/sh\n")
            source = source.replace('[ -S "$socket" ]', '[ -f "$socket" ]')
            self.script(path, pattern.sub(lambda m: str(self.root / paths[m[0]]), source))
        for name, body in {
            "systemctl": """
case "$1" in
    daemon-reload)
        if [ "${TAR_RELOAD:-}" = yes ] && [ -f "$TAR_UNIT" ]; then
            echo loaded >"$CASE/manager/LoadState"
            echo "$TAR_UNIT" >"$CASE/manager/FragmentPath"
            printf '{ path=%s ; argv[]=%s daemon --data-dir %s/var/lib/miocube --socket %s/run/miocube/localapi.sock ; ignore_errors=no ; pid=0 }\n' \
                "$TAR_EXE" "$TAR_EXE" "$CASE" "$CASE" >"$CASE/manager/ExecStart"
        fi ;;
    show)
        property=${2#--property=}
        cat "$CASE/manager/$property" ;;
    is-active) [ "$(cat "$CASE/manager/ActiveState")" = active ] ;;
    is-enabled) [ -f "$CASE/enabled" ] ;;
    *) exit 99 ;;
esac
""",
            "deb-systemd-helper": 'echo "helper:$*" >>"$CASE/commands"',
            "deb-systemd-invoke": """
echo "invoke:$*" >>"$CASE/commands"
case "$1" in
    start|restart)
        if [ "${NEW_HOST:-}" = yes ]; then
            ln -sfn "$DEB_EXE" "$CASE/proc/42/exe"
            echo active >"$CASE/manager/ActiveState"
            echo 42 >"$CASE/manager/MainPID"
        fi ;;
    stop)
        echo inactive >"$CASE/manager/ActiveState"
        echo 0 >"$CASE/manager/MainPID" ;;
    *) exit 99 ;;
esac
""",
            "getent": """
case "$1" in
    group) echo miocube:x:100: ;;
    passwd) echo miocube:x:100:100::/var/lib/miocube:/usr/sbin/nologin ;;
esac
""",
            "id": 'case "$*" in -u) echo 0 ;; *) echo 100 ;; esac',
            "chown": "exit 0",
            "install": 'for path do :; done\nmkdir -p "$path"',
            "dpkg-query": "exit 1",
            "sleep": "exit 0",
            "update-desktop-database": "exit 0",
            "gtk-update-icon-cache": "exit 0",
        }.items():
            self.script(self.tools / name, body)

    def script(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)

    def manager_state(self, **props):
        for key, value in props.items():
            (self.manager / key).write_text(f"{value}\n")

    def set_unit(self, fragment, executable):
        self.manager_state(LoadState="loaded", FragmentPath=fragment, ExecStart=(
            f"{{ path={executable} ; argv[]={executable} daemon --data-dir {self.root}/var/lib/miocube"
            f" --socket {self.localapi} ; ignore_errors=no ; pid=42 }}"
        ))

    def set_process(self, executable, *, owns_socket):
        self.manager_state(MainPID=42, InvocationID="invocation-a", ActiveState="active")
        proc_exe = self.process / "exe"
        proc_exe.unlink(missing_ok=True)
        proc_exe.symlink_to(executable)
        (self.root / "proc/net/unix").write_text(
            f"0: 00000002 00000000 00010000 0001 01 12345 {self.localapi}\n")
        fd = self.process / "fd/5"
        fd.unlink(missing_ok=True)
        fd.symlink_to("socket:[12345]" if owns_socket else "socket:[67890]")

    def invoke(self, script, *args, succeeds=True, **extra_env):
        env = dict(os.environ, PATH=f"{self.tools}:/usr/bin:/bin", CASE=str(self.root),
                   TAR_UNIT=str(self.tar_unit), TAR_EXE=str(self.tar), DEB_EXE=str(self.deb),
                   **extra_env)
        result = subprocess.run(["sh", script, *args], cwd=self.root, env=env,
                                text=True, capture_output=True, timeout=15)
        self.assertEqual(result.returncode == 0, succeeds, result.stdout + result.stderr)
        return result

    def test_debian_rejects_residual_tar_fragment_and_changed_execstart_before_enable(self):
        self.tar_unit.parent.mkdir(parents=True)
        self.tar_unit.write_text("locally modified")
        self.manager_state(MainPID=0, ActiveState="inactive")
        result = self.invoke("postinst", "configure", succeeds=False)
        self.assertIn("uninstall.sh --system", result.stderr)
        self.assertEqual(self.tar_unit.read_text(), "locally modified")
        self.tar_unit.unlink()
        self.set_unit(self.deb_unit, self.tar)
        self.invoke("postinst", "configure", succeeds=False)
        self.assertEqual(self.commands.read_text(), "")

    def test_debian_upgrade_replaces_old_inode_before_health_read(self):
        self.set_unit(self.root / "legacy/systemd/system/miocube.service", self.deb)
        self.set_process(f"{self.deb} (deleted)", owns_socket=True)
        self.invoke("postinst", "configure", "previous-version", succeeds=False)
        self.assertTrue(self.commands.read_text().endswith("invoke:restart miocube.service\n"))
        self.invoke("postinst", "configure", "previous-version", NEW_HOST="yes")
        self.assertTrue(self.commands.read_text().endswith("invoke:restart miocube.service\nstatus\n"))

    def test_debian_starts_fresh_enabled_install_but_leaves_inactive_upgrade_stopped(self):
        self.manager_state(MainPID=0, ActiveState="inactive")
        (self.root / "enabled").touch()
        self.invoke("postinst", "configure", "previous-version")
        self.assertNotIn("invoke:", self.commands.read_text())
        self.invoke("postinst", "configure", NEW_HOST="yes")
        self.assertTrue(self.commands.read_text().endswith("invoke:start miocube.service\nstatus\n"))

    def test_debian_rejects_status_from_another_process_and_accepts_owned_socket(self):
        self.set_process(self.tar, owns_socket=True)
        self.invoke("postinst", "configure", succeeds=False)
        self.assertEqual(self.commands.read_text(), "")
        self.set_process(self.deb, owns_socket=False)
        self.invoke("postinst", "configure", succeeds=False)
        self.assertTrue(self.commands.read_text().endswith("invoke:restart miocube.service\n"))
        self.set_process(self.deb, owns_socket=True)
        self.invoke("postinst", "configure")
        self.assertTrue(self.commands.read_text().endswith("status\n"))

    def test_debian_rejects_status_when_ownership_changes_during_read(self):
        self.script(self.deb, """echo status >>"$CASE/commands"
printf 'changed-%s\n' "$$" >"$CASE/manager/InvocationID"
printf '{"status":"unconfigured","host_mode":"unix_daemon"}\n'
exit 3
""")
        self.invoke("postinst", "configure", succeeds=False)
        self.assertIn("status\n", self.commands.read_text())

    def test_debian_remove_and_purge_leave_foreign_host_and_enablement_alone(self):
        self.set_unit(self.tar_unit, self.tar)
        self.set_process(self.tar, owns_socket=True)
        self.invoke("prerm", "remove", succeeds=False)
        self.assertEqual(self.commands.read_text(), "")
        self.set_unit(self.deb_unit, self.deb)
        self.set_process(self.deb, owns_socket=True)
        self.invoke("prerm", "remove")
        self.deb_unit.unlink()
        link = self.root / "etc/systemd/system/multi-user.target.wants/miocube.service"
        link.parent.mkdir()
        link.symlink_to(self.tar_unit)
        self.invoke("postrm", "purge", succeeds=False)
        self.assertEqual(link.readlink(), self.tar_unit)
        self.assertEqual(self.commands.read_text(), "invoke:stop miocube.service\n")
        link.unlink()
        link.symlink_to(self.deb_unit)
        self.invoke("postrm", "purge")
        self.assertIn(f"helper:purge {self.deb_unit}\n", self.commands.read_text())

    def test_system_tar_refuses_debian_then_installs_only_its_inactive_unit(self):
        # A partial Debian removal may leave the unit without the binary.
        self.deb.unlink()
        self.invoke("install.sh", "--system", succeeds=False)
        self.deb_unit.unlink()
        self.manager_state(LoadState="loaded", MainPID=0, ActiveState="inactive")
        self.invoke("install.sh", "--system", succeeds=False)
        self.manager_state(LoadState="not-found")
        for name in ("bin/miocube", "share/doc/miocube/README.md",
                     "lib/systemd/system/miocube.service"):
            path = self.root / "payload" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        self.invoke("install.sh", "--system", TAR_RELOAD="yes")
        self.assertTrue(self.tar.is_file())
        self.set_process(self.tar, owns_socket=True)
        self.invoke("uninstall.sh", "--system", succeeds=False)
        self.assertTrue(self.tar.is_file())
        self.manager_state(MainPID=0, ActiveState="inactive")
        self.tar_unit.write_text("locally modified")
        self.invoke("uninstall.sh", "--system")
        self.assertFalse(self.tar.exists())
        self.assertEqual(self.tar_unit.read_text(), "locally modified")


class LinuxPackages(unittest.TestCase):
    def setUp(self):
        base = ROOT / ".artifacts"
        base.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=base)
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.source = self.work / "source"
        for name in ("packaging/linux", "packaging/systemd", "LICENSES"):
            shutil.copytree(ROOT / name, self.source / name)
        for name in ("scripts/build_nsh_linux.py", "scripts/cargo_cache.py", "scripts/pin_artifact.py",
                     "scripts/frozen_build.py", "scripts/build_native_client.py", ".cargo/config.toml",
                     "scripts/linux-mold-linker.sh", "scripts/windows-lld-linker.sh", "Cargo.lock",
                     "crates/miocube-cli/Cargo.toml", "platform/nsh-onboarding/Cargo.toml",
                     "platform/linux/README.md", "LICENSE"):
            dest = self.source / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, dest)
        (self.source / "Cargo.toml").write_text("[workspace]\nmembers = []\n")
        self.script = self.source / "scripts/build_nsh_linux.py"
        for binary in ("miocube", GUI):
            shutil.copyfile("/bin/true", self.work / binary)

    def build(self, label, *options):
        dest = self.work / label
        result = subprocess.run([sys.executable, self.script, "--arch", ARCH, "--package-from", self.work,
                                 "--output", dest, *options], cwd=ROOT, capture_output=True, text=True,
                                env=dict(os.environ, SOURCE_DATE_EPOCH="1700000000"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        receipt = json.loads((dest / "build.json").read_text())
        self.assertEqual(receipt["exit"], 0)
        return {Path(path).name: Path(path) for path in receipt["packages"]}

    def artwork(self, names):
        for name in names:
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">'
                            f'<title>{name}</title><circle cx="12" cy="12" r="10"/></svg>')

    def test_exact_preflight_before_build_or_repack(self):
        for missing in [ICONS, *({name} for name in sorted(ICONS))]:
            self.artwork((ICONS - missing) | {"assets/icons/spare.svg"})
            for name in missing:
                (self.source / name).unlink(missing_ok=True)
            for mode in (["--check"], ["--package-from", self.work]):
                result = subprocess.run([sys.executable, self.script, "--with-gui", *mode],
                                        text=True, capture_output=True)
                self.assertEqual(result.returncode, 2)
                self.assertTrue(result.stderr.endswith("Missing GUI icons: " + ", ".join(sorted(missing)) + "\n"),
                                result.stderr)
            label = "headless-" + Path(sorted(missing)[0]).stem + str(len(missing))
            self.assertEqual(len(self.build(label, "--headless")), 2)
            inputs = json.loads((self.work / label / "inputs.json").read_text())
            self.assertFalse(any(name.startswith("assets/") for name in inputs))

    def test_desktop_packages(self):
        self.artwork(ICONS | {"assets/icons/spare.svg"})
        packages = self.build("first", "--format", "all", "--with-gui")
        version = tomllib.loads((ROOT / "crates/miocube-cli/Cargo.toml").read_text())["package"]["version"]
        deb_arch = {"x86_64": "amd64", "aarch64": "arm64"}[ARCH]
        deb = packages[f"miocube_{version}_{deb_arch}.deb"]
        bundle = packages[f"miocube-linux-{ARCH}.tar.gz"]
        self.assertEqual(len(packages), 2)
        inputs = json.loads((self.work / "first/inputs.json").read_text())
        self.assertEqual({name for name in inputs if name.startswith("assets/")}, ICONS)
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
        self.assertEqual((icons / "scalable/apps/miocube.svg").read_bytes(),
                         (self.source / "assets/icons/light/master.svg").read_bytes())
        self.assertEqual((icons / "symbolic/apps/miocube-symbolic.svg").read_bytes(),
                         (self.source / "assets/icons/mono/mark-24.svg").read_bytes())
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
        user_unit = tree / "payload/share/systemd/user/miocube-user.service"
        # The installed unit selects the same profile as a bare foreground
        # daemon; only the runtime socket is explicitly set by systemd.
        self.assertEqual([line for line in user_unit.read_text().splitlines() if line.startswith("ExecStart=")],
                         ["ExecStart=%h/.local/bin/miocube daemon --socket %t/miocube/localapi.sock"])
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

    def test_web_app_pins_survive_receipt_removal_and_rotate_separately(self):
        with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
            import build_browser_client as web
            import cargo_cache as cache
            import pin_artifact as pins

        store = self.work / ".artifacts"
        runs = store / "runs"
        web_apps = []
        shared = []

        def publish_web(index):
            with tempfile.TemporaryDirectory(dir=self.work) as receipt, ExitStack() as active:
                site = Path(receipt) / "web-app"
                (site / "pkg").mkdir(parents=True)
                (site / "pkg/sdk.js").write_text(str(index))
                release = {"artifacts": web.file_manifest(site), "version": str(index)}
                (site / "release.json").write_text(json.dumps(release))
                web_apps.append(web.pin_web_app(site, release, active))

        def check_web(index):
            app = web_apps[index]
            self.assertEqual(json.loads((app / "release.json").read_text())["version"], str(index))
            self.assertEqual((app / "pkg/sdk.js").read_text(), str(index))

        def publish_shared(index):
            run = runs / f"linux-{index}"
            source = self.work / "package"
            source.write_text(f"linux-{index}")
            with ExitStack() as active:
                # Exercise reservation on creation and on the first pin.
                if index % 2:
                    pins.create_artifact_directory(run, active, store=store)
                shared.append(pins.pin_artifact(source, run / "package", store=store, min_free=0))
            os.utime(run, (index, index))

        with patch.object(web, "ROOT", self.work):
            publish_web(0)
            for i in range(3):
                publish_shared(i)
            check_web(0)

            with ExitStack() as active:
                pins.hold_run(web_apps[0], active, store=store)
                pins.hold_run(shared[1], active, store=store)
                for i in range(1, 5):
                    publish_web(i)
                    publish_shared(i + 2)
                pins.prune_runs(store=store)
                self.assertEqual({p for p in web_apps if p.exists()}, {web_apps[0], *web_apps[-3:]})
                self.assertEqual({p for p in shared if p.exists()}, {shared[1], *shared[-3:]})
                check_web(0)
                self.assertEqual(shared[1].read_text(), "linux-1")

        report = cache.prune_stale_outputs(self.work / "target", root=self.work, keep_versions=2, artifacts=store)
        self.assertEqual(report["artifactsPruned"], {"removedRuns": 4, "gcBlobs": 6, "removedReceipts": 0})
        self.assertEqual({p for p in web_apps if p.exists()}, set(web_apps[-2:]))
        self.assertEqual({p for p in shared if p.exists()}, set(shared[-2:]))
        for i in (3, 4):
            check_web(i)

    def test_mismatched_architecture_is_rejected(self):
        other = "aarch64" if ARCH == "x86_64" else "x86_64"
        result = subprocess.run([sys.executable, self.script, "--arch", other, "--package-from", self.work,
                                 "--output", self.work / "bad"], text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"expected a Linux {other} ELF", result.stdout)


if __name__ == "__main__":
    unittest.main()
