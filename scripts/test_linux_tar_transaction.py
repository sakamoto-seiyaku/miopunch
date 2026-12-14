"""Fault injection at the tar archive's actual copy, link and commit boundaries."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
PACK = ROOT / "packaging/linux"


class TarTransaction(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=ROOT / "scripts")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        paths = {
            "/usr/local": '"$HOME/system"',
            "/usr/bin/miocube": '"$HOME/deb/bin/miocube"',
            "/usr/bin/MioCube-Onboarding": '"$HOME/deb/bin/MioCube-Onboarding"',
            "/usr/lib/systemd/system": '"$HOME/deb/usr/lib/systemd/system"',
            "/lib/systemd/system": '"$HOME/deb/lib/systemd/system"',
            "/etc/systemd/system": '"$HOME/etc/systemd/system"',
            "/run/systemd/system": '"$HOME/run/systemd/system"',
        }
        # The fixture has no running systemd manager. Leave its run directory
        # absent and redirect only absolute paths, not paths below $prefix.
        pattern = re.compile(r"(?<![\w/])(?:" + "|".join(map(re.escape, paths)) + ")")
        for script in ("install.sh", "uninstall.sh"):
            text = pattern.sub(lambda match: paths[match[0]], (PACK / script).read_text())
            (self.root / script).write_text(text)
        for name in ("bin/miocube", "bin/MioCube-Onboarding", "share/systemd/user/miocube-user.service",
                     "lib/systemd/system/miocube.service"):
            path = self.root / "payload" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode() * 2048)
        self.tools = self.root / "tools"
        self.tools.mkdir()
        for tool, body in {
            "id": "echo 0",
            "systemctl": "exit 1",
            "dpkg-query": "exit 1",
            "stat": """
for target do :; done
case "$FAULT:$target" in
    split:*/bin/*|split:*/bin)
        case "$2" in
            %d:%i) echo "123456789:$(/usr/bin/stat -c %i "$target")" ;;
            %d) echo 123456789 ;;
            *) exit 1 ;;
        esac ;;
    *) exec /usr/bin/stat "$@" ;;
esac
""",
            "sync": """
[ "$1" = -f ] || exit 1
shift
if [ "$1" != -- ]; then
    echo state >>"$HOME/fences"
    exit 0
fi
shift
case "$2$1" in *"/system/"*) base=$HOME/system ;; *) base=$HOME/.local ;; esac
state=$base/lib/miocube-tar
if [ -f "$state/manifest" ]; then phase=removed
elif [ -f "$state/publishing" ]; then phase=linked
else phase=staged
fi
for target do
    [ -d "$target" ] || exit 1
    echo "$phase" >>"$HOME/fences"
done
[ "$#" -gt 0 ] && [ "$FAULT" != "$phase" ]
""",
            "cat": """
