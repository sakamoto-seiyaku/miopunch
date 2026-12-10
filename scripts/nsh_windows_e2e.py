#!/usr/bin/env python3
"""Reusable dual-machine Windows NSH feature-debugging & E2E verification runner.

Drives real running `MioCube-Onboarding.exe` instances across two Windows hosts
(e.g. `--pair main-laptop` or `--pair laptop-u22sz`) through Console Session 1
UIAutomation, Win32 OLE/STA clipboard, `--share` IPC handoff, and structured
`link-*.log` / `panic-*.log` verification.

Service mode uses dedicated fixture machines with elevated host operations,
unlocked Console Session 1 logons and an already joined service node pair for
the live scenarios. The drag fixture has one monitor per host and the peer
arranged to the initiator's right. CLI authorization also needs a logged-on,
non-elevated RDP test user on the initiator and a TCP forwarding grant from the
peer to the initiator. Run --service-mode --service-scenarios cold-install separately on blank
fixtures with no registered service or MioCube machine state. It creates a
node on each host; join the pair before running the live service suite
(--service-mode, or --service-mode --service-scenarios all).

Standalone scenarios:
- `link`      : direct path health, live Ping rounds, and continuous throughput
                probes across `--link-modes` (`channel-1`, `channel-4`, `raw-tcp-1`,
                `raw-tcp-4`) with manual `停止测速`.
- `clipboard` : plain-text relay + 4x4 RGBA PNG image relay + `HTML Format`
                (`CF_HTML`) relay + zero-spool virtual file paste (`OleGetClipboard`
                -> `IDataObjectAsyncCapability::StartOperation` -> `IStream::CopyTo`)
                + peer revocation stop-leak & clean re-allow check.
- `files`     : real `--data-dir <profile> --share <dir>` multi-file + nested empty
                subdir handoff -> UI directory-tree & completed task action checks
                (`打开文件夹` / `打开文件` / `打开所在目录`) -> duplicate-name
                collision safety check (`name.txt` -> `name (2).txt`).
- `input`     : DesktopInput tab status, peer monitor geometry sync, layout save sync
                (`编辑屏幕摆放` -> `保存布局`), one-click force-reclaim presence
                (`一键强制释放／归还键鼠`), and sanitized diagnostic summary check.
- `stream`    : host display wake (`SetThreadExecutionState` + 1px relative move)
                -> DesktopStream host allow -> per-codec viewer hardware decode
                (`--stream-codecs`, e.g. `h264,hevc,av1` + `d3d11va` / FPS / kbps /
                latency) -> optional `--stream-fullscreen` (`F11` + `Ctrl+Alt+~`)
                -> optional `--stream-parsec` (steady D3D11 latency <= 15 ms, live
                VSync / resolution / FPS / bitrate / host-display hot-switch,
                `隐藏悬浮按钮` + `沉浸热键` toggles, F11 + `Ctrl+Alt+~` with Immersive on)
                -> same-peer `已因桌面串流暂停` & restoration -> supports
                `--stream-host {initiator,peer,both}`.
"""

from __future__ import annotations

import argparse
import concurrent.futures
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from dataclasses import replace
from datetime import datetime, timezone
import fcntl
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

from cargo_cache import ARTIFACTS
from pin_artifact import create_active_directory, directory_is_active
from nsh_windows_ops import (
    DEFAULT_PAIRS_FILE,
    DEFAULT_RUNTIME_DIR,
    REQUIRED_MEDIA_DLLS,
    HostBinding,
    build_session1_launch_ps,
    build_status_ps,
    build_ui_helpers_ps,
    deploy_service_host,
    deploy_host,
    ensure_media_runtime,
    ensure_session1_bridge,
    exec_ps_on_host,
    fetch_logs,
    finish_cold_service_host,
    parse_exec_ps_json,
    prepare_deploy_binary,
    preflight_cold_service_host,
    resolve_binary,
    resolve_bindings,
    run_doctor,
    run_powershell_json,
    run_service_powershell_json,
    sha256_file,
    start_host,
    stop_host,
    ui_click,
    ui_dump,
    ui_screenshot,
)
from windows_interactive import quote as ps_quote

LIVE_SERVICE_SCENARIOS = ("desktop-agent", "collab-conn3", "files-conn4", "cli-localapi")
SERVICE_SCENARIOS = ("cold-install", *LIVE_SERVICE_SCENARIOS)
ALL_SCENARIOS = ("link", "clipboard", "files", "input", "stream")
CORE_SCENARIOS = ("link", "clipboard", "files", "input")
DEFAULT_KEEP_RUNS = 3
SECRET_PATTERNS = ("token=", "secret=", "private_key", "Bearer ", "sk-")

LINK_MODE_BUTTONS: dict[str, str] = {
    "channel-1": "通道 1流",
    "channel-4": "通道 4流",
    "raw-tcp-1": "裸TCP 1流",
    "raw-tcp-4": "裸TCP 4流",
}

STREAM_CODEC_META: dict[str, dict[str, str]] = {
    "h264": {"button": "H.264", "encoderPrefix": "h264_", "decoder": "h264/d3d11va"},
    "hevc": {"button": "HEVC", "encoderPrefix": "hevc_", "decoder": "hevc/d3d11va"},
    "av1": {"button": "AV1", "encoderPrefix": "av1_", "decoder": "av1/d3d11va"},
}

RGBA_PNG_CORNERS: dict[str, tuple[int, int, int, int, int, int]] = {
    # key: (x, y, r, g, b, a) — includes non-255 alpha values to verify lossless RGBA relay
    "topLeft": (0, 0, 255, 16, 32, 128),
    "topRight": (3, 0, 16, 224, 48, 192),
    "bottomLeft": (0, 3, 24, 64, 240, 64),
    "bottomRight": (3, 3, 240, 200, 16, 255),
}

DESKTOP_INPUT_FORCE_RECLAIM_LABEL = "一键强制释放／归还键鼠"
DESKTOP_INPUT_ERROR_MARKERS = (
    "最近错误：",
    "无法启动键鼠共享",
    "键鼠设置未更新",
    "文件投放失败",
)


def parse_link_modes(raw: str) -> list[str]:
    selected: list[str] = []
    for part in raw.split(","):
        name = part.strip().lower()
        if not name:
            continue
        if name not in LINK_MODE_BUTTONS:
            raise ValueError(
                f"unknown link mode {name!r}; expected one of: {', '.join(LINK_MODE_BUTTONS)}"
            )
        if name not in selected:
            selected.append(name)
    if not selected:
        raise ValueError("at least one link mode must be selected")
    return selected


def parse_stream_codecs(raw: str) -> list[str]:
    aliases = {"h.264": "h264", "h265": "hevc"}
    selected: list[str] = []
    for part in raw.split(","):
        name = aliases.get(part.strip().lower(), part.strip().lower())
        if not name:
            continue
        if name not in STREAM_CODEC_META:
            raise ValueError(
                f"unknown stream codec {name!r}; expected one of: {', '.join(STREAM_CODEC_META)}"
            )
        if name not in selected:
            selected.append(name)
    if not selected:
        raise ValueError("at least one stream codec must be selected")
    return selected


def build_cf_html_payload(fragment: str) -> str:
    """Build a Win32 CF_HTML (`HTML Format`) payload with exact UTF-8 byte offsets."""
    header_template = (
        "Version:1.0\r\n"
        "StartHTML:0000000000\r\n"
        "EndHTML:0000000000\r\n"
        "StartFragment:0000000000\r\n"
        "EndFragment:0000000000\r\n"
    )
    prefix = "<html><body><!--StartFragment-->"
    suffix = "<!--EndFragment--></body></html>"
    begin_html = len(header_template.encode("utf-8"))
    start_fragment = begin_html + len(prefix.encode("utf-8"))
    end_fragment = start_fragment + len(fragment.encode("utf-8"))
    end_html = end_fragment + len(suffix.encode("utf-8"))
    header = (
        f"Version:1.0\r\n"
        f"StartHTML:{begin_html:010d}\r\n"
        f"EndHTML:{end_html:010d}\r\n"
        f"StartFragment:{start_fragment:010d}\r\n"
        f"EndFragment:{end_fragment:010d}\r\n"
    )
    return f"{header}{prefix}{fragment}{suffix}"


def build_set_rgba_png_clipboard_ps() -> str:
    """PowerShell STA script: create a 4x4 RGBA PNG with known corner pixels and place it on the clipboard."""
    pixel_lines = []
    for x, y, r, g, b, a in RGBA_PNG_CORNERS.values():
        pixel_lines.append(
            f"    $bmp.SetPixel({x}, {y}, [System.Drawing.Color]::FromArgb({a}, {r}, {g}, {b}))"
        )
    pixels_block = "\n".join(pixel_lines)
    return (
        "Add-Type -AssemblyName System.Windows.Forms\n"
        "Add-Type -AssemblyName System.Drawing\n"
        "$bmp = New-Object System.Drawing.Bitmap(4, 4, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)\n"
        "$ms = New-Object System.IO.MemoryStream\n"
        "try {\n"
        "    for ($y = 0; $y -lt 4; $y++) {\n"
        "        for ($x = 0; $x -lt 4; $x++) {\n"
        "            $bmp.SetPixel($x, $y, [System.Drawing.Color]::FromArgb(160, 80, 120, 160))\n"
        "        }\n"
        "    }\n"
        f"{pixels_block}\n"
        "    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)\n"
        "    $bytes = $ms.ToArray()\n"
        "    $ms.Position = 0\n"
        "    $do = New-Object System.Windows.Forms.DataObject\n"
        "    $do.SetData('PNG', $false, $ms)\n"
        "    [System.Windows.Forms.Clipboard]::SetDataObject($do, $true, 10, 100)\n"
        "    $sha = [BitConverter]::ToString(([Security.Cryptography.SHA256]::Create()).ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()\n"
        "    [ordered]@{ ok = $true; width = 4; height = 4; bytes = $bytes.Length; sha256 = $sha } | ConvertTo-Json -Compress\n"
        "} finally {\n"
        "    $ms.Dispose()\n"
        "    $bmp.Dispose()\n"
        "}\n"
    )


def build_read_png_clipboard_ps() -> str:
    """PowerShell STA script: read 'PNG' clipboard data and decode 4x4 RGBA corner pixels."""
    return r"""
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$hasPng = [System.Windows.Forms.Clipboard]::ContainsData('PNG')
if (-not $hasPng) {
    [ordered]@{ hasPng = $false } | ConvertTo-Json -Compress
    return
}
$raw = [System.Windows.Forms.Clipboard]::GetData('PNG')
$bytes = $null
if ($raw -is [System.IO.MemoryStream]) {
    $bytes = $raw.ToArray()
    $raw.Dispose()
} elseif ($raw -is [byte[]]) {
    $bytes = $raw
}
if (-not $bytes -or $bytes.Length -lt 8) {
    [ordered]@{ hasPng = $true; bytes = 0; pngMagic = $false } | ConvertTo-Json -Compress
    return
}
$pngMagic = ($bytes[0] -eq 0x89 -and $bytes[1] -eq 0x50 -and $bytes[2] -eq 0x4E -and $bytes[3] -eq 0x47)
$inMs = New-Object System.IO.MemoryStream(,$bytes)
try {
    $img = [System.Drawing.Bitmap]::FromStream($inMs)
    try {
        $bmp = [System.Drawing.Bitmap]$img
        $corners = [ordered]@{}
        if ($bmp.Width -ge 4 -and $bmp.Height -ge 4) {
            $tl = $bmp.GetPixel(0, 0)
            $tr = $bmp.GetPixel(3, 0)
            $bl = $bmp.GetPixel(0, 3)
            $br = $bmp.GetPixel(3, 3)
            $corners = [ordered]@{
                topLeft     = [ordered]@{ r = [int]$tl.R; g = [int]$tl.G; b = [int]$tl.B; a = [int]$tl.A }
                topRight    = [ordered]@{ r = [int]$tr.R; g = [int]$tr.G; b = [int]$tr.B; a = [int]$tr.A }
                bottomLeft  = [ordered]@{ r = [int]$bl.R; g = [int]$bl.G; b = [int]$bl.B; a = [int]$bl.A }
                bottomRight = [ordered]@{ r = [int]$br.R; g = [int]$br.G; b = [int]$br.B; a = [int]$br.A }
            }
        }
        $sha = [BitConverter]::ToString(([Security.Cryptography.SHA256]::Create()).ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
        [ordered]@{
            hasPng = $true
            pngMagic = $pngMagic
            bytes = $bytes.Length
            width = $bmp.Width
            height = $bmp.Height
            sha256 = $sha
            corners = $corners
        } | ConvertTo-Json -Depth 5 -Compress
    } finally {
        $img.Dispose()
    }
} finally {
    $inMs.Dispose()
}
"""


def verify_rgba_png_result(info: dict) -> bool:
    if not info.get("hasPng") or not info.get("pngMagic"):
        return False
    if int(info.get("width") or 0) != 4 or int(info.get("height") or 0) != 4:
        return False
    corners = info.get("corners") or {}
    for key, (_x, _y, r, g, b, a) in RGBA_PNG_CORNERS.items():
        pixel = corners.get(key)
        if not isinstance(pixel, dict):
            return False
        if (
            int(pixel.get("r", -1)) != r
            or int(pixel.get("g", -1)) != g
            or int(pixel.get("b", -1)) != b
            or int(pixel.get("a", -1)) != a
        ):
            return False
    return True


def build_set_html_clipboard_ps(html_payload: str, plain_text: str) -> str:
    """PowerShell STA script: set both 'HTML Format' (CF_HTML) and plain Unicode text on clipboard."""
    return (
        "Add-Type -AssemblyName System.Windows.Forms\n"
        f"$cfHtml = {ps_quote(html_payload)}\n"
        f"$plain = {ps_quote(plain_text)}\n"
        "$htmlBytes = [byte[]]([System.Text.Encoding]::UTF8.GetBytes($cfHtml) + [byte]0)\n"
        "$ms = New-Object System.IO.MemoryStream(,$htmlBytes)\n"
        "try {\n"
        "    $do = New-Object System.Windows.Forms.DataObject\n"
        "    $do.SetData('HTML Format', $false, $ms)\n"
        "    $do.SetData([System.Windows.Forms.DataFormats]::UnicodeText, $true, $plain)\n"
        "    [System.Windows.Forms.Clipboard]::SetDataObject($do, $true, 10, 100)\n"
        "    [ordered]@{ ok = $true; htmlBytes = $htmlBytes.Length; plain = $plain } | ConvertTo-Json -Compress\n"
        "} finally {\n"
        "    $ms.Dispose()\n"
        "}\n"
    )


def build_read_html_clipboard_ps() -> str:
    """PowerShell STA script: read 'HTML Format' (CF_HTML) and plain text from clipboard."""
    return r"""
Add-Type -AssemblyName System.Windows.Forms
$hasHtml = [System.Windows.Forms.Clipboard]::ContainsData('HTML Format')
$html = ''
if ($hasHtml) {
    $raw = [System.Windows.Forms.Clipboard]::GetData('HTML Format')
    if ($raw -is [System.IO.MemoryStream]) {
        $bytes = $raw.ToArray()
        $raw.Dispose()
        $html = [System.Text.Encoding]::UTF8.GetString($bytes).TrimEnd([char]0)
    } elseif ($raw -is [byte[]]) {
        $html = [System.Text.Encoding]::UTF8.GetString($raw).TrimEnd([char]0)
    } elseif ($raw -is [string]) {
        $html = $raw.TrimEnd([char]0)
    }
}
$plain = ''
if ([System.Windows.Forms.Clipboard]::ContainsText()) {
    $plain = [System.Windows.Forms.Clipboard]::GetText()
}
[ordered]@{ hasHtml = $hasHtml; html = $html; plain = $plain } | ConvertTo-Json -Compress
"""


def build_display_wake_ps() -> str:
    """PowerShell Session-1 script: wake display via SetThreadExecutionState + 1px relative mouse move."""
    return r"""
if (-not ('MioDisplayWake' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Threading;

public static class MioDisplayWake {
    private const uint ES_SYSTEM_REQUIRED = 0x00000001;
    private const uint ES_DISPLAY_REQUIRED = 0x00000002;
    private const uint MOUSEEVENTF_MOVE = 0x0001;

    [DllImport("kernel32.dll")]
    private static extern uint SetThreadExecutionState(uint esFlags);

    [DllImport("user32.dll")]
    private static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, UIntPtr dwExtraInfo);

    public static uint Wake() {
        uint prev = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        mouse_event(MOUSEEVENTF_MOVE, 1, 0, 0, UIntPtr.Zero);
        Thread.Sleep(50);
        mouse_event(MOUSEEVENTF_MOVE, unchecked((uint)-1), 0, 0, UIntPtr.Zero);
        return prev;
    }
}
"@ -ErrorAction SilentlyContinue
}
$prev = [MioDisplayWake]::Wake()
[ordered]@{ ok = $true; prevExecutionState = [int64]$prev } | ConvertTo-Json -Compress
"""


def build_stream_motion_pulse_ps(duration_ms: int = 1600) -> str:
    """PowerShell Session-1 script: briefly repaint a tiny non-activating 16x16 corner indicator on the host so DXGI emits steady-state frames even on an idle static desktop."""
    ms = max(400, min(int(duration_ms), 5000))
    return (
        r"""
Add-Type -AssemblyName System.Windows.Forms | Out-Null
Add-Type -AssemblyName System.Drawing | Out-Null
$form = New-Object System.Windows.Forms.Form
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$form.ShowInTaskbar = $false
$form.TopMost = $true
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Location = New-Object System.Drawing.Point(8, 8)
$form.Size = New-Object System.Drawing.Size(24, 24)
$form.BackColor = [System.Drawing.Color]::FromArgb(40, 120, 220)
$form.Show()
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$ticks = 0
while ($sw.ElapsedMilliseconds -lt __DURATION_MS__) {
    $v = ($ticks * 37) % 256
    $form.BackColor = [System.Drawing.Color]::FromArgb($v, (255 - $v), (($v * 2) % 256))
    $form.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    $ticks++
    Start-Sleep -Milliseconds 33
}
$form.Close()
$form.Dispose()
[ordered]@{ ok = $true; ticks = $ticks; elapsedMs = [int64]$sw.ElapsedMilliseconds } | ConvertTo-Json -Compress
""".replace(
            "__DURATION_MS__", str(ms)
        )
    )


def build_stream_fullscreen_ps(window_contains: str = "桌面串流") -> str:
    """PowerShell Session-1 script: toggle F11 fullscreen, trigger Ctrl+Alt+~, and restore viewer window."""
    template = r"""
if (-not ('MioStreamFullscreen' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class MioStreamFullscreen {
    public const uint INPUT_KEYBOARD = 1;
    public const uint KEYEVENTF_KEYUP = 0x0002;
    public const ushort VK_CONTROL = 0x11;
    public const ushort VK_MENU = 0x12;
    public const ushort VK_F11 = 0x7A;
    public const ushort VK_OEM_3 = 0xC0;
    public const uint WM_KEYDOWN = 0x0100;
    public const uint WM_KEYUP = 0x0101;
    public const int SW_RESTORE = 9;
    public const int GWL_STYLE = -16;
    public const uint WS_POPUP = 0x80000000;
    public const uint WS_CAPTION = 0x00C00000;
    public const uint MONITOR_DEFAULTTONEAREST = 2;

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    public struct MONITORINFO {
        public int cbSize;
        public RECT rcMonitor;
        public RECT rcWork;
        public uint dwFlags;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MOUSEINPUT {
        public int dx, dy;
        public uint mouseData, dwFlags, time;
        public IntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct KEYBDINPUT {
        public ushort wVk, wScan;
        public uint dwFlags, time;
        public IntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct HARDWAREINPUT {
        public uint uMsg;
        public ushort wParamL, wParamH;
    }

    [StructLayout(LayoutKind.Explicit)]
    public struct INPUTUNION {
        [FieldOffset(0)] public MOUSEINPUT mi;
        [FieldOffset(0)] public KEYBDINPUT ki;
        [FieldOffset(0)] public HARDWAREINPUT hi;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct INPUT {
        public uint type;
        public INPUTUNION u;
    }

    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern int GetWindowTextLengthW(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern IntPtr MonitorFromWindow(IntPtr hwnd, uint dwFlags);
    [DllImport("user32.dll")] public static extern bool GetMonitorInfoW(IntPtr hMonitor, ref MONITORINFO lpmi);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll", EntryPoint = "GetWindowLong")] public static extern int GetWindowLong32(IntPtr hWnd, int nIndex);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtr")] public static extern IntPtr GetWindowLongPtr64(IntPtr hWnd, int nIndex);

    public static long GetStyle(IntPtr hwnd) {
        return IntPtr.Size == 8 ? GetWindowLongPtr64(hwnd, GWL_STYLE).ToInt64() : GetWindowLong32(hwnd, GWL_STYLE);
    }

    public static bool IsPopupStyle(long style) {
        return ((unchecked((uint)style) & WS_POPUP) != 0);
    }

    public static bool HasCaptionStyle(long style) {
        return ((unchecked((uint)style) & WS_CAPTION) != 0);
    }

    public static IntPtr FindWindowByTitle(string needle, out string matchedTitle) {
        IntPtr found = IntPtr.Zero;
        string bestTitle = "";
        EnumWindows((hwnd, lparam) => {
            if (!IsWindowVisible(hwnd)) return true;
            int len = GetWindowTextLengthW(hwnd);
            if (len <= 0) return true;
            var sb = new StringBuilder(len + 1);
            GetWindowTextW(hwnd, sb, sb.Capacity);
            string title = sb.ToString();
            if (title.IndexOf(needle, StringComparison.OrdinalIgnoreCase) >= 0) {
                if (found == IntPtr.Zero || title.IndexOf("MioCube", StringComparison.OrdinalIgnoreCase) >= 0) {
                    found = hwnd;
                    bestTitle = title;
                }
            }
            return true;
        }, IntPtr.Zero);
        matchedTitle = bestTitle;
        return found;
    }

    private static INPUT KeyEvent(ushort vk, bool keyUp) {
        var inp = new INPUT { type = INPUT_KEYBOARD };
        inp.u.ki.wVk = vk;
        inp.u.ki.dwFlags = keyUp ? KEYEVENTF_KEYUP : 0;
        return inp;
    }

    public static void FocusWindow(IntPtr hwnd) {
        if (IsIconic(hwnd)) ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        Thread.Sleep(120);
    }

    public static void SendF11(IntPtr hwnd) {
        FocusWindow(hwnd);
        var inputs = new[] { KeyEvent(VK_F11, false), KeyEvent(VK_F11, true) };
        uint sent = SendInput((uint)inputs.Length, inputs, Marshal.SizeOf(typeof(INPUT)));
        if (sent == 0) {
            PostF11Fallback(hwnd);
        }
    }

    public static void PostF11Fallback(IntPtr hwnd) {
        PostMessageW(hwnd, WM_KEYDOWN, new IntPtr((int)VK_F11), IntPtr.Zero);
        Thread.Sleep(40);
        PostMessageW(hwnd, WM_KEYUP, new IntPtr((int)VK_F11), new IntPtr(unchecked((int)0xC0000001)));
    }

    public static uint SendCtrlAltGrave(IntPtr hwnd) {
        FocusWindow(hwnd);
        try {
            var down = new[] {
                KeyEvent(VK_CONTROL, false),
                KeyEvent(VK_MENU, false),
                KeyEvent(VK_OEM_3, false)
            };
            uint sentDown = SendInput((uint)down.Length, down, Marshal.SizeOf(typeof(INPUT)));
            Thread.Sleep(80);
            return sentDown;
        } finally {
            var up = new[] {
                KeyEvent(VK_OEM_3, true),
                KeyEvent(VK_MENU, true),
                KeyEvent(VK_CONTROL, true)
            };
            SendInput((uint)up.Length, up, Marshal.SizeOf(typeof(INPUT)));
        }
    }

    public static bool CoversMonitor(RECT r, RECT m) {
        return r.Left <= m.Left + 2 && r.Top <= m.Top + 2 && r.Right >= m.Right - 2 && r.Bottom >= m.Bottom - 2;
    }
}
"@ -ErrorAction SilentlyContinue
}

$needle = __WINDOW_CONTAINS__
$title = ''
$hwnd = [MioStreamFullscreen]::FindWindowByTitle($needle, [ref]$title)
if ($hwnd -eq [IntPtr]::Zero) {
    throw "stream viewer window matching '$needle' not found"
}
$mon = New-Object MioStreamFullscreen+MONITORINFO
$mon.cbSize = [Runtime.InteropServices.Marshal]::SizeOf($mon)
$hMon = [MioStreamFullscreen]::MonitorFromWindow($hwnd, [MioStreamFullscreen]::MONITOR_DEFAULTTONEAREST)
[void][MioStreamFullscreen]::GetMonitorInfoW($hMon, [ref]$mon)
$before = New-Object MioStreamFullscreen+RECT
[void][MioStreamFullscreen]::GetWindowRect($hwnd, [ref]$before)
$styleBefore = [MioStreamFullscreen]::GetStyle($hwnd)

[MioStreamFullscreen]::SendF11($hwnd)
Start-Sleep -Milliseconds 450
$afterF11 = New-Object MioStreamFullscreen+RECT
[void][MioStreamFullscreen]::GetWindowRect($hwnd, [ref]$afterF11)
$entered = [MioStreamFullscreen]::CoversMonitor($afterF11, $mon.rcMonitor)
if (-not $entered) {
    [MioStreamFullscreen]::PostF11Fallback($hwnd)
    Start-Sleep -Milliseconds 450
    [void][MioStreamFullscreen]::GetWindowRect($hwnd, [ref]$afterF11)
    $entered = [MioStreamFullscreen]::CoversMonitor($afterF11, $mon.rcMonitor)
}
$styleFullscreen = [MioStreamFullscreen]::GetStyle($hwnd)

$hotkeySent = [MioStreamFullscreen]::SendCtrlAltGrave($hwnd)
Start-Sleep -Milliseconds 350
$aliveAfterHotkey = [MioStreamFullscreen]::IsWindow($hwnd)

[MioStreamFullscreen]::SendF11($hwnd)
Start-Sleep -Milliseconds 450
$afterExit = New-Object MioStreamFullscreen+RECT
[void][MioStreamFullscreen]::GetWindowRect($hwnd, [ref]$afterExit)
$styleAfterExit = [MioStreamFullscreen]::GetStyle($hwnd)
$exited = (-not [MioStreamFullscreen]::CoversMonitor($afterExit, $mon.rcMonitor)) -or [MioStreamFullscreen]::HasCaptionStyle($styleAfterExit)
if (-not $exited -and [MioStreamFullscreen]::IsWindow($hwnd)) {
    [MioStreamFullscreen]::PostF11Fallback($hwnd)
    Start-Sleep -Milliseconds 450
    [void][MioStreamFullscreen]::GetWindowRect($hwnd, [ref]$afterExit)
    $styleAfterExit = [MioStreamFullscreen]::GetStyle($hwnd)
    $exited = (-not [MioStreamFullscreen]::CoversMonitor($afterExit, $mon.rcMonitor)) -or [MioStreamFullscreen]::HasCaptionStyle($styleAfterExit)
}

function RectToObj($r) {
    [ordered]@{ left = $r.Left; top = $r.Top; right = $r.Right; bottom = $r.Bottom; width = ($r.Right - $r.Left); height = ($r.Bottom - $r.Top) }
}
[ordered]@{
    title = $title
    monitorRect = (RectToObj $mon.rcMonitor)
    beforeRect = (RectToObj $before)
    fullscreenRect = (RectToObj $afterF11)
    afterExitRect = (RectToObj $afterExit)
    fullscreenEntered = [bool]$entered
    fullscreenPopupStyle = [bool]([MioStreamFullscreen]::IsPopupStyle($styleFullscreen))
    ctrlAltGraveSent = [int]$hotkeySent
    aliveAfterHotkey = [bool]$aliveAfterHotkey
    fullscreenExited = [bool]$exited
    styleBefore = [int64]$styleBefore
    styleAfterExit = [int64]$styleAfterExit
} | ConvertTo-Json -Depth 5 -Compress
"""
    return template.replace("__WINDOW_CONTAINS__", ps_quote(window_contains))


