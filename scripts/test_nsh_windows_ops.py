#!/usr/bin/env python3
"""Unit tests for scripts/nsh_windows_ops.py path, BOM, and Session-1 helpers."""

import base64
import json
from pathlib import Path
import tempfile
import unittest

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


if __name__ == "__main__":
    unittest.main()
