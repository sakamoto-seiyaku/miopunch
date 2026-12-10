"""Unit tests for the Windows Service E2E PowerShell probes."""

from pathlib import Path
import re
import sys
import unittest
from unittest import mock
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))

import nsh_windows_e2e as e2e


class ServiceSasScriptTests(unittest.TestCase):
    def test_escape_uses_first_exposed_viewport_point_and_rechecks_before_sending(self):
        viewer = mock.sentinel.viewer
        with mock.patch.object(e2e, "_service_console") as invoke:
            e2e._send_sas_escape(viewer)

        invoke.assert_called_once_with(viewer, mock.ANY)
        body = invoke.call_args.args[1].removeprefix(e2e.build_ui_helpers_ps())
        self.assertEqual(re.findall(r"\((0\.\d+, 0\.\d+)\)", body), [
            "0.50, 0.60", "0.38, 0.60", "0.62, 0.60",
            "0.50, 0.72", "0.38, 0.72", "0.62, 0.72",
            "0.50, 0.45", "0.38, 0.45", "0.62, 0.45",
            "0.25, 0.60", "0.75, 0.60", "0.25, 0.75", "0.75, 0.75",
        ])
        search, send = body.split("Start-Sleep -Milliseconds 150", 1)
        hit = "[MioWin32Ui]::WindowFromPoint($pt) -eq $window.Hwnd"
        self.assertIn(f"if ({hit}) {{\n            $found = $true\n            break", search)
        self.assertIn("throw 'viewer viewport is occluded at all candidate points'", search)
        self.assertIn("SetCursorPos($pt.X, $pt.Y)", search)
        self.assertNotIn("GetAncestor", body)

        guards, keys = send.split("[MioWin32Ui]::keybd_event", 1)
        self.assertIn("[MioWin32Ui]::GetForegroundWindow() -eq $window.Hwnd", guards)
        self.assertIn(hit, guards)
        self.assertIn("(0x1B, 0x01, 0, [UIntPtr]::Zero)", keys)
        self.assertIn("try { Start-Sleep -Milliseconds 50 }", keys)
        self.assertIn("finally { [MioWin32Ui]::keybd_event(0x1B, 0x01, 2, [UIntPtr]::Zero) }", keys)

    def test_resumed_video_requires_five_exposed_points_and_preserves_color_proof(self):
        host, viewer = mock.sentinel.host, mock.sentinel.viewer
        replies = {host: {"painted": True}, viewer: {"presentedFramesAtLeast": 2}}
        with mock.patch.object(e2e.uuid, "uuid4", return_value=uuid.UUID(int=1)), \
             mock.patch.object(e2e, "_service_console", side_effect=lambda binding, *a, **kw: replies[binding]) as invoke:
            result = e2e._verify_resumed_sas_video(host, viewer, "h264")

        scripts = {call.args[0]: call.args[1].removeprefix(e2e.build_ui_helpers_ps())
                   for call in invoke.call_args_list}
        paint, watch = scripts[host], scripts[viewer]
        self.assertIn("[int]($screen.Width * 0.26), [int]($screen.Height * 0.26)", paint)
        self.assertIn("[int]($screen.Width * 0.48), [int]($screen.Height * 0.48)", paint)
        self.assertIn(f"foreach ($color in @({e2e.ps_quote('Blue')}, {e2e.ps_quote('Yellow')}))", paint)
        self.assertIn("$f.BackColor = [Drawing.Color]::FromName($color)", paint)
        sample, match = watch.split("$colors = @('0,0,255', '255,255,0')", 1)
        self.assertEqual(re.findall(r"\((0\.\d+, 0\.\d+)\)", sample), [
            "0.50, 0.50", "0.38, 0.50", "0.62, 0.50",
            "0.50, 0.62", "0.38, 0.62", "0.62, 0.62",
            "0.50, 0.40", "0.38, 0.40", "0.62, 0.40",
        ])
        self.assertIn("$x = $cx - 16\n        $y = $cy - 16", sample)
        self.assertIn("$right = $x + 31\n        $bottom = $y + 31", sample)
        self.assertIn("foreach ($probe in @(($cx, $cy), ($x, $y), ($right, $y), "
                      "($x, $bottom), ($right, $bottom)))", sample)
        self.assertIn(":sample foreach ($candidate in @(", sample)
        self.assertIn("if (-not ([MioWin32Ui]::WindowFromPoint($pt) -eq $window.Hwnd)) {\n"
                      "                continue sample", sample)
        self.assertIn("$found = $true\n        break", sample)
        self.assertIn("throw 'viewer video sample area is occluded by another window'", sample)
        self.assertNotIn("GetAncestor", watch)

        foreground, pixels = match.split("$graphics.CopyFromScreen($x, $y, 0, 0, $bmp.Size)", 1)
        self.assertIn("[Drawing.Bitmap]::new(32, 32)", foreground)
        self.assertIn("if ([MioWin32Ui]::GetForegroundWindow() -ne $window.Hwnd)", foreground)
        self.assertIn("$rgb = $colors[$hit].Split(',')", pixels)
        for axis in ("px", "py"):
            self.assertIn(f"foreach (${axis} in @(4, 16, 28))", pixels)
        for index, channel in enumerate("RGB"):
            self.assertIn(f"[Math]::Abs($p.{channel} - [int]$rgb[{index}]) -le 35", pixels)
        self.assertIn("if ($count -ge 8) { $hit++ }", pixels)
        self.assertIn("if ($hit -ne $colors.Count)", pixels)
        self.assertEqual(result, {"presentedFramesAtLeast": 2, "codec": "h264", "hostColors": ["Blue", "Yellow"]})