STREAM_PARSEC_LATENCY_BUDGET_MS = 15
STREAM_PARSEC_LATENCY_SAMPLES = 5
STREAM_DISPLAY_ANCHOR = "主机显示器 (Ctrl+Shift+D)"
STREAM_RESOLUTION_LABELS = ("原画", "1440p", "1080p", "720p")
STREAM_FPS_LABELS = ("30 FPS", "60 FPS", "120 FPS")
STREAM_BITRATE_LABELS = ("自动", "3 Mbps", "5 Mbps", "10 Mbps", "20 Mbps", "30 Mbps", "50 Mbps")
STREAM_VSYNC_LABEL = "垂直同步"
STREAM_HIDE_BUTTON_LABEL = "隐藏悬浮按钮"
STREAM_IMMERSIVE_LABEL = "沉浸热键"
STREAM_HOST_MUTE_LABEL = "被观看时自动静音本机扬声器"
STREAM_AUDIO_ON_LABEL = "声音：开"
STREAM_AUDIO_OFF_LABEL = "声音：关"
STREAM_AUDIO_VOLUME_LABELS = ("25%", "50%", "75%", "100%")


def viewer_sound_state(texts: list[str]) -> bool | None:
    """Current on/off state of viewer `声音：开` / `声音：关`, or None when absent."""
    texts = list(texts)
    if STREAM_AUDIO_ON_LABEL in texts:
        return True
    if STREAM_AUDIO_OFF_LABEL in texts:
        return False
    return None


def parse_stream_audio_status(line: str) -> dict | None:
    """Parse structured audio status from a desktop stream host or viewer status line."""
    if not line:
        return None
    state = None
    if "音频：系统采音" in line:
        state = "ProcessLoopback"
    elif "音频：兼容回环" in line:
        state = "EndpointLoopbackNoMute"
    elif "音频：无输出设备" in line:
        state = "Unavailable"
    elif "声音：关" in line:
        state = "MutedByViewer"
    if state is None:
        return None
    tail = line.split("音频：", 1)[1] if "音频：" in line else line
    kbps_m = re.search(r"(\d+)\s*kbps", tail, re.IGNORECASE)
    jitter_m = re.search(r"抖动\s*(\d+)\s*ms", tail)
    buffer_m = re.search(r"缓冲\s*(\d+)\s*ms", tail)
    frames_m = re.search(r"解码帧\s*(\d+)", tail)
    underruns_m = re.search(r"欠载\s*(\d+)", tail)
    return {
        "audioState": state,
        "hostMuted": ("已静音本机" in line) or ("主机已静音" in line),
        "audioKbps": int(kbps_m.group(1)) if kbps_m else None,
        "audioJitterMs": int(jitter_m.group(1)) if jitter_m else None,
        "audioBufferMs": int(buffer_m.group(1)) if buffer_m else None,
        "audioDecodedFrames": int(frames_m.group(1)) if frames_m else None,
        "audioUnderruns": int(underruns_m.group(1)) if underruns_m else None,
        "audioPlaybackError": ("本地播放异常" in line) or ("本地音频异常" in line),
    }


def _host_audio_mute_probe_type_ps() -> str:
    """Shared C# COM interop helper for querying/setting eConsole default render endpoint mute."""
    return r"""
if (-not ('MioAudioMuteProbeV2' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public sealed class MioAudioMuteProbeResult {
    public bool HasOutputDevice;
    public bool NoOutputDevice;
    public bool Muted;
    public string DeviceId;
    public int HResult;
    public string HResultHex;
    public string Error;
}

public static class MioAudioMuteProbeV2 {
    private const int ERender = 0;
    private const int ERoleConsole = 0;
    private const int ClsCtxAll = 23;
    private const int HrNotFound = unchecked((int)0x80070490);

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
    private class MMDeviceEnumeratorComObject {}

    [Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IMMDeviceEnumerator {
        [PreserveSig] int EnumAudioEndpoints(int dataFlow, int dwStateMask, out IntPtr ppDevices);
        [PreserveSig] int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice ppEndpoint);
        [PreserveSig] int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string pwstrId, out IMMDevice ppDevice);
    }

    [Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IMMDevice {
        [PreserveSig] int Activate(ref Guid iid, int dwClsCtx, IntPtr pActivationParams, [MarshalAs(UnmanagedType.IUnknown)] out object ppInterface);
        [PreserveSig] int OpenPropertyStore(int stgmAccess, out IntPtr ppProperties);
        [PreserveSig] int GetId([MarshalAs(UnmanagedType.LPWStr)] out string ppstrId);
        [PreserveSig] int GetState(out int pdwState);
    }

    [Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IAudioEndpointVolume {
        [PreserveSig] int RegisterControlChangeNotify(IntPtr pNotify);
        [PreserveSig] int UnregisterControlChangeNotify(IntPtr pNotify);
        [PreserveSig] int GetChannelCount(out uint pnChannelCount);
        [PreserveSig] int SetMasterVolumeLevel(float fLevelDB, IntPtr pguidEventContext);
        [PreserveSig] int SetMasterVolumeLevelScalar(float fLevel, IntPtr pguidEventContext);
        [PreserveSig] int GetMasterVolumeLevel(out float pfLevelDB);
        [PreserveSig] int GetMasterVolumeLevelScalar(out float pfLevel);
        [PreserveSig] int SetChannelVolumeLevel(uint nChannel, float fLevelDB, IntPtr pguidEventContext);
        [PreserveSig] int SetChannelVolumeLevelScalar(uint nChannel, float fLevel, IntPtr pguidEventContext);
        [PreserveSig] int GetChannelVolumeLevel(uint nChannel, out float pfLevelDB);
        [PreserveSig] int GetChannelVolumeLevelScalar(uint nChannel, out float pfLevel);
        [PreserveSig] int SetMute([MarshalAs(UnmanagedType.Bool)] bool bMute, IntPtr pguidEventContext);
        [PreserveSig] int GetMute([MarshalAs(UnmanagedType.Bool)] out bool pbMute);
    }

    private static MioAudioMuteProbeResult MakeError(string step, int hr, bool isLookup) {
        bool noDevice = isLookup && (hr == HrNotFound);
        return new MioAudioMuteProbeResult {
            HasOutputDevice = false,
            NoOutputDevice = noDevice,
            Muted = false,
            DeviceId = null,
            HResult = hr,
            HResultHex = string.Format("0x{0:X8}", unchecked((uint)hr)),
            Error = noDevice ? null : (step + " failed: 0x" + string.Format("{0:X8}", unchecked((uint)hr)))
        };
    }

    public static MioAudioMuteProbeResult QueryOrSetDefaultMute(bool doSet, bool targetMute, string pinnedDeviceId) {
        IMMDeviceEnumerator enumerator = null;
        IMMDevice device = null;
        IAudioEndpointVolume vol = null;
        try {
            enumerator = (IMMDeviceEnumerator)(new MMDeviceEnumeratorComObject());
            int hr;
            if (!string.IsNullOrEmpty(pinnedDeviceId)) {
                hr = enumerator.GetDevice(pinnedDeviceId, out device);
                if (hr != 0 || device == null) {
                    return MakeError("IMMDeviceEnumerator.GetDevice", hr == 0 ? unchecked((int)0x80004005) : hr, false);
                }
            } else {
                hr = enumerator.GetDefaultAudioEndpoint(ERender, ERoleConsole, out device);
                if (hr != 0 || device == null) {
                    return MakeError("GetDefaultAudioEndpoint(eRender,eConsole)", hr == 0 ? unchecked((int)0x80004005) : hr, true);
                }
            }
            string deviceId = null;
            hr = device.GetId(out deviceId);
            if (hr != 0 || string.IsNullOrEmpty(deviceId)) {
                return MakeError("IMMDevice.GetId", hr == 0 ? unchecked((int)0x80004005) : hr, false);
            }
            Guid iid = typeof(IAudioEndpointVolume).GUID;
            object obj = null;
            hr = device.Activate(ref iid, ClsCtxAll, IntPtr.Zero, out obj);
            if (hr != 0 || obj == null) {
                return MakeError("IMMDevice.Activate(IAudioEndpointVolume)", hr == 0 ? unchecked((int)0x80004005) : hr, false);
            }
            vol = (IAudioEndpointVolume)obj;
            if (doSet) {
                hr = vol.SetMute(targetMute, IntPtr.Zero);
                if (hr != 0) {
                    return MakeError("IAudioEndpointVolume.SetMute", hr, false);
                }
            }
            bool muted = false;
            hr = vol.GetMute(out muted);
            if (hr != 0) {
                return MakeError("IAudioEndpointVolume.GetMute", hr, false);
            }
            return new MioAudioMuteProbeResult {
                HasOutputDevice = true,
                NoOutputDevice = false,
                Muted = muted,
                DeviceId = deviceId,
                HResult = 0,
                HResultHex = "0x00000000",
                Error = null
            };
        } finally {
            if (vol != null) Marshal.ReleaseComObject(vol);
            if (device != null) Marshal.ReleaseComObject(device);
            if (enumerator != null) Marshal.ReleaseComObject(enumerator);
        }
    }
}
"@ -ErrorAction Stop
}
"""


def build_host_audio_mute_query_ps(pinned_device_id: str | None = None) -> str:
    """PowerShell script: query the default (or pinned) eConsole render endpoint master mute state via COM."""
    pinned_ps = ps_quote(pinned_device_id) if pinned_device_id else "$null"
    return (
        _host_audio_mute_probe_type_ps()
        + f"""
$r = [MioAudioMuteProbeV2]::QueryOrSetDefaultMute($false, $false, {pinned_ps})
[ordered]@{{
    hasOutputDevice = [bool]$r.HasOutputDevice
    noOutputDevice = [bool]$r.NoOutputDevice
    muted = [bool]$r.Muted
    deviceId = $r.DeviceId
    hresult = [int]$r.HResult
    hresultHex = $r.HResultHex
    error = $r.Error
}} | ConvertTo-Json -Compress
"""
    )


def build_host_audio_mute_set_ps(muted: bool, pinned_device_id: str | None = None) -> str:
    """PowerShell script: set the default (or pinned) eConsole render endpoint master mute state via COM."""
    target = "$true" if muted else "$false"
    pinned_ps = ps_quote(pinned_device_id) if pinned_device_id else "$null"
    return (
        _host_audio_mute_probe_type_ps()
        + f"""
$r = [MioAudioMuteProbeV2]::QueryOrSetDefaultMute($true, {target}, {pinned_ps})
[ordered]@{{
    hasOutputDevice = [bool]$r.HasOutputDevice
    noOutputDevice = [bool]$r.NoOutputDevice
    muted = [bool]$r.Muted
    deviceId = $r.DeviceId
    hresult = [int]$r.HResult
    hresultHex = $r.HResultHex
    error = $r.Error
}} | ConvertTo-Json -Compress
"""
    )


def build_play_tone_ps(freq_hz: int = 440, duration_ms: int = 2400) -> str:
    """PowerShell script: synthesize a 48kHz stereo sine WAV in memory and play it synchronously."""
    freq = max(100, min(int(freq_hz), 4000))
    dur_ms = max(200, min(int(duration_ms), 25000))
    return f"""
$sampleRate = 48000
$channels = 2
$bitsPerSample = 16
$durationMs = {dur_ms}
$freq = {freq}.0
$numFrames = [int](($sampleRate * $durationMs) / 1000)
$dataSize = $numFrames * $channels * ($bitsPerSample / 8)
$ms = New-Object System.IO.MemoryStream
$bw = New-Object System.IO.BinaryWriter($ms)
try {{
    $bw.Write([Text.Encoding]::ASCII.GetBytes('RIFF'))
    $bw.Write([int](36 + $dataSize))
    $bw.Write([Text.Encoding]::ASCII.GetBytes('WAVE'))
    $bw.Write([Text.Encoding]::ASCII.GetBytes('fmt '))
    $bw.Write([int]16)
    $bw.Write([int16]1)
    $bw.Write([int16]$channels)
    $bw.Write([int]$sampleRate)
    $bw.Write([int]($sampleRate * $channels * ($bitsPerSample / 8)))
    $bw.Write([int16]($channels * ($bitsPerSample / 8)))
    $bw.Write([int16]$bitsPerSample)
    $bw.Write([Text.Encoding]::ASCII.GetBytes('data'))
    $bw.Write([int]$dataSize)
    $twoPiF = 2.0 * [Math]::PI * $freq / $sampleRate
    for ($i = 0; $i -lt $numFrames; $i++) {{
        $sample = [int16]([Math]::Round(11000.0 * [Math]::Sin($twoPiF * $i)))
        $bw.Write($sample)
        $bw.Write($sample)
    }}
    $bw.Flush()
    $ms.Position = 0
    $player = New-Object System.Media.SoundPlayer($ms)
    try {{
        $player.PlaySync()
    }} finally {{
        $player.Dispose()
    }}
    [ordered]@{{ ok = $true; freqHz = {freq}; durationMs = $durationMs }} | ConvertTo-Json -Compress
}} finally {{
    $bw.Dispose()
    $ms.Dispose()
}}
"""


def toggle_label(base: str, enabled: bool) -> str:
    """NSH desktop stream toggle text, e.g. `垂直同步 · 已开启`."""
    return f"{base} · {'已开启' if enabled else '已关闭'}"


def toggle_state(texts: list[str], base: str) -> bool | None:
    """Current on/off state of a `<base> · 已开启/已关闭` toggle, or None when absent."""
    texts = list(texts)
    if toggle_label(base, True) in texts:
        return True
    if toggle_label(base, False) in texts:
        return False
    return None


def selected_choice(texts: list[str], options: tuple[str, ...]) -> str | None:
    """The option shown as `<option> · 已选`, or None."""
    texts = list(texts)
    for option in options:
        if f"{option} · 已选" in texts:
            return option
    return None


def alternate_choice(texts: list[str], options: tuple[str, ...]) -> str | None:
    """Pick a visible, not-selected option to hot-switch to (None when unavailable)."""
    texts = list(texts)
    current = selected_choice(texts, options)
    for option in options:
        if option != current and option in texts:
            return option
    return None


_DISPLAY_BUTTON_RE = re.compile(r"\d+\s*[×x]\s*\d+")


def find_stream_display_buttons(texts: list[str]) -> list[dict]:
    """Host display buttons listed after the `主机显示器 (Ctrl+Shift+D)` header.

    Each entry is `{"label": <click text>, "selected": bool}`. Empty when the host
    exposes a single display (the list is only rendered for more than one).
    """
    texts = list(texts)
    if STREAM_DISPLAY_ANCHOR not in texts:
        return []
    found: list[dict] = []
    for text in texts[texts.index(STREAM_DISPLAY_ANCHOR) + 1 :]:
        if not _DISPLAY_BUTTON_RE.search(text):
            break
        selected = text.endswith(" · 已选")
        found.append({"label": text, "selected": selected, "name": text[: -len(" · 已选")] if selected else text})
    return found


def steady_stream_latency_ms(samples: list) -> float | None:
    """Median of the numeric latency samples (None when there are none)."""
    values = sorted(float(v) for v in samples if isinstance(v, (int, float)))
    if not values:
        return None
    mid = len(values) // 2
    return values[mid] if len(values) % 2 else (values[mid - 1] + values[mid]) / 2


def check_stream_latency_budget(latency_ms: float | None, budget_ms: float = STREAM_PARSEC_LATENCY_BUDGET_MS) -> None:
    """Raise unless the steady D3D11 zero-copy decode+paint latency is within budget."""
    if latency_ms is None:
        raise RuntimeError("desktop stream status line carried no decode/paint latency to assert")
    if latency_ms > budget_ms:
        raise RuntimeError(
            f"desktop stream steady latency {latency_ms:g} ms exceeds the {budget_ms:g} ms D3D11 zero-copy budget"
        )


def parse_stream_media_line(line: str) -> dict | None:
    """Parse viewer media status line into structured FPS / kbps / latency / encoder / decoder metrics."""
    if not line or "FPS" not in line or "kbps" not in line:
        return None
    fps_m = re.search(r"(\d+(?:\.\d+)?)\s*FPS", line, re.IGNORECASE)
    kbps_m = re.search(r"(\d+(?:\.\d+)?)\s*kbps", line, re.IGNORECASE)
    if not fps_m or not kbps_m:
        return None
    dec_ms_m = re.search(r"(?:解码及绘制|延迟)\s*(\d+(?:\.\d+)?)\s*ms", line)
    rtt_m = re.search(r"RTT\s*(\d+(?:\.\d+)?)\s*ms", line, re.IGNORECASE)
    enc_m = re.search(r"编码\s+([A-Za-z0-9_./-]+)", line)
    dec_m = re.search(r"解码\s+([A-Za-z0-9_./-]+)", line)
    fps = float(fps_m.group(1))
    kbps = float(kbps_m.group(1))
    decode_ms = float(dec_ms_m.group(1)) if dec_ms_m else None
    rtt_ms = float(rtt_m.group(1)) if rtt_m else None
    return {
        "statusLine": line,
        "fps": int(fps) if fps.is_integer() else fps,
        "kbps": int(kbps) if kbps.is_integer() else kbps,
        "latencyMs": (
            (int(decode_ms) if decode_ms.is_integer() else decode_ms)
            if decode_ms is not None
            else (int(rtt_ms) if (rtt_ms is not None and rtt_ms.is_integer()) else rtt_ms)
        ),
        "rttMs": (int(rtt_ms) if (rtt_ms is not None and rtt_ms.is_integer()) else rtt_ms),
        "encoder": enc_m.group(1) if enc_m else None,
        "decoder": dec_m.group(1) if dec_m else None,
        "audio": parse_stream_audio_status(line),
    }


def matches_stream_codec(line: str, codec: str) -> bool:
    meta = STREAM_CODEC_META.get(codec.lower())
    if not meta or not line:
        return False
    low = line.lower()
    return (
        "fps" in low
        and "kbps" in low
        and meta["encoderPrefix"] in low
        and "d3d11va" in low
    )


def find_peer_action_button(texts: list[str], prefix: str, peer_name: str, *, strict: bool = False) -> str | None:
    """Find a peer-scoped button such as '禁止 <peer>' or '允许 <peer>' in UI texts."""
    matches = [text for text in texts if text.startswith(prefix)]
    target = peer_name.casefold()
    if strict:
        peers = [text for text in matches if text[len(prefix):].split(" · ", 1)[0].casefold() == target]
        return peers[0] if len(peers) == 1 else None
    for text in matches:
        if target in text.casefold():
            return text
    return matches[0] if len(matches) == 1 else None


def parse_scenarios(raw: str) -> list[str]:
    selected: list[str] = []
    for part in raw.split(","):
        name = part.strip().lower()
        if not name:
            continue
        if name == "all":
            items = list(ALL_SCENARIOS)
        elif name == "core":
            items = list(CORE_SCENARIOS)
        elif name in ALL_SCENARIOS:
            items = [name]
        else:
            raise ValueError(
                f"unknown scenario {name!r}; expected one of: all, core, {', '.join(ALL_SCENARIOS)}"
            )
        for item in items:
            if item not in selected:
                selected.append(item)
    if not selected:
        raise ValueError("at least one scenario must be selected")
    return selected


def parse_service_scenarios(raw: str) -> list[str]:
    parts = [part.strip().lower() for part in raw.split(",")]
    selected = list(LIVE_SERVICE_SCENARIOS) if parts == ["all"] else list(dict.fromkeys(parts))
    if not selected or any(name not in SERVICE_SCENARIOS for name in selected):
        raise argparse.ArgumentTypeError(
            f"expected all or a comma-separated selection of {', '.join(SERVICE_SCENARIOS)}"
        )
    if "cold-install" in selected and len(selected) != 1:
        raise argparse.ArgumentTypeError("cold-install must run separately from the live service scenarios")
    return selected