case "$FAULT:$1" in
    before:payload/bin/*) kill -KILL "$PPID"; exit 1 ;;
    full:payload/bin/*) head -c 16 "$1"; echo "No space left on device" >&2; exit 1 ;;
esac
if [ "$FAULT" = "copy:$1" ]; then
    head -c 16 "$1"
    kill -KILL "$PPID"
    exit 1
fi
exec /bin/cat "$@"
""",
            "ln": """
for dest do :; done
case "$FAULT:$dest" in race:*/bin/miocube) echo occupied >"$dest" ;; esac
/bin/ln "$@" || exit 1
case "$FAULT:$dest" in published:*/bin/miocube|last:*/uninstall.sh) kill -KILL "$PPID" ;; esac
""",
        }.items():
            script = self.tools / tool
            script.write_text("#!/bin/sh\n" + body + "\n")
            script.chmod(0o755)

    def invoke(self, script, fault="", success=True):
        env = dict(os.environ, HOME=str(self.root), PATH=f"{self.tools}:/usr/bin:/bin", FAULT=fault)
        result = subprocess.run(["sh", script, self.scope], cwd=self.root, env=env, capture_output=True)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result

    def scopes(self):
        for self.scope, directory in (("--user", ".local"), ("--system", "system")):
            self.prefix = self.root / directory
            self.state = self.prefix / "lib/miocube-tar"
            yield self.scope

    def assert_clean(self):
        self.assertFalse(self.state.exists())
        self.assertFalse(any(p.is_file() or p.name.startswith(".miocube-") for p in self.prefix.rglob("*")))

    def test_one_payload_fence_per_device_per_phase(self):
        fences = self.root / "fences"
        for scope in self.scopes():
            for fault, devices in (("", 1), ("split", 2)):
                with self.subTest(scope=scope, devices=devices):
                    fences.write_text("")
                    self.invoke("install.sh", fault)
                    self.assertEqual(fences.read_text().splitlines(),
                                     ["state"] + ["staged"] * devices + ["state"]
                                     + ["linked"] * devices + ["state", "state"])
                    fences.write_text("")
                    self.invoke("uninstall.sh", fault)
                    self.assertEqual(fences.read_text().splitlines(), ["removed"] * devices + ["state"])
                    self.assert_clean()

    def test_failed_fence_keeps_replay_record(self):
        for scope in self.scopes():
            for phase, record in (("staged", "plan"), ("linked", "publishing"), ("removed", "manifest")):
                with self.subTest(scope=scope, phase=phase):
                    if phase == "removed":
                        self.invoke("install.sh")
                        self.invoke("uninstall.sh", phase, False)
                    else:
                        self.invoke("install.sh", phase, False)
                    self.assertTrue((self.state / record).is_file())
                    self.assertEqual((self.prefix / "bin/miocube").exists(), phase == "linked")
                    fences = self.root / "fences"
                    fences.write_text("")
                    self.invoke("uninstall.sh")
                    self.assertEqual(fences.read_text().splitlines(), [phase, "state"])
                    self.assert_clean()

    def test_installed_entry_survives_failed_removal_and_retries_without_archive(self):
        for scope in self.scopes():
            with self.subTest(scope=scope):
                installed = self.invoke("install.sh")
                command = installed.stdout.decode().split("Uninstall: ")[1].strip()
                entry = self.state / "uninstall.sh"
                self.assertEqual(command, f"{entry} {scope}")
                archive = self.root / "uninstall.sh"
                archive.rename(self.root / "hidden")
                replacement = self.prefix / "bin/miocube"
                replacement.write_text("user replacement")
                self.invoke(entry, "removed", False)
                self.assertTrue(os.access(entry, os.X_OK))
                self.assertTrue((self.state / "manifest").is_file())
                self.assertFalse((self.prefix / "bin/MioCube-Onboarding").exists())
                self.invoke(entry)
                self.assertEqual(replacement.read_text(), "user replacement")
                replacement.unlink()
                self.assert_clean()
                (self.root / "hidden").rename(archive)

    def test_interruption_then_retry_or_archive_rollback(self):
        for scope in self.scopes():
            for fault in ("before", "copy:payload/bin/miocube", "copy:payload/bin/MioCube-Onboarding",
                          "full", "copy:uninstall.sh", "published", "last"):
                with self.subTest(scope=scope, fault=fault):
                    for retry in (False, True):
                        result = self.invoke("install.sh", fault, False)
                        if fault == "full":
                            self.assertIn(b"No space left", result.stderr)
                        else:
                            self.assertEqual(result.returncode, -9, result.stderr)
                        if fault.startswith("copy:"):
                            staged = list(self.prefix.rglob(".miocube-*/item"))
                            self.assertIn(16, [path.stat().st_size for path in staged])
                        for source in (self.root / "payload/bin").iterdir():
                            dest = self.prefix / "bin" / source.name
                            if dest.exists():
                                self.assertEqual(dest.read_bytes(), source.read_bytes())
                        if retry:
                            self.invoke("install.sh")
                            self.assertTrue((self.state / "manifest").is_file())
                            for source in (self.root / "payload/bin").iterdir():
                                self.assertEqual((self.prefix / "bin" / source.name).read_bytes(),
                                                 source.read_bytes())
                            self.assertFalse((self.state / "plan").exists())
                            self.assertEqual((self.state / "uninstall.sh").read_bytes(),
                                             (self.root / "uninstall.sh").read_bytes())
                            self.invoke(self.state / "uninstall.sh")
                        else:
                            self.invoke("uninstall.sh")
                        self.assert_clean()

    def test_replacement_and_concurrent_destination_survive(self):
        for scope in self.scopes():
            for fault in ("race", "published"):
                with self.subTest(scope=scope, fault=fault):
                    self.invoke("install.sh", fault, False)
                    dest = self.prefix / "bin/miocube"
                    if fault == "published":
                        other = dest.with_suffix(".replacement")
                        other.write_bytes(dest.read_bytes())
                        other.replace(dest)
                    else:
                        self.assertEqual(dest.read_text(), "occupied\n")
                    inode = dest.stat().st_ino
                    self.invoke("install.sh", success=False)
                    self.invoke("uninstall.sh")
                    self.assertEqual(dest.stat().st_ino, inode)
                    dest.unlink()
                    self.assert_clean()


if __name__ == "__main__":
    unittest.main()
