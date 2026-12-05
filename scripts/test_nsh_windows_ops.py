#!/usr/bin/env python3
"""Unit tests for scripts/nsh_windows_ops.py path, BOM, and Session-1 helpers."""

import base64
import json
from pathlib import Path
import tempfile
import unittest

import nsh_windows_e2e as e2e
import nsh_windows_ops as ops


class NshWindowsOpsTests(unittest.TestCase):
    def test_wsl_and_windows_drive_path_roundtrip(self):
        win = r"C:\Users\stati\AppData\Local\Temp\miocube-manual-live"
        wsl = ops.windows_to_wsl_path(win)
        self.assertEqual(wsl, Path("/mnt/c/Users/stati/AppData/Local/Temp/miocube-manual-live"))
        self.assertEqual(ops.wsl_to_windows_path(Path("/mnt/c/Users")), r"C:\Users")

    def test_parse_targets_distinguishes_local_wsl_from_ssh_hosts(self):
        targets = ops.parse_targets("main, laptop, u22sz, main")
        self.assertEqual([t.name for t in targets], ["main", "laptop", "u22sz"])
        self.assertEqual(targets[0].transport, "wsl")
        self.assertIsNone(targets[0].ssh_host)
        self.assertEqual(targets[1].transport, "ssh")
        self.assertEqual(targets[1].ssh_host, "laptop")

    def test_encode_powershell_forces_utf8_console_and_utf16le_wire(self):
        encoded = ops.encode_powershell("Write-Output '链路信息 · 停止测速'")
        decoded = base64.b64decode(encoded).decode("utf-16le")
        self.assertIn("[System.Text.Encoding]::UTF8", decoded)
        self.assertIn("链路信息 · 停止测速", decoded)

    def test_session1_launch_uses_interactive_logon_and_deletes_registration(self):
        ps = ops.build_session1_launch_ps("'C:\\app\\MioCube-Onboarding.exe'", "--share-host", "'C:\\app'")
        self.assertIn("$def.Principal.LogonType = 3", ps)
        self.assertIn("$def.Principal.RunLevel = 0", ps)
        self.assertIn("$folder.DeleteTask($taskName, 0)", ps)

    def test_pair_registry_resolves_per_host_profiles_and_overrides(self):
        with tempfile.TemporaryDirectory() as tmp:
            pairs_file = Path(tmp) / "windows-pairs.json"
            h1, c1 = ops.parse_host_spec(r"main=C:\Users\stati\profile-a")
            h2, c2 = ops.parse_host_spec(r"u22sz=C:\Users\zy\profile-b|C:\Users\zy\live")
            ops.save_pairs({"pair-1": {"hosts": {h1: c1, h2: c2}}}, pairs_file)
            bindings = ops.resolve_bindings(pair="pair-1", hosts=None, pairs_file=pairs_file)
            self.assertEqual([b.target.name for b in bindings], ["main", "u22sz"])
            self.assertEqual(bindings[0].data_dir, r"C:\Users\stati\profile-a")
            self.assertEqual(bindings[1].data_dir, r"C:\Users\zy\profile-b")
            self.assertEqual(bindings[1].install_dir, r"C:\Users\zy\live")

    def test_summarize_link_log_lines_extracts_direct_path_and_switches(self):
        lines = [
            json.dumps({
                "event": "member-path",
                "result": "selected",
                "peer": "peer-a",
                "detail": {
                    "kind": "direct",
                    "pathId": "3",
                    "addressScope": "private-lan",
                    "transport": {"transport": "udp", "addressScope": "private-lan"},
                    "stats": {"minRttUs": 2100, "rttUs": 3400},
                },
            }),
        ]
        summary = ops.summarize_link_log_lines(lines)
        self.assertEqual(summary["selectedKind"], "direct")
        self.assertEqual(summary["selectedPathId"], "3")
        self.assertEqual(summary["addressScope"], "private-lan")
        self.assertEqual(summary["transport"], "udp")
        self.assertEqual(summary["pathSwitches"], 1)
        self.assertEqual(summary["minRttUs"], 2100)

    def test_ui_helpers_and_json_parser(self):
        ps = ops.build_ui_helpers_ps()
        self.assertIn("TreeWalker]::RawViewWalker", ps)
        self.assertIn("PrintWindow", ps)
        self.assertIn("NativeWindowHandle", ps)
        self.assertIn("ProcessIdProperty", ps)
        parsed = ops.parse_exec_ps_json(
            {"exit": 0, "stdout": "noise\n{\"host\":\"main\",\"ok\":true}\n", "stderr": ""},
            "main",
        )
        self.assertEqual(parsed, {"host": "main", "ok": True})
        with self.assertRaises(RuntimeError):
            ops.parse_exec_ps_json({"exit": 1, "stdout": "", "stderr": "boom"}, "laptop")

    def test_e2e_scenario_parsing_and_run_dir_rotation(self):
        self.assertEqual(e2e.parse_scenarios("core"), ["link", "clipboard", "files", "input"])
        self.assertEqual(e2e.parse_scenarios("all"), ["link", "clipboard", "files", "input", "stream"])
        self.assertEqual(e2e.parse_scenarios("clipboard,link,clipboard"), ["clipboard", "link"])
        with self.assertRaises(ValueError):
            e2e.parse_scenarios("unknown")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dirs = []
            for _ in range(5):
                d = e2e.allocate_run_dir(root, keep=3)
                dirs.append(d)
            remaining = [p for p in root.iterdir() if p.is_dir() and p.name.startswith("win-e2e-")]
            self.assertEqual(len(remaining), 3)
            self.assertIn(dirs[-1], remaining)

    def test_anchor_skips_diagnostic_strip_and_stdin_uses_readline(self):
        self.assertIn("ReadLine()", ops.STDIN_RUNNER_COMMAND)
        dump = {
            "texts": [
                "链路：会话 1/2 · LAPTOP 直连 · 内网（private-lan）",
                "DESKTOP-NENAA6F",
                "Ping",
                "LAPTOP",
                "Ping",
            ]
        }
        self.assertEqual(e2e._find_anchor(dump, "LAPTOP"), "LAPTOP")
        stream_dump = {
            "texts": [
                "链路：会话 1/2 · LAPTOP 直连",
                "MAIN · 246a2eae62b0",
                "LAPTOP · 562d9f1a0c10",
            ]
        }
        self.assertEqual(e2e._find_anchor(stream_dump, "LAPTOP"), "LAPTOP · 562d9f1a0c10")


if __name__ == "__main__":
    unittest.main()