def allocate_run_dir(
    runs_root: Path | None = None,
    *,
    keep: int = DEFAULT_KEEP_RUNS,
    active: ExitStack | None = None,
) -> Path:
    root = (runs_root or (ARTIFACTS / "runs")).resolve()
    root.mkdir(parents=True, exist_ok=True)
    lock_parent = root.parent if root.name == "runs" else root
    lock_parent.mkdir(parents=True, exist_ok=True)
    with (lock_parent / ".pin.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        run_dir = root / f"win-e2e-{stamp}-{uuid.uuid4().hex[:6]}"
        while run_dir.exists():
            run_dir = root / f"win-e2e-{stamp}-{uuid.uuid4().hex[:6]}"
        if active is not None:
            create_active_directory(run_dir, root, active)
        else:
            run_dir.mkdir(parents=True, exist_ok=False)
        others = sorted(
            (
                p
                for p in root.iterdir()
                if p.is_dir()
                and p.name.startswith("win-e2e-")
                and p != run_dir
                and not directory_is_active(p)
            ),
            key=lambda p: p.stat().st_mtime_ns,
            reverse=True,
        )
        for stale in others[max(0, max(1, keep) - 1) :]:
            shutil.rmtree(stale, ignore_errors=True)
        return run_dir


def _host_computer_names(bindings: list[HostBinding]) -> dict[str, str]:
    with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
        futs = {
            b.target.name: pool.submit(run_powershell_json, b.target, build_status_ps(b.install_dir), timeout=45)
            for b in bindings
        }
        return {name: str(fut.result().get("computerName") or name) for name, fut in futs.items()}


def _maybe_shot(
    enabled: bool,
    host_binding: HostBinding,
    run_dir: Path,
    filename: str,
    *,
    window_contains: str | None = None,
) -> str | None:
    if not enabled:
        return None
    out = run_dir / "screenshots" / filename
    ui_screenshot(host_binding.target, out_path=out, window_contains=window_contains)
    return str(out)


def _parallel_two(fn1, fn2):
    with ThreadPoolExecutor(max_workers=2) as pool:
        f1 = pool.submit(fn1)
        f2 = pool.submit(fn2)
        return f1.result(), f2.result()


def _poll_ui(target, predicate, *, timeout: float = 5.0, interval: float = 0.12) -> tuple[bool, dict]:
    deadline = time.monotonic() + timeout
    last: dict = {}
    while True:
        last = ui_dump(target)
        if predicate(last):
            return True, last
        if time.monotonic() >= deadline:
            return False, last
        time.sleep(interval)


def _maybe_shots_pair(
    enabled: bool,
    init_binding: HostBinding,
    init_filename: str,
    peer_binding: HostBinding,
    peer_filename: str,
    run_dir: Path,
) -> tuple[str | None, str | None]:
    if not enabled:
        return None, None
    return _parallel_two(
        lambda: _maybe_shot(True, init_binding, run_dir, init_filename),
        lambda: _maybe_shot(True, peer_binding, run_dir, peer_filename),
    )


def _ensure_toggle_on(binding: HostBinding, *, tab: str, enable_button: str) -> bool:
    ui_click(binding.target, text=tab)
    dump = ui_dump(binding.target)
    if any(t == enable_button for t in dump.get("texts") or []):
        ui_click(binding.target, text=enable_button)
        _poll_ui(
            binding.target,
            lambda d: not any(t == enable_button for t in d.get("texts") or []),
            timeout=5.0,
            interval=0.12,
        )
        return True
    return False


def _find_anchor(dump: dict, computer_name: str) -> str | None:
    target = computer_name.lower()
    texts = [
        t
        for t in (dump.get("texts") or [])
        if not t.startswith(("链路：", "服务：", "最近错误："))
    ]
    for text in texts:
        if text.lower() == target:
            return text
    for text in texts:
        low = text.lower()
        if low.startswith(target + " · ") or low.startswith(target + " "):
            return text
    for text in texts:
        if target in text.lower():
            return text
    return None


def _read_clipboard_text(binding: HostBinding) -> str:
    ps = r"""
Add-Type -AssemblyName System.Windows.Forms
$txt = ''
try {
    if ([System.Windows.Forms.Clipboard]::ContainsText()) {
        $txt = [System.Windows.Forms.Clipboard]::GetText()
    }
} catch {
    $locked = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue).Count -gt 0
    if ($locked) {
        throw "Desktop is locked (LogonUI active); Windows denies OpenClipboard on locked desktops: $($_.Exception.Message)"
    }
    throw
}
[ordered]@{ text = $txt } | ConvertTo-Json -Compress
"""
    res = exec_ps_on_host(binding.target, ps, session1=True, sta=True, timeout=30)
    return str(parse_exec_ps_json(res, binding.target.name).get("text") or "")


def run_link_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    screenshots: bool,
    link_modes: list[str] | None = None,
    link_seconds: float = 5.0,
) -> dict:
    peer_name = names[peer.target.name]
    modes = link_modes or ["channel-1"]
    ui_click(initiator.target, text="链路信息")
    dump0 = ui_dump(initiator.target)
    anchor = _find_anchor(dump0, peer_name)

    # Stop any leftover active ping or throughput run before starting cleanly.
    if any(t == "停止 Ping" for t in dump0.get("texts") or []):
        try:
            ui_click(initiator.target, text="停止 Ping", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            ui_click(initiator.target, text="停止 Ping")
        _poll_ui(initiator.target, lambda d: not any(t == "停止 Ping" for t in d.get("texts") or []), timeout=3.0)
    if any(t == "停止测速" for t in dump0.get("texts") or []):
        try:
            ui_click(initiator.target, text="停止测速", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            ui_click(initiator.target, text="停止测速")
        _poll_ui(initiator.target, lambda d: not any(t == "停止测速" for t in d.get("texts") or []), timeout=3.0)

    # 1. Live Ping verification
    ui_click(initiator.target, text="Ping", after_text=anchor, after_exact=bool(anchor))
    ping_line = None
    shot_ping = None
    try:
        time.sleep(0.15)
        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline:
            d = ui_dump(initiator.target)
            hits = [t for t in d.get("texts") or [] if "Ping #" in t and "成功" in t]
            if hits:
                ping_line = hits[0]
                break
            time.sleep(0.15)
        shot_ping = _maybe_shot(screenshots, initiator, run_dir, "link-ping.png")
    finally:
        try:
            ui_click(initiator.target, text="停止 Ping", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            pass
    if not ping_line:
        raise RuntimeError(f"Ping did not record a successful round on {initiator.target.name}")

    # 2. Continuous throughput probe(s) + manual `停止测速`
    throughputs: list[dict] = []
    shot_list: list[str] = [s for s in (shot_ping,) if s]
    probe_duration = max(1.0, float(link_seconds))
    for idx, mode in enumerate(modes):
        button_label = LINK_MODE_BUTTONS[mode]
        before_logs = fetch_logs(
            initiator.target,
            data_dir=initiator.data_dir,
            kind="link",
            tail=50,
            event_filter='"event":"link-throughput"',
        )
        before_max_ts = 0
        for raw in before_logs.get("lines") or []:
            try:
                obj = json.loads(raw)
            except json.JSONDecodeError:
                continue
            if obj.get("event") == "link-throughput":
                before_max_ts = max(before_max_ts, int(obj.get("unixMs") or 0))

        ui_click(initiator.target, text=button_label, after_text=anchor, after_exact=bool(anchor))
        shot_probe = None
        try:
            if screenshots:
                time.sleep(max(0.6, probe_duration - 0.5))
                shot_name = "link-throughput.png" if len(modes) == 1 else f"link-throughput-{mode}.png"
                shot_probe = _maybe_shot(True, initiator, run_dir, shot_name)
            else:
                time.sleep(probe_duration)
        finally:
            ui_click(initiator.target, text="停止测速", after_text=anchor, after_exact=bool(anchor))
        if shot_probe:
            shot_list.append(shot_probe)

        tp_record = None
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            after_logs = fetch_logs(
                initiator.target,
                data_dir=initiator.data_dir,
                kind="link",
                tail=50,
                event_filter='"event":"link-throughput"',
            )
            lines = after_logs.get("lines") or []
            for raw in reversed(lines):
                try:
                    obj = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                if obj.get("event") == "link-throughput" and int(obj.get("unixMs") or 0) > before_max_ts:
                    tp_record = obj
                    break
            if tp_record is not None:
                break
            time.sleep(0.2)

        if tp_record is None:
            raise RuntimeError(f"link-throughput log event not recorded after stopping {button_label}")
        detail = tp_record.get("detail") or {}
        mbps = float(detail.get("mbps") or 0.0)
        elapsed_ms = int(detail.get("elapsedMs") or 0)
        path_switches = int(detail.get("pathSwitches") or 0)
        if mbps <= 0.0:
            raise RuntimeError(f"{mode} throughput reported non-positive mbps: {detail}")
        selected_path = detail.get("selectedPath")
        if selected_path is None:
            for ep in detail.get("endPaths") or []:
                if ep.get("selected"):
                    selected_path = ep.get("pathId")
                    break
        throughputs.append(
            {
                "requestedMode": mode,
                "button": button_label,
                "mode": detail.get("mode"),
                "mbps": round(mbps, 2),
                "elapsedMs": elapsed_ms,
                "pathSwitches": path_switches,
                "selectedPath": selected_path,
                "result": tp_record.get("result"),
            }
        )
        if idx + 1 < len(modes):
            time.sleep(0.25)

    return {
        "ok": True,
        "peerAnchor": anchor,
        "pingLine": ping_line,
        "throughput": throughputs[0],
        "throughputs": throughputs,
        "screenshots": shot_list,
    }



@contextmanager
def _fixture_cleanup(*, on_error_only: bool = False):
    """Run every registered cleanup, retaining the probe's failure if there was one."""
    with ExitStack() as cleanup:
        errors = []

        def register(fn, *args, **kwargs):
            def attempt():
                try:
                    fn(*args, **kwargs)
                except Exception as error:
                    errors.append(error)

            cleanup.callback(attempt)

        try:
            yield register
        except BaseException as failure:
            cleanup.close()
            for error in errors:
                failure.add_note(f"fixture cleanup failed: {error}")
            raise
        else:
            if on_error_only:
                cleanup.pop_all()
            cleanup.close()
            if errors:
                raise RuntimeError("fixture cleanup failed: " + "; ".join(map(str, errors)))


def _click_fixture_setting(binding, tab, current, expected, *, restore=False):
    if restore:
        ui_click(binding.target, text=tab)
        texts = ui_dump(binding.target).get("texts", [])
        if expected in texts:
            return
        if current not in texts:
            raise RuntimeError(f"[{binding.target.name}] cannot restore {expected!r}: setting not found")
    ui_click(binding.target, text=current)
    ok, _ = _poll_ui(binding.target, lambda d: expected in d.get("texts", []))
    if not ok:
        raise RuntimeError(f"[{binding.target.name}] expected setting control {expected!r}")


def _enable_fixture_setting(binding, tab, enable, disable, cleanup) -> tuple[bool, dict]:
    ui_click(binding.target, text=tab)
    dump = ui_dump(binding.target)
    texts = dump.get("texts", [])
    if disable in texts:
        return False, dump
    if enable not in texts:
        raise RuntimeError(f"[{binding.target.name}] missing setting controls for {tab}")
    cleanup(_click_fixture_setting, binding, tab, disable, enable, restore=True)
    _click_fixture_setting(binding, tab, enable, disable)
    return True, ui_dump(binding.target)


def _remove_fixture_path(binding: HostBinding, path_expr: str, *, recurse: bool = False) -> None:
    _service_console(binding, f"""
$path = {path_expr}
if (Test-Path -LiteralPath $path) {{ Remove-Item -LiteralPath $path -Force {'-Recurse' if recurse else ''} }}
@{{ cleaned = $true }} | ConvertTo-Json -Compress
""")


def _temp_fixture(tag: str) -> str:
    return rf"(Join-Path $env:LOCALAPPDATA ('Temp\' + {ps_quote(tag)}))"


def _prep_clipboard_host(binding: HostBinding, cleanup, *, peer_name: str | None = None) -> tuple[dict[str, bool], dict]:
    files, _ = _enable_fixture_setting(binding, "分享文件", "开启文件接收", "关闭文件接收", cleanup)
    clipboard, dump = _enable_fixture_setting(binding, "剪贴板", "开启剪贴板接力", "关闭剪贴板接力", cleanup)
    if peer_name:
        texts = dump.get("texts", [])
        allow = find_peer_action_button(texts, "允许 ", peer_name, strict=binding.target.service_pid is not None)
        if allow:
            revoke = "禁止 " + allow[len("允许 "):]
            cleanup(_click_fixture_setting, binding, "剪贴板", revoke, allow, restore=True)
            _click_fixture_setting(binding, "剪贴板", allow, revoke)
            dump = ui_dump(binding.target)
    return {"clipboard": clipboard, "files": files}, dump


def run_clipboard_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    file_mb: int,
    screenshots: bool,
) -> dict:
    with _fixture_cleanup() as cleanup:
        return _run_clipboard_scenario(initiator, peer, names, run_dir, file_mb, screenshots, cleanup)


def _run_clipboard_scenario(initiator, peer, names, run_dir, file_mb, screenshots, cleanup) -> dict:
    peer_name = names[peer.target.name]
    init_toggled, init_clip_dump = _prep_clipboard_host(initiator, cleanup, peer_name=peer_name)
    peer_toggled, _ = _prep_clipboard_host(peer, cleanup)
    toggled = {
        initiator.target.name: init_toggled,
        peer.target.name: peer_toggled,
    }

    # 1. Plain-text relay
    nonce = f"miocube-e2e-text-{uuid.uuid4().hex[:12]}"
    set_text_ps = f"""
Add-Type -AssemblyName System.Windows.Forms
$txt = {ps_quote(nonce)}
$ok = $false
for ($i = 0; $i -lt 10; $i++) {{
    try {{
        [System.Windows.Forms.Clipboard]::SetText($txt)
        $ok = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 120
    }}
}}
if (-not $ok) {{
    $locked = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue).Count -gt 0
    if ($locked) {{ throw 'Desktop is locked (LogonUI active); Windows denies OpenClipboard on locked desktops' }}
    throw 'Clipboard.SetText failed after retries'
}}
[ordered]@{{ ok = $true; text = $txt }} | ConvertTo-Json -Compress
"""
    parse_exec_ps_json(
        exec_ps_on_host(initiator.target, set_text_ps, session1=True, sta=True, timeout=30),
        initiator.target.name,
    )

    received_text = ""
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        received_text = _read_clipboard_text(peer)
        if received_text == nonce:
            break
        time.sleep(0.12)
    if received_text != nonce:
        raise RuntimeError(f"clipboard text relay mismatch: expected {nonce!r}, got {received_text!r}")

    # 2. 4x4 RGBA PNG image relay (verifying lossless corners including non-255 alpha)
    png_src = parse_exec_ps_json(
        exec_ps_on_host(initiator.target, build_set_rgba_png_clipboard_ps(), session1=True, sta=True, timeout=30),
        initiator.target.name,
    )
    png_recv: dict = {}
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        png_recv = parse_exec_ps_json(
            exec_ps_on_host(peer.target, build_read_png_clipboard_ps(), session1=True, sta=True, timeout=30),
            peer.target.name,
        )
        if verify_rgba_png_result(png_recv):
            break
        time.sleep(0.12)
    if not verify_rgba_png_result(png_recv):
        raise RuntimeError(f"clipboard RGBA PNG relay mismatch: src={png_src}, recv={png_recv}")

    # 3. HTML (`HTML Format` / CF_HTML) + plain text relay
    html_token = f"miocube-e2e-html-{uuid.uuid4().hex[:10]}"
    html_fragment = f"<p><b>{html_token}</b> <i>alpha</i></p>"
    html_plain = f"{html_token} alpha"
    cf_html_payload = build_cf_html_payload(html_fragment)
    parse_exec_ps_json(
        exec_ps_on_host(
            initiator.target,
            build_set_html_clipboard_ps(cf_html_payload, html_plain),
            session1=True,
            sta=True,
            timeout=30,
        ),
        initiator.target.name,
    )
    html_recv: dict = {}
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        html_recv = parse_exec_ps_json(
            exec_ps_on_host(peer.target, build_read_html_clipboard_ps(), session1=True, sta=True, timeout=30),
            peer.target.name,
        )
        if (
            html_recv.get("hasHtml")
            and html_fragment in str(html_recv.get("html") or "")
            and str(html_recv.get("plain") or "") == html_plain
        ):
            break
        time.sleep(0.12)
    if (
        not html_recv.get("hasHtml")
        or html_fragment not in str(html_recv.get("html") or "")
        or str(html_recv.get("plain") or "") != html_plain
    ):
        raise RuntimeError(f"clipboard CF_HTML relay mismatch: expected fragment={html_fragment!r}, got {html_recv!r}")

    # 4. Zero-spool virtual file paste (`CF_HDROP` -> `OleGetClipboard` + `IStream::CopyTo`)
    tag = f"miocube-e2e-clip-{uuid.uuid4().hex[:8]}"
    cleanup(_remove_fixture_path, initiator, _temp_fixture(tag), recurse=True)
    cleanup(_remove_fixture_path, peer, _temp_fixture(tag + "-dst"), recurse=True)
    size_bytes = max(1, int(file_mb)) * 1024 * 1024
    prep_file_ps = f"""
Add-Type -AssemblyName System.Windows.Forms
$dir = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag)})
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$filePath = Join-Path $dir 'payload.bin'
$size = [int64]{size_bytes}
$rng = New-Object System.Random(20261206)
$buf = New-Object byte[] (1024 * 1024)
$fs = [IO.File]::Create($filePath)
try {{
    $rem = $size
    while ($rem -gt 0) {{
        $chunk = [int][Math]::Min($buf.Length, $rem)
        $rng.NextBytes($buf)
        $fs.Write($buf, 0, $chunk)
        $rem -= $chunk
    }}
}} finally {{
    $fs.Dispose()
}}
$sha = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
$drop = New-Object System.Collections.Specialized.StringCollection
[void]$drop.Add($filePath)
$ok = $false
for ($i = 0; $i -lt 10; $i++) {{
    try {{
        [System.Windows.Forms.Clipboard]::SetFileDropList($drop)
        $ok = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 150
    }}
}}
if (-not $ok) {{ throw 'Clipboard.SetFileDropList failed' }}
[ordered]@{{ dir = $dir; filePath = $filePath; bytes = $size; sha256 = $sha }} | ConvertTo-Json -Compress
"""
    src_info = parse_exec_ps_json(
        exec_ps_on_host(initiator.target, prep_file_ps, session1=True, sta=True, timeout=60),
        initiator.target.name,
    )

    paste_ps = f"""
Add-Type -AssemblyName System.Windows.Forms
if (-not ('MioClipPaste' -as [type])) {{
Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;

public static class MioClipPaste {{
    [DllImport("ole32.dll")]
    public static extern int OleGetClipboard(out IDataObject ppDataObj);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern uint RegisterClipboardFormat(string lpszFormat);
    [DllImport("shlwapi.dll", CharSet = CharSet.Unicode)]
    public static extern int SHCreateStreamOnFileEx(
        string pszFile, uint grfMode, uint dwAttributes, bool fCreate, IStream pstmTemplate, out IStream ppstm);
    [DllImport("kernel32.dll")]
    public static extern IntPtr GlobalLock(IntPtr hMem);
    [DllImport("kernel32.dll")]
    public static extern bool GlobalUnlock(IntPtr hMem);
    [DllImport("ole32.dll")]
    public static extern void ReleaseStgMedium(ref STGMEDIUM pmedium);

    [ComImport, Guid("3D8B0590-F691-11d2-8EA9-006097DF5BD4"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface IDataObjectAsyncCapability {{
        int SetAsyncMode([MarshalAs(UnmanagedType.Bool)] bool fDoOpAsync);
        int GetAsyncMode([MarshalAs(UnmanagedType.Bool)] out bool pfIsOpAsync);
        int StartOperation(IBindCtx pbcReserved);
        int InOperation([MarshalAs(UnmanagedType.Bool)] out bool pfInAsyncOp);
        int EndOperation(int hResult, IBindCtx pbcReserved, uint dwEffects);
    }}

    public static string PasteFirstFile(string destPath, out long copiedBytes, out string[] spoolSeen) {{
        copiedBytes = 0;
        var spools = new System.Collections.Generic.HashSet<string>(StringComparer.OrdinalIgnoreCase);
        IDataObject dataObj;
        int hr = OleGetClipboard(out dataObj);
        if (hr != 0 || dataObj == null) throw new COMException("OleGetClipboard failed", hr);
        var asyncCap = dataObj as IDataObjectAsyncCapability;
        bool startedAsync = false;
        int opHr = 0;
        try {{
            if (asyncCap != null) {{
                int shr = asyncCap.StartOperation(null);
                if (shr == 0) startedAsync = true;
            }}
            short cfDesc = unchecked((short)RegisterClipboardFormat("FileGroupDescriptorW"));
            var fmtDesc = new FORMATETC {{
                cfFormat = cfDesc, ptd = IntPtr.Zero, dwAspect = DVASPECT.DVASPECT_CONTENT, lindex = -1, tymed = TYMED.TYMED_HGLOBAL
            }};
            STGMEDIUM medDesc;
            dataObj.GetData(ref fmtDesc, out medDesc);
            string fileName = "payload.bin";
            try {{
                IntPtr ptr = GlobalLock(medDesc.unionmember);
                if (ptr != IntPtr.Zero) {{
                    try {{
                        int count = Marshal.ReadInt32(ptr, 0);
                        if (count < 1) throw new InvalidOperationException("empty FileGroupDescriptorW");
                        fileName = Marshal.PtrToStringUni(IntPtr.Add(ptr, 4 + 72), 260).TrimEnd('\\0');
                    }} finally {{
                        GlobalUnlock(medDesc.unionmember);
                    }}
                }}
            }} finally {{
                ReleaseStgMedium(ref medDesc);
            }}

            short cfCont = unchecked((short)RegisterClipboardFormat("FileContents"));
            var fmtCont = new FORMATETC {{
                cfFormat = cfCont, ptd = IntPtr.Zero, dwAspect = DVASPECT.DVASPECT_CONTENT, lindex = 0, tymed = TYMED.TYMED_ISTREAM
            }};
            STGMEDIUM medCont;
            dataObj.GetData(ref fmtCont, out medCont);
            try {{
                var srcStream = (IStream)Marshal.GetObjectForIUnknown(medCont.unionmember);
                IStream dstStream;
                const uint STGM_CREATE = 0x1000;
                const uint STGM_WRITE = 0x1;
                const uint STGM_SHARE_DENY_NONE = 0x40;
                int chr = SHCreateStreamOnFileEx(destPath, STGM_CREATE | STGM_WRITE | STGM_SHARE_DENY_NONE, 0x80, true, null, out dstStream);
                if (chr != 0) throw new COMException("SHCreateStreamOnFileEx failed", chr);
                try {{
                    var tempDir = Path.GetTempPath();
                    var readPtr = Marshal.AllocCoTaskMem(8);
                    var writePtr = Marshal.AllocCoTaskMem(8);
                    try {{
                        const long step = 1024 * 1024;
                        while (true) {{
                            srcStream.CopyTo(dstStream, step, readPtr, writePtr);
                            long r = Marshal.ReadInt64(readPtr);
                            long w = Marshal.ReadInt64(writePtr);
                            copiedBytes += w;
                            foreach (var f in Directory.GetFiles(tempDir, "MioCube-Clipboard-*.tmp")) {{
                                spools.Add(Path.GetFileName(f));
                            }}
                            if (r == 0) break;
                        }}
                    }} finally {{
                        Marshal.FreeCoTaskMem(readPtr);
                        Marshal.FreeCoTaskMem(writePtr);
                    }}
                    dstStream.Commit(0);
                }} finally {{
                    Marshal.ReleaseComObject(dstStream);
                    Marshal.ReleaseComObject(srcStream);
                }}
            }} finally {{
                ReleaseStgMedium(ref medCont);
            }}
            spoolSeen = new string[spools.Count];
            spools.CopyTo(spoolSeen);
            return fileName;
        }} catch (Exception ex) {{
            opHr = Marshal.GetHRForException(ex);
            throw;
        }} finally {{
            if (startedAsync && asyncCap != null) {{
                asyncCap.EndOperation(opHr, null, opHr == 0 ? 1u : 0u);
            }}
            Marshal.ReleaseComObject(dataObj);
        }}
    }}
}}
"@ -ErrorAction SilentlyContinue
}}

$deadline = [Diagnostics.Stopwatch]::StartNew()
$ready = $false
while ($deadline.Elapsed.TotalSeconds -lt 20) {{
    if ([System.Windows.Forms.Clipboard]::ContainsData('FileGroupDescriptorW')) {{
        $ready = $true
        break
    }}
    Start-Sleep -Milliseconds 300
}}
if (-not $ready) {{ throw 'FileGroupDescriptorW did not arrive on peer clipboard within 20s' }}

$dstDir = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag + '-dst')})
New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
$dstPath = Join-Path $dstDir 'payload.bin'
$sw = [Diagnostics.Stopwatch]::StartNew()
[long]$copied = 0
[string[]]$spools = @()
$entryName = [MioClipPaste]::PasteFirstFile($dstPath, [ref]$copied, [ref]$spools)
$sw.Stop()
$sha = (Get-FileHash -LiteralPath $dstPath -Algorithm SHA256).Hash.ToLowerInvariant()
$spoolsAfter = @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'MioCube-Clipboard-*.tmp' -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name)
$mbps = if ($sw.Elapsed.TotalSeconds -gt 0) {{ ($copied / 1MB) / $sw.Elapsed.TotalSeconds }} else {{ 0 }}
[ordered]@{{
    entryName = $entryName
    copiedBytes = $copied
    seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 3)
    mbPerSec = [Math]::Round($mbps, 2)
    sha256 = $sha
    spoolsDuringPaste = $spools
    spoolsAfterPaste = $spoolsAfter
}} | ConvertTo-Json -Compress
"""
    paste_info = parse_exec_ps_json(
        exec_ps_on_host(peer.target, paste_ps, session1=True, sta=True, timeout=max(90, int(file_mb) * 2 + 45)),
        peer.target.name,
    )

    if paste_info["sha256"] != src_info["sha256"]:
        raise RuntimeError(f"clipboard file SHA-256 mismatch: {paste_info['sha256']} != {src_info['sha256']}")
    if paste_info.get("spoolsDuringPaste") or paste_info.get("spoolsAfterPaste"):
        raise RuntimeError(
            f"unexpected temp spool file during sequential clipboard paste: "
            f"during={paste_info.get('spoolsDuringPaste')}, after={paste_info.get('spoolsAfterPaste')}"
        )

    # 5. Revocation stop-leak check (`禁止 <peer>` -> secret not relayed -> re-allow `允许 <peer>`)
    strict = initiator.target.service_pid is not None
    revoke_btn = find_peer_action_button(init_clip_dump.get("texts") or [], "禁止 ", peer_name, strict=strict)
    if not revoke_btn:
        ui_click(initiator.target, text="剪贴板")
        revoke_dump = ui_dump(initiator.target)
        revoke_btn = find_peer_action_button(revoke_dump.get("texts") or [], "禁止 ", peer_name, strict=strict)
    if not revoke_btn:
        raise RuntimeError(
            f"clipboard peer revoke button '禁止 <{peer_name}>' not found on {initiator.target.name}"
        )

    revoked_secret = f"miocube-e2e-revoked-{uuid.uuid4().hex[:12]}"
    leaked_secret = True
    allow_btn = "允许 " + revoke_btn[len("禁止 "):]
    with _fixture_cleanup() as restore:
        restore(_click_fixture_setting, initiator, "剪贴板", allow_btn, revoke_btn, restore=True)
        _click_fixture_setting(initiator, "剪贴板", revoke_btn, allow_btn)

        set_secret_ps = f"""
Add-Type -AssemblyName System.Windows.Forms
$txt = {ps_quote(revoked_secret)}
$ok = $false
for ($i = 0; $i -lt 10; $i++) {{
    try {{
        [System.Windows.Forms.Clipboard]::SetText($txt)
        $ok = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 120
    }}
}}
if (-not $ok) {{ throw 'Clipboard.SetText(revoked_secret) failed after retries' }}
[ordered]@{{ ok = $true }} | ConvertTo-Json -Compress
"""
        parse_exec_ps_json(
            exec_ps_on_host(initiator.target, set_secret_ps, session1=True, sta=True, timeout=30),
            initiator.target.name,
        )
        time.sleep(1.0)
        peer_after_revoke = _read_clipboard_text(peer)
        leaked_secret = revoked_secret in peer_after_revoke
    shot_init, shot_peer = _maybe_shots_pair(
        screenshots, initiator, "clipboard-initiator.png", peer, "clipboard-peer.png", run_dir
    )

    if leaked_secret:
        raise RuntimeError(f"clipboard revocation leaked secret {revoked_secret!r} to peer {peer.target.name}")

    return {
        "ok": True,
        "toggledOn": toggled,
        "textRelay": {"nonce": nonce, "matched": True},
        "rgbaPngRelay": {
            "width": png_recv.get("width"),
            "height": png_recv.get("height"),
            "bytes": png_recv.get("bytes"),
            "cornersMatched": True,
            "sha256": png_recv.get("sha256"),
        },
        "htmlRelay": {
            "token": html_token,
            "fragmentMatched": True,
            "plainMatched": True,
        },
        "virtualFilePaste": {
            "bytes": paste_info["copiedBytes"],
            "seconds": paste_info["seconds"],
            "mbPerSec": paste_info["mbPerSec"],
            "shaMatch": True,
            "sha256": paste_info["sha256"],
            "spoolsDuringPaste": paste_info["spoolsDuringPaste"],
            "spoolsAfterPaste": paste_info["spoolsAfterPaste"],
        },
        "revocation": {
            "revokedButton": revoke_btn,
            "reallowedButton": allow_btn,
            "leakedSecret": leaked_secret,
            "reallowed": True,
        },
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


def _detect_peer_receive_dir(peer: HostBinding, *, dump: dict | None = None) -> str:
    if dump is None:
        dump = ui_dump(peer.target)
    for text in dump.get("texts") or []:
        m = re.search(r"([A-Za-z]:\\[^\r\n]+)", text)
        if m:
            candidate = m.group(1).strip()
            if "Downloads" in candidate or "接收" in text or "目录" in text:
                return candidate
    res = _service_console(
        peer,
        "[ordered]@{ dir = (Join-Path $env:USERPROFILE 'Downloads') } | ConvertTo-Json -Compress",
        timeout=20,
    )
    return str(res["dir"])


def _click_send_to_peer(initiator: HostBinding, peer_name: str, *, timeout: float = 15.0) -> str:
    send_label = f"发送给 {peer_name}"
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        dump = ui_dump(initiator.target)
        hit = next(
            (t for t in dump.get("texts") or [] if t.startswith("发送给 ") and peer_name.lower() in t.lower()),
            None,
        )
        if hit:
            ui_click(initiator.target, text=hit)
            return hit
        time.sleep(0.15)
    raise RuntimeError(f"button matching {send_label!r} did not appear after --share handoff")



_SHARE_HANDOFF_PS = r"""
function Invoke-MioShare([string]$sharePath) {
    $exe = Join-Path $installDir 'MioCube-Onboarding.exe'
    $shareArgs = @()
    if ($dataDir) { $shareArgs += @('--data-dir', $dataDir) }
    $shareArgs += @('--share', $sharePath)
    $oldExit = $global:LASTEXITCODE
    Push-Location -LiteralPath $installDir
    try {
        # The pipeline waits for this GUI executable and keeps the response JSON clean.
        & $exe @shareArgs | Out-Null
        $code = $global:LASTEXITCODE
    } finally {
        $global:LASTEXITCODE = $oldExit
        Pop-Location
    }
    $code
}
"""


def _remove_received_share(binding: HostBinding, receive_dir: str, tag: str) -> None:
    _service_console(binding, rf"""
$root = {ps_quote(receive_dir)}
$pattern = '^{{0}}( \([0-9]+\))?$' -f [regex]::Escape({ps_quote(tag)})
if (Test-Path -LiteralPath $root) {{
    Get-ChildItem -LiteralPath $root -Directory | Where-Object Name -Match $pattern |
        ForEach-Object {{ Remove-Item -LiteralPath $_.FullName -Recurse -Force }}
}}
@{{ cleaned = $true }} | ConvertTo-Json -Compress
""")


def run_files_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    file_mb: int,
    screenshots: bool,
    receiver_sid: str | None = None,
) -> dict:
    with _fixture_cleanup() as cleanup:
        return _run_files_scenario(initiator, peer, names, run_dir, file_mb, screenshots, receiver_sid, cleanup)


def _run_files_scenario(initiator, peer, names, run_dir, file_mb, screenshots, receiver_sid, cleanup) -> dict:
    peer_name = names[peer.target.name]
    for binding in (initiator, peer):
        _, dump = _enable_fixture_setting(binding, "分享文件", "开启文件接收", "关闭文件接收", cleanup)
    receive_dir = _detect_peer_receive_dir(peer, dump=dump)

    tag = f"miocube-e2e-share {uuid.uuid4().hex[:8]}"
    cleanup(_remove_fixture_path, initiator, _temp_fixture(tag), recurse=True)
    cleanup(_remove_received_share, peer, receive_dir, tag)
    share_mb = max(1, min(int(file_mb), 8))
    size_bytes = share_mb * 1024 * 1024
    note_text = f"miocube-files-e2e-{uuid.uuid4().hex}"
    install_expr = (
        ps_quote(initiator.install_dir)
        if initiator.install_dir
        else "Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live'"
    )
    data_expr = ps_quote(initiator.data_dir) if initiator.data_dir else "$null"

    # 1. Multi-file + subdir + nested empty subdir (`sub/empty_nested`) transfer
    stage_and_share_ps = _SHARE_HANDOFF_PS + f"""
$root = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag)})
$sub = Join-Path $root 'sub'
$emptyNested = Join-Path $sub 'empty_nested'
New-Item -ItemType Directory -Force -Path $emptyNested | Out-Null
$notePath = Join-Path $sub 'note.txt'
[IO.File]::WriteAllText($notePath, {ps_quote(note_text)}, (New-Object Text.UTF8Encoding($false)))
$binPath = Join-Path $root 'payload.bin'
$rng = New-Object System.Random(20261207)
$buf = New-Object byte[] (512 * 1024)
$fs = [IO.File]::Create($binPath)
try {{
    $rem = [int64]{size_bytes}
    while ($rem -gt 0) {{
        $n = [int][Math]::Min($buf.Length, $rem)
        $rng.NextBytes($buf)
        $fs.Write($buf, 0, $n)
        $rem -= $n
    }}
}} finally {{
    $fs.Dispose()
}}
$binSha = (Get-FileHash -LiteralPath $binPath -Algorithm SHA256).Hash.ToLowerInvariant()
$noteSha = (Get-FileHash -LiteralPath $notePath -Algorithm SHA256).Hash.ToLowerInvariant()

$installDir = {install_expr}
$dataDir = {data_expr}
$shareExit = Invoke-MioShare $root
[ordered]@{{
    dir = $root
    folderName = {ps_quote(tag)}
    binSha = $binSha
    noteSha = $noteSha
    shareExit = $shareExit
}} | ConvertTo-Json -Compress
"""
    src_info = parse_exec_ps_json(
        exec_ps_on_host(initiator.target, stage_and_share_ps, session1=True, sta=True, timeout=60),
        initiator.target.name,
    )
    if int(src_info.get("shareExit") or 0) != 0:
        raise RuntimeError(f"--share handoff exited with {src_info['shareExit']}")

    clicked_send = _click_send_to_peer(initiator, peer_name)

    # Wait for received folder + exact SHA-256 + nested empty subdir on peer disk.
    verify_ps = f"""
$recvRoot = {ps_quote(receive_dir)}
$folderName = {ps_quote(tag)}
$expectedSize = [int64]{size_bytes}
$deadline = [Diagnostics.Stopwatch]::StartNew()
$foundDir = $null
while ($deadline.Elapsed.TotalSeconds -lt 60) {{
    $candidates = @(Get-ChildItem -LiteralPath $recvRoot -Directory -ErrorAction SilentlyContinue | Where-Object {{
        $_.Name -eq $folderName -or $_.Name.StartsWith($folderName + ' ', [StringComparison]::OrdinalIgnoreCase)
    }} | Sort-Object CreationTimeUtc -Descending)
    foreach ($c in $candidates) {{
        $bin = Join-Path $c.FullName 'payload.bin'
        $note = Join-Path $c.FullName 'sub\\note.txt'
        if ((Test-Path -LiteralPath $bin) -and (Test-Path -LiteralPath $note)) {{
            $fi = Get-Item -LiteralPath $bin
            if ($fi.Length -eq $expectedSize) {{
                $foundDir = $c.FullName
                break
            }}
        }}
    }}
    if ($foundDir) {{ break }}
    Start-Sleep -Milliseconds 100
}}
if (-not $foundDir) {{ throw "received folder $folderName did not complete inside $recvRoot within 60s" }}
$binPathOut = Join-Path $foundDir 'payload.bin'
for ($r = 0; $r -lt 20; $r++) {{
    try {{
        $binSha = (Get-FileHash -LiteralPath $binPathOut -Algorithm SHA256).Hash.ToLowerInvariant()
        break
    }} catch {{ Start-Sleep -Milliseconds 50 }}
}}
$noteSha = (Get-FileHash -LiteralPath (Join-Path $foundDir 'sub\\note.txt') -Algorithm SHA256).Hash.ToLowerInvariant()
$emptyDir = Join-Path $foundDir 'sub\\empty_nested'
$emptyExists = Test-Path -LiteralPath $emptyDir -PathType Container
$ownerSid = $null
if ({'$true' if receiver_sid else '$false'}) {{
    $ownerSid = (Get-Acl -LiteralPath $binPathOut).GetOwner([Security.Principal.SecurityIdentifier]).Value
}}
$emptyChildCount = if ($emptyExists) {{ @(Get-ChildItem -LiteralPath $emptyDir -Force -ErrorAction SilentlyContinue).Count }} else {{ -1 }}
[ordered]@{{
    receivedDir = $foundDir
    binSha = $binSha
    noteSha = $noteSha
    ownerSid = $ownerSid
    emptySubdirExists = [bool]$emptyExists
    emptySubdirChildCount = [int]$emptyChildCount
}} | ConvertTo-Json -Compress
"""
    started = time.monotonic()
    recv_info = _service_console(peer, verify_ps, timeout=80)
    # Verify directory-tree completion & task actions in peer UI before removing folder.
    _, peer_dir_dump = _poll_ui(
        peer.target,
        lambda d: (
            any(tag.lower() in t.lower() for t in d.get("texts") or [])
            and any(t == "打开文件夹" for t in d.get("texts") or [])
            and any(t == "打开所在目录" for t in d.get("texts") or [])
        ),
        timeout=5.0,
    )
    peer_dir_texts = peer_dir_dump.get("texts") or []
    dir_ui_tree_seen = any(tag.lower() in t.lower() for t in peer_dir_texts)
    dir_open_folder_seen = any(t == "打开文件夹" for t in peer_dir_texts)
    dir_open_parent_seen = any(t == "打开所在目录" for t in peer_dir_texts)
    elapsed = round(time.monotonic() - started, 2)

    if recv_info["binSha"] != src_info["binSha"] or recv_info["noteSha"] != src_info["noteSha"]:
        raise RuntimeError(f"files SHA-256 mismatch: src={src_info}, recv={recv_info}")
    if not recv_info.get("emptySubdirExists") or int(recv_info.get("emptySubdirChildCount", -1)) != 0:
        raise RuntimeError(f"nested empty subdir was not preserved cleanly: {recv_info}")
    if not dir_ui_tree_seen or not dir_open_folder_seen or not dir_open_parent_seen:
        raise RuntimeError(
            f"peer UI did not show completed directory task actions: "
            f"tree={dir_ui_tree_seen}, 打开文件夹={dir_open_folder_seen}, 打开所在目录={dir_open_parent_seen}"
        )

    # 2. Duplicate-name collision safety + single-file task actions (`打开文件` + `打开所在目录`)
    dup_stem = f"miocube-e2e-dup-{uuid.uuid4().hex[:8]}"
    dup_filename = f"{dup_stem}.txt"
    dup_collision_filename = f"{dup_stem} (2).txt"
    dup_body_v1 = f"miocube-dup-v1-{uuid.uuid4().hex}"
    dup_body_v2 = f"miocube-dup-v2-{uuid.uuid4().hex}"

    dup_source_tag = dup_stem + " source"

    def _stage_and_share_single(body: str) -> dict:
        ps = _SHARE_HANDOFF_PS + f"""
$dir = {_temp_fixture(dup_source_tag)}
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$filePath = Join-Path $dir {ps_quote(dup_filename)}
[IO.File]::WriteAllText($filePath, {ps_quote(body)}, (New-Object Text.UTF8Encoding($false)))
$sha = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
$installDir = {install_expr}
$dataDir = {data_expr}
$shareExit = Invoke-MioShare $filePath
[ordered]@{{ dir = $dir; filePath = $filePath; sha256 = $sha; shareExit = $shareExit }} | ConvertTo-Json -Compress
"""
        info = parse_exec_ps_json(
            exec_ps_on_host(initiator.target, ps, session1=True, sta=True, timeout=45),
            initiator.target.name,
        )
        if int(info.get("shareExit") or 0) != 0:
            raise RuntimeError(f"single-file --share exited with {info['shareExit']}")
        return info

    cleanup(_remove_fixture_path, initiator, _temp_fixture(dup_source_tag), recurse=True)
    for name in (dup_filename, dup_collision_filename):
        cleanup(_remove_fixture_path, peer, f"(Join-Path {ps_quote(receive_dir)} {ps_quote(name)})")
    dup_v1_info = _stage_and_share_single(dup_body_v1)
    _click_send_to_peer(initiator, peer_name)
    wait_v1_ps = f"""
$target = Join-Path {ps_quote(receive_dir)} {ps_quote(dup_filename)}
$deadline = [Diagnostics.Stopwatch]::StartNew()
while ($deadline.Elapsed.TotalSeconds -lt 30) {{
    if (Test-Path -LiteralPath $target -PathType Leaf) {{ break }}
    Start-Sleep -Milliseconds 100
}}
if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {{ throw "first duplicate test file $target did not arrive" }}
$sha = $null
for ($r = 0; $r -lt 20; $r++) {{
    try {{
    $sha = (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash.ToLowerInvariant()
    break
    }} catch {{ Start-Sleep -Milliseconds 50 }}
}}
[ordered]@{{ path = $target; sha256 = $sha }} | ConvertTo-Json -Compress
"""
    first_recv = _service_console(peer, wait_v1_ps, timeout=45)
    if first_recv["sha256"] != dup_v1_info["sha256"]:
        raise RuntimeError(f"first single-file SHA-256 mismatch: {first_recv} != {dup_v1_info}")

    # Second send with identical basename -> must save safely as `<stem> (2).txt` without clobbering v1!
    dup_v2_info = _stage_and_share_single(dup_body_v2)
    _click_send_to_peer(initiator, peer_name)
    wait_v2_ps = f"""
$p1 = Join-Path {ps_quote(receive_dir)} {ps_quote(dup_filename)}
$p2 = Join-Path {ps_quote(receive_dir)} {ps_quote(dup_collision_filename)}
$deadline = [Diagnostics.Stopwatch]::StartNew()
while ($deadline.Elapsed.TotalSeconds -lt 30) {{
    if (Test-Path -LiteralPath $p2 -PathType Leaf) {{ break }}
    Start-Sleep -Milliseconds 100
}}
if (-not (Test-Path -LiteralPath $p2 -PathType Leaf)) {{ throw "collision-renamed file $p2 did not arrive" }}
$sha1 = (Get-FileHash -LiteralPath $p1 -Algorithm SHA256).Hash.ToLowerInvariant()
$sha2 = $null
for ($r = 0; $r -lt 20; $r++) {{
    try {{
    $sha2 = (Get-FileHash -LiteralPath $p2 -Algorithm SHA256).Hash.ToLowerInvariant()
    break
    }} catch {{ Start-Sleep -Milliseconds 50 }}
}}
[ordered]@{{ firstPath = $p1; firstSha = $sha1; secondPath = $p2; secondSha = $sha2 }} | ConvertTo-Json -Compress
"""
    dup_peer_check = _service_console(peer, wait_v2_ps, timeout=45)

    (_, peer_file_dump), init_file_dump = _parallel_two(
        lambda: _poll_ui(
            peer.target,
            lambda d: (
                any(t == "打开文件" for t in d.get("texts") or [])
                and any(t == "打开所在目录" for t in d.get("texts") or [])
            ),
            timeout=5.0,
        ),
        lambda: ui_dump(initiator.target),
    )
    peer_file_texts = peer_file_dump.get("texts") or []
    file_open_seen = any(t == "打开文件" for t in peer_file_texts)
    file_open_parent_seen = any(t == "打开所在目录" for t in peer_file_texts)

    init_file_texts = init_file_dump.get("texts") or []
    collision_ui_arrow_seen = any(
        dup_filename in t and dup_collision_filename in t and "→" in t for t in init_file_texts
    )
    shot_init, shot_peer = _maybe_shots_pair(
        screenshots, initiator, "files-initiator.png", peer, "files-peer.png", run_dir
    )

    if receiver_sid and recv_info.get("ownerSid") != receiver_sid:
        raise RuntimeError("received file is not owned by the interactive user")
    if dup_peer_check.get("firstSha") != dup_v1_info.get("sha256"):
        raise RuntimeError(f"duplicate-name collision overwrote first file: {dup_peer_check}")
    if dup_peer_check.get("secondSha") != dup_v2_info.get("sha256"):
        raise RuntimeError(f"collision-renamed file SHA-256 mismatch: {dup_peer_check}")
    if not file_open_seen or not file_open_parent_seen:
        raise RuntimeError(
            f"peer UI did not show completed single-file actions: "
            f"打开文件={file_open_seen}, 打开所在目录={file_open_parent_seen}"
        )

    return {
        "ok": True,
        "clickedSend": clicked_send,
        **({"receiverOwnsFile": True, "explorerShareExit": src_info["shareExit"]} if receiver_sid else {}),
        "receiveDir": receive_dir,
        "bytes": size_bytes,
        "elapsedSeconds": elapsed,
        "binShaMatch": True,
        "noteShaMatch": True,
        "emptySubdirPreserved": True,
        "directoryUi": {
            "treeVisible": dir_ui_tree_seen,
            "openFolderAction": dir_open_folder_seen,
            "openParentAction": dir_open_parent_seen,
        },
        "duplicateCollision": {
            "originalName": dup_filename,
            "renamedName": dup_collision_filename,
            "firstPreserved": True,
            "secondShaMatch": True,
            "openFileAction": file_open_seen,
            "openParentAction": file_open_parent_seen,
            "senderRenameArrowSeen": collision_ui_arrow_seen,
        },
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


def _find_desktop_input_errors(texts: list[str]) -> list[str]:
    errors: list[str] = []
    for t in texts:
        stripped = t.strip()
        if stripped in ("最近错误：无", "最近错误: 无", "最近错误:无", "最近错误："):
            continue
        if stripped.startswith(("最近错误：", "最近错误:")) and any(
            other in stripped for other in ("剪贴板", "文件", "桌面串流")
        ):
            continue
        if any(marker in stripped for marker in DESKTOP_INPUT_ERROR_MARKERS):
            errors.append(t)
    return errors


def _find_monitor_layout_lines(texts: list[str]) -> list[str]:
    return [t for t in texts if "像素" in t and "台显示器" in t]


def _prep_input_host(binding: HostBinding, expected_peer_name: str) -> tuple[bool, dict]:
    toggled = _ensure_toggle_on(binding, tab="键鼠共享", enable_button="开启键鼠共享")
    _, dump = _poll_ui(
        binding.target,
        lambda d: (
            any(expected_peer_name.lower() in t.lower() for t in d.get("texts") or [])
            and any(DESKTOP_INPUT_FORCE_RECLAIM_LABEL in t or "归还键鼠" in t for t in d.get("texts") or [])
        ),
        timeout=5.0,
    )
    return toggled, dump


def run_input_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    screenshots: bool,
) -> dict:
    peer_name = names[peer.target.name]
    init_name = names[initiator.target.name]
    (init_toggled, d_init), (peer_toggled, d_peer) = _parallel_two(
        lambda: _prep_input_host(initiator, peer_name),
        lambda: _prep_input_host(peer, init_name),
    )
    toggled = {
        initiator.target.name: init_toggled,
        peer.target.name: peer_toggled,
    }

    init_texts = d_init.get("texts") or []
    peer_texts = d_peer.get("texts") or []
    init_sees_peer = any(peer_name.lower() in t.lower() for t in init_texts)
    peer_sees_init = any(init_name.lower() in t.lower() for t in peer_texts)

    # Check one-click force-reclaim button presence (`一键强制释放／归还键鼠`)
    init_force_reclaim = any(
        DESKTOP_INPUT_FORCE_RECLAIM_LABEL in t or "归还键鼠" in t for t in init_texts
    )
    peer_force_reclaim = any(
        DESKTOP_INPUT_FORCE_RECLAIM_LABEL in t or "归还键鼠" in t for t in peer_texts
    )

    # Layout save sync check (`编辑屏幕摆放` -> `保存布局`)
    opened_editor = False
    clicked_save = False
    prev_layout_line = next((t for t in init_texts if t.startswith("布局 v")), None)
    try:
        if any(t == "保存布局" for t in init_texts):
            ui_click(initiator.target, text="保存布局")
            clicked_save = True
        elif any(t == "编辑屏幕摆放" for t in init_texts):
            ui_click(initiator.target, text="编辑屏幕摆放")
            opened_editor = True
            has_save, _ = _poll_ui(
                initiator.target,
                lambda d: any(t == "保存布局" for t in d.get("texts") or []),
                timeout=3.0,
            )
            if has_save:
                ui_click(initiator.target, text="保存布局")
                clicked_save = True
        if clicked_save:
            _poll_ui(
                initiator.target,
                lambda d: (
                    not any(t == "保存布局" for t in d.get("texts") or [])
                    or next((t for t in d.get("texts") or [] if t.startswith("布局 v")), None) != prev_layout_line
                ),
                timeout=4.0,
            )
    finally:
        if opened_editor and not clicked_save:
            try:
                ui_click(initiator.target, text="取消编辑")
            except Exception:
                pass

    d_init_after, d_peer_after = _parallel_two(
        lambda: ui_dump(initiator.target),
        lambda: ui_dump(peer.target),
    )
    init_after_texts = d_init_after.get("texts") or []
    peer_after_texts = d_peer_after.get("texts") or []
    init_after_sees_peer = any(peer_name.lower() in t.lower() for t in init_after_texts)
    peer_after_sees_init = any(init_name.lower() in t.lower() for t in peer_after_texts)
    init_errors_before = set(_find_desktop_input_errors(init_texts))
    peer_errors_before = set(_find_desktop_input_errors(peer_texts))
    init_errors = [e for e in _find_desktop_input_errors(init_after_texts) if e not in init_errors_before]
    peer_errors = [e for e in _find_desktop_input_errors(peer_after_texts) if e not in peer_errors_before]
    init_monitors = _find_monitor_layout_lines(init_after_texts)
    peer_monitors = _find_monitor_layout_lines(peer_after_texts)
    init_layout_line = next((t for t in init_after_texts if t.startswith("布局 v")), None)
    peer_layout_line = next((t for t in peer_after_texts if t.startswith("布局 v")), None)

    ui_click(initiator.target, text="复制诊断摘要")
    summary_text = ""
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        summary_text = _read_clipboard_text(initiator)
        if "MioCube" in summary_text or "链路" in summary_text or "服务" in summary_text:
            break
        time.sleep(0.1)
    leaked = [pat for pat in SECRET_PATTERNS if pat.lower() in summary_text.lower()]
    if not summary_text.strip():
        raise RuntimeError("复制诊断摘要 produced empty clipboard text")
    if leaked:
        raise RuntimeError(f"diagnostic summary leaked sensitive token patterns: {leaked}")
    if not init_sees_peer or not peer_sees_init or not init_after_sees_peer or not peer_after_sees_init:
        raise RuntimeError(
            f"DesktopInput tab did not show paired device names "
            f"(before={init_sees_peer}/{peer_sees_init}, after={init_after_sees_peer}/{peer_after_sees_init})"
        )
    if init_errors or peer_errors:
        raise RuntimeError(
            f"DesktopInput reported errors after layout save sync: init={init_errors}, peer={peer_errors}"
        )
    if not init_force_reclaim or not peer_force_reclaim:
        raise RuntimeError(
            f"DesktopInput force-reclaim control ({DESKTOP_INPUT_FORCE_RECLAIM_LABEL}) missing: "
            f"init={init_force_reclaim}, peer={peer_force_reclaim}"
        )
    if not init_monitors or not peer_monitors:
        raise RuntimeError(
            f"DesktopInput monitor geometry missing after layout save: init={init_monitors}, peer={peer_monitors}"
        )

    shot_init, shot_peer = _maybe_shots_pair(
        screenshots, initiator, "input-initiator.png", peer, "input-peer.png", run_dir
    )
    return {
        "ok": True,
        "toggledOn": toggled,
        "initSeesPeer": init_after_sees_peer,
        "peerSeesInit": peer_after_sees_init,
        "forceReclaimControl": {
            "label": DESKTOP_INPUT_FORCE_RECLAIM_LABEL,
            "initiator": init_force_reclaim,
            "peer": peer_force_reclaim,
        },
        "layoutSaveSync": {
            "openedEditor": opened_editor,
            "clickedSave": clicked_save,
            "initLayoutStatus": init_layout_line,
            "peerLayoutStatus": peer_layout_line,
            "initMonitorLayouts": init_monitors,
            "peerMonitorLayouts": peer_monitors,
            "errors": [],
        },
        "diagnosticSummaryChars": len(summary_text),
        "diagnosticSecretLeaks": leaked,
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


def _first_button_after(dump: dict, anchor: str | None) -> str | None:
    """Return the first Button label immediately following `anchor` (scoped to that row)."""
    seen = anchor is None
    for ctrl in dump.get("controls") or []:
        cname = str(ctrl.get("name") or "")
        if not seen:
            if cname == anchor:
                seen = True
            continue
        if ctrl.get("controlType") == "Button":
            return cname
    return None


def _stream_panel_texts(peer: HostBinding) -> list[str]:
    ui_click(peer.target, text="桌面串流")
    return list(ui_dump(peer.target).get("texts") or [])


def _sample_stream_latency(
    peer: HostBinding,
    codec: str,
    *,
    host: HostBinding | None = None,
) -> float | None:
    """Median steady-state decode+paint latency, nudging a tiny repaint pulse on idle hosts so cold frame #0 isn't sampled repeatedly."""
    samples: list = []

    def _collect() -> None:
        # Let at least one steady post-keyframe picture render before sampling.
        time.sleep(0.45)
        deadline = time.monotonic() + 8.0
        while len(samples) < STREAM_PARSEC_LATENCY_SAMPLES and time.monotonic() < deadline:
            for text in ui_dump(peer.target).get("texts") or []:
                if matches_stream_codec(text, codec):
                    parsed = parse_stream_media_line(text)
                    if parsed and parsed["latencyMs"] is not None:
                        samples.append(parsed["latencyMs"])
                    break
            time.sleep(0.3)

    if host is not None:
        _parallel_two(
            lambda: exec_ps_on_host(
                host.target,
                build_stream_motion_pulse_ps(1800),
                session1=True,
                sta=True,
                timeout=20,
            ),
            _collect,
        )
    else:
        _collect()
    return steady_stream_latency_ms(samples)


def _wait_stream_alive(peer: HostBinding, codec: str, *, timeout: float = 12.0) -> str:
    """Wait until the viewer keeps reporting live media for `codec` (hot-switch survived)."""
    ok, dump = _poll_ui(
        peer.target,
        lambda d: any(matches_stream_codec(t, codec) for t in d.get("texts") or []),
        timeout=timeout,
        interval=0.25,
    )
    if not ok:
        raise RuntimeError(f"desktop stream stopped reporting {codec} media after a live setting change")
    return next(t for t in dump.get("texts") or [] if matches_stream_codec(t, codec))


def _set_stream_toggle(peer: HostBinding, base: str, enabled: bool) -> dict:
    texts = _stream_panel_texts(peer)
    state = toggle_state(texts, base)
    if state is None:
        raise RuntimeError(f"desktop stream toggle {base!r} not found in NSH panel")
    if state != enabled:
        ui_click(peer.target, text=toggle_label(base, state))
        ok, _ = _poll_ui(
            peer.target,
            lambda d: toggle_state(d.get("texts") or [], base) == enabled,
            timeout=4.0,
        )
        if not ok:
            raise RuntimeError(f"desktop stream toggle {base!r} did not become {toggle_label(base, enabled)!r}")
    return {"toggle": base, "from": state, "to": enabled}


def _round_trip_stream_toggle(peer: HostBinding, base: str, codec: str) -> dict:
    texts = _stream_panel_texts(peer)
    original = toggle_state(texts, base)
    if original is None:
        raise RuntimeError(f"desktop stream toggle {base!r} not found in NSH panel")
    _set_stream_toggle(peer, base, not original)
    _wait_stream_alive(peer, codec)
    _set_stream_toggle(peer, base, original)
    _wait_stream_alive(peer, codec)
    return {"toggle": base, "original": original, "roundTrip": True}


def _hot_switch_stream_choice(peer: HostBinding, name: str, options: tuple[str, ...], codec: str) -> dict:
    """Switch to another resolution/FPS/bitrate live, confirm media survives, then restore."""
    texts = _stream_panel_texts(peer)
    original = selected_choice(texts, options)
    alt = alternate_choice(texts, options)
    if original is None or alt is None:
        raise RuntimeError(f"desktop stream {name} choices not available for hot-switch: selected={original!r} alt={alt!r}")
    ui_click(peer.target, text=alt)
    ok, _ = _poll_ui(
        peer.target, lambda d: f"{alt} · 已选" in (d.get("texts") or []), timeout=4.0
    )
    if not ok:
        raise RuntimeError(f"desktop stream {name} did not switch to {alt!r}")
    switched_line = _wait_stream_alive(peer, codec)
    ui_click(peer.target, text=original)
    ok, _ = _poll_ui(
        peer.target, lambda d: f"{original} · 已选" in (d.get("texts") or []), timeout=4.0
    )
    if not ok:
        raise RuntimeError(f"desktop stream {name} did not restore to {original!r}")
    _wait_stream_alive(peer, codec)
    return {"setting": name, "original": original, "switchedTo": alt, "statusAfterSwitch": switched_line}


def _hot_switch_stream_display(peer: HostBinding, codec: str) -> dict:
    """Multi-monitor: list host displays and switch live when there is more than one."""
    displays = find_stream_display_buttons(_stream_panel_texts(peer))
    if len(displays) < 2:
        return {"displays": [d["name"] for d in displays], "switched": False}
    original = next((d for d in displays if d["selected"]), None)
    target = next((d for d in displays if not d["selected"]), None)
    if target is None:
        return {"displays": [d["name"] for d in displays], "switched": False}
    ui_click(peer.target, text=target["label"])
    ok, _ = _poll_ui(
        peer.target,
        lambda d: f"{target['name']} · 已选" in (d.get("texts") or []),
        timeout=8.0,
    )
    if not ok:
        raise RuntimeError(f"desktop stream did not switch to host display {target['name']!r}")
    _wait_stream_alive(peer, codec, timeout=15.0)
    if original is not None:
        ui_click(peer.target, text=original["name"])
        ok, _ = _poll_ui(
            peer.target,
            lambda d: f"{original['name']} · 已选" in (d.get("texts") or []),
            timeout=8.0,
        )
        if not ok:
            raise RuntimeError(f"desktop stream did not restore host display {original['name']!r}")
        _wait_stream_alive(peer, codec, timeout=15.0)
    return {
        "displays": [d["name"] for d in displays],
        "switched": True,
        "switchedTo": target["name"],
        "restoredTo": original["name"] if original else None,
    }


def _query_host_audio_mute(host: HostBinding, pinned_device_id: str | None = None) -> dict:
    res = parse_exec_ps_json(
        exec_ps_on_host(
            host.target,
            build_host_audio_mute_query_ps(pinned_device_id),
            session1=True,
            sta=False,
            timeout=20,
        ),
        host.target.name,
    )
    if res.get("error"):
        raise RuntimeError(
            f"host COM audio mute probe failed on {host.target.name}: "
            f"{res.get('error')} (hresult={res.get('hresultHex')})"
        )
    if res.get("hasOutputDevice") and not str(res.get("deviceId") or "").strip():
        raise RuntimeError(f"host COM audio mute probe returned empty deviceId on {host.target.name}: {res}")
    return res


def _set_host_audio_mute(host: HostBinding, muted: bool, pinned_device_id: str | None = None) -> dict:
    res = parse_exec_ps_json(
        exec_ps_on_host(
            host.target,
            build_host_audio_mute_set_ps(muted, pinned_device_id),
            session1=True,
            sta=False,
            timeout=20,
        ),
        host.target.name,
    )
    if res.get("error"):
        raise RuntimeError(
            f"host COM audio set-mute({muted}) failed on {host.target.name}: "
            f"{res.get('error')} (hresult={res.get('hresultHex')})"
        )
    return res


def _assert_same_audio_device(expected_id: str | None, probe: dict, context: str) -> None:
    if expected_id and probe.get("deviceId") != expected_id:
        raise RuntimeError(
            f"host default eConsole audio device changed unexpectedly during {context}: "
            f"expected={expected_id!r}, got={probe.get('deviceId')!r}"
        )


def _set_viewer_volume_choice(peer: HostBinding, target_label: str) -> None:
    texts = _stream_panel_texts(peer)
    current = selected_choice(texts, STREAM_AUDIO_VOLUME_LABELS)
    if current == target_label:
        return
    ui_click(peer.target, text=target_label, after_text="观看端", after_exact=True)
    ok, _ = _poll_ui(
        peer.target,
        lambda d: selected_choice(d.get("texts") or [], STREAM_AUDIO_VOLUME_LABELS) == target_label,
        timeout=4.0,
    )
    if not ok:
        raise RuntimeError(f"desktop stream viewer volume did not restore to {target_label!r}")


def _set_viewer_sound_enabled(peer: HostBinding, enabled: bool) -> dict:
    texts = _stream_panel_texts(peer)
    state = viewer_sound_state(texts)
    if state is None:
        raise RuntimeError("desktop stream viewer sound toggle (声音：开/关) not found in NSH panel")
    if state != enabled:
        ui_click(peer.target, text=STREAM_AUDIO_ON_LABEL if state else STREAM_AUDIO_OFF_LABEL)
        ok, _ = _poll_ui(
            peer.target,
            lambda d: viewer_sound_state(d.get("texts") or []) == enabled,
            timeout=4.0,
        )
        if not ok:
            raise RuntimeError(f"desktop stream viewer sound toggle did not become {enabled}")
    return {"from": state, "to": enabled}


def _round_trip_viewer_audio_controls(
    peer: HostBinding,
    codec: str,
    host: HostBinding | None = None,
    expected_device_id: str | None = None,
) -> dict:
    vol = _hot_switch_stream_choice(peer, "audioVolume", STREAM_AUDIO_VOLUME_LABELS, codec)
    texts = _stream_panel_texts(peer)
    original = viewer_sound_state(texts)
    if original is None:
        raise RuntimeError("desktop stream viewer sound toggle not found during audio hot-control check")
    _set_viewer_sound_enabled(peer, not original)
    _wait_stream_alive(peer, codec)
    host_mute_while_viewer_off = None
    if host is not None and original is True:
        # Viewer toggled sound OFF: host speaker auto-mute must remain engaged!
        host_mute_while_viewer_off = _query_host_audio_mute(host)
        _assert_same_audio_device(expected_device_id, host_mute_while_viewer_off, "viewer sound OFF")
        if host_mute_while_viewer_off.get("hasOutputDevice") and not host_mute_while_viewer_off.get("muted"):
            raise RuntimeError(
                f"toggling viewer sound OFF unexpectedly unmuted host speaker: {host_mute_while_viewer_off}"
            )
    _set_viewer_sound_enabled(peer, original)
    _wait_stream_alive(peer, codec)
    return {
        "volume": vol,
        "soundToggle": {
            "original": original,
            "roundTrip": True,
            "hostMuteWhileViewerOff": host_mute_while_viewer_off,
        },
    }


def run_stream_parsec_checks(peer: HostBinding, codec: str) -> dict:
    """Parsec-style live checks on an open viewer: every setting is restored afterwards."""
    return {
        "vsync": _round_trip_stream_toggle(peer, STREAM_VSYNC_LABEL, codec),
        "resolution": _hot_switch_stream_choice(peer, "resolution", STREAM_RESOLUTION_LABELS, codec),
        "fps": _hot_switch_stream_choice(peer, "fps", STREAM_FPS_LABELS, codec),
        "bitrate": _hot_switch_stream_choice(peer, "bitrate", STREAM_BITRATE_LABELS, codec),
        "display": _hot_switch_stream_display(peer, codec),
        "hideFloatingButton": _round_trip_stream_toggle(peer, STREAM_HIDE_BUTTON_LABEL, codec),
        "immersiveKeys": _round_trip_stream_toggle(peer, STREAM_IMMERSIVE_LABEL, codec),
    }


def run_stream_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    screenshots: bool,
    stream_codecs: list[str] | None = None,
    stream_fullscreen: bool = False,
    stream_parsec: bool = False,
    stream_audio: bool = False,
    shot_prefix: str = "stream",
    service_sas: bool = False,
) -> dict:
    with _fixture_cleanup() as cleanup:
        return _run_stream_scenario(
            initiator, peer, names, run_dir, screenshots=screenshots, stream_codecs=stream_codecs,
            stream_fullscreen=stream_fullscreen, stream_parsec=stream_parsec, stream_audio=stream_audio,
            shot_prefix=shot_prefix, service_sas=service_sas, cleanup=cleanup,
        )


def _run_stream_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    screenshots: bool,
    stream_codecs: list[str] | None = None,
    stream_fullscreen: bool = False,
    stream_parsec: bool = False,
    stream_audio: bool = False,
    shot_prefix: str = "stream",
    service_sas: bool = False,
    cleanup,
) -> dict:
    init_name = names[initiator.target.name]
    peer_name = names[peer.target.name]
    codecs = list(stream_codecs or ["h264"])
    if stream_audio and len(codecs) < 2:
        # --stream-audio always verifies live audio survival across a video codec switch (H.264 -> HEVC).
        codecs.append("hevc" if codecs[0] != "hevc" else "h264")
    # Parsec acceptance always covers F11 + Ctrl+Alt+~ (with Immersive on).
    stream_fullscreen = stream_fullscreen or stream_parsec

    # Host = initiator, Viewer = peer. Prep host (display wake + grant) and viewer tab concurrently.
    def _prep_stream_host():
        wake = parse_exec_ps_json(
            exec_ps_on_host(initiator.target, build_display_wake_ps(), session1=True, sta=False, timeout=25),
            initiator.target.name,
        )
        ui_click(initiator.target, text="桌面串流")
        h_dump = ui_dump(initiator.target)
        toggled_master = False
        if any(t == "允许远程串流本机 · 已关闭" for t in h_dump.get("texts") or []):
            cleanup(
                _click_fixture_setting, initiator, "桌面串流",
                "允许远程串流本机 · 已开启", "允许远程串流本机 · 已关闭", restore=True,
            )
            ui_click(initiator.target, text="允许远程串流本机 · 已关闭")
            toggled_master = True
            _, h_dump = _poll_ui(
                initiator.target,
                lambda d: any(t == "允许远程串流本机 · 已开启" for t in d.get("texts") or []),
                timeout=5.0,
            )
        h_anchor = _find_anchor(h_dump, peer_name)
        row_btn = _first_button_after(h_dump, h_anchor)
        if row_btn == "开启被控授权":
            def revoke_stream_grant():
                ui_click(initiator.target, text="桌面串流")
                row = _first_button_after(ui_dump(initiator.target), h_anchor)
                if row == "开启被控授权":
                    return
                if row != "立即撤权":
                    raise RuntimeError(f"missing stream grant control for {peer_name}")
                ui_click(initiator.target, text=row, after_text=h_anchor, after_exact=bool(h_anchor))
                restored, _ = _poll_ui(
                    initiator.target, lambda d: _first_button_after(d, h_anchor) == "开启被控授权",
                )
                if not restored:
                    raise RuntimeError(f"stream grant for {peer_name} was not restored")

            cleanup(revoke_stream_grant)
            ui_click(initiator.target, text="开启被控授权", after_text=h_anchor, after_exact=bool(h_anchor))
            _poll_ui(
                initiator.target,
                lambda d: _first_button_after(d, h_anchor) == "立即撤权",
                timeout=4.0,
            )
            # Allow the updated grant record to replicate over the live member link.
            time.sleep(0.35)
        elif toggled_master:
            time.sleep(0.35)
        h_texts = list(h_dump.get("texts") or [])
        orig_host_mute_toggle = toggle_state(h_texts, STREAM_HOST_MUTE_LABEL)
        return wake, orig_host_mute_toggle

    def _prep_stream_viewer():
        ui_click(peer.target, text="桌面串流")
        return ui_dump(peer.target)

    (wake_info, orig_host_mute_toggle), v_dump = _parallel_two(
        _prep_stream_host, _prep_stream_viewer
    )
    v_texts = list(v_dump.get("texts") or [])
    orig_viewer_sound_toggle = viewer_sound_state(v_texts)
    orig_viewer_volume_choice = selected_choice(v_texts, STREAM_AUDIO_VOLUME_LABELS)
    if orig_host_mute_toggle is None:
        raise RuntimeError(f"host audio mute toggle {STREAM_HOST_MUTE_LABEL!r} not found in NSH panel")
    if orig_viewer_sound_toggle is None or orig_viewer_volume_choice is None:
        raise RuntimeError(
            f"viewer audio controls missing in NSH panel: sound={orig_viewer_sound_toggle!r}, volume={orig_viewer_volume_choice!r}"
        )

    pre_host_mute: dict | None = None
    orig_host_hw_muted: bool | None = None
    pinned_device_id: str | None = None
    viewer_opened = False
    codec_results: list[dict] = []
    fullscreen_info: dict | None = None
    parsec_info: dict | None = None
    audio_info: dict | None = None
    suspended_seen = False
    restored_seen = False
    shot_list: list[str] = []
    tone_pool = concurrent.futures.ThreadPoolExecutor(max_workers=1) if stream_audio else None
    switch_tone_future: concurrent.futures.Future | None = None
    frames_before_switch = 0
    underruns_before_switch = 0
    try:
        # Perform all preference and hardware-mute mutations INSIDE `try` so `finally`
        # always restores original snapshots even if setup fails mid-way.
        if stream_audio:
            if orig_host_mute_toggle is False:
                _set_stream_toggle(initiator, STREAM_HOST_MUTE_LABEL, True)
            if orig_viewer_sound_toggle is False:
                _set_viewer_sound_enabled(peer, True)
            pre_host_mute = _query_host_audio_mute(initiator)
            if not pre_host_mute.get("hasOutputDevice") or not str(pre_host_mute.get("deviceId") or "").strip():
                raise RuntimeError(
                    f"--stream-audio requires a usable eConsole output device on {initiator.target.name}: {pre_host_mute}"
                )
            pinned_device_id = str(pre_host_mute["deviceId"])
            orig_host_hw_muted = bool(pre_host_mute.get("muted"))
            if orig_host_hw_muted:
                # Host speaker started muted; unmute the pinned endpoint so we verify a
                # real unmuted -> muted -> restored transition, and restore it in `finally`.
                unmuted = _set_host_audio_mute(initiator, False, pinned_device_id=pinned_device_id)
                _assert_same_audio_device(pinned_device_id, unmuted, "pre-test pinned unmute")
                if unmuted.get("muted"):
                    raise RuntimeError(f"failed to unmute pinned host speaker prior to --stream-audio test: {unmuted}")
                pre_host_mute = unmuted
        # Ensure initiator peer is selected on viewer (peer button appears after "观看端" as "<NAME> · <short_id>").
        if not any(init_name.lower() in t.lower() and "已选" in t for t in v_dump.get("texts") or []):
            seen_viewer_section = False
            candidate = None
            for ctrl in v_dump.get("controls") or []:
                cname = str(ctrl.get("name") or "")
                if not seen_viewer_section:
                    if cname == "观看端":
                        seen_viewer_section = True
                    continue
                if ctrl.get("controlType") == "Button" and cname.lower().startswith(init_name.lower()):
                    candidate = cname
                    break
            if candidate:
                ui_click(peer.target, text=candidate, after_text="观看端", after_exact=True)
                _, v_dump = _poll_ui(
                    peer.target,
                    lambda d: any(init_name.lower() in t.lower() and "已选" in t for t in d.get("texts") or []),
                    timeout=3.0,
                )

        first_button = STREAM_CODEC_META[codecs[0]]["button"]
        if not any(t == f"{first_button} · 已选" for t in v_dump.get("texts") or []):
            try:
                ui_click(peer.target, text=first_button, after_text="观看端", after_exact=True)
                _poll_ui(
                    peer.target,
                    lambda d: any(t == f"{first_button} · 已选" for t in d.get("texts") or []),
                    timeout=3.0,
                )
            except RuntimeError:
                pass

        viewer_opened = True
        ui_click(peer.target, text="打开观看窗口", after_text="观看端", after_exact=True)

        for idx, codec in enumerate(codecs):
            meta = STREAM_CODEC_META[codec]
            btn_label = meta["button"]
            if idx > 0:
                if stream_audio and tone_pool is not None and pre_host_mute and pre_host_mute.get("hasOutputDevice"):
                    # Keep a continuous 440Hz tone playing across every live video codec switch.
                    switch_tone_future = tone_pool.submit(
                        lambda: parse_exec_ps_json(
                            exec_ps_on_host(
                                initiator.target,
                                build_play_tone_ps(440, 10000),
                                session1=True,
                                sta=False,
                                timeout=30,
                            ),
                            initiator.target.name,
                        )
                    )
                    time.sleep(0.35)
                cur_dump = ui_dump(peer.target)
                if not any(t == f"{btn_label} · 已选" for t in cur_dump.get("texts") or []):
                    ui_click(peer.target, text=btn_label, after_text="观看端", after_exact=True)
                    _poll_ui(
                        peer.target,
                        lambda d: any(t == f"{btn_label} · 已选" for t in d.get("texts") or []),
                        timeout=3.0,
                    )

            wait_seconds = 15.0 if idx == 0 else 12.0
            matched_line = None
            time.sleep(0.25)
            deadline = time.monotonic() + wait_seconds
            while time.monotonic() < deadline:
                d = ui_dump(peer.target)
                for t in d.get("texts") or []:
                    if matches_stream_codec(t, codec):
                        matched_line = t
                        break
                if matched_line:
                    break
                time.sleep(0.25)
            if not matched_line:
                raise RuntimeError(
                    f"desktop stream viewer did not report {codec} ({meta['encoderPrefix']}* + d3d11va + FPS/kbps) "
                    f"within {int(wait_seconds)}s"
                )
            parsed = parse_stream_media_line(matched_line)
            if not parsed:
                raise RuntimeError(f"failed to parse desktop stream status line: {matched_line!r}")

            steady_latency_ms = None
            if stream_parsec:
                steady_latency_ms = _sample_stream_latency(peer, codec, host=initiator)
                check_stream_latency_budget(steady_latency_ms)
            codec_shots: list[str] = []
            ctrl_shot = _maybe_shot(screenshots, peer, run_dir, f"{shot_prefix}-{codec}-control.png")
            if ctrl_shot:
                codec_shots.append(ctrl_shot)
                shot_list.append(ctrl_shot)
            try:
                view_shot = _maybe_shot(
                    screenshots,
                    peer,
                    run_dir,
                    f"{shot_prefix}-{codec}-viewer.png",
                    window_contains="桌面串流",
                )
                if view_shot:
                    codec_shots.append(view_shot)
                    shot_list.append(view_shot)
            except Exception:
                pass

            codec_results.append(
                {
                    "codec": codec,
                    "statusLine": parsed["statusLine"],
                    "fps": parsed["fps"],
                    "kbps": parsed["kbps"],
                    "latencyMs": parsed["latencyMs"],
                    "steadyLatencyMs": steady_latency_ms,
                    "rttMs": parsed["rttMs"],
                    "encoder": parsed["encoder"],
                    "decoder": parsed["decoder"],
                    "audio": parsed.get("audio"),
                    "screenshots": codec_shots,
                }
            )

            if stream_audio and idx == 0:
                expected_dev_id = pre_host_mute.get("deviceId") if pre_host_mute else None

                def _poll_live_audio(min_frames_exclusive: int = 0, require_advance: bool = True):
                    deadline = time.monotonic() + 10.0
                    last_line = matched_line
                    last_audio = parsed.get("audio")
                    first_seen_frames: int | None = None
                    while time.monotonic() < deadline:
                        d = ui_dump(peer.target)
                        for t in d.get("texts") or []:
                            if matches_stream_codec(t, codec):
                                last_line = t
                                p = parse_stream_media_line(t)
                                last_audio = p.get("audio") if p else None
                                if last_audio and (
                                    last_audio.get("audioState") == "ProcessLoopback"
                                    and not last_audio.get("audioPlaybackError")
                                    and (last_audio.get("audioKbps") or 0) > 0
                                ):
                                    frames = last_audio.get("audioDecodedFrames") or 0
                                    if frames > min_frames_exclusive:
                                        if not require_advance:
                                            return last_line, last_audio
                                        if first_seen_frames is None:
                                            first_seen_frames = frames
                                        elif frames > first_seen_frames:
                                            return last_line, last_audio
                                break
                        time.sleep(0.25)
                    return last_line, last_audio

                tone_res, (live_audio_line, live_audio_status) = _parallel_two(
                    lambda: parse_exec_ps_json(
                        exec_ps_on_host(
                            initiator.target,
                            build_play_tone_ps(440, 5000),
                            session1=True,
                            sta=False,
                            timeout=25,
                        ),
                        initiator.target.name,
                    ),
                    lambda: _poll_live_audio(0, True),
                )
                if not tone_res.get("ok"):
                    raise RuntimeError(f"host 440Hz tone playback failed: {tone_res}")
                during_host_mute = _query_host_audio_mute(initiator)
                _assert_same_audio_device(expected_dev_id, during_host_mute, "active stream")
                host_audio_texts = _stream_panel_texts(initiator)
                host_audio_line = next(
                    (t for t in host_audio_texts if t.startswith("音频：")),
                    None,
                )
                controls_check = _round_trip_viewer_audio_controls(peer, codec, initiator, expected_dev_id)
                if not during_host_mute.get("muted"):
                    raise RuntimeError(
                        f"host speaker was not auto-muted while viewer was active: {during_host_mute}"
                    )
                if not live_audio_status or live_audio_status.get("audioState") != "ProcessLoopback":
                    raise RuntimeError(
                        f"viewer did not report ProcessLoopback audio during 440Hz tone: line={live_audio_line!r}, parsed={live_audio_status}"
                    )
                if live_audio_status.get("audioPlaybackError"):
                    raise RuntimeError(
                        f"viewer reported local audio playback error during 440Hz tone: line={live_audio_line!r}"
                    )
                if (live_audio_status.get("audioKbps") or 0) <= 0:
                    raise RuntimeError(
                        f"viewer reported 0 audio kbps during 440Hz tone: line={live_audio_line!r}"
                    )
                if (live_audio_status.get("audioDecodedFrames") or 0) <= 0:
                    raise RuntimeError(
                        f"viewer did not report rendered non-silent audio frames during 440Hz tone: "
                        f"line={live_audio_line!r}, parsed={live_audio_status}"
                    )
                if live_audio_status.get("audioBufferMs") is None or int(live_audio_status["audioBufferMs"]) > 250:
                    raise RuntimeError(
                        f"viewer audio buffer fill out of healthy range during 440Hz tone: {live_audio_status}"
                    )
                frames_before_switch = int(live_audio_status.get("audioDecodedFrames") or 0)
                underruns_before_switch = int(live_audio_status.get("audioUnderruns") or 0)
                audio_info = {
                    "tone": tone_res,
                    "preHostMute": pre_host_mute,
                    "duringHostMute": during_host_mute,
                    "hostAudioLine": host_audio_line,
                    "viewerAudioStatus": live_audio_status,
                    "controls": controls_check,
                    "survivedCodecSwitch": False,
                    "afterCodecSwitchAudio": None,
                    "postHostMute": None,
                    "crashRecovery": None,
                }
            elif stream_audio and idx > 0 and audio_info is not None:
                expected_dev_id = pre_host_mute.get("deviceId") if pre_host_mute else None
                deadline = time.monotonic() + 10.0
                after_switch_line = matched_line
                after_switch_audio = parsed.get("audio")
                while time.monotonic() < deadline:
                    d = ui_dump(peer.target)
                    for t in d.get("texts") or []:
                        if matches_stream_codec(t, codec):
                            after_switch_line = t
                            p = parse_stream_media_line(t)
                            after_switch_audio = p.get("audio") if p else None
                            break
                    if (
                        after_switch_audio
                        and after_switch_audio.get("audioState") == "ProcessLoopback"
                        and not after_switch_audio.get("audioPlaybackError")
                        and (after_switch_audio.get("audioKbps") or 0) > 0
                        and (after_switch_audio.get("audioDecodedFrames") or 0) > frames_before_switch + 5
                    ):
                        break
                    time.sleep(0.25)
                switch_tone_res = switch_tone_future.result(timeout=30) if switch_tone_future is not None else None
                switch_tone_future = None
                if switch_tone_res is not None and not switch_tone_res.get("ok"):
                    raise RuntimeError(f"host 440Hz tone across codec switch failed: {switch_tone_res}")
                after_switch_mute = _query_host_audio_mute(initiator)
                _assert_same_audio_device(expected_dev_id, after_switch_mute, f"codec switch to {codec}")
                if not after_switch_mute.get("muted"):
                    raise RuntimeError(
                        f"host speaker lost auto-mute after video codec switch to {codec}: {after_switch_mute}"
                    )
                if (
                    not after_switch_audio
                    or after_switch_audio.get("audioState") != "ProcessLoopback"
                    or after_switch_audio.get("audioPlaybackError")
                ):
                    raise RuntimeError(
                        f"audio did not survive live video codec switch to {codec}: line={after_switch_line!r}"
                    )
                if (after_switch_audio.get("audioKbps") or 0) <= 0:
                    raise RuntimeError(
                        f"audio bitrate dropped to 0 after video codec switch to {codec}: line={after_switch_line!r}"
                    )
                if (after_switch_audio.get("audioDecodedFrames") or 0) <= frames_before_switch + 5:
                    raise RuntimeError(
                        f"rendered non-silent audio frames did not continuously advance across video codec switch to {codec}: "
                        f"before={frames_before_switch}, after={after_switch_audio}, line={after_switch_line!r}"
                    )
                if after_switch_audio.get("audioBufferMs") is None or int(after_switch_audio["audioBufferMs"]) > 250:
                    raise RuntimeError(
                        f"viewer audio buffer fill out of healthy range after codec switch to {codec}: {after_switch_audio}"
                    )
                underruns_after_switch = int(after_switch_audio.get("audioUnderruns") or 0)
                if underruns_after_switch - underruns_before_switch > 5:
                    raise RuntimeError(
                        f"excessive audio underruns across video codec switch to {codec}: "
                        f"before={underruns_before_switch}, after={underruns_after_switch}"
                    )
                frames_before_switch = int(after_switch_audio.get("audioDecodedFrames") or frames_before_switch)
                underruns_before_switch = underruns_after_switch
                audio_info["survivedCodecSwitch"] = True
                audio_info["switchTone"] = switch_tone_res
                audio_info["afterCodecSwitchAudio"] = after_switch_audio
                audio_info["afterCodecSwitchMute"] = after_switch_mute

        if stream_parsec:
            parsec_info = run_stream_parsec_checks(peer, codecs[-1])
        try:
            if stream_parsec:
                _set_stream_toggle(peer, STREAM_IMMERSIVE_LABEL, True)
            if stream_fullscreen:
                fullscreen_info = parse_exec_ps_json(
                    exec_ps_on_host(
                        peer.target,
                        build_stream_fullscreen_ps("桌面串流"),
                        session1=True,
                        sta=True,
                        timeout=35,
                    ),
                    peer.target.name,
                )
                if not fullscreen_info.get("fullscreenEntered"):
                    raise RuntimeError(f"stream viewer did not enter fullscreen on F11: {fullscreen_info}")
                if not fullscreen_info.get("aliveAfterHotkey"):
                    raise RuntimeError(f"stream viewer closed unexpectedly after Ctrl+Alt+~: {fullscreen_info}")
                if not fullscreen_info.get("fullscreenExited"):
                    raise RuntimeError(f"stream viewer did not restore cleanly after exiting fullscreen: {fullscreen_info}")
                if stream_parsec:
                    # Ctrl+Alt+~ must turn 沉浸热键 off in the viewer prefs and the NSH panel,
                    # so refocusing the window cannot silently re-enable Immersive.
                    _stream_panel_texts(peer)
                    escaped_off, _ = _poll_ui(
                        peer.target,
                        lambda d: toggle_state(d.get("texts") or [], STREAM_IMMERSIVE_LABEL) is False,
                        timeout=5.0,
                    )
                    if not escaped_off:
                        raise RuntimeError("Ctrl+Alt+~ did not turn 沉浸热键 off in the NSH panel")
                    if parsec_info is not None:
                        parsec_info["immersiveEscapeTurnsOff"] = True
        finally:
            if stream_parsec:
                # Always leave the pref off, even when fullscreen checks failed.
                try:
                    _set_stream_toggle(peer, STREAM_IMMERSIVE_LABEL, False)
                except Exception:
                    pass

        sas_info = _exercise_service_sas(initiator, peer, codecs[-1]) if service_sas else None

        # Verify same-peer DesktopInput auto-suspension while viewer is open
        ui_click(peer.target, text="键鼠共享")
        suspended_seen, _ = _poll_ui(
            peer.target,
            lambda d: any("已因桌面串流暂停" in t for t in d.get("texts") or []),
            timeout=4.0,
        )

        # Close viewer cleanly and verify suspension clears
        ui_click(peer.target, text="桌面串流")
        _poll_ui(peer.target, lambda d: any(t == "关闭观看窗口" for t in d.get("texts") or []), timeout=3.0)
        ui_click(peer.target, text="关闭观看窗口")
        viewer_opened = False
        if stream_audio and audio_info is not None and pre_host_mute is not None:
            expected_dev_id = pre_host_mute.get("deviceId")
            deadline = time.monotonic() + 5.0
            post_mute = _query_host_audio_mute(initiator)
            while (
                pre_host_mute.get("hasOutputDevice")
                and post_mute.get("muted") != pre_host_mute.get("muted")
                and time.monotonic() < deadline
            ):
                time.sleep(0.25)
                post_mute = _query_host_audio_mute(initiator)
            _assert_same_audio_device(expected_dev_id, post_mute, "viewer close restore")
            audio_info["postHostMute"] = post_mute
            if pre_host_mute.get("hasOutputDevice") and post_mute.get("muted") != pre_host_mute.get("muted"):
                raise RuntimeError(
                    f"host speaker mute state did not restore after viewer close: pre={pre_host_mute}, post={post_mute}"
                )
        ui_click(peer.target, text="键鼠共享")
        restored_seen, _ = _poll_ui(
            peer.target,
            lambda d: not any("已因桌面串流暂停" in t for t in d.get("texts") or []),
            timeout=5.0,
        )

        # Forced host kill + restart startup-recovery verification (--stream-audio).
        if stream_audio and audio_info is not None and pre_host_mute and pre_host_mute.get("hasOutputDevice"):
            expected_dev_id = pre_host_mute.get("deviceId")
            ui_click(peer.target, text="桌面串流")
            _poll_ui(peer.target, lambda d: any(t == "打开观看窗口" for t in d.get("texts") or []), timeout=4.0)
            ui_click(peer.target, text="打开观看窗口", after_text="观看端", after_exact=True)
            viewer_opened = True
            mute_deadline = time.monotonic() + 12.0
            crash_engaged = _query_host_audio_mute(initiator)
            while not crash_engaged.get("muted") and time.monotonic() < mute_deadline:
                time.sleep(0.25)
                crash_engaged = _query_host_audio_mute(initiator)
            _assert_same_audio_device(expected_dev_id, crash_engaged, "pre-kill auto-mute")
            if not crash_engaged.get("muted"):
                raise RuntimeError(f"host speaker did not re-engage auto-mute before crash-recovery check: {crash_engaged}")
            # Hard-kill host (Stop-Process -Force, no Drop handlers run) while muted,
            # and verify the original PID(s) actually exited before restarting.
            kill_info = stop_host(initiator.target, install_dir=initiator.install_dir)
            killed_pids = set(kill_info.get("stoppedPids") or [])
            if not killed_pids:
                raise RuntimeError(f"stop_host did not kill any running host PID: {kill_info}")
            exit_deadline = time.monotonic() + 8.0
            still_alive = killed_pids
            while still_alive and time.monotonic() < exit_deadline:
                st = run_powershell_json(
                    initiator.target,
                    build_status_ps(initiator.install_dir),
                    timeout=15,
                )
                live_pids = {int(p.get("pid")) for p in (st.get("running") or []) if p.get("pid") is not None}
                still_alive = killed_pids & live_pids
                if still_alive:
                    time.sleep(0.25)
            if still_alive:
                raise RuntimeError(f"host PID(s) survived forced kill before restart check: {sorted(still_alive)}")
            muted_after_kill = _query_host_audio_mute(initiator)
            _assert_same_audio_device(expected_dev_id, muted_after_kill, "post-kill mute persistence")
            if not muted_after_kill.get("muted"):
                raise RuntimeError(
                    f"host speaker unexpectedly unmuted immediately on forced kill before restart recovery: {muted_after_kill}"
                )
            # Close viewer first so restarting host does not immediately re-enter an active stream and re-mute.
            ui_click(peer.target, text="桌面串流")
            _poll_ui(peer.target, lambda d: any(t == "关闭观看窗口" for t in d.get("texts") or []), timeout=4.0)
            ui_click(peer.target, text="关闭观看窗口")
            viewer_opened = False
            restart_info = start_host(
                initiator.target,
                install_dir=initiator.install_dir,
                data_dir=initiator.data_dir,
                extra_args=[],
            )
            recover_deadline = time.monotonic() + 12.0
            recovered_mute = _query_host_audio_mute(initiator)
            while recovered_mute.get("muted") and time.monotonic() < recover_deadline:
                time.sleep(0.25)
                recovered_mute = _query_host_audio_mute(initiator)
            _assert_same_audio_device(expected_dev_id, recovered_mute, "post-restart mute recovery")
            if recovered_mute.get("muted"):
                raise RuntimeError(
                    f"host speaker mute did not recover on NSH startup after forced kill: {recovered_mute}"
                )
            # Wait for the freshly restarted host to re-establish its live peer link
            # before post-run cleanup or reverse-direction scenarios start.
            reconnect_doctor = run_doctor([initiator, peer], wait_direct=20)
            audio_info["crashRecovery"] = {
                "kill": kill_info,
                "mutedAfterKill": muted_after_kill,
                "restart": restart_info,
                "recoveredAfterRestart": recovered_mute,
                "reconnectDoctor": reconnect_doctor,
            }
    finally:
        if switch_tone_future is not None:
            try:
                switch_tone_future.result(timeout=5)
            except Exception:
                pass
        if tone_pool is not None:
            tone_pool.shutdown(wait=False)
        if viewer_opened:
            try:
                ui_click(peer.target, text="桌面串流")
                ui_click(peer.target, text="关闭观看窗口")
            except Exception:
                pass
        if stream_audio:
            # Always restore persisted audio preferences & pinned hardware mute state from original snapshots.
            if orig_viewer_sound_toggle is not None:
                try:
                    _set_viewer_sound_enabled(peer, orig_viewer_sound_toggle)
                except Exception:
                    pass
            if orig_viewer_volume_choice is not None:
                try:
                    _set_viewer_volume_choice(peer, orig_viewer_volume_choice)
                except Exception:
                    pass
            if orig_host_mute_toggle is not None:
                try:
                    _set_stream_toggle(initiator, STREAM_HOST_MUTE_LABEL, orig_host_mute_toggle)
                except Exception:
                    pass
            if orig_host_hw_muted is not None:
                try:
                    _set_host_audio_mute(initiator, orig_host_hw_muted, pinned_device_id=pinned_device_id)
                except Exception:
                    pass

    if not suspended_seen or not restored_seen:
        raise RuntimeError(
            f"DesktopInput arbitration mismatch during stream: suspended={suspended_seen}, restored={restored_seen}"
        )
    result = {
        "ok": True,
        "streamHost": initiator.target.name,
        "streamViewer": peer.target.name,
        "displayWake": wake_info,
        "mediaLine": codec_results[-1]["statusLine"],
        "codecs": codec_results,
        "audioUi": {
            "hostAutoMute": orig_host_mute_toggle,
            "viewerSound": orig_viewer_sound_toggle,
            "viewerVolume": orig_viewer_volume_choice,
        },
        "desktopInputSuspended": suspended_seen,
        "desktopInputRestored": restored_seen,
        "screenshots": shot_list,
    }
    if sas_info is not None:
        result["secureAttention"] = sas_info
    if audio_info is not None:
        result["audio"] = audio_info
    if fullscreen_info is not None:
        result["fullscreen"] = fullscreen_info
    if parsec_info is not None:
        result["parsec"] = parsec_info
        result["latencyBudgetMs"] = STREAM_PARSEC_LATENCY_BUDGET_MS
    return result



_SERVICE_CLI_PS = r"""
$ErrorActionPreference = 'Stop'
$cli = Join-Path $installDir 'miocube.exe'
function Invoke-MioCli([string[]]$Arguments, [int]$ExpectedExit = 0) {
    $old = $ErrorActionPreference
    $oldExit = $global:LASTEXITCODE
    $ErrorActionPreference = 'Continue'
    try {
        $raw = @(& $cli @Arguments --service-name 'MioCubeHostService' --json 2>&1 | ForEach-Object { "$_" })
        $code = $global:LASTEXITCODE
    } finally {
        $global:LASTEXITCODE = $oldExit
        $ErrorActionPreference = $old
    }
    if ($code -ne $ExpectedExit) { throw "miocube $($Arguments[0]) exit $code; expected $ExpectedExit" }
    $line = $raw | Where-Object { $_.StartsWith('{') } | Select-Object -Last 1
    if (-not $line) { throw "miocube $($Arguments[0]) did not return JSON" }
    $line | ConvertFrom-Json
}
"""

_SERVICE_PROCS_PS = r"""
$svc = Get-CimInstance Win32_Service -Filter "Name='MioCubeHostService'"
$exe = Join-Path $installDir 'MioCube-Onboarding.exe'
function Confirm-MioServiceProcess {
    if (-not $svc -or $svc.State -ne 'Running' -or $svc.StartName -ne 'LocalSystem' -or
        -not $svc.ProcessId -or ($expectedServicePid -and $svc.ProcessId -ne $expectedServicePid)) {
        throw 'expected the running MioCube SCM service under LocalSystem'
    }
    $process = Get-CimInstance Win32_Process -Filter "ProcessId=$($svc.ProcessId)"
    if (-not $process -or $process.SessionId -ne 0 -or $process.ExecutablePath -ne $exe) {
        throw 'SCM PID is not running the expected installed executable in Session 0'
    }
    $owner = Invoke-CimMethod -InputObject $process -MethodName GetOwnerSid
    if ($owner.ReturnValue -ne 0 -or $owner.Sid -ne 'S-1-5-18') {
        throw 'SCM PID is not owned by LocalSystem'
    }
}
$procs = @(Get-CimInstance Win32_Process -Filter "Name='MioCube-Onboarding.exe'" |
    Where-Object { $_.ExecutablePath -eq $exe -and $_.SessionId -eq 1 })
$agents = @($procs | Where-Object { $_.CommandLine -match '\s--desktop-agent(\s|$)' })
$companions = @($procs | Where-Object {
    $_.CommandLine -and
    $_.CommandLine -notmatch '\s--(desktop-agent|standalone|share|service|install-service|uninstall-service|data-dir|service-name)([=\s]|$)'
})
"""


def _service_dir(binding: HostBinding) -> str:
    return ps_quote(binding.install_dir) if binding.install_dir else "(Join-Path $env:ProgramFiles 'MioCube')"


def _service_admin(binding: HostBinding, body: str, *, timeout: int = 45) -> dict:
    script = (
        f"$installDir = [IO.Path]::GetFullPath({_service_dir(binding)})\n"
        f"$expectedServicePid = {int(binding.target.service_pid or 0)}\n"
        "$ErrorActionPreference = 'Stop'\n" + body
    )
    return run_service_powershell_json(binding.target, script, timeout=timeout)


def _service_console(binding: HostBinding, body: str, *, timeout: int = 30) -> dict:
    script = (
        "$ErrorActionPreference = 'Stop'\n"
        "if ((Get-Process -Id $PID).SessionId -ne 1) { throw 'Expected Console Session 1' }\n"
        f"$installDir = {_service_dir(binding)}\n" + body
    )
    return parse_exec_ps_json(
        exec_ps_on_host(binding.target, script, session1=True, sta=True, timeout=timeout),
        binding.target.name,
    )


def _poll_service(check, description: str, *, seconds: float = 15):
    deadline = time.monotonic() + seconds
    while True:
        evidence = check()
        if evidence:
            return evidence
        if time.monotonic() >= deadline:
            raise RuntimeError(f"timed out waiting for {description}")
        time.sleep(0.2)


def _service_status(binding: HostBinding, *, console: bool = False) -> dict:
    runner = _service_console if console else _service_admin
    result = runner(binding, _SERVICE_CLI_PS + """
$result = Invoke-MioCli @('status')
$result.snapshot | ConvertTo-Json -Compress -Depth 10
""")
    if result.get("host_mode") != "windows_service":
        raise RuntimeError(f"[{binding.target.name}] CLI is not connected to the Windows service")
    return result


def _console_preflight(bindings: list[HostBinding]) -> None:
    for binding in bindings:
        _service_admin(binding, _WTS_PROBE_PS + """
if ([MioE2eWts]::WTSGetActiveConsoleSessionId() -ne 1) { throw 'Session 1 is not the active Console' }
if (Get-Process LogonUI -ErrorAction SilentlyContinue | Where-Object SessionId -eq 1) {
    throw 'Console Session 1 must be unlocked'
}
@{ session = 1 } | ConvertTo-Json -Compress
""")


def _service_layout(bindings: list[HostBinding]) -> tuple[list[HostBinding], dict[str, str]]:
    _console_preflight(bindings)
    inventory = []
    network_id = None
    for binding in bindings:
        info = _service_admin(binding, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
@{ computer = $env:COMPUTERNAME; installDir = $installDir; servicePid = $svc.ProcessId } |
    ConvertTo-Json -Compress
""")
        status = _service_status(binding)
        if status["stage"] != "running" or not status.get("network_id"):
            raise RuntimeError(f"[{binding.target.name}] use an onboarded service fixture (stage={status['stage']})")
        if network_id is not None and status["network_id"] != network_id:
            raise RuntimeError("live service scenarios require an already joined pair on the same network")
        network_id = status["network_id"]
        inventory.append((binding, info, status))

    active = []
    names = {}
    for binding, info, status in inventory:
        target = replace(binding.target, service_pid=int(info["servicePid"]), companion_pid=None)
        current = HostBinding(target, None, info["installDir"])
        _service_admin(current, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
if ($companions.Count -gt 1) { throw 'expected at most one installed Session 1 companion' }
if ($companions.Count -eq 0) {
""" + build_session1_launch_ps("$exe", "", "$installDir", session_id=1) + """
}
@{ checked = $true } | ConvertTo-Json -Compress
""")

        def companion_pid():
            result = _service_admin(current, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
if ($companions.Count -gt 1) { throw 'multiple installed Session 1 companions' }
@{ companionPid = $companions.ProcessId } | ConvertTo-Json -Compress
""")
            return result.get("companionPid")

        pid = _poll_service(companion_pid, "the installed Session 1 companion")
        current = replace(current, target=replace(target, companion_pid=int(pid)))
        _service_console(current, """
$clock = [Diagnostics.Stopwatch]::StartNew()
do {
    $proc = Get-Process -Id $MioCubeCompanionPid
    if ($proc.SessionId -ne 1) { throw 'companion is not in Session 1' }
    if ($proc.MainWindowHandle -ne 0) { break }
    Start-Sleep -Milliseconds 100
} while ($clock.Elapsed.TotalSeconds -lt 12)
if ($proc.MainWindowHandle -eq 0) { throw 'open the validated MioCube companion on Console Session 1' }
@{ ready = $true } | ConvertTo-Json -Compress
""")
        active.append(current)
        names[binding.target.name] = status.get("alias") or info["computer"]
    return active, names


def _cold_install(args, bindings, run_dir, evidence):
    source = args.service_bundle or resolve_binary(args.mode, None).parent
    for name in ("MioCube-Onboarding.exe", "miocube.exe"):
        if not (source / name).is_file():
            raise FileNotFoundError(f"provide a prebuilt service bundle containing {source / name}")
    media = source / "media-runtime"
    if not media.is_dir():
        media = DEFAULT_RUNTIME_DIR
    with ExitStack() as stage:
        # Deploy the existing binaries and media with the service helper's rollback and integrity check.
        bundle = Path(stage.enter_context(tempfile.TemporaryDirectory(dir=run_dir, prefix="service-bundle-")))
        for name in ("MioCube-Onboarding.exe", "miocube.exe"):
            (bundle / name).symlink_to((source / name).resolve())
        (bundle / "media-runtime").mkdir()
        for name in REQUIRED_MEDIA_DLLS:
            path = media / name
            if not path.is_file():
                raise FileNotFoundError(f"stage the prebuilt Windows media runtime: missing {path}")
            (bundle / "media-runtime" / name).symlink_to(path.resolve())
        for binding in bindings:
            preflight_cold_service_host(binding.target, binding.install_dir)

        cold_run = uuid.uuid4().hex
        deployed = []
        with _fixture_cleanup(on_error_only=True) as cleanup:
            for binding in bindings:
                host = evidence.setdefault(binding.target.name, {})
                cleanup(finish_cold_service_host, binding.target, binding.install_dir, cold_run, rollback=True)
                host["deploy"] = deploy_service_host(binding.target, bundle, binding.install_dir, cold_run=cold_run)
                installed = replace(binding, install_dir=host["deploy"]["installDir"])
                deployed.append(installed)
                if host["deploy"]["verification"]["status"]["snapshot"]["stage"] != "unconfigured":
                    raise RuntimeError("a blank service fixture did not report an unconfigured status")
                _service_admin(installed, _SERVICE_CLI_PS + """
Invoke-MioCli @('init', '--alias', $env:COMPUTERNAME) | Out-Null
@{ created = $true } | ConvertTo-Json -Compress
""")
                host["initialized"] = True

                before = _service_status(installed)
                host["machineState"] = _service_admin(installed, _SERVICE_PROCS_PS + _SERVICE_DPAPI_PS)

                def reopened():
                    current = _service_status(installed)
                    return current if current.get("node_id") else None

                after = _poll_service(reopened, "service to reopen its protected node")
                if before.get("node_id") != after["node_id"]:
                    raise RuntimeError("service restart did not reopen the same protected node")
                host["status"] = after

        # Commit only once both hosts pass; try both journal removals independently.
        with _fixture_cleanup() as cleanup:
            for binding in deployed:
                cleanup(finish_cold_service_host, binding.target, binding.install_dir, cold_run, rollback=False)


_SERVICE_DPAPI_PS = r"""
Confirm-MioServiceProcess
$state = Join-Path $env:ProgramData 'MioCube'
$node = Join-Path $state 'node'
if (-not (Test-Path -LiteralPath $node -PathType Container)) { $node = $state }
$system = 'S-1-5-18'
$admins = 'S-1-5-32-544'
function Confirm-PrivateState($path) {
    $acl = Get-Acl -LiteralPath $path
    $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    $aces = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))
    if (-not $acl.AreAccessRulesProtected -or $owner -notin @($system, $admins) -or $aces.Count -ne 2) {
        throw "unexpected owner or DACL on $path"
    }
    foreach ($sid in @($system, $admins)) {
        $ace = @($aces | Where-Object { $_.IdentityReference.Value -eq $sid -and
            -not $_.IsInherited -and $_.AccessControlType -eq 'Allow' -and $_.FileSystemRights -eq 'FullControl' })
        if ($ace.Count -ne 1) { throw "unexpected access for $sid on $path" }
    }
    $owner
}
$owner = Confirm-PrivateState $state
$null = Confirm-PrivateState $node
$labels = [ordered]@{'node.key'='node-key'; 'admission.secret'='admission-secret'; 'genesis.credential'='genesis-credential'}
$sealed = @()
foreach ($item in $labels.GetEnumerator()) {
    $path = Join-Path $node $item.Key
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { continue }
    $null = Confirm-PrivateState $path
    $data = [IO.File]::ReadAllBytes($path)
    $label = 'MioCube/DPAPI/v1/' + $item.Value
    $offset = 6 + $label.Length
    if ($data.Length -lt ($offset + 20) -or [Text.Encoding]::ASCII.GetString($data, 0, 4) -ne 'MCDP' -or
        $data[4] -ne 1 -or $data[5] -ne $label.Length -or
        [Text.Encoding]::ASCII.GetString($data, 6, $label.Length) -ne $label -or
        [BitConverter]::ToString($data, $offset, 20) -ne '01-00-00-00-D0-8C-9D-DF-01-15-D1-11-8C-7A-00-C0-4F-C2-97-EB') {
        throw "invalid machine DPAPI envelope: $($item.Key)"
    }
    $sealed += $item.Key
}
if ($sealed -notcontains 'node.key') { throw 'no DPAPI-protected node key found' }
Restart-Service -Name 'MioCubeHostService'
(Get-Service -Name 'MioCubeHostService').WaitForStatus('Running', [TimeSpan]::FromSeconds(25))
@{ session = 0; account = $svc.StartName; ownerSid = $owner; protectedDacl = $true
   dpapiEnvelopeFiles = $sealed; restarted = $true } | ConvertTo-Json -Compress
