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

    def test_summarize_link_log_lines_accepts_zero_switch_established_direct_session(self):
        lines = [
            json.dumps({
                "event": "member-session",
                "result": "established",
                "peer": "peer-a",
                "detail": {
                    "paths": [{"id": "0", "kind": "direct", "selected": True, "rttUs": 5600}],
                    "pathDetails": [{
                        "pathId": "0",
                        "kind": "direct",
                        "selected": True,
                        "transport": {"transport": "udp", "addressScope": "private-lan"},
                        "stats": {"minRttUs": 3551, "rttUs": 5600},
                    }],
                },
            }),
        ]
        summary = ops.summarize_link_log_lines(lines)
        self.assertEqual(summary["selectedKind"], "direct")
        self.assertEqual(summary["selectedPathId"], "0")
        self.assertEqual(summary["addressScope"], "private-lan")
        self.assertEqual(summary["transport"], "udp")
        self.assertEqual(summary["pathSwitches"], 0)
        self.assertEqual(summary["minRttUs"], 3551)
        self.assertEqual(summary["rttUs"], 5600)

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

    def test_e2e_cli_flags_link_modes_stream_codecs_fullscreen_and_both(self):
        parser = e2e.build_parser()
        defaults = parser.parse_args(["--pair", "main-laptop"])
        self.assertEqual(defaults.link_modes, "channel-1")
        self.assertEqual(defaults.stream_host, "initiator")
        self.assertEqual(defaults.stream_codecs, "h264")
        self.assertFalse(defaults.stream_fullscreen)

        parsed = parser.parse_args(
            [
                "--pair",
                "main-laptop",
                "--scenario",
                "all",
                "--link-modes",
                "channel-1,channel-4,raw-tcp-1",
                "--stream-host",
                "both",
                "--stream-codecs",
                "h264,hevc,av1",
                "--stream-fullscreen",
            ]
        )
        self.assertEqual(e2e.parse_link_modes(parsed.link_modes), ["channel-1", "channel-4", "raw-tcp-1"])
        self.assertEqual(parsed.stream_host, "both")
        self.assertEqual(e2e.parse_stream_codecs(parsed.stream_codecs), ["h264", "hevc", "av1"])
        self.assertTrue(parsed.stream_fullscreen)

    def test_parse_link_modes_and_stream_codecs_validation(self):
        self.assertEqual(
            e2e.parse_link_modes("channel-1, raw-tcp-4, channel-1"),
            ["channel-1", "raw-tcp-4"],
        )
        with self.assertRaises(ValueError):
            e2e.parse_link_modes("bad-mode")
        with self.assertRaises(ValueError):
            e2e.parse_link_modes(" , ")

        self.assertEqual(e2e.parse_stream_codecs("H.264, h265, AV1, h264"), ["h264", "hevc", "av1"])
        with self.assertRaises(ValueError):
            e2e.parse_stream_codecs("vp9")
        with self.assertRaises(ValueError):
            e2e.parse_stream_codecs("")

    def test_cf_html_payload_byte_offsets_and_ps_builders(self):
        fragment = "<p><b>miocube-测试</b> <i>alpha</i></p>"
        payload = e2e.build_cf_html_payload(fragment)
        raw = payload.encode("utf-8")
        headers = {}
        for line in payload.split("\r\n")[:5]:
            key, val = line.split(":", 1)
            headers[key] = val
        start_html = int(headers["StartHTML"])
        end_html = int(headers["EndHTML"])
        start_frag = int(headers["StartFragment"])
        end_frag = int(headers["EndFragment"])
        self.assertEqual(raw[start_frag:end_frag].decode("utf-8"), fragment)
        self.assertTrue(raw[start_html:end_html].decode("utf-8").startswith("<html><body><!--StartFragment-->"))
        self.assertTrue(raw[start_html:end_html].decode("utf-8").endswith("<!--EndFragment--></body></html>"))

        set_html_ps = e2e.build_set_html_clipboard_ps(payload, "miocube-测试 alpha")
        self.assertIn("HTML Format", set_html_ps)
        self.assertIn("SetDataObject($do, $true, 10, 100)", set_html_ps)
        read_html_ps = e2e.build_read_html_clipboard_ps()
        self.assertIn("ContainsData('HTML Format')", read_html_ps)
        self.assertIn("GetData('HTML Format')", read_html_ps)

    def test_rgba_png_clipboard_builders_and_verifier(self):
        set_ps = e2e.build_set_rgba_png_clipboard_ps()
        self.assertIn("Format32bppArgb", set_ps)
        self.assertIn("SetData('PNG', $false, $ms)", set_ps)
        self.assertIn("SetDataObject($do, $true, 10, 100)", set_ps)
        read_ps = e2e.build_read_png_clipboard_ps()
        self.assertIn("Clipboard]::GetData('PNG')", read_ps)
        self.assertIn("GetPixel(0, 0)", read_ps)

        good = {
            "hasPng": True,
            "pngMagic": True,
            "width": 4,
            "height": 4,
            "corners": {
                name: {"r": r, "g": g, "b": b, "a": a}
                for name, (_x, _y, r, g, b, a) in e2e.RGBA_PNG_CORNERS.items()
            },
        }
        self.assertTrue(e2e.verify_rgba_png_result(good))

        bad_alpha = json.loads(json.dumps(good))
        bad_alpha["corners"]["topLeft"]["a"] = 255
        self.assertFalse(e2e.verify_rgba_png_result(bad_alpha))

        bad_size = json.loads(json.dumps(good))
        bad_size["width"] = 8
        self.assertFalse(e2e.verify_rgba_png_result(bad_size))

    def test_display_wake_and_fullscreen_ps_builders(self):
        wake_ps = e2e.build_display_wake_ps()
        self.assertIn("SetThreadExecutionState", wake_ps)
        self.assertIn("ES_DISPLAY_REQUIRED", wake_ps)
        self.assertIn("ES_SYSTEM_REQUIRED", wake_ps)
        self.assertIn("mouse_event", wake_ps)
        self.assertIn("MOUSEEVENTF_MOVE", wake_ps)

        fs_ps = e2e.build_stream_fullscreen_ps("MioCube — 桌面串流")
        self.assertIn("SetForegroundWindow", fs_ps)
        self.assertIn("SendInput", fs_ps)
        self.assertIn("VK_F11 = 0x7A", fs_ps)
        self.assertIn("VK_CONTROL = 0x11", fs_ps)
        self.assertIn("VK_MENU = 0x12", fs_ps)
        self.assertIn("VK_OEM_3 = 0xC0", fs_ps)
        self.assertIn("MioCube — 桌面串流", fs_ps)
        self.assertIn("CoversMonitor", fs_ps)

    def test_ui_screenshot_uses_opaque_24bpp_bitmaps(self):
        for full_screen in (False, True):
            ps = ops.build_ui_screenshot_ps("main", full_screen=full_screen, window_contains="桌面串流")
            self.assertIn("[System.Drawing.Imaging.PixelFormat]::Format24bppRgb", ps)
            self.assertNotIn("Format32bppArgb", ps)
            self.assertNotIn("Bitmap($width, $height)", ps)
            self.assertNotIn("Bitmap($bounds.Width, $bounds.Height)", ps)
        window_ps = ops.build_ui_screenshot_ps("main", window_contains="桌面串流")
        self.assertIn(
            "System.Drawing.Bitmap($width, $height, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)", window_ps
        )
        self.assertIn("PrintWindow($w.Hwnd, $hdc, 2)", window_ps)

    def test_parsec_flag_is_optional_and_other_stream_flags_stay_compatible(self):
        parser = e2e.build_parser()
        defaults = parser.parse_args([])
        self.assertFalse(defaults.stream_parsec)
        parsed = parser.parse_args(
            ["--stream-host", "both", "--stream-codecs", "h264,hevc", "--stream-fullscreen", "--stream-parsec"]
        )
        self.assertTrue(parsed.stream_parsec)
        self.assertTrue(parsed.stream_fullscreen)
        self.assertEqual(parsed.stream_host, "both")

    def test_parsec_latency_budget_uses_median_of_steady_samples(self):
        self.assertEqual(e2e.STREAM_PARSEC_LATENCY_BUDGET_MS, 15)
        self.assertEqual(e2e.steady_stream_latency_ms([2, None, 14, 3]), 3)
        self.assertEqual(e2e.steady_stream_latency_ms([2, 4]), 3)
        self.assertIsNone(e2e.steady_stream_latency_ms([None]))
        e2e.check_stream_latency_budget(15)
        e2e.check_stream_latency_budget(2.5)
        with self.assertRaises(RuntimeError):
            e2e.check_stream_latency_budget(15.5)
        with self.assertRaises(RuntimeError):
            e2e.check_stream_latency_budget(None)

    def test_parsec_panel_helpers_read_toggles_choices_and_displays(self):
        texts = [
            "垂直同步 · 已开启",
            "隐藏悬浮按钮 · 已关闭",
            "沉浸热键 · 已关闭",
            "原画",
            "1440p",
            "1080p · 已选",
            "720p",
            "30 FPS",
            "60 FPS · 已选",
            "自动 · 已选",
            "10 Mbps",
            "主机显示器 (Ctrl+Shift+D)",
            "MAIN · 2560×1440 @144Hz · 主屏 · 已选",
            "显示器 2 · 1920×1080 @60Hz",
            "30 Mbps",
        ]
        self.assertEqual(e2e.toggle_label("沉浸热键", True), "沉浸热键 · 已开启")
        self.assertTrue(e2e.toggle_state(texts, e2e.STREAM_VSYNC_LABEL))
        self.assertFalse(e2e.toggle_state(texts, e2e.STREAM_IMMERSIVE_LABEL))
        self.assertIsNone(e2e.toggle_state(texts, "不存在"))
        self.assertEqual(e2e.selected_choice(texts, e2e.STREAM_RESOLUTION_LABELS), "1080p")
        self.assertEqual(e2e.alternate_choice(texts, e2e.STREAM_RESOLUTION_LABELS), "原画")
        self.assertEqual(e2e.selected_choice(texts, e2e.STREAM_FPS_LABELS), "60 FPS")
        self.assertEqual(e2e.alternate_choice(texts, e2e.STREAM_FPS_LABELS), "30 FPS")
        self.assertIsNone(e2e.alternate_choice(["自动 · 已选"], e2e.STREAM_BITRATE_LABELS))
        displays = e2e.find_stream_display_buttons(texts)
        self.assertEqual([d["selected"] for d in displays], [True, False])
        self.assertEqual(displays[0]["name"], "MAIN · 2560×1440 @144Hz · 主屏")
        self.assertEqual(displays[1]["label"], "显示器 2 · 1920×1080 @60Hz")
        self.assertEqual(e2e.find_stream_display_buttons(["桌面串流"]), [])

    def test_stream_media_line_parsing_and_codec_matching(self):
        line_h264 = "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/d3d11va · 60 FPS · 4512 kbps · 解码及绘制 2 ms · 直连 · RTT 1 ms"
        self.assertTrue(e2e.matches_stream_codec(line_h264, "h264"))
        self.assertFalse(e2e.matches_stream_codec(line_h264, "hevc"))
        parsed = e2e.parse_stream_media_line(line_h264)
        self.assertEqual(parsed["fps"], 60)
        self.assertEqual(parsed["kbps"], 4512)
        self.assertEqual(parsed["latencyMs"], 2)
        self.assertEqual(parsed["rttMs"], 1)
        self.assertEqual(parsed["encoder"], "h264_nvenc")
        self.assertEqual(parsed["decoder"], "h264/d3d11va")

        line_hevc = "实时观看 · HEVC · 编码 hevc_amf · 解码 hevc/d3d11va · 59.5 FPS · 3100 kbps · 解码及绘制 3.5 ms · 直连 · RTT 2 ms"
        self.assertTrue(e2e.matches_stream_codec(line_hevc, "hevc"))
        parsed_hevc = e2e.parse_stream_media_line(line_hevc)
        self.assertEqual(parsed_hevc["fps"], 59.5)
        self.assertEqual(parsed_hevc["latencyMs"], 3.5)

        line_av1 = "实时观看 · AV1 · 编码 av1_nvenc · 解码 av1/d3d11va · 60 FPS · 2800 kbps · 解码及绘制 4 ms · 直连 · RTT 1 ms"
        self.assertTrue(e2e.matches_stream_codec(line_av1, "av1"))

        line_sw = "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/sw · 60 FPS · 4512 kbps · 解码及绘制 2 ms"
        self.assertFalse(e2e.matches_stream_codec(line_sw, "h264"))

    def test_find_peer_action_button_matches_exact_peer_or_single_fallback(self):
        texts = ["剪贴板已开启", "禁止 LAPTOP", "允许 U22SZ"]
        self.assertEqual(e2e.find_peer_action_button(texts, "禁止 ", "LAPTOP"), "禁止 LAPTOP")
        self.assertEqual(e2e.find_peer_action_button(texts, "允许 ", "u22sz"), "允许 U22SZ")
        self.assertEqual(e2e.find_peer_action_button(["禁止 DESKTOP-X"], "禁止 ", "OTHER"), "禁止 DESKTOP-X")
        self.assertIsNone(e2e.find_peer_action_button(["禁止 A", "禁止 B"], "禁止 ", "OTHER"))

    def test_find_desktop_input_errors_ignores_no_error_placeholder(self):
        self.assertEqual(
            e2e._find_desktop_input_errors(
                ["布局 v3", "最近错误：无", "最近错误: 无", "最近错误：剪贴板传输中断或超时"]
            ),
            [],
        )
        self.assertEqual(
            e2e._find_desktop_input_errors(["最近错误：无", "最近错误：布局同步失败"]),
            ["最近错误：布局同步失败"],
        )

    def test_run_scoped_session1_bridge_and_ssh_control_master_helpers(self):
        with tempfile.TemporaryDirectory() as tmp:
            cm_opts = ops.ssh_control_options(Path(tmp) / "cm")
            joined = " ".join(cm_opts)
            self.assertIn("ControlMaster=auto", joined)
            self.assertIn("ControlPersist=10m", joined)

        worker_ps = ops.build_session1_worker_ps("MioCube.OpsRun.test12345678")
        self.assertIn("NamedPipeServerStream", worker_ps)
        self.assertIn("PipeAccessRule", worker_ps)
        self.assertIn("Get-MioCubeMainWindow", worker_ps)
        self.assertIn("GetForegroundWindow", worker_ps)
        self.assertIn("if ($null -eq $reqLine) { break }", worker_ps)
        self.assertIn("if ($op -eq 'exit') { break }", worker_ps)

        open_ps = ops.build_session1_bridge_open_ps("MioCube.OpsRun.test12345678")
        self.assertIn("NamedPipeClientStream", open_ps)
        self.assertIn("Schedule.Service", open_ps)
        self.assertIn("$global:MioS1Client", open_ps)

        eval_ps = ops.build_session1_bridge_eval_ps("YQ==", 30)
        self.assertIn("ReadLineAsync()", eval_ps)
        self.assertIn("S1_BRIDGE_DISCONNECTED", eval_ps)

        tcp_worker_ps = ops.build_ssh_session1_tcp_worker_ps(r"C:\Temp\port.txt", "tok-123")
        self.assertIn("TcpListener([System.Net.IPAddress]::Loopback, 0)", tcp_worker_ps)
        self.assertIn("tok-123", tcp_worker_ps)
        self.assertIn("if ($null -eq $reqLine) { break }", tcp_worker_ps)

        with tempfile.TemporaryDirectory() as tmp:
            run_wsl = Path(tmp)
            s1 = run_wsl / "100_interop"
            s2 = run_wsl / "200_interop"
            s1.write_text("")
            s2.write_text("")
            import os
            os.utime(s1, (1000, 1000))
            os.utime(s2, (2000, 2000))
            from unittest.mock import patch
            with patch.dict(os.environ, {"WSL_INTEROP": str(run_wsl / "dead_interop")}):
                resolved = ops.wsl_interop_env(run_wsl=run_wsl)
            self.assertEqual(resolved["WSL_INTEROP"], str(s2))

        # Verify reusable bridge scripts never kill the host shell or fail on repeated Add-Type.
        self.assertNotIn("exit 0", e2e.build_read_png_clipboard_ps())
        self.assertIn("if (-not ('MioDisplayWake' -as [type]))", e2e.build_display_wake_ps())
        self.assertIn("if (-not ('MioStreamFullscreen' -as [type]))", e2e.build_stream_fullscreen_ps())

        # Verify row-scoped stream host button lookup does not spill onto the next peer row.
        multi_peer_dump = {
            "controls": [
                {"name": "被控端", "controlType": "Text"},
                {"name": "LAPTOP · aaaa", "controlType": "Text"},
                {"name": "立即撤权", "controlType": "Button"},
                {"name": "DESKTOP-NENAA6F · bbbb", "controlType": "Text"},
                {"name": "开启被控授权", "controlType": "Button"},
            ]
        }
        self.assertEqual(e2e._first_button_after(multi_peer_dump, "LAPTOP · aaaa"), "立即撤权")
        self.assertEqual(e2e._first_button_after(multi_peer_dump, "DESKTOP-NENAA6F · bbbb"), "开启被控授权")
        self.assertIn("computerName = $env:COMPUTERNAME", ops.build_status_ps(None))

        smoke_args = e2e.build_parser().parse_args(["--pair", "main-laptop", "--scenario", "all", "--smoke"])
        self.assertTrue(smoke_args.smoke)
        self.assertEqual(smoke_args.link_seconds, 5.0)

    def test_stream_audio_cli_parsers_and_powershell_helpers(self):
        audio_args = e2e.build_parser().parse_args(
            ["--pair", "laptop-u22sz", "--scenario", "stream", "--stream-audio"]
        )
        self.assertTrue(audio_args.stream_audio)
        self.assertEqual(audio_args.stream_codecs, "h264")

        default_args = e2e.build_parser().parse_args(
            ["--pair", "laptop-u22sz", "--scenario", "stream"]
        )
        self.assertFalse(default_args.stream_audio)

        self.assertTrue(e2e.viewer_sound_state(["音频", "声音：开", "100% · 已选"]))
        self.assertFalse(e2e.viewer_sound_state(["音频", "声音：关", "50% · 已选"]))
        self.assertIsNone(e2e.viewer_sound_state(["音频"]))
        self.assertTrue(
            e2e.toggle_state(
                ["被观看时自动静音本机扬声器 · 已开启"],
                e2e.STREAM_HOST_MUTE_LABEL,
            )
        )
        self.assertFalse(
            e2e.toggle_state(
                ["被观看时自动静音本机扬声器 · 已关闭"],
                e2e.STREAM_HOST_MUTE_LABEL,
            )
        )

        live_line = (
            "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/d3d11va · 60 FPS · "
            "8200 kbps · 解码及绘制 2 ms · 直连 · RTT 1 ms · "
            "音频：系统采音（主机已静音） · 128 kbps · 抖动 24 ms · 缓冲 40 ms · 解码帧 150 · 欠载 1"
        )
        parsed = e2e.parse_stream_media_line(live_line)
        self.assertIsNotNone(parsed)
        self.assertEqual(parsed["kbps"], 8200)
        self.assertEqual(
            parsed["audio"],
            {
                "audioState": "ProcessLoopback",
                "hostMuted": True,
                "audioKbps": 128,
                "audioJitterMs": 24,
                "audioBufferMs": 40,
                "audioDecodedFrames": 150,
                "audioUnderruns": 1,
                "audioPlaybackError": False,
            },
        )

        local_err = e2e.parse_stream_audio_status("音频：系统采音 · 本地播放异常（仅画面）")
        self.assertEqual(local_err["audioState"], "ProcessLoopback")
        self.assertTrue(local_err["audioPlaybackError"])
        self.assertFalse(local_err["hostMuted"])

        legacy = e2e.parse_stream_audio_status("音频：兼容回环（不静音本机） · 128 kbps")
        self.assertEqual(legacy["audioState"], "EndpointLoopbackNoMute")
        self.assertFalse(legacy["hostMuted"])
        self.assertEqual(legacy["audioKbps"], 128)
        self.assertFalse(legacy["audioPlaybackError"])

        unavail = e2e.parse_stream_audio_status("音频：无输出设备（仅画面）")
        self.assertEqual(unavail["audioState"], "Unavailable")
        self.assertFalse(unavail["hostMuted"])

        muted_viewer = e2e.parse_stream_audio_status("实时观看 · H.264 · 声音：关（主机已静音）")
        self.assertEqual(muted_viewer["audioState"], "MutedByViewer")
        self.assertTrue(muted_viewer["hostMuted"])

        mute_ps = e2e.build_host_audio_mute_query_ps()
        self.assertIn("if (-not ('MioAudioMuteProbeV2' -as [type]))", mute_ps)
        self.assertIn("[PreserveSig]", mute_ps)
        self.assertIn("ERoleConsole = 0", mute_ps)
        self.assertIn("0x80070490", mute_ps)
        self.assertIn("IMMDevice.GetId", mute_ps)
        self.assertIn("IAudioEndpointVolume", mute_ps)
        self.assertIn("-ErrorAction Stop", mute_ps)
        self.assertIn("deviceId = $r.DeviceId", mute_ps)
        self.assertIn("noOutputDevice = [bool]$r.NoOutputDevice", mute_ps)
        self.assertNotIn("exit 0", mute_ps)

        set_mute_ps = e2e.build_host_audio_mute_set_ps(False, "{dev-1}")
        self.assertIn("QueryOrSetDefaultMute($true, $false, '{dev-1}')", set_mute_ps)
        self.assertIn("IMMDeviceEnumerator.GetDevice", set_mute_ps)
        self.assertNotIn("exit 0", set_mute_ps)

        e2e._assert_same_audio_device("{dev-1}", {"deviceId": "{dev-1}"}, "test")
        with self.assertRaises(RuntimeError):
            e2e._assert_same_audio_device("{dev-1}", {"deviceId": "{dev-2}"}, "test")

        tone_ps = e2e.build_play_tone_ps(440, 12000)
        self.assertIn("$freq = 440.0", tone_ps)
        self.assertIn("$durationMs = 12000", tone_ps)
        self.assertIn("System.Media.SoundPlayer", tone_ps)
        self.assertNotIn("exit 0", tone_ps)


if __name__ == "__main__":
    unittest.main()