"""


def _agent_snapshot(binding: HostBinding) -> dict:
    return _service_admin(binding, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
$agent = if ($agents.Count -eq 1) { $agents[0] } else { $null }
$sid = if ($agent) { (Invoke-CimMethod -InputObject $agent -MethodName GetOwnerSid).Sid } else { $null }
@{ servicePid = $svc.ProcessId; agentPid = $agent.ProcessId; agentSession = $agent.SessionId
   agentSid = $sid } | ConvertTo-Json -Compress
""")


def _exercise_service_sas(host: HostBinding, viewer: HostBinding, codec: str) -> dict:
    def secure_desktop():
        return _service_admin(host, """
@{ active = [bool](Get-Process LogonUI -ErrorAction SilentlyContinue |
                    Where-Object SessionId -eq 1) } | ConvertTo-Json -Compress
""")["active"]

    def dismiss():
        if not secure_desktop():
            return
        with _fixture_cleanup() as cleanup:
            cleanup(_poll_service, lambda: not secure_desktop(), "secure desktop dismissal by viewer input", seconds=8)
            _service_console(viewer, build_ui_helpers_ps() + """
$window = Get-MioCubeMainWindow '桌面串流'
[MioWin32Ui]::SetForegroundWindow($window.Hwnd) | Out-Null
if ([MioWin32Ui]::GetForegroundWindow() -ne $window.Hwnd) { throw 'viewer did not take focus' }
[System.Windows.Forms.SendKeys]::SendWait('{ESC}')
@{ sentEscape = $true } | ConvertTo-Json -Compress
""")

    if secure_desktop():
        raise RuntimeError("secure desktop already active before the SAS probe")
    before = _wait_stream_alive(viewer, codec)
    with _fixture_cleanup() as cleanup:
        cleanup(dismiss)
        ui_click(viewer.target, text="发送 Ctrl+Alt+Del")
        replied, _ = _poll_ui(viewer.target, lambda d: "已发送 Ctrl+Alt+Del" in d.get("texts", []), timeout=5)
        if not replied:
            raise RuntimeError("the service did not acknowledge the viewer's SAS request")
        _poll_service(secure_desktop, "SAS secure desktop", seconds=8)
        during = _secure_desktop_presentations(viewer, codec, secure_desktop, before)
    return {
        "acknowledged": True,
        "mediaOnSecureDesktop": during["samples"][-1],
        "secureDesktopPresentations": during,
        "escapeResumedMedia": _wait_stream_alive(viewer, codec),
    }


def _secure_desktop_presentations(viewer, codec, secure_desktop, before) -> dict:
    # Viewer FPS counts GPU presentations in the trailing one second. Wait out
    # every pre-SAS frame, then count two disjoint windows and reject cached UI.
    interval = 1.1
    sample_after = time.monotonic() + interval
    samples = []
    fps = []

    def counters(media):
        return media["fps"], media["kbps"], media["latencyMs"]

    baseline = parse_stream_media_line(before)
    seen = {counters(baseline)} if baseline else set()

    def advance():
        nonlocal sample_after
        if not secure_desktop():
            raise RuntimeError("secure desktop dismissed before the media check completed")
        if time.monotonic() < sample_after:
            return None
        dump = ui_dump(viewer.target)
        for line in dump.get("texts", []):
            if not matches_stream_codec(line, codec):
                continue
            media = parse_stream_media_line(line)
            if media and media["fps"] > 0 and counters(media) not in seen and secure_desktop():
                seen.add(counters(media))
                samples.append(line)
                fps.append(int(media["fps"]))
                sample_after = time.monotonic() + interval
                if len(samples) == 2:
                    return {"samples": samples, "presentedFramesAtLeast": sum(fps)}
                break
        return None

    return _poll_service(advance, "advancing viewer presentations on the SAS secure desktop", seconds=8)


def _desktop_agent(args, bindings, run_dir, evidence):
    active, names = _service_layout(bindings)
    for binding in active:
        def system_agent():
            info = _agent_snapshot(binding)
            return info if info["agentSession"] == 1 and info["agentSid"] == "S-1-5-18" else None

        before = _poll_service(system_agent, "SYSTEM desktop agent in Console Session 1")
        _service_admin(binding, _SERVICE_PROCS_PS + f"""
Confirm-MioServiceProcess
$owned = @($agents | Where-Object ProcessId -eq {int(before['agentPid'])})
if ($owned.Count -ne 1) {{ throw 'agent changed before the supervision check' }}
Stop-Process -Id $owned[0].ProcessId -Force
@{{ stopped = $true }} | ConvertTo-Json -Compress
""")
        def supervised():
            info = system_agent()
            if info and info["agentPid"] != before["agentPid"] and info["servicePid"] == before["servicePid"]:
                return info
            return None

        after = _poll_service(supervised, "replacement agent under the original service", seconds=30)
        evidence[binding.target.name] = {"originalAgent": before, "replacementAgent": after}
    evidence["stream"] = run_stream_scenario(
        *active, names, run_dir, screenshots=args.screenshots, service_sas=True,
    )


def _service_clipboard_and_drag(args, bindings, run_dir, evidence):
    active, names = _service_layout(bindings)
    evidence["clipboard"] = run_clipboard_scenario(
        *active, names, run_dir, file_mb=args.file_mb, screenshots=args.screenshots,
    )
    evidence["drag"] = _exercise_service_drag(*active, names)
    evidence["serviceLogs"] = {}
    for binding in active:
        evidence["serviceLogs"][binding.target.name] = _service_admin(binding, _SERVICE_PROCS_PS + r"""
Confirm-MioServiceProcess
$logs = Join-Path $env:ProgramData 'MioCube\logs'
$runtime = Join-Path $logs ('service-runtime-' + $svc.ProcessId + '.log')
if (-not (Select-String -LiteralPath $runtime -SimpleMatch 'SERVICE_RUNNING' -Quiet)) {
    throw 'current Session 0 startup log is missing'
}
$files = @(Get-Item -LiteralPath $runtime) +
    @(Get-ChildItem -LiteralPath $logs -Filter "link-*-$($svc.ProcessId).log" -File)
$ole = '(?i)OLE.{0,80}(fail|error|unsupported|unavailable)|(?:fail|error).{0,80}(?:OLE|RegisterDragDrop)|local.{0,15}OLE|OLE.{0,40}fallback|CLIPBRD_E_|0x800401d0'
$hits = @($files | Select-String -Pattern $ole)
@{ pid = $svc.ProcessId; files = @($files.Name); oleErrorOrFallbackCount = $hits.Count } | ConvertTo-Json -Compress
""")
        if evidence["serviceLogs"][binding.target.name]["oleErrorOrFallbackCount"] != 0:
            raise RuntimeError(f"[{binding.target.name}] Session 0 log contains OLE errors or local fallback")


def _exercise_service_drag(source: HostBinding, receiver: HostBinding, names: dict) -> dict:
    with _fixture_cleanup() as cleanup:
        return _run_service_drag(source, receiver, names, cleanup)


def _run_service_drag(source, receiver, names, cleanup):
    tag = "miocube-e2e-drag-" + uuid.uuid4().hex[:12]
    name = tag + ".txt"
    for binding, other in ((source, receiver), (receiver, source)):
        _, dump = _enable_fixture_setting(binding, "键鼠共享", "开启键鼠共享", "关闭键鼠共享", cleanup)
        other_name = names[other.target.name]
        allow = f"允许 {other_name} 控制此设备"
        deny = f"禁止 {other_name} 控制此设备"
        if not any(label in dump.get("texts", []) for label in (allow, deny)):
            _, dump = _poll_ui(binding.target, lambda d: any(label in d.get("texts", []) for label in (allow, deny)))
        if allow in dump.get("texts", []):
            cleanup(_click_fixture_setting, binding, "键鼠共享", deny, allow, restore=True)
            _click_fixture_setting(binding, "键鼠共享", allow, deny)
        elif deny not in dump.get("texts", []):
            raise RuntimeError(f"[{binding.target.name}] missing DesktopInput policy for {other_name}")

    # Two owned Explorer folders, one file, one real button-down/edge/remote-drop path.
    prepare = build_ui_helpers_ps() + r"""
Add-Type -AssemblyName System.Windows.Forms
if ([Windows.Forms.Screen]::AllScreens.Length -ne 1) { throw 'drag fixture requires one monitor per host' }
$root = Join-Path $env:LOCALAPPDATA ('Temp\' + TAG)
$null = New-Item -ItemType Directory -Path $root
if (SOURCE) { [IO.File]::WriteAllText((Join-Path $root NAME), TAG) }
Start-Process explorer.exe -ArgumentList ('/n,"' + $root + '"')
$shell = New-Object -ComObject Shell.Application
$deadline = [Diagnostics.Stopwatch]::StartNew()
do {
    $win = @($shell.Windows() | Where-Object { $_.Document.Folder.Self.Path -eq $root }) |
        Select-Object -First 1
    if ($win) { break }
    Start-Sleep -Milliseconds 100
} while ($deadline.Elapsed.TotalSeconds -lt 8)
if (-not $win) { throw 'Explorer fixture folder did not open' }
$handle = [IntPtr][long]$win.HWND
[MioWin32Ui]::ShowWindow($handle, 3) | Out-Null
[MioWin32Ui]::SetForegroundWindow($handle) | Out-Null
@{ hwnd = $handle.ToInt64(); width = [Windows.Forms.Screen]::PrimaryScreen.Bounds.Width } | ConvertTo-Json -Compress
"""
    cleanup(_cleanup_drag_fixture, receiver, tag)
    cleanup(_cleanup_drag_fixture, source, tag)
    dest = _service_console(receiver, prepare.replace("SOURCE", "$false").replace("NAME", ps_quote(name)).replace("TAG", ps_quote(tag)))
    src = _service_console(source, prepare.replace("SOURCE", "$true").replace("NAME", ps_quote(name)).replace("TAG", ps_quote(tag)))
    _service_console(source, build_ui_helpers_ps() + rf"""
$handle = [IntPtr]{int(src['hwnd'])}
$window = [Windows.Automation.AutomationElement]::FromHandle($handle)
$nameProp = [Windows.Automation.AutomationElement]::NameProperty
$cond = [Windows.Automation.OrCondition]::new(
    [Windows.Automation.PropertyCondition]::new($nameProp, {ps_quote(name)}),
    [Windows.Automation.PropertyCondition]::new($nameProp, {ps_quote(tag)})
)
$file = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $cond)
if (-not $file) {{ throw 'fixture Explorer file is not visible' }}
$point = $file.GetClickablePoint()
[MioWin32Ui]::SetForegroundWindow($handle) | Out-Null
if ([MioWin32Ui]::GetForegroundWindow() -ne $handle) {{ throw 'Explorer did not take focus' }}
[MioWin32Ui]::SetCursorPos([int]$point.X, [int]$point.Y) | Out-Null
try {{
    [MioWin32Ui]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    $bounds = [Windows.Forms.Screen]::PrimaryScreen.Bounds
    $y = [int]($bounds.Height * 0.55)
    $right = $bounds.Right - 2
    for ($i = 1; $i -le 18; $i++) {{
    $x = [int]($point.X + ($right - $point.X) * $i / 18)
    $row = [int]($point.Y + ($y - $point.Y) * $i / 18)
    [MioWin32Ui]::SetCursorPos($x, $row) | Out-Null
    Start-Sleep -Milliseconds 35
    }}
    # Relative movement crosses the arranged right/left edge, then moves
    # inside the maximized destination's file pane before releasing.
    for ($i = 0; $i -lt 28; $i++) {{
    [MioWin32Ui]::mouse_event(1, {max(16, int(dest['width']) // 65)}, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    }}
}} finally {{ [MioWin32Ui]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero) }}
@{{ dragged = $true }} | ConvertTo-Json -Compress
""")
    return _poll_service(lambda: _service_console(receiver, rf"""
$path = Join-Path (Join-Path $env:LOCALAPPDATA ('Temp\' + {ps_quote(tag)})) {ps_quote(name)}
$match = (Test-Path -LiteralPath $path) -and ([IO.File]::ReadAllText($path) -eq {ps_quote(tag)})
@{{ exactDropBytes = [bool]$match }} | ConvertTo-Json -Compress
""")["exactDropBytes"] and {"direction": "initiator-right-to-peer", "exactDropBytes": True},
        "the drag payload at the peer Explorer drop location", seconds=25)


def _cleanup_drag_fixture(binding, tag):
    _service_console(binding, rf"""
$root = {_temp_fixture(tag)}
try {{
    $shell = New-Object -ComObject Shell.Application
    foreach ($win in @($shell.Windows())) {{ if ($win.Document.Folder.Self.Path -eq $root) {{ $win.Quit() }} }}
}} finally {{
    if (Test-Path -LiteralPath $root) {{ Remove-Item -LiteralPath $root -Recurse -Force }}
}}
@{{ cleaned = $true }} | ConvertTo-Json -Compress
""")


_CONN4_DETACHED_PS = r"""
# A real Conn #1 client (kernel-authenticated PID/Session ID), deliberately
# without the file-data sibling lease, asks to enable file reception.
$access = [IO.Pipes.PipeAccessRights]0x12019b
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'MioCube.User.MioCubeHostService', $access,
    [IO.Pipes.PipeOptions]::None, [Security.Principal.TokenImpersonationLevel]::Identification,
    [System.IO.HandleInheritability]::None)
function Write-Mcip($frame) {
    $bytes = [Text.Encoding]::UTF8.GetBytes(($frame | ConvertTo-Json -Compress -Depth 8))
    $writer.Write([byte[]](77,67,73,80,1,0,1,0))
    $writer.Write([uint32]$bytes.Length)
    $writer.Write($bytes)
    $writer.Flush()
}
function Read-Mcip {
    $header = $reader.ReadBytes(8)
    if ([BitConverter]::ToString($header) -ne '4D-43-49-50-01-00-01-00') { throw 'invalid MCIP header' }
    $len = $reader.ReadUInt32()
    if ($len -lt 2 -or $len -gt 262144) { throw 'invalid MCIP length' }
    [Text.Encoding]::UTF8.GetString($reader.ReadBytes([int]$len)) | ConvertFrom-Json
}
try {
    $pipe.Connect(3000)
    $writer = [IO.BinaryWriter]::new($pipe)
    $reader = [IO.BinaryReader]::new($pipe)
    Write-Mcip @{ type='hello'; role='user_companion'; pid=$PID; session_id=1; protocol_version=1 }
    $welcome = Read-Mcip
    if ($welcome.type -eq 'shutdown' -and $welcome.reason -like 'another MioCube companion UI is already attached*') {
        @{ code = 'companion_detaching' } | ConvertTo-Json -Compress
        return
    }
    if ($welcome.type -ne 'welcome' -or $welcome.active_console_session -ne 1) {
        throw "expected a real Session 1 control connection, got $($welcome.type)"
    }
    Write-Mcip @{ request_id=1; request=@{ op='set_files_enabled'; enabled=$true } }
    $response = Read-Mcip
    if ($response.kind -ne 'response' -or $response.request_id -ne 1 -or
        $response.result.code -ne 'NO_INTERACTIVE_COMPANION') { throw 'missing explicit Conn #4 denial' }
    @{ code = $response.result.code; servicePid = $welcome.service_pid } | ConvertTo-Json -Compress
} finally { $pipe.Dispose() }
"""


def _service_files(args, bindings, run_dir, evidence):
    active, names = _service_layout(bindings)
    sender, receiver = active
    identity = _service_console(receiver, """
@{ sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value } | ConvertTo-Json -Compress
""")
    evidence["transfer"] = run_files_scenario(
        sender, receiver, names, run_dir, file_mb=args.file_mb, screenshots=args.screenshots,
        receiver_sid=identity["sid"],
    )
    def restore_companion():
        restored, _ = _service_layout([receiver])
        ui_click(restored[0].target, text="分享文件")

    with _fixture_cleanup() as cleanup:
        cleanup(restore_companion)
        stopped = _service_admin(receiver, _SERVICE_PROCS_PS + f"""
Confirm-MioServiceProcess
$owned = @($companions | Where-Object ProcessId -eq {int(receiver.target.companion_pid)})
if ($owned.Count -ne 1) {{ throw 'validated Session 1 companion is no longer running' }}
$companion = Get-Process -Id $owned[0].ProcessId
$companion.Kill()
if (-not $companion.WaitForExit(3000)) {{ throw 'companion did not exit' }}
@{{ companionPid = $companion.Id; servicePid = $svc.ProcessId }} | ConvertTo-Json -Compress
""")

        def detached():
            result = _service_console(receiver, _CONN4_DETACHED_PS, timeout=10)
            return result if result["code"] == "NO_INTERACTIVE_COMPANION" else None

        denied = _poll_service(detached, "service to release the terminated companion lease", seconds=5)
        if denied["servicePid"] != stopped["servicePid"]:
            raise RuntimeError("service changed while the companion was stopped")
        evidence["detached"] = denied
    evidence["companionRestored"] = True



_CLI_DENIAL_PS = r"""
$snapshot = (Invoke-MioCli @('status')).snapshot
if ($snapshot.host_mode -ne 'windows_service' -or $snapshot.access_tier -ne 'read_only') {
    throw 'expected successful read-only status on the service CLI pipe'
}
$null = Invoke-MioCli @('peers')
# "0" is not an allocated forward handle. Authorization must reject it before
# lookup; even a regression to Operator must not remove a real forward.
$operatorDenial = (Invoke-MioCli @('forward', 'rm', '0') 4).code
$adminDenial = (Invoke-MioCli @('set', '--clear-operator') 4).code
if ($operatorDenial -ne 'permission_denied' -or $adminDenial -ne 'permission_denied') {
    throw 'mutation failed without the permission_denied code'
}
@{ tier = $snapshot.access_tier; denial = $operatorDenial; adminDenial = $adminDenial } | ConvertTo-Json -Compress
"""


def _cli_json(binding: HostBinding, *arguments: str, console: bool = False, timeout: int = 45) -> dict:
    runner = _service_console if console else _service_admin
    argv = ", ".join(map(ps_quote, arguments))
    return runner(binding, _SERVICE_CLI_PS +
                  f"Invoke-MioCli @({argv}) | ConvertTo-Json -Compress -Depth 20", timeout=timeout)


def _set_service_operator(binding: HostBinding, sid: str | None):
    if sid:
        _cli_json(binding, "set", "--operator", sid)
    else:
        _cli_json(binding, "set", "--clear-operator")


_WTS_PROBE_PS = r"""
if (-not ('MioE2eWts' -as [type])) {
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class MioE2eWts {
    [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
    [DllImport("wtsapi32.dll", SetLastError=true)]
    static extern bool WTSQuerySessionInformation(IntPtr server, int session, int info, out IntPtr data, out int bytes);
    [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr data);
    public static bool IsRdp(int session) {
        IntPtr data; int bytes;
        if (!WTSQuerySessionInformation(IntPtr.Zero, session, 16, out data, out bytes)) return false;
        try { return bytes >= 2 && Marshal.ReadInt16(data) == 2; }
        finally { WTSFreeMemory(data); }
    }
}
'@
}
"""


def _service_rdp_denial(binding: HostBinding) -> dict:
    # Select a real logged-on RDP user. The task runs with that user's existing
    # interactive token in that session; handing it a console token would make
    # this test say nothing about the RDP boundary.
    rdp = _service_admin(binding, _WTS_PROBE_PS + r"""
$session = Get-CimInstance Win32_Process -Filter "Name='explorer.exe'" |
    Where-Object { $_.SessionId -ne 1 -and [MioE2eWts]::IsRdp($_.SessionId) } | Select-Object -First 1
if (-not $session) { throw 'log on a non-elevated RDP fixture user on the initiator before cli-localapi' }
$owner = Invoke-CimMethod -InputObject $session -MethodName GetOwner
$sid = (Invoke-CimMethod -InputObject $session -MethodName GetOwnerSid).Sid
@{ id = $session.SessionId; account = "$($owner.Domain)\$($owner.User)"; sid = $sid } | ConvertTo-Json -Compress
""")
    _set_service_operator(binding, rdp["sid"])
    child = (
        f"$installDir = {_service_dir(binding)}\n" + _WTS_PROBE_PS +
        f"""
$session = (Get-Process -Id $PID).SessionId
if ($session -ne {int(rdp['id'])} -or -not [MioE2eWts]::IsRdp($session) -or
    [Security.Principal.WindowsIdentity]::GetCurrent().User.Value -ne {ps_quote(rdp['sid'])}) {{
    throw 'CLI not running with the selected RDP token'
}}
""" + _SERVICE_CLI_PS + _CLI_DENIAL_PS
    )
    return _service_admin(binding, rf"""
$root = Join-Path $env:ProgramData ('MioCube-E2E-RDP-' + [guid]::NewGuid().ToString('N'))
$script = Join-Path $root 'probe.ps1'
$out = Join-Path $root 'out.json'
$taskName = Split-Path -Leaf $root
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')
$task = $null
$null = New-Item -ItemType Directory -Path $root
try {{
    & icacls.exe $root /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' {ps_quote('*' + rdp['sid'] + ':(OI)(CI)M')} | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw 'could not grant the RDP user access to its probe directory' }}
    $body = {ps_quote(child)}
    $wrapped = "try {{ & {{`n$body`n}} | Set-Content -LiteralPath (Join-Path `$PSScriptRoot 'out.json') -Encoding UTF8 }} catch {{ exit 1 }}"
    [IO.File]::WriteAllText($script, $wrapped, [Text.UTF8Encoding]::new($true))
    $def = $scheduler.NewTask(0)
    $def.Principal.UserId = {ps_quote(rdp['account'])}
    $def.Principal.LogonType = 3
    $def.Principal.RunLevel = 0
    $def.Settings.DisallowStartIfOnBatteries = $false
    $def.Settings.StopIfGoingOnBatteries = $false
    $def.Settings.ExecutionTimeLimit = 'PT30S'
    $action = $def.Actions.Create(0)
    $action.Path = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $action.Arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $script + '"'
    $task = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
    $null = $task.RunEx($null, 4, {int(rdp['id'])}, $null)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {{
        Start-Sleep -Milliseconds 100
        if ((Test-Path -LiteralPath $out) -and $task.State -ne 4) {{ break }}
    }} while ($clock.Elapsed.TotalSeconds -lt 20)
    if (-not (Test-Path -LiteralPath $out)) {{ throw 'RDP token did not complete the CLI probe' }}
    $result = Get-Content -LiteralPath $out -Raw | ConvertFrom-Json
    if ($result.denial -ne 'permission_denied' -or $result.adminDenial -ne 'permission_denied') {{
        throw 'missing RDP mutation rejection'
    }}
    @{{ sessionId = {int(rdp['id'])}; tier = $result.tier
       denial = $result.denial; adminDenial = $result.adminDenial }} | ConvertTo-Json -Compress
}} finally {{
    try {{
        if ($task) {{
            if ($task.State -eq 4) {{ $task.Stop(0) }}
            $folder.DeleteTask($taskName, 0)
        }}
    }} finally {{ Remove-Item -LiteralPath $root -Recurse -Force }}
}}
""", timeout=35)


_TCP_PORT_PS = """
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$listener.Start()
try { @{ port = $listener.LocalEndpoint.Port } | ConvertTo-Json -Compress }
finally { $listener.Stop() }
"""


def _cli_foreground_forward(binding: HostBinding, provider: HostBinding, peer: str, source_id: str) -> dict:
    # A disposable allowlisted target is enough for the bind/RAII contract.
    # This probe makes no assertion about forwarding payload throughput.
    target = f"127.0.0.1:{_service_admin(provider, _TCP_PORT_PS)['port']}"
    local = f"127.0.0.1:{_service_console(binding, _TCP_PORT_PS)['port']}"
    acl = _cli_json(provider, "acl", "show")
    rule = next((entry for entry in acl["services"] if entry["service"] == "tcp_forward"), None)
    if rule is None:
        raise RuntimeError("CLI ACL inventory did not include tcp_forward")
    if rule["peer_rules"].get(source_id) is not True:
        raise RuntimeError("grant the initiator tcp_forward on the peer fixture before cli-localapi")

    def listed():
        return any(entry["target"] == target for entry in _cli_json(provider, "serve", "list")["entries"])

    if listed():
        raise RuntimeError(f"fixture target {target} already has a serve ACL")

    def remove_owned_target():
        if listed():
            _cli_json(provider, "serve", "remove", target)

    with _fixture_cleanup() as cleanup:
        cleanup(remove_owned_target)
        _cli_json(provider, "serve", "add", target, "--allow", source_id)
        return _service_console(binding, _SERVICE_CLI_PS + rf"""
function Test-ForwardListed {{
    [bool](@((Invoke-MioCli @('forward', 'ls')).entries |
        Where-Object {{ $_.bind_addr -eq {ps_quote(local)} -and $_.target -eq {ps_quote(target)} }}).Count)
}}
if (Test-ForwardListed) {{ throw 'fixture port was already registered' }}
$proc = Start-Process -FilePath $cli -ArgumentList @('forward', {ps_quote(peer)},
    {ps_quote(local)}, {ps_quote(target)}) -PassThru -WindowStyle Hidden
try {{
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while (-not (Test-ForwardListed)) {{
        if ($proc.HasExited -or $timer.Elapsed.TotalSeconds -gt 12) {{ throw 'foreground forward never listened' }}
        Start-Sleep -Milliseconds 100
    }}
    $port = [int]({ps_quote(local)}.Split(':')[-1])
    $probe = [Net.Sockets.TcpClient]::new()
    try {{ $probe.Connect([Net.IPAddress]::Loopback, $port) }} finally {{ $probe.Dispose() }}
}} finally {{
    if (-not $proc.HasExited) {{ $proc.Kill() }}
    if (-not $proc.WaitForExit(3000)) {{ throw 'foreground client did not exit' }}
}}
$timer.Restart()
while (Test-ForwardListed) {{
    if ($timer.Elapsed.TotalSeconds -gt 5) {{ throw 'forward survived the pipe owner exit' }}
    Start-Sleep -Milliseconds 100
}}
$available = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, $port)
try {{ $available.Start() }} finally {{ $available.Stop() }}
@{{ bound = $true; exitRemovedForward = $true; localPortRebound = $true }} | ConvertTo-Json -Compress
""", timeout=30)


def _service_cli(args, bindings, run_dir, evidence):
    initiator, peer = bindings
    _console_preflight(bindings)
    admin = _service_status(initiator)
    remote = _service_status(peer)
    if admin["access_tier"] != "admin" or remote["access_tier"] != "admin":
        raise RuntimeError("elevated Windows operations tokens are required for the admin and fixture probes")
    if admin["stage"] != "running" or remote["stage"] != "running" or admin["network_id"] != remote["network_id"]:
        raise RuntimeError("CLI acceptance requires two running nodes on the same service fixture network")
    original_operator = admin["operator"]
    console = _service_console(initiator, """
@{ sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value } | ConvertTo-Json -Compress
""")
    with _fixture_cleanup() as cleanup:
        cleanup(_set_service_operator, initiator, original_operator)
        _set_service_operator(initiator, None)
        evidence["nonOperator"] = _service_console(initiator, _SERVICE_CLI_PS + _CLI_DENIAL_PS)
        rdp_error = None
        try:
            evidence["rdp"] = _service_rdp_denial(initiator)
        except Exception as error:
            rdp_error = error
            evidence["rdp"] = {"ok": False, "error": str(error)}
        _set_service_operator(initiator, console["sid"])
        status = _service_status(initiator, console=True)
        if status["access_tier"] != "operator" or status["node_id"] != admin["node_id"]:
            raise RuntimeError("Console Session 1 CLI did not receive the operator tier on the service node")
        evidence["operator"] = {"status": status}
        daily = evidence["operator"]
        peers = _cli_json(initiator, "peers", console=True)["peers"]
        peer_id = remote["node_id"]
        if not any(row["node_id"] == peer_id for row in peers):
            raise RuntimeError("operator peers output omitted the fixture peer")
        daily["peers"] = peers
        daily["ping"] = _cli_json(initiator, "ping", peer_id, "-c", "1", console=True, timeout=30)
        daily["netcheck"] = _cli_json(initiator, "netcheck", console=True, timeout=90)["report"]
        if not daily["netcheck"]["diagnostics_redacted"]:
            raise RuntimeError("operator netcheck did not return a redacted diagnostic report")
        daily["serve"] = _cli_json(initiator, "serve", "list", console=True)["entries"]
        daily["forward"] = _cli_foreground_forward(initiator, peer, peer_id, admin["node_id"])
        denied = _service_console(initiator, _SERVICE_CLI_PS + """
Invoke-MioCli @('admin', 'custody') 4 | ConvertTo-Json -Compress
""")
        if denied["code"] != "permission_denied":
            raise RuntimeError("operator admin command did not return permission_denied")
        evidence["admin"] = {
            "status": admin,
            "custody": _cli_json(initiator, "admin", "custody")["result"],
            "rotation": _cli_json(initiator, "admin", "rotate")["result"],
            "operatorAdminDenied": denied["code"],
        }
        if rdp_error is not None:
            raise RuntimeError(f"RDP authorization: {rdp_error}") from rdp_error


def _execute_service_e2e(args: argparse.Namespace, bindings: list[HostBinding], run_dir: Path) -> int:
    dispatch = {
        "cold-install": _cold_install,
        "desktop-agent": _desktop_agent,
        "collab-conn3": _service_clipboard_and_drag,
        "files-conn4": _service_files,
        "cli-localapi": _service_cli,
    }
    report = {
        "mode": "service",
        "runDir": str(run_dir),
        "initiator": bindings[0].target.name,
        "peer": bindings[1].target.name,
        "scenarios": args.service_scenarios,
        "results": {},
        "ok": False,
    }
    for name in args.service_scenarios:
        started = time.monotonic()
        result = {"scenario": name, "ok": False, "checks": {}}
        try:
            dispatch[name](args, bindings, run_dir, result["checks"])
            result["ok"] = True
        except Exception as error:
            result["error"] = str(error)
            if getattr(error, "__notes__", None):
                result["cleanupErrors"] = error.__notes__
        result["seconds"] = round(time.monotonic() - started, 2)
        (run_dir / f"{name}.json").write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n",
                                              encoding="utf-8")
        report["results"][name] = result
    report["ok"] = all(result["ok"] for result in report["results"].values())
    summary = json.dumps(report, indent=2, ensure_ascii=False)
    (run_dir / "summary.json").write_text(summary + "\n", encoding="utf-8")
    print(summary)
    return 0 if report["ok"] else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", help="named host/profile pair from .artifacts/tools/windows-pairs.json")
    parser.add_argument("--hosts", help="comma-separated two hosts (first=initiator, second=peer)")
    parser.add_argument("--pairs-file", type=Path, default=DEFAULT_PAIRS_FILE, help=argparse.SUPPRESS)
    parser.add_argument(
        "--scenario",
        default="core",
        help="scenarios to run: core (link,clipboard,files,input), all (+stream), or comma-separated list",
    )
    parser.add_argument("--service-mode", action="store_true", help="run Windows service acceptance instead")
    parser.add_argument(
        "--service-scenarios", type=parse_service_scenarios, default="all",
        help="all (live joined pair), cold-install (separate blank-fixture stage), or a comma-separated selection of "
             + ", ".join(LIVE_SERVICE_SCENARIOS),
    )
    parser.add_argument(
        "--service-bundle", type=Path,
        help="prebuilt service bundle directory for cold-install (defaults to the selected build profile)",
    )
    parser.add_argument("--deploy", action="store_true", help="deploy & start both hosts before running scenarios")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--release", action="store_const", const="release", dest="mode")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode")
    parser.set_defaults(mode="release")
    parser.add_argument("--restart", action="store_true", help="stop & start both hosts before running scenarios")
    parser.add_argument("--file-mb", type=int, default=16, help="virtual clipboard file size in MiB (default: 16)")
    parser.add_argument(
        "--link-seconds",
        type=float,
        default=5.0,
        help="seconds to run each link throughput probe before clicking 停止测速 (default: 5.0)",
    )
    parser.add_argument(
        "--smoke",
        action="store_true",
        help="fast routine verification preset (2 MiB payload, 2.0s link probe, no screenshots unless passed)",
    )
    parser.add_argument("--screenshots", action="store_true", help="capture Session-1 window screenshots into run dir")
    parser.add_argument("--reverse", action="store_true", help="swap initiator and peer order")
    parser.add_argument(
        "--link-modes",
        default="channel-1",
        help="comma-separated link throughput modes to benchmark (default: channel-1; valid: channel-1,channel-4,raw-tcp-1,raw-tcp-4)",
    )
    parser.add_argument(
        "--stream-host",
        choices=("initiator", "peer", "both"),
        default="initiator",
        help="which side acts as desktop stream host: initiator, peer, or both (default: initiator)",
    )
    parser.add_argument(
        "--stream-codecs",
        default="h264",
        help="comma-separated codecs to verify in stream scenario (default: h264; valid: h264,hevc,av1)",
    )
    parser.add_argument(
        "--stream-fullscreen",
        action="store_true",
        help="exercise F11 fullscreen entry, Ctrl+Alt+~ control-bar hotkey, and clean windowed restore",
    )
    parser.add_argument(
        "--stream-parsec",
        action="store_true",
        help=(
            "Parsec-style stream acceptance: assert steady D3D11 latency <= 15 ms, hot-switch VSync / resolution / "
            "FPS / bitrate / host display, toggle 隐藏悬浮按钮 + 沉浸热键, and run F11 + Ctrl+Alt+~ (implies "
            "--stream-fullscreen)"
        ),
    )
    parser.add_argument(
        "--stream-audio",
        action="store_true",
        help=(
            "verify live system audio streaming, host speaker auto-mute during 440Hz tone playback, "
            "viewer sound/volume hot-controls, survival across codec switch, and mute restoration on close"
        ),
    )
    parser.add_argument("--wait-direct", type=int, default=25, help="seconds to wait for direct path convergence")
    parser.add_argument("--keep-runs", type=int, default=DEFAULT_KEEP_RUNS, help=argparse.SUPPRESS)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.service_mode and (args.deploy or args.restart):
        parser.error("service deployment is the cold-install scenario; --deploy/--restart are standalone flags")
    if args.smoke:
        if "--file-mb" not in (argv if argv is not None else sys.argv[1:]):
            args.file_mb = 2
        if "--link-seconds" not in (argv if argv is not None else sys.argv[1:]):
            args.link_seconds = 2.0

    if not args.service_mode:
        scenarios = parse_scenarios(args.scenario)
        link_modes = parse_link_modes(args.link_modes)
        raw_argv = argv if argv is not None else sys.argv[1:]
        if args.stream_audio and "--stream-codecs" not in raw_argv:
            stream_codecs = parse_stream_codecs("h264,hevc")
        else:
            stream_codecs = parse_stream_codecs(args.stream_codecs)
    bindings = resolve_bindings(pair=args.pair, hosts=args.hosts, pairs_file=args.pairs_file)
    if len(bindings) != 2:
        parser.error(f"exactly 2 distinct Windows hosts are required, got {len(bindings)} after resolving aliases")
    identities = {
        run_powershell_json(binding.target, r"""
@{ id = (Get-ItemPropertyValue -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Cryptography' -Name MachineGuid) } |
    ConvertTo-Json -Compress
""")["id"].lower()
        for binding in bindings
    }
    if len(identities) != 2:
        parser.error("both targets refer to the same Windows machine")
    if args.reverse:
        bindings = [bindings[1], bindings[0]]
    with ExitStack() as active:
        run_dir = allocate_run_dir(keep=args.keep_runs, active=active)
        if args.service_mode:
            return _execute_service_e2e(args, bindings, run_dir)
        return _execute_e2e(
            args,
            scenarios=scenarios,
            link_modes=link_modes,
            stream_codecs=stream_codecs,
            bindings=bindings,
            run_dir=run_dir,
        )


def _execute_e2e(
    args: argparse.Namespace,
    *,
    scenarios: list[str],
    link_modes: list[str],
    stream_codecs: list[str],
    bindings: list[HostBinding],
    run_dir: Path,
) -> int:
    initiator, peer = bindings[0], bindings[1]

    report: dict = {
        "runDir": str(run_dir),
        "initiator": initiator.target.name,
        "peer": peer.target.name,
        "scenarios": scenarios,
        "linkModes": link_modes,
        "streamHost": args.stream_host,
        "streamCodecs": stream_codecs,
        "streamFullscreen": bool(args.stream_fullscreen or args.stream_parsec),
        "streamParsec": bool(args.stream_parsec),
        "streamAudio": bool(args.stream_audio),
        "results": {},
        "ok": False,
    }

    started = time.monotonic()
    if args.deploy:
        source_binary = resolve_binary(args.mode, None)
        media_dir = ensure_media_runtime(None)
        with tempfile.TemporaryDirectory(prefix="miocube-e2e-strip-") as strip_tmp:
            deploy_bin, src_bytes, dep_bytes, was_stripped = prepare_deploy_binary(
                source_binary, strip=True, stage_dir=Path(strip_tmp)
            )
            expected_sha = sha256_file(deploy_bin)
            with ThreadPoolExecutor(max_workers=2) as pool:
                futs = {
                    b.target.name: pool.submit(deploy_host, b.target, deploy_bin, expected_sha, media_dir, b.install_dir)
                    for b in bindings
                }
                report["deploy"] = {name: fut.result() for name, fut in futs.items()}
            with ThreadPoolExecutor(max_workers=2) as pool:
                sfuts = {
                    b.target.name: pool.submit(start_host, b.target, install_dir=b.install_dir, data_dir=b.data_dir, extra_args=[])
                    for b in bindings
                }
                for name, fut in sfuts.items():
                    report["deploy"][name]["started"] = fut.result()
    elif args.restart:
        with ThreadPoolExecutor(max_workers=2) as pool:
            futs = [pool.submit(stop_host, b.target, b.install_dir) for b in bindings]
            for fut in futs:
                fut.result()
        with ThreadPoolExecutor(max_workers=2) as pool:
            sfuts = {
                b.target.name: pool.submit(start_host, b.target, install_dir=b.install_dir, data_dir=b.data_dir, extra_args=[])
                for b in bindings
            }
            report["restart"] = {name: fut.result() for name, fut in sfuts.items()}

    # Establish run-scoped Session-1 bridges first (parallel across hosts, ~1.8s),
    # then run preDoctor over those already-open bridges (~0.4s) without SSH/PS contention.
    with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
        bridge_futs = {b.target.name: pool.submit(ensure_session1_bridge, b.target) for b in bindings}
        report["sessionBridges"] = {name: fut.result() for name, fut in bridge_futs.items()}
    report["preDoctor"] = run_doctor(bindings, wait_direct=args.wait_direct)
    if not report["preDoctor"]["healthy"]:
        (run_dir / "summary.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 1

    names: dict[str, str] = {}
    missing_name_bindings: list[HostBinding] = []
    for b in bindings:
        cname = (report["preDoctor"].get("hosts", {}).get(b.target.name) or {}).get("computerName")
        if cname:
            names[b.target.name] = str(cname)
        else:
            missing_name_bindings.append(b)
    if missing_name_bindings:
        names.update(_host_computer_names(missing_name_bindings))

    report["computerNames"] = names
    all_ok = True
    for name in scenarios:
        t0 = time.monotonic()
        try:
            if name == "link":
                res = run_link_scenario(
                    initiator,
                    peer,
                    names,
                    run_dir,
                    screenshots=args.screenshots,
                    link_modes=link_modes,
                    link_seconds=args.link_seconds,
                )
            elif name == "clipboard":
                res = run_clipboard_scenario(
                    initiator,
                    peer,
                    names,
                    run_dir,
                    file_mb=args.file_mb,
                    screenshots=args.screenshots,
                )
            elif name == "files":
                res = run_files_scenario(
                    initiator,
                    peer,
                    names,
                    run_dir,
                    file_mb=args.file_mb,
                    screenshots=args.screenshots,
                )
            elif name == "input":
                res = run_input_scenario(initiator, peer, names, run_dir, screenshots=args.screenshots)
            elif args.stream_host == "both":
                runs: list[dict] = []
                directions = [
                    ("initiator", initiator, peer),
                    ("peer", peer, initiator),
                ]
                for role, s_host, s_viewer in directions:
                    rt0 = time.monotonic()
                    try:
                        sub = run_stream_scenario(
                            s_host,
                            s_viewer,
                            names,
                            run_dir,
                            screenshots=args.screenshots,
                            stream_codecs=stream_codecs,
                            stream_fullscreen=args.stream_fullscreen,
                            stream_parsec=args.stream_parsec,
                            stream_audio=args.stream_audio,
                            shot_prefix=f"stream-{role}-host",
                        )
                        sub["role"] = role
                        sub["seconds"] = round(time.monotonic() - rt0, 2)
                        runs.append(sub)
                    except Exception as sub_exc:
                        runs.append(
                            {
                                "ok": False,
                                "role": role,
                                "streamHost": s_host.target.name,
                                "streamViewer": s_viewer.target.name,
                                "seconds": round(time.monotonic() - rt0, 2),
                                "error": str(sub_exc),
                            }
                        )
                res = {
                    "ok": all(bool(r.get("ok")) for r in runs),
                    "mode": "both",
                    "runs": runs,
                }
            else:
                stream_host, stream_viewer = (peer, initiator) if args.stream_host == "peer" else (initiator, peer)
                res = run_stream_scenario(
                    stream_host,
                    stream_viewer,
                    names,
                    run_dir,
                    screenshots=args.screenshots,
                    stream_codecs=stream_codecs,
                    stream_fullscreen=args.stream_fullscreen,
                    stream_parsec=args.stream_parsec,
                    stream_audio=args.stream_audio,
                )
            res["seconds"] = round(time.monotonic() - t0, 2)
            if not res.get("ok", True):
                all_ok = False
            report["results"][name] = res
        except Exception as exc:
            all_ok = False
            report["results"][name] = {
                "ok": False,
                "seconds": round(time.monotonic() - t0, 2),
                "error": str(exc),
                **({"cleanupErrors": exc.__notes__} if getattr(exc, "__notes__", None) else {}),
            }

    report["postDoctor"] = run_doctor(bindings, wait_direct=10)
    report["totalSeconds"] = round(time.monotonic() - started, 2)
    report["ok"] = all_ok and bool(report["postDoctor"]["healthy"])
    (run_dir / "summary.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
