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
import fnmatch
import json
import os
from pathlib import Path, PureWindowsPath
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import uuid

from cargo_cache import ARTIFACTS
from pin_artifact import (
    _ensure_dir_nofollow,
    _hold_slot_fd,
    _open_dir_nofollow,
    _open_lock_nofollow,
    directory_is_active,
    rmtree_dir_fd,
)
from nsh_windows_ops import (
    _service_prefix_ps,
    DEFAULT_PAIRS_FILE,
    DEFAULT_RUNTIME_DIR,
    NATIVE_CLI_UTF8_PS,
    REQUIRED_MEDIA_DLLS,
    HostBinding,
    PsTransportError,
    remaining_time,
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
    service_bundle_files,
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


_PNG_MARKER_PIXELS = ((1, 0), (2, 0), (0, 1), (1, 1), (2, 1), (3, 1), (0, 2), (1, 2))


def build_set_rgba_png_clipboard_ps(marker: str = "0000000000000000") -> str:
    """PowerShell STA script: create a 4x4 RGBA PNG with known corner pixels and place it on the clipboard."""
    pixel_lines = []
    for x, y, r, g, b, a in RGBA_PNG_CORNERS.values():
        pixel_lines.append(
            f"    $bmp.SetPixel({x}, {y}, [System.Drawing.Color]::FromArgb({a}, {r}, {g}, {b}))"
        )
    for (x, y), byte in zip(_PNG_MARKER_PIXELS, bytes.fromhex(marker), strict=True):
        pixel_lines.append(f"    $bmp.SetPixel({x}, {y}, [Drawing.Color]::FromArgb(255, {byte}, 44, 99))")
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
        $marker = ''
        if ($bmp.Width -ge 4 -and $bmp.Height -ge 4) {
            $marker = -join (@(
                $bmp.GetPixel(1,0).R; $bmp.GetPixel(2,0).R; $bmp.GetPixel(0,1).R; $bmp.GetPixel(1,1).R
                $bmp.GetPixel(2,1).R; $bmp.GetPixel(3,1).R; $bmp.GetPixel(0,2).R; $bmp.GetPixel(1,2).R
            ) | ForEach-Object { $_.ToString('x2') })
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
            marker = $marker
        } | ConvertTo-Json -Depth 5 -Compress
    } finally {
        $img.Dispose()
    }
} finally {
    $inMs.Dispose()
}
"""


def verify_rgba_png_result(info: dict, marker: str | None = None) -> bool:
    if not info.get("hasPng") or not info.get("pngMagic"):
        return False
    if int(info.get("width") or 0) != 4 or int(info.get("height") or 0) != 4:
        return False
    if marker is not None and info.get("marker") != marker:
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
    if not meta or not line or not line.startswith("实时观看 · "):
        return False
    media = parse_stream_media_line(line)
    return bool(media and (media["encoder"] or "").lower().startswith(meta["encoderPrefix"])
                and (media["decoder"] or "").lower() == meta["decoder"])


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
    raw_root = Path(runs_root) if runs_root is not None else (ARTIFACTS / "runs")
    if raw_root.is_symlink():
        raise RuntimeError(f"artifact collection must not be a symlink: {raw_root}")
    lock_parent = raw_root.parent if raw_root.name == "runs" else raw_root
    if lock_parent.is_symlink():
        raise RuntimeError(f"artifact store root must not be a symlink: {lock_parent}")
    lock_parent.mkdir(parents=True, exist_ok=True)
    lock_parent_fd = _open_dir_nofollow(lock_parent)
    try:
        runs_fd = _ensure_dir_nofollow(lock_parent_fd, "runs") if raw_root.name == "runs" else os.dup(lock_parent_fd)
        try:
            with _open_lock_nofollow(lock_parent, ".pin.lock") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
                while True:
                    name = f"win-e2e-{stamp}-{uuid.uuid4().hex[:6]}"
                    try:
                        os.mkdir(name, dir_fd=runs_fd)
                        break
                    except FileExistsError:
                        continue
                if active is not None:
                    _hold_slot_fd(runs_fd, name, active)
                others: list[tuple[int, str]] = []
                for entry in os.listdir(runs_fd):
                    if not entry.startswith("win-e2e-") or entry == name:
                        continue
                    try:
                        st = os.stat(entry, dir_fd=runs_fd, follow_symlinks=False)
                    except FileNotFoundError:
                        continue
                    if not stat.S_ISDIR(st.st_mode):
                        continue
                    if directory_is_active(entry, dir_fd=runs_fd):
                        continue
                    others.append((st.st_mtime_ns, entry))
                others.sort(key=lambda item: item[0], reverse=True)
                for _, stale_name in others[max(0, max(1, keep) - 1) :]:
                    try:
                        rmtree_dir_fd(runs_fd, stale_name)
                    except OSError:
                        pass
                return (raw_root / name).resolve()
        finally:
            os.close(runs_fd)
    finally:
        os.close(lock_parent_fd)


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
    _require_product_ui(host_binding)
    out = run_dir / "screenshots" / filename
    ui_screenshot(host_binding.target, out_path=out, window_contains=window_contains)
    return str(out)


def _parallel_two(fn1, fn2):
    with ThreadPoolExecutor(max_workers=2) as pool:
        f1 = pool.submit(fn1)
        f2 = pool.submit(fn2)
        return f1.result(), f2.result()


def _poll_result(check, *, timeout: float, interval: float = 0.2):
    deadline = time.monotonic() + timeout
    last_error = None
    while budget := remaining_time(deadline):
        try:
            result = check(budget)
        except (PsTransportError, subprocess.TimeoutExpired) as error:
            last_error = error
        else:
            if result and remaining_time(deadline):
                return result, None
        time.sleep(min(interval, remaining_time(deadline)))
    return None, last_error


def _poll_ui(target, predicate, *, timeout: float = 12.0, interval: float = 0.12) -> tuple[bool, dict]:
    last: dict = {}

    def observe(budget):
        nonlocal last
        last = ui_dump(target, timeout=budget)
        return predicate(last)

    found, _ = _poll_result(observe, timeout=timeout, interval=interval)
    return bool(found), last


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


def _find_anchor(dump: dict, computer_name: str) -> str | None:
    # Never use a diagnostic, a prefix match or the first of two same-name peers.
    pattern = re.compile(re.escape(computer_name) + r"(?: · [\w-]{12})?", re.IGNORECASE)
    matches = [t for t in dump.get("texts", [])
               if not t.startswith(("链路：", "服务：", "最近错误：")) and pattern.fullmatch(t)]
    return matches[0] if len(matches) == 1 else None


def _read_clipboard_text(binding: HostBinding, *, timeout: float = 30) -> str:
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
    res = exec_ps_on_host(binding.target, ps, session1=True, sta=True, timeout=timeout, read_only=True)
    return str(parse_exec_ps_json(res, binding.target.name).get("text") or "")


def _link_row(dump, peer_name):
    anchor = _find_anchor(dump, peer_name)
    if not anchor:
        return []
    texts = dump["texts"]
    start = texts.index(anchor) + 1
    # Each member has one Ping control, including when a probe is running.
    pings = [i for i in range(start, len(texts)) if texts[i] in ("Ping", "停止 Ping")]
    if not pings:
        return []
    return texts[start:pings[1] if len(pings) > 1 else len(texts)]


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
    with _fixture_cleanup() as cleanup:
        _prepare_product_ui(initiator, cleanup)
        _open_peer_action(initiator, peer_name, "连接与权限")
        dump = _open_fixture_tab(initiator, "链路信息", peer_name=peer_name)
        return _probe_link(initiator, peer_name, dump, run_dir, screenshots, modes, link_seconds)


def _probe_link(initiator, peer_name, dump, run_dir, screenshots, modes, link_seconds):
    anchor = _find_anchor(dump, peer_name)

    def click(label):
        ui_click(initiator.target, text=label, after_text=anchor, after_exact=True)

    def wait_for(label):
        return _wait_ui(initiator, lambda d: label in _link_row(d, peer_name), f"{peer_name}: {label}")

    # Never stop an unrelated member's active probe.
    if "停止 Ping" in _link_row(dump, peer_name):
        click("停止 Ping")
        dump = wait_for("Ping")
    if "停止测速" in _link_row(dump, peer_name):
        click("停止测速")
        wait_for(LINK_MODE_BUTTONS[modes[0]])

    # 1. Live Ping verification
    click("Ping")
    ping_line = None
    shot_ping = None
    try:
        time.sleep(0.15)
        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline:
            d = ui_dump(initiator.target)
            row = _link_row(d, peer_name)
            hits = [t for t in row if "Ping #" in t and "成功" in t and "停止 Ping" in row]
            if hits:
                ping_line = hits[0]
                break
            time.sleep(0.15)
        shot_ping = _maybe_shot(screenshots, initiator, run_dir, "link-ping.png")
    finally:
        click("停止 Ping")
        wait_for("Ping")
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

        wait_for(button_label)
        click(button_label)
        shot_probe = None
        try:
            wait_for("停止测速")
            if screenshots:
                time.sleep(max(0.6, probe_duration - 0.5))
                shot_name = "link-throughput.png" if len(modes) == 1 else f"link-throughput-{mode}.png"
                shot_probe = _maybe_shot(True, initiator, run_dir, shot_name)
            else:
                time.sleep(probe_duration)
        finally:
            click("停止测速")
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



class FixtureCleanupError(RuntimeError):
    pass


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
                raise FixtureCleanupError("fixture cleanup failed: " + "; ".join(map(str, errors)))


_WORKBENCH = {"设备", "跨屏", "网络", "设置"}
_REMOVED_NAV = {"文件传输", "桌面串流", "链路信息"}
_DEBUG_BUTTONS = {"实时诊断", "复制诊断摘要"}
_DEBUG_SWITCH = "开发者诊断（Debug）开关"
_DEVICE_SEARCH = "搜索设备名称或节点 ID"
_STREAM_MASTER = ("允许远程串流本机 · 已关闭", "允许远程串流本机 · 已开启")


def _buttons(dump):
    return {c["name"] for c in dump.get("controls", []) if c["controlType"] == "Button"}


def _wait_ui(binding, predicate, description, *, timeout=15):
    found, dump = _poll_ui(binding.target, predicate, timeout=timeout)
    if not found:
        raise RuntimeError(f"[{binding.target.name}] timed out waiting for {description}")
    return dump


def _click_nav(binding, label):
    _wait_ui(binding, lambda d: label in _buttons(d), label)
    ui_click(binding.target, text=label)


def _open_root(binding, root, entry):
    _click_nav(binding, root)
    back = {"设备": "← 返回全部设备", "设置": "← 返回设置"}.get(root)

    def ready(d):
        buttons = _buttons(d)
        return (entry in buttons or (root == "设备" and _DEVICE_SEARCH in d["texts"])
                or (entry == "开发者选项" and _DEBUG_SWITCH in d["texts"]))

    dump = _wait_ui(binding, lambda d: ready(d) or back in _buttons(d), entry)
    if not ready(dump):
        ui_click(binding.target, text=back)
        dump = _wait_ui(binding, ready, entry)
    if root == "设备" and _DEVICE_SEARCH in dump["texts"]:
        # Clear only the device filter. Do not send keystrokes to a foreground viewer.
        _service_console(binding, build_ui_helpers_ps() + f"""
$w = Get-MioCubeMainWindow -NoActivate
$edit = @(Walk-UiElements $w.Root | Where-Object {{
    $_.ControlType -eq 'Edit' -and $_.Name -ceq {ps_quote(_DEVICE_SEARCH)}
}})
if ($edit.Count -eq 1) {{
    $value = $null
    if ($edit[0].Element.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$value) -and
        $value.Current.Value) {{ $value.SetValue('') }}
}}
@{{ ok = $true }} | ConvertTo-Json -Compress
""")
    return dump


def _debug_state(dump):
    # A missing window, a partial tree and a half-mounted strip are not Debug OFF.
    buttons = _buttons(dump)
    if not _WORKBENCH <= buttons:
        return None
    if legacy := buttons & _REMOVED_NAV:
        raise RuntimeError(f"obsolete MioCube sidebar buttons: {sorted(legacy)}")
    present = buttons & _DEBUG_BUTTONS
    if present == _DEBUG_BUTTONS:
        return True
    if not present:
        return False
    return None


def _workbench(binding):
    return _wait_ui(binding, lambda d: _debug_state(d) is not None, "v3 workbench and Debug state")


def _require_product_ui(binding):
    if _debug_state(_workbench(binding)):
        raise RuntimeError(f"[{binding.target.name}] developer diagnostics visible in product UI")


def _toggle_debug_switch(binding, enabled):
    # Prefer the provider's state. For a Switch without TogglePattern, ui_click
    # additionally verifies the window and hit point before a physical click.
    result = _service_console(binding, build_ui_helpers_ps() + f"""
$w = Get-MioCubeMainWindow -NoActivate
$switches = @(Walk-UiElements $w.Root | Where-Object {{ $_.Name -ceq {ps_quote(_DEBUG_SWITCH)} }})
if ($switches.Count -ne 1) {{ throw 'expected one developer diagnostics switch' }}
$el = $switches[0].Element
$pattern = $null
$toggle = $el.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)
if ($toggle) {{
    $state = $pattern.Current.ToggleState
    if ($state -eq 'Indeterminate') {{ throw 'indeterminate developer diagnostics switch' }}
    if (($state -eq 'On') -ne {"$true" if enabled else "$false"}) {{ $pattern.Toggle() }}
}} elseif ($el.Current.IsOffscreen -or $el.Current.BoundingRectangle.IsEmpty) {{
    throw 'developer diagnostics switch is not visible'
}}
@{{ handled = $toggle }} | ConvertTo-Json -Compress
""")
    if not result["handled"]:
        ui_click(binding.target, text=_DEBUG_SWITCH)


def _set_debug(binding, enabled):
    if _debug_state(_workbench(binding)) == enabled:
        return
    page = _open_root(binding, "设置", "开发者选项")
    if _DEBUG_SWITCH not in page["texts"]:
        ui_click(binding.target, text="开发者选项")
    page = _wait_ui(binding, lambda d: _DEBUG_SWITCH in d["texts"] and _debug_state(d) is not None,
                    _DEBUG_SWITCH)
    if _debug_state(page) == enabled:
        return
    try:
        _toggle_debug_switch(binding, enabled)
    except (PsTransportError, subprocess.TimeoutExpired):
        # The click may have landed. Re-read the current window, never replay.
        if not _poll_ui(binding.target, lambda d: _debug_state(d) == enabled, timeout=15)[0]:
            raise
        return
    _wait_ui(binding, lambda d: _debug_state(d) == enabled, f"developer Debug={enabled}")


def _prepare_product_ui(binding, cleanup, *, diagnostics=False):
    original = _debug_state(_workbench(binding))
    if original or diagnostics:
        # Register before business changes. Restoration re-reads the live PID
        # and is a no-op if we already returned to the original state.
        cleanup(_set_debug, binding, original)
    if original:
        _set_debug(binding, False)


def _stream_panel_ready(dump):
    texts = dump["texts"]
    return "被控端" in texts and "观看端" in texts and any(label in texts for label in _STREAM_MASTER)


def _open_fixture_tab(binding, tab, *, peer_name=None):
    # Legacy fixture keys describe intent only. Never invoke a page title.
    if tab in ("文件传输", "桌面串流"):
        _open_root(binding, "设备", "管理服务 ›")
        _click_nav(binding, "管理服务 ›")
        if tab == "桌面串流":
            _click_nav(binding, "观看与串流设置")
            return _wait_ui(binding, _stream_panel_ready, "stream host and viewer controls")
        _click_nav(binding, "全部传输任务")
        return _wait_ui(binding, lambda d: "传输记录" in d["texts"] and
                        any(t in d["texts"] for t in ("开启文件接收", "关闭文件接收")), "all transfers")
    if tab in ("键鼠共享", "剪贴板"):
        _click_nav(binding, "跨屏")
        _click_nav(binding, tab)
        service = "剪贴板接力" if tab == "剪贴板" else tab
        return _wait_ui(binding, lambda d: any(prefix + service in d["texts"] for prefix in ("开启", "关闭")),
                        service)
    if tab == "链路信息" and peer_name:
        _open_root(binding, "设置", "链路与测速")
        ui_click(binding.target, text="链路与测速")
        return _wait_ui(binding, lambda d: _link_row(d, peer_name), f"Ping for {peer_name}")
    if tab == "诊断与身份":
        _open_root(binding, "设置", tab)
        ui_click(binding.target, text="诊断与身份")
        return _wait_ui(binding, lambda d: "诊断与日志" in d["texts"] and
                        "复制脱敏诊断摘要" in _buttons(d), "diagnostic summary")
    raise ValueError(f"unknown or incomplete v3 fixture route {tab!r}")


def _open_peer_action(binding, peer_name, action):
    if action not in ("文件", "连接与权限", "看桌面"):
        raise ValueError(f"unknown device action {action!r}")
    _open_root(binding, "设备", "详情 ›")

    def ready(d):
        anchor = _find_anchor(d, peer_name)
        return anchor and "详情 ›" in d["texts"][d["texts"].index(anchor) + 1:]

    cards = _wait_ui(binding, ready, f"device card for {peer_name}")
    ui_click(binding.target, text="详情 ›", after_text=_find_anchor(cards, peer_name), after_exact=True)
    # 看桌面 can also appear on every card. Wait for detail navigation
    # before allowing it to match, even on a slow UI refresh.
    _wait_ui(binding, lambda d: {"连接与权限", action} <= _buttons(d) and "详情 ›" not in _buttons(d),
             f"{peer_name} detail: {action}")
    ui_click(binding.target, text=action)
    if action == "文件":
        return _wait_ui(binding, lambda d: any(t.casefold() == f"文件 · {peer_name}".casefold()
                                               for t in d["texts"]), f"Files for {peer_name}")
    if action == "连接与权限":
        return _wait_ui(binding, lambda d: "刷新权限" in _buttons(d), "peer permissions")
    return _wait_ui(binding, _stream_panel_ready, "peer viewer controls")


def _click_fixture_setting(binding, tab, current, expected, *, restore=False):
    if restore:
        _open_fixture_tab(binding, tab)
        found, dump = _poll_ui(binding.target, lambda d: any(
            t in d.get("texts", []) for t in (current, expected)), timeout=15)
        if expected in dump.get("texts", []):
            return
        if not found:
            raise RuntimeError(f"[{binding.target.name}] cannot restore {expected!r}: setting not found")
    try:
        ui_click(binding.target, text=current)
    except (PsTransportError, subprocess.TimeoutExpired):
        # A transport error may occur after the setting changed. Check state
        # without sending another click that could undo the desired setting.
        ok, _ = _poll_ui(binding.target, lambda d: expected in d.get("texts", []), timeout=15)
        if not ok:
            raise
        return
    ok, _ = _poll_ui(binding.target, lambda d: expected in d.get("texts", []), timeout=15)
    if not ok:
        raise RuntimeError(f"[{binding.target.name}] expected setting control {expected!r}")


def _enable_fixture_setting(binding, tab, enable, disable, cleanup) -> tuple[bool, dict]:
    dump = _open_fixture_tab(binding, tab)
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


def _prep_clipboard_host(binding: HostBinding, cleanup, *, peer_name: str) -> bool:
    clipboard, dump = _enable_fixture_setting(binding, "剪贴板", "开启剪贴板接力", "关闭剪贴板接力", cleanup)
    texts = dump.get("texts", [])
    allow = find_peer_action_button(texts, "允许 ", peer_name, strict=binding.target.service_pid is not None)
    if allow:
        revoke = "禁止 " + allow[len("允许 "):]
        cleanup(_click_fixture_setting, binding, "剪贴板", revoke, allow, restore=True)
        _click_fixture_setting(binding, "剪贴板", allow, revoke)
    return clipboard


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
        for binding in (initiator, peer):
            _prepare_product_ui(binding, cleanup)
        return _run_clipboard_scenario(initiator, peer, names, run_dir, file_mb, screenshots, cleanup)


_CLIP_PASTE_PS = r"""
Add-Type -AssemblyName System.Windows.Forms
if (-not ('MioClipPaste' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;

public static class MioClipPaste {
    [DllImport("ole32.dll")]
    public static extern int OleInitialize(IntPtr pvReserved);
    [DllImport("ole32.dll")]
    static extern void OleUninitialize();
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

    [DllImport("kernel32.dll")]
    public static extern UIntPtr GlobalSize(IntPtr hMem);
    [DllImport("user32.dll")]
    public static extern uint GetClipboardSequenceNumber();
    [DllImport("user32.dll", SetLastError=true)]
    static extern bool OpenClipboard(IntPtr hwnd);
    [DllImport("user32.dll", SetLastError=true)]
    static extern bool EmptyClipboard();
    [DllImport("user32.dll")]
    static extern bool CloseClipboard();

    static void EnsureOle() {
        // PowerShell -Sta initializes COM, but OleGetClipboard also needs OLE.
        int hr = OleInitialize(IntPtr.Zero);
        if (hr < 0) throw new COMException("OleInitialize failed", hr);
    }

    public static bool ClearIfUnchanged(uint sequence) {
        for (int i = 0; i < 10; i++) {
            if (OpenClipboard(IntPtr.Zero)) {
                try {
                    if (GetClipboardSequenceNumber() != sequence) return false;
                    if (!EmptyClipboard()) throw new System.ComponentModel.Win32Exception();
                    return true;
                } finally { CloseClipboard(); }
            }
            System.Threading.Thread.Sleep(60);
        }
        throw new System.ComponentModel.Win32Exception();
    }

    [ComImport, Guid("3D8B0590-F691-11d2-8EA9-006097DF5BD4"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface IDataObjectAsyncCapability {
        [PreserveSig] int SetAsyncMode([MarshalAs(UnmanagedType.Bool)] bool fDoOpAsync);
        [PreserveSig] int GetAsyncMode([MarshalAs(UnmanagedType.Bool)] out bool pfIsOpAsync);
        [PreserveSig] int StartOperation(IBindCtx pbcReserved);
        [PreserveSig] int InOperation([MarshalAs(UnmanagedType.Bool)] out bool pfInAsyncOp);
        [PreserveSig] int EndOperation(int hResult, IBindCtx pbcReserved, uint dwEffects);
    }

    static bool ReadDescriptor(IDataObject data, out string name, out long size) {
        name = null;
        size = -1;
        var format = new FORMATETC {
            cfFormat = unchecked((short)RegisterClipboardFormat("FileGroupDescriptorW")),
            ptd = IntPtr.Zero, dwAspect = DVASPECT.DVASPECT_CONTENT, lindex = -1, tymed = TYMED.TYMED_HGLOBAL
        };
        if (data.QueryGetData(ref format) != 0) return false;
        STGMEDIUM medium;
        data.GetData(ref format, out medium);
        try {
            if (medium.tymed != TYMED.TYMED_HGLOBAL || GlobalSize(medium.unionmember).ToUInt64() < 596) return false;
            IntPtr ptr = GlobalLock(medium.unionmember);
            if (ptr == IntPtr.Zero) throw new InvalidOperationException("cannot lock FileGroupDescriptorW");
            try {
                if (Marshal.ReadInt32(ptr, 0) != 1 || (Marshal.ReadInt32(ptr, 4) & 0x40) == 0) return false;
                name = Marshal.PtrToStringUni(IntPtr.Add(ptr, 4 + 72), 260).Split('\0')[0];
                size = ((long)(uint)Marshal.ReadInt32(ptr, 4 + 64) << 32) | (uint)Marshal.ReadInt32(ptr, 4 + 68);
                return true;
            } finally { GlobalUnlock(medium.unionmember); }
        } finally { ReleaseStgMedium(ref medium); }
    }

    public static bool HasDescriptor(string expectedName, long expectedSize) {
        EnsureOle();
        IDataObject data = null;
        try {
            int hr = OleGetClipboard(out data);
            if (hr != 0 || data == null) throw new COMException("OleGetClipboard failed", hr);
            string name;
            long size;
            return ReadDescriptor(data, out name, out size) &&
                name == expectedName && (expectedSize < 0 || size == expectedSize);
        } finally {
            try { if (data != null) Marshal.ReleaseComObject(data); }
            finally { OleUninitialize(); }
        }
    }

    public static string PasteFirstFile(string destPath, string expectedName, long expectedSize, out long copiedBytes, out string[] spoolSeen) {
        EnsureOle();
        copiedBytes = 0;
        IDataObject dataObj = null;
        IDataObjectAsyncCapability asyncCap = null;
        bool startedAsync = false;
        int opHr = 0;
        try {
            int hr = OleGetClipboard(out dataObj);
            if (hr != 0 || dataObj == null) throw new COMException("OleGetClipboard failed", hr);
            asyncCap = dataObj as IDataObjectAsyncCapability;
            if (asyncCap == null)
                throw new InvalidOperationException("virtual clipboard data object does not support IDataObjectAsyncCapability");
            string fileName;
            long fileSize;
            if (!ReadDescriptor(dataObj, out fileName, out fileSize) ||
                fileName != expectedName || fileSize != expectedSize)
                throw new InvalidOperationException("virtual clipboard descriptor changed before FileContents");
            int shr = asyncCap.StartOperation(null);
            if (shr != 0) throw new COMException("StartOperation failed", shr);
            startedAsync = true;
            var spools = new System.Collections.Generic.HashSet<string>(StringComparer.OrdinalIgnoreCase);
            short cfCont = unchecked((short)RegisterClipboardFormat("FileContents"));
            var fmtCont = new FORMATETC {
                cfFormat = cfCont, ptd = IntPtr.Zero, dwAspect = DVASPECT.DVASPECT_CONTENT, lindex = 0, tymed = TYMED.TYMED_ISTREAM
            };
            STGMEDIUM medCont;
            dataObj.GetData(ref fmtCont, out medCont);
            try {
                var srcStream = (IStream)Marshal.GetObjectForIUnknown(medCont.unionmember);
                IStream dstStream = null;
                try {
                const uint STGM_CREATE = 0x1000;
                const uint STGM_WRITE = 0x1;
                const uint STGM_SHARE_DENY_NONE = 0x40;
                int chr = SHCreateStreamOnFileEx(destPath, STGM_CREATE | STGM_WRITE | STGM_SHARE_DENY_NONE, 0x80, true, null, out dstStream);
                if (chr != 0) throw new COMException("SHCreateStreamOnFileEx failed", chr);
                    var tempDir = Path.GetTempPath();
                    var readPtr = Marshal.AllocCoTaskMem(8);
                    var writePtr = Marshal.AllocCoTaskMem(8);
                    try {
                        const long step = 1024 * 1024;
                        while (true) {
                            srcStream.CopyTo(dstStream, step, readPtr, writePtr);
                            long r = Marshal.ReadInt64(readPtr);
                            long w = Marshal.ReadInt64(writePtr);
                            if (r != w || copiedBytes + w > expectedSize)
                                throw new IOException("virtual file exceeded its declared size or write was partial");
                            copiedBytes += w;
                            foreach (var f in Directory.GetFiles(tempDir, "MioCube-Clipboard-*.tmp")) {
                                spools.Add(Path.GetFileName(f));
                            }
                            if (r == 0) break;
                        }
                    } finally {
                        Marshal.FreeCoTaskMem(readPtr);
                        Marshal.FreeCoTaskMem(writePtr);
                    }
                    if (copiedBytes != expectedSize) throw new EndOfStreamException("virtual file was truncated");
                    dstStream.Commit(0);
                } finally {
                    try { if (dstStream != null) Marshal.ReleaseComObject(dstStream); }
                    finally { Marshal.ReleaseComObject(srcStream); }
                }
            } finally {
                ReleaseStgMedium(ref medCont);
            }
            spoolSeen = new string[spools.Count];
            spools.CopyTo(spoolSeen);
            return fileName;
        } catch (Exception ex) {
            opHr = Marshal.GetHRForException(ex);
            throw;
        } finally {
            try {
                if (startedAsync) {
                    int endHr = asyncCap.EndOperation(opHr, null, opHr == 0 ? 1u : 0u);
                    if (endHr != 0 && opHr == 0) throw new COMException("EndOperation failed", endHr);
                }
            } finally {
                try { if (dataObj != null) Marshal.ReleaseComObject(dataObj); }
                finally { OleUninitialize(); }
            }
        }
    }
}
"@ -ErrorAction Stop
}
"""


def _set_fixture_clipboard_text(binding, text):
    return _service_console(binding, f"""
Add-Type -AssemblyName System.Windows.Forms
$txt = {ps_quote(text)}
for ($i = 0; $i -lt 10; $i++) {{
    try {{
        [Windows.Forms.Clipboard]::SetText($txt)
        @{{ ok = $true }} | ConvertTo-Json -Compress
        return
    }} catch [Runtime.InteropServices.ExternalException] {{
        if ($i -eq 9) {{ throw }}
        Start-Sleep -Milliseconds 120
    }}
}}
""")


def _clipboard_denial_window(binding, secret, *, seconds=10):
    result = _service_console(binding, rf"""
Add-Type -AssemblyName System.Windows.Forms
$secret = {ps_quote(secret)}
$clock = [Diagnostics.Stopwatch]::StartNew()
$samples = 0
do {{
    if ([Windows.Forms.Clipboard]::ContainsText() -and [Windows.Forms.Clipboard]::GetText().Contains($secret)) {{
        throw 'clipboard relayed the test marker while permission was revoked'
    }}
    $samples++
    Start-Sleep -Milliseconds 120
}} while ($clock.Elapsed.TotalSeconds -lt {seconds})
@{{ samples = $samples; seconds = $clock.Elapsed.TotalSeconds }} | ConvertTo-Json -Compress
""", timeout=seconds + 15)
    return result


def _cleanup_fixture_clipboard(binding, marker, filename, tag):
    body = _CLIP_PASTE_PS + rf"""
Add-Type -AssemblyName System.Drawing
$marker = {ps_quote(marker)}
$filename = {ps_quote(filename)}
for ($try = 0; $try -lt 3; $try++) {{
$sequence = [MioClipPaste]::GetClipboardSequenceNumber()
$owns = [Windows.Forms.Clipboard]::ContainsText() -and [Windows.Forms.Clipboard]::GetText().Contains($marker)
if (-not $owns -and [Windows.Forms.Clipboard]::ContainsFileDropList()) {{
    $owns = @([Windows.Forms.Clipboard]::GetFileDropList() |
        Where-Object {{ [IO.Path]::GetFileName($_) -ceq $filename }}).Count -eq 1
}}
if (-not $owns -and [Windows.Forms.Clipboard]::ContainsData('FileGroupDescriptorW')) {{
    $owns = [MioClipPaste]::HasDescriptor($filename, -1)
}}
if (-not $owns -and [Windows.Forms.Clipboard]::ContainsData('PNG')) {{
    $png = & {{
{build_read_png_clipboard_ps()}
    }} | ConvertFrom-Json
    $owns = $png.marker -ceq $marker
}}
if ([MioClipPaste]::GetClipboardSequenceNumber() -ne $sequence) {{ continue }}
if (-not $owns -or [MioClipPaste]::ClearIfUnchanged($sequence)) {{
    @{{ cleared = $owns }} | ConvertTo-Json -Compress
    return
}}
}}
throw 'clipboard did not settle; its fixture backing file was retained'

"""
    # Only delete the offer's backing file once the clipboard no longer holds
    # our offer. Clearing is conditional on both exact fixture content and the
    # sequence still matching while the Win32 clipboard lock is held.
    _service_console(binding, body)
    _remove_fixture_path(binding, _temp_fixture(tag), recurse=True)


def _run_clipboard_scenario(initiator, peer, names, run_dir, file_mb, screenshots, cleanup) -> dict:
    peer_name = names[peer.target.name]
    init_clipboard = _prep_clipboard_host(initiator, cleanup, peer_name=peer_name)
    peer_clipboard = _prep_clipboard_host(peer, cleanup, peer_name=names[initiator.target.name])

    marker = uuid.uuid4().hex[:16]
    tag = f"miocube-e2e-clip-{marker}"
    virtual_name = f"miocube-{marker}.bin"
    cleanup(_cleanup_fixture_clipboard, initiator, marker, virtual_name, tag)
    cleanup(_cleanup_fixture_clipboard, peer, marker, virtual_name, tag + "-dst")

    nonce = f"miocube-e2e-text-{marker}"
    _set_fixture_clipboard_text(initiator, nonce)
    _poll_service(lambda budget: _read_clipboard_text(peer, timeout=budget) == nonce,
                  "the fresh clipboard text", seconds=20)

    # 2. 4x4 RGBA PNG image relay (verifying lossless corners including non-255 alpha)
    png_src = parse_exec_ps_json(
        exec_ps_on_host(initiator.target, build_set_rgba_png_clipboard_ps(marker), session1=True, sta=True, timeout=30),
        initiator.target.name,
    )
    def receive_png(budget):
        png = parse_exec_ps_json(exec_ps_on_host(
            peer.target, build_read_png_clipboard_ps(), session1=True, sta=True, timeout=budget, read_only=True,
        ), peer.target.name)
        return png if verify_rgba_png_result(png, marker) and png["sha256"] == png_src["sha256"] else None

    png_recv = _poll_service(receive_png, "the fresh lossless RGBA PNG relay", seconds=20)

    # 3. HTML (CF_HTML) + plain text relay
    html_token = f"miocube-e2e-html-{marker}"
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
    def receive_html(budget):
        received = parse_exec_ps_json(exec_ps_on_host(
            peer.target, build_read_html_clipboard_ps(), session1=True, sta=True, timeout=budget, read_only=True,
        ), peer.target.name)
        return received.get("hasHtml") and html_fragment in str(received.get("html") or "") and (
            received.get("plain") == html_plain
        )

    _poll_service(receive_html, "the fresh CF_HTML and plain text relay", seconds=20)

    # The peer reads the virtual file body from the initiator under Files access.
    init_files, _ = _enable_fixture_setting(initiator, "文件传输", "开启文件接收", "关闭文件接收", cleanup)
    _allow_fixture_files_sender(initiator, peer_name, cleanup)
    peer_files, _ = _enable_fixture_setting(peer, "文件传输", "开启文件接收", "关闭文件接收", cleanup)
    for binding in (initiator, peer):
        _open_fixture_tab(binding, "剪贴板")

    # 4. Zero-spool virtual file paste (`CF_HDROP` -> `OleGetClipboard` + `IStream::CopyTo`)
    size_bytes = max(1, int(file_mb)) * 1024 * 1024
    prep_file_ps = f"""
Add-Type -AssemblyName System.Windows.Forms
$dir = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag)})
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$filePath = Join-Path $dir {ps_quote(virtual_name)}
$size = [int64]{size_bytes}
$rng = New-Object System.Random(20261206)
$buf = New-Object byte[] (1024 * 1024)
$fs = [IO.File]::Create($filePath)
try {{
    $header = [Text.Encoding]::ASCII.GetBytes({ps_quote(marker)})
    $fs.Write($header, 0, $header.Length)
    $rem = $size - $header.Length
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

    paste_ps = _CLIP_PASTE_PS + rf"""
$expectedName = {ps_quote(virtual_name)}
$expectedSize = [long]{size_bytes}
$deadline = [Diagnostics.Stopwatch]::StartNew()
$ready = $false
while ($deadline.Elapsed.TotalSeconds -lt 20) {{
    if ([MioClipPaste]::HasDescriptor($expectedName, $expectedSize)) {{
        $ready = $true
        break
    }}
    Start-Sleep -Milliseconds 300
}}
if (-not $ready) {{ throw 'expected run-specific FileGroupDescriptorW did not arrive within 20s' }}

$dstDir = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag + '-dst')})
New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
$dstPath = Join-Path $dstDir $expectedName
$sw = [Diagnostics.Stopwatch]::StartNew()
[long]$copied = 0
[string[]]$spools = @()
$entryName = [MioClipPaste]::PasteFirstFile($dstPath, $expectedName, $expectedSize, [ref]$copied, [ref]$spools)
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
        exec_ps_on_host(peer.target, paste_ps, session1=True, sta=True, use_bridge=False,
                        timeout=max(90, int(file_mb) * 2 + 45)),
        peer.target.name,
    )

    if paste_info["entryName"] != virtual_name or paste_info["copiedBytes"] != size_bytes:
        raise RuntimeError(f"virtual clipboard file did not match the offered descriptor: {paste_info}")
    if paste_info["sha256"] != src_info["sha256"]:
        raise RuntimeError(f"clipboard file SHA-256 mismatch: {paste_info['sha256']} != {src_info['sha256']}")
    if paste_info.get("spoolsDuringPaste") or paste_info.get("spoolsAfterPaste"):
        raise RuntimeError(
            f"unexpected temp spool file during sequential clipboard paste: "
            f"during={paste_info.get('spoolsDuringPaste')}, after={paste_info.get('spoolsAfterPaste')}"
        )

    # 5. Revocation stop-leak check (`禁止 <peer>` -> secret not relayed -> re-allow `允许 <peer>`)
    strict = initiator.target.service_pid is not None
    revoke_dump = ui_dump(initiator.target)
    revoke_btn = find_peer_action_button(revoke_dump.get("texts") or [], "禁止 ", peer_name, strict=strict)
    if not revoke_btn:
        raise RuntimeError(
            f"clipboard peer revoke button '禁止 <{peer_name}>' not found on {initiator.target.name}"
        )

    revoked_secret = f"miocube-e2e-revoked-{marker}"
    allow_btn = "允许 " + revoke_btn[len("禁止 "):]
    with _fixture_cleanup() as restore:
        restore(_click_fixture_setting, initiator, "剪贴板", allow_btn, revoke_btn, restore=True)
        _click_fixture_setting(initiator, "剪贴板", revoke_btn, allow_btn)
        _set_fixture_clipboard_text(initiator, revoked_secret)
        denial_window = _clipboard_denial_window(peer, revoked_secret)

    reallowed = f"miocube-e2e-reallowed-{marker}"
    _set_fixture_clipboard_text(initiator, reallowed)
    _poll_service(lambda budget: _read_clipboard_text(peer, timeout=budget) == reallowed,
                  "a new clipboard relay after re-allow", seconds=20)
    shot_init, shot_peer = _maybe_shots_pair(
        screenshots, initiator, "clipboard-initiator.png", peer, "clipboard-peer.png", run_dir
    )

    return {
        "ok": True,
        "toggledOn": {
            initiator.target.name: {"clipboard": init_clipboard, "files": init_files},
            peer.target.name: {"clipboard": peer_clipboard, "files": peer_files},
        },
        "textRelay": {"nonce": nonce, "matched": True},
        "rgbaPngRelay": {
            "width": png_recv.get("width"),
            "height": png_recv.get("height"),
            "bytes": png_recv.get("bytes"),
            "cornersMatched": True,
            "marker": marker,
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
            "descriptorName": virtual_name,
            "mbPerSec": paste_info["mbPerSec"],
            "shaMatch": True,
            "sha256": paste_info["sha256"],
            "spoolsDuringPaste": paste_info["spoolsDuringPaste"],
            "spoolsAfterPaste": paste_info["spoolsAfterPaste"],
        },
        "revocation": {
            "revokedButton": revoke_btn,
            "reallowedButton": allow_btn,
            "leakedSecret": False,
            "denialWindow": denial_window,
            "postReallowNonce": reallowed,
        },
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


_RECEIVE_DIR_LABEL = re.compile(r"^(?:系统下载目录|接收目录) · (.+)$")
_FILE_TASK_HEADER = re.compile(r"^.+ · (?:来自设备|发给设备) .+$")
_FILE_TASK_PROGRESS = re.compile(r"^.+ · \d+ / \d+ 字节")
_FILE_GROUP_HEADER = re.compile(r"^发给设备 (.+) · 已保存 \d+ / \d+ (?:项|个文件)$")
_FILE_TERMINAL = frozenset({"已保存", "已取消", "失败", "未发送"})


def _receive_directory(dump: dict) -> str | None:
    for label in dump.get("texts", []):
        match = _RECEIVE_DIR_LABEL.fullmatch(label)
        if match and PureWindowsPath(match[1]).is_absolute():
            return match[1]
    return None


def _detect_peer_receive_dir(peer: HostBinding, *, dump: dict | None = None) -> str:
    path = _receive_directory(dump or {})
    if not path:
        ok, dump = _poll_ui(peer.target, _receive_directory, timeout=18)
        if not ok:
            raise RuntimeError(f"[{peer.target.name}] configured Files receive directory is unavailable")
        path = _receive_directory(dump)
    return path


def _click_send_to_peer(initiator: HostBinding, peer_name: str, filename: str, *,
                        timeout: float = 18, before_click=lambda: None) -> str:
    send_label = f"发送给 {peer_name}"
    deadline = time.monotonic() + timeout

    def selection_ready(dump):
        texts = dump.get("texts", [])
        for i, label in enumerate(texts[:-1]):
            if label == filename and texts[i + 1] == "取消选择":
                for control in texts[i + 2:]:
                    if not control.startswith("发送给 "):
                        break
                    if control == send_label:
                        return True
        return False

    ready, _ = _poll_ui(initiator.target, selection_ready, timeout=remaining_time(deadline))
    if not ready:
        raise RuntimeError(f"exact selection {filename!r} did not expose {send_label!r}")
    before_click()
    ui_click(initiator.target, text=send_label, after_text=filename, after_exact=True,
             stop_at=r"^(?:发给设备 .* · 已保存 |.+ · (?:来自设备|发给设备) )",
             timeout=remaining_time(deadline))
    return send_label


def _file_row_body(texts, start):
    row = []
    for label in texts[start:]:
        if _FILE_TASK_HEADER.fullmatch(label) or _FILE_GROUP_HEADER.fullmatch(label):
            break
        row.append(label)
    return row


def _file_receive_rows(dump, filename, sender):
    texts = dump.get("texts", [])
    anchor = f"{filename} · 来自设备 {sender}"
    for i, text in enumerate(texts):
        if text != anchor:
            continue
        row = _file_row_body(texts, i + 1)
        if row and _FILE_TASK_PROGRESS.match(row[0]):
            yield row[0].split(" · ", 1)[0], row[1:]


def _file_received(dump, filename, sender, action):
    return any(state == "已保存" and action in controls and "打开所在目录" in controls
               for state, controls in _file_receive_rows(dump, filename, sender))


def _file_send_rows(dump, original, receiver, *, saved=None, exact=False):
    if saved is None:
        saved = original
    batch_label = original if saved == original else f"{original} → {saved}"
    task_names = {saved, batch_label}
    if not exact:
        # A task without a receipt still shows the original name during cleanup.
        task_names.add(original)
    task_titles = {f"{name} · 发给设备 {receiver}": name for name in task_names}

    texts = dump.get("texts", [])
    for i, title in enumerate(texts):
        if title in task_titles:
            row = _file_row_body(texts, i + 1)
            if row and _FILE_TASK_PROGRESS.match(row[0]):
                yield task_titles[title], row[0].split(" · ", 1)[0], row
            continue
        group = _FILE_GROUP_HEADER.fullmatch(title)
        if not group or group[1] != receiver:
            continue
        block = _file_row_body(texts, i + 1)
        for j, label in enumerate(block[:-1]):
            if label == batch_label or (
                not exact and (label == original or label.startswith(original + " → "))
            ):
                yield label, block[j + 1].split(" · ", 1)[0], block


def _file_sent(dump, original, receiver, saved):
    return any(state == "已保存"
               for _, state, _ in _file_send_rows(dump, original, receiver, saved=saved, exact=True))


def _settle_fixture_files(sender, receiver, names, original, attempts):
    if not attempts or all(item["settled"] for item in attempts):
        return
    sender_name, receiver_name = names[sender.target.name], names[receiver.target.name]
    settled_count = sum(item["settled"] for item in attempts)
    cancel_requested = False

    def reconciled(budget):
        nonlocal cancel_requested
        deadline = time.monotonic() + budget
        outgoing, incoming = _parallel_two(
            lambda: ui_dump(sender.target, timeout=remaining_time(deadline)),
            lambda: ui_dump(receiver.target, timeout=remaining_time(deadline)),
        )
        pending = attempts[-1]
        sends = list(_file_send_rows(outgoing, original, receiver_name, saved=pending["saved"]))
        rows = list(_file_receive_rows(incoming, original, sender_name))
        if pending["saved"] != original:
            rows.extend(_file_receive_rows(incoming, pending["saved"], sender_name))
        if len(sends) <= settled_count:
            # Do not let the first completed collision task stand in for the second.
            return None
        _, state, _ = sends[0]  # Product lists its newest sends first.
        if (state in _FILE_TERMINAL and len(rows) > settled_count and
                all(value in _FILE_TERMINAL for value, _ in rows)):
            return True
        if not cancel_requested:
            active = next((controls for value, controls in rows
                           if value not in _FILE_TERMINAL and "取消传输" in controls), None)
            if active and rows[0][1] == active:
                cancel_requested = True
                try:
                    ui_click(receiver.target, text="取消传输", after_text=f"{original} · 来自设备 {sender_name}",
                             after_exact=True, stop_at=_FILE_TASK_HEADER.pattern, timeout=remaining_time(deadline))
                except (PsTransportError, subprocess.TimeoutExpired):
                    # Its outcome is unknown. Observe the task; do not replay cancellation.
                    pass
        return None

    _poll_service(reconciled, f"fixture transfer {original!r} to settle before deleting its paths", seconds=38)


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
        for binding in (initiator, peer):
            _prepare_product_ui(binding, cleanup)
        return _run_files_scenario(initiator, peer, names, run_dir, file_mb, screenshots, receiver_sid, cleanup)


def _allow_fixture_files_sender(receiver: HostBinding, sender_name: str, cleanup) -> None:
    suffix = " 发送文件"
    expected_names = {f"{verb} {sender_name}".casefold() for verb in ("允许", "禁止")}

    def matching_buttons(dump: dict) -> list[str]:
        return [
            text for text in dump.get("texts") or []
            if text.endswith(suffix)
            and text.removesuffix(suffix).split(" · ", 1)[0].casefold() in expected_names
        ]

    found, dump = _poll_ui(receiver.target, lambda d: len(matching_buttons(d)) == 1)
    if not found:
        raise RuntimeError(f"[{receiver.target.name}] expected one Files access control for {sender_name!r}")
    (current,) = matching_buttons(dump)
    if current.startswith("允许 "):
        revoke = "禁止 " + current[len("允许 "):]
        cleanup(_click_fixture_setting, receiver, "文件传输", revoke, current, restore=True)
        _click_fixture_setting(receiver, "文件传输", current, revoke)


def _run_files_scenario(initiator, peer, names, run_dir, file_mb, screenshots, receiver_sid, cleanup) -> dict:
    peer_name = names[peer.target.name]
    for binding in (initiator, peer):
        _, dump = _enable_fixture_setting(binding, "文件传输", "开启文件接收", "关闭文件接收", cleanup)
    _allow_fixture_files_sender(peer, names[initiator.target.name], cleanup)
    receive_dir = _detect_peer_receive_dir(peer, dump=dump)

    tag = f"miocube-e2e-share {uuid.uuid4().hex[:8]}"
    sender_name = names[initiator.target.name]
    tree_attempts = []
    def cleanup_tree():
        _settle_fixture_files(initiator, peer, names, tag, tree_attempts)
        with _fixture_cleanup() as remove:
            remove(_remove_fixture_path, initiator, _temp_fixture(tag), recurse=True)
            remove(_remove_received_share, peer, receive_dir, tag)
    cleanup(cleanup_tree)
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

    def send(original, saved, attempts):
        ticket = {"saved": saved, "settled": False}
        label = _click_send_to_peer(initiator, peer_name, original,
                                    before_click=lambda: attempts.append(ticket))
        return label, ticket

    clicked_send, tree = send(tag, tag, tree_attempts)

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
    def receive_complete(filename, action):
        ok, dump = _poll_ui(peer.target, lambda d: _file_received(d, filename, sender_name, action), timeout=18)
        if not ok:
            raise RuntimeError(f"exact receiver task {filename!r} did not reach 已保存 with its open actions")
        return dump

    def send_complete(original, expected_saved):
        ok, _ = _poll_ui(
            initiator.target, lambda d: _file_sent(d, original, peer_name, expected_saved), timeout=18,
        )
        if not ok:
            raise RuntimeError(f"exact sender share {original!r} saving as {expected_saved!r} did not reach 已保存")

    receive_complete(tag, "打开文件夹")
    send_complete(tag, tag)
    tree["settled"] = True
    elapsed = round(time.monotonic() - started, 2)

    if recv_info["binSha"] != src_info["binSha"] or recv_info["noteSha"] != src_info["noteSha"]:
        raise RuntimeError(f"files SHA-256 mismatch: src={src_info}, recv={recv_info}")
    if not recv_info.get("emptySubdirExists") or int(recv_info.get("emptySubdirChildCount", -1)) != 0:
        raise RuntimeError(f"nested empty subdir was not preserved cleanly: {recv_info}")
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

    dup_attempts = []
    def cleanup_duplicate():
        _settle_fixture_files(initiator, peer, names, dup_filename, dup_attempts)
        with _fixture_cleanup() as remove:
            remove(_remove_fixture_path, initiator, _temp_fixture(dup_source_tag), recurse=True)
            for name in (dup_filename, dup_collision_filename):
                remove(_remove_fixture_path, peer, f"(Join-Path {ps_quote(receive_dir)} {ps_quote(name)})")
    cleanup(cleanup_duplicate)
    dup_v1_info = _stage_and_share_single(dup_body_v1)
    _, first = send(dup_filename, dup_filename, dup_attempts)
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

    receive_complete(dup_filename, "打开文件")
    send_complete(dup_filename, dup_filename)
    first["settled"] = True

    # Second send with identical basename -> must save safely as `<stem> (2).txt` without clobbering v1!
    dup_v2_info = _stage_and_share_single(dup_body_v2)
    _, second = send(dup_filename, dup_collision_filename, dup_attempts)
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

    _parallel_two(
        lambda: receive_complete(dup_collision_filename, "打开文件"),
        lambda: send_complete(dup_filename, dup_collision_filename),
    )
    second["settled"] = True
    # The unfiltered task list above is authoritative. Also check that the
    # sender-specific view exposes this run's received file and its actions.
    _open_peer_action(peer, sender_name, "文件")
    receive_complete(dup_collision_filename, "打开文件")
    shot_init, shot_peer = _maybe_shots_pair(
        screenshots, initiator, "files-initiator.png", peer, "files-peer.png", run_dir
    )

    if receiver_sid and recv_info.get("ownerSid") != receiver_sid:
        raise RuntimeError("received file is not owned by the interactive user")
    if dup_peer_check.get("firstSha") != dup_v1_info.get("sha256"):
        raise RuntimeError(f"duplicate-name collision overwrote first file: {dup_peer_check}")
    if dup_peer_check.get("secondSha") != dup_v2_info.get("sha256"):
        raise RuntimeError(f"collision-renamed file SHA-256 mismatch: {dup_peer_check}")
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
            "treeVisible": True,
            "openFolderAction": True,
            "openParentAction": True,
        },
        "duplicateCollision": {
            "originalName": dup_filename,
            "renamedName": dup_collision_filename,
            "firstPreserved": True,
            "secondShaMatch": True,
            "openFileAction": True,
            "openParentAction": True,
            "senderRenameArrowSeen": True,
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


def _layout_status(texts):
    return next((t for t in texts if re.fullmatch(r"布局 v\d+ · (?:已同步|\d+ 台待同步)", t)), None)


def _prep_input_host(binding: HostBinding, expected_peer_name: str, cleanup) -> tuple[bool, dict]:
    toggled, _ = _enable_fixture_setting(binding, "键鼠共享", "开启键鼠共享", "关闭键鼠共享", cleanup)
    dump = _wait_ui(
        binding,
        lambda d: (
            _layout_status(d["texts"])
            and any(expected_peer_name.lower() in t.lower() for t in d.get("texts") or [])
            and any(DESKTOP_INPUT_FORCE_RECLAIM_LABEL in t or "归还键鼠" in t for t in d.get("texts") or [])
        ),
        "peer, layout revision and force-reclaim control", timeout=12,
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
    with _fixture_cleanup() as cleanup:
        for binding in (initiator, peer):
            _prepare_product_ui(binding, cleanup, diagnostics=True)
        return _run_input_scenario(initiator, peer, names, run_dir, screenshots, cleanup)


def _run_input_scenario(initiator, peer, names, run_dir, screenshots, cleanup):
    # The public sync label omits the revision. Compare versions and the
    # before/after error sets while both workbenches expose their debug strip.
    _parallel_two(lambda: _set_debug(initiator, True), lambda: _set_debug(peer, True))
    peer_name = names[peer.target.name]
    init_name = names[initiator.target.name]
    (init_toggled, d_init), (peer_toggled, d_peer) = _parallel_two(
        lambda: _prep_input_host(initiator, peer_name, cleanup),
        lambda: _prep_input_host(peer, init_name, cleanup),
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
    prev_version = _layout_status(init_texts).split(" · ", 1)[0]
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
                timeout=12,
            )
            if has_save:
                ui_click(initiator.target, text="保存布局")
                clicked_save = True
        if not clicked_save:
            raise RuntimeError("DesktopInput layout editor did not expose 保存布局")
        _wait_ui(
            initiator,
            lambda d: (line := _layout_status(d["texts"])) and line.split(" · ", 1)[0] != prev_version,
            "a new saved layout revision", timeout=12,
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
    init_layout_line = _layout_status(init_after_texts)
    peer_layout_line = _layout_status(peer_after_texts)
    if not init_layout_line or not peer_layout_line:
        raise RuntimeError("DesktopInput layout version missing after save")

    _parallel_two(lambda: _set_debug(initiator, False), lambda: _set_debug(peer, False))
    _open_fixture_tab(initiator, "诊断与身份")
    ui_click(initiator.target, text="复制脱敏诊断摘要")
    summary_text = ""
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        summary_text = _read_clipboard_text(initiator)
        if "MioCube" in summary_text or "链路" in summary_text or "服务" in summary_text:
            break
        time.sleep(0.1)
    leaked = [pat for pat in SECRET_PATTERNS if pat.lower() in summary_text.lower()]
    if not summary_text.strip():
        raise RuntimeError("复制脱敏诊断摘要 produced empty clipboard text")
    if not any(marker in summary_text for marker in ("MioCube", "链路", "服务")):
        raise RuntimeError("clipboard did not contain a MioCube diagnostic summary")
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

    _parallel_two(lambda: _open_fixture_tab(initiator, "键鼠共享"), lambda: _open_fixture_tab(peer, "键鼠共享"))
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
    """Stop at the next member or viewer section if this row has no button."""
    seen = False
    for ctrl in dump["controls"]:
        label = ctrl["name"]
        if not seen:
            seen = label == anchor
        elif label == "观看端" or re.search(r" · [\w-]{12}$", label):
            break
        elif ctrl["controlType"] == "Button":
            return label
    return None


def _stream_grant(dump, peer_name):
    texts = dump["texts"]
    if "被控端" not in texts or "观看端" not in texts:
        return None
    section = texts[texts.index("被控端") + 1:texts.index("观看端")]
    anchor = _find_anchor({"texts": section}, peer_name)
    if not anchor:
        return None
    button = _first_button_after(dump, anchor)
    if button in ("开启被控授权", "立即撤权"):
        return anchor, button
    return None


def _allow_stream_viewer(host, peer_name, cleanup):
    def current(d):
        return _stream_grant(d, peer_name)

    anchor, button = current(_wait_ui(host, current, f"stream grant for {peer_name}"))
    if button == "立即撤权":
        return False

    def change(label, expected):
        ui_click(host.target, text=label, after_text=anchor, after_exact=True, stop_at="^观看端$")
        _wait_ui(host, lambda d: current(d) == (anchor, expected), expected)

    def revoke():
        _open_fixture_tab(host, "桌面串流")
        row = _wait_ui(host, lambda d: (grant := current(d)) and grant[0] == anchor, f"stream grant for {anchor}")
        if current(row)[1] == "立即撤权":
            change("立即撤权", "开启被控授权")

    cleanup(revoke)
    change("开启被控授权", "立即撤权")
    return True


def _stream_panel_texts(peer: HostBinding) -> list[str]:
    dump = ui_dump(peer.target)
    if not _stream_panel_ready(dump):
        dump = _open_fixture_tab(peer, "桌面串流")
    return dump["texts"]


def _viewer_buttons(dump):
    texts = dump["texts"]
    if "观看端" not in texts:
        return []
    return [c["name"] for c in dump["controls"][texts.index("观看端") + 1:] if c["controlType"] == "Button"]


def _select_viewer_choice(peer, label):
    selected = f"{label} · 已选"
    dump = _wait_ui(peer, lambda d: any(t in _viewer_buttons(d) for t in (label, selected)), label)
    if selected not in _viewer_buttons(dump):
        ui_click(peer.target, text=label, after_text="观看端", after_exact=True)
        _wait_ui(peer, lambda d: selected in _viewer_buttons(d), selected)


def _select_stream_peer(peer, name):
    def candidate(d):
        return _find_anchor({"texts": [t.removesuffix(" · 已选") for t in _viewer_buttons(d)]}, name)

    dump = _wait_ui(peer, candidate, f"viewer target {name}")
    _select_viewer_choice(peer, candidate(dump))


def _viewer_action(peer, label):
    _stream_panel_texts(peer)
    _wait_ui(peer, lambda d: label in _viewer_buttons(d), label)
    ui_click(peer.target, text=label, after_text="观看端", after_exact=True)


def _stream_shots(peer, run_dir, prefix, codec):
    _set_debug(peer, False)
    _open_fixture_tab(peer, "桌面串流")
    selected = STREAM_CODEC_META[codec]["button"] + " · 已选"
    _wait_ui(peer, lambda d: {selected, "关闭观看窗口"} <= set(_viewer_buttons(d)), "live viewer selection")
    return [
        _maybe_shot(True, peer, run_dir, f"{prefix}-{codec}-control.png"),
        _maybe_shot(True, peer, run_dir, f"{prefix}-{codec}-viewer.png", window_contains="桌面串流"),
    ]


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
            timeout=12,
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
        peer.target, lambda d: f"{alt} · 已选" in (d.get("texts") or []), timeout=12
    )
    if not ok:
        raise RuntimeError(f"desktop stream {name} did not switch to {alt!r}")
    switched_line = _wait_stream_alive(peer, codec)
    ui_click(peer.target, text=original)
    ok, _ = _poll_ui(
        peer.target, lambda d: f"{original} · 已选" in (d.get("texts") or []), timeout=12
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
        timeout=12,
    )
    if not ok:
        raise RuntimeError(f"desktop stream did not switch to host display {target['name']!r}")
    _wait_stream_alive(peer, codec, timeout=15.0)
    if original is not None:
        ui_click(peer.target, text=original["name"])
        ok, _ = _poll_ui(
            peer.target,
            lambda d: f"{original['name']} · 已选" in (d.get("texts") or []),
            timeout=12,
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
        timeout=12,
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
            timeout=12,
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
        _prepare_product_ui(initiator, cleanup)
        _prepare_product_ui(peer, cleanup, diagnostics=True)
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
        toggled_master, h_dump = _enable_fixture_setting(initiator, "桌面串流", *_STREAM_MASTER, cleanup)
        granted = _allow_stream_viewer(initiator, peer_name, cleanup)
        if granted or toggled_master:
            # Allow the updated grant record to replicate over the live member link.
            time.sleep(0.35)
        h_texts = list(h_dump.get("texts") or [])
        orig_host_mute_toggle = toggle_state(h_texts, STREAM_HOST_MUTE_LABEL)
        return wake, orig_host_mute_toggle

    def _prep_stream_viewer():
        return _open_fixture_tab(peer, "桌面串流")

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
        # Exercise the product shortcut after authorization has propagated.
        # It selects the host; opening the separate window is still explicit.
        _open_peer_action(peer, init_name, "看桌面")
        _select_stream_peer(peer, init_name)
        _select_viewer_choice(peer, STREAM_CODEC_META[codecs[0]]["button"])
        viewer_opened = True
        _viewer_action(peer, "打开观看窗口")

        _set_debug(peer, True)
        _open_fixture_tab(peer, "桌面串流")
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
                _select_viewer_choice(peer, btn_label)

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
                    "screenshots": [],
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

            # Keep the panel mounted throughout each measurement, including
            # live audio. Return to the product UI only between samples.
            if screenshots:
                shots = _stream_shots(peer, run_dir, shot_prefix, codec)
                codec_results[-1]["screenshots"] = shots
                shot_list.extend(shots)
                if idx + 1 < len(codecs) or stream_parsec or service_sas:
                    _set_debug(peer, True)
                    _open_fixture_tab(peer, "桌面串流")

        if stream_parsec:
            parsec_info = run_stream_parsec_checks(peer, codecs[-1])
        if not service_sas:
            _set_debug(peer, False)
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
                        timeout=12,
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

        if service_sas:
            _set_debug(peer, False)

        # Verify same-peer DesktopInput auto-suspension while viewer is open
        _open_fixture_tab(peer, "键鼠共享")
        suspended_seen, _ = _poll_ui(
            peer.target,
            lambda d: any("已因桌面串流暂停" in t for t in d.get("texts") or []),
            timeout=12,
        )

        # Close viewer cleanly and verify suspension clears
        if service_sas:
            _close_service_viewer(peer)
        else:
            _viewer_action(peer, "关闭观看窗口")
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
        _open_fixture_tab(peer, "键鼠共享")
        restored_seen, _ = _poll_ui(
            peer.target,
            lambda d: not any("已因桌面串流暂停" in t for t in d.get("texts") or []),
            timeout=12,
        )

        # Forced host kill + restart startup-recovery verification (--stream-audio).
        if stream_audio and audio_info is not None and pre_host_mute and pre_host_mute.get("hasOutputDevice"):
            expected_dev_id = pre_host_mute.get("deviceId")
            _viewer_action(peer, "打开观看窗口")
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
            _viewer_action(peer, "关闭观看窗口")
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
            _require_product_ui(initiator)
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
            failure = sys.exception()
            try:
                if service_sas:
                    _close_service_viewer(peer)
                else:
                    _viewer_action(peer, "关闭观看窗口")
            except Exception as error:
                if failure is None:
                    raise
                failure.add_note(f"fixture cleanup failed: viewer closure: {error}")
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



_SERVICE_CLI_PS = NATIVE_CLI_UTF8_PS + r"""
$ErrorActionPreference = 'Stop'
$cli = Join-Path $installDir 'miocube.exe'
function Read-MioCliTerminal($native, [string]$kind, [int]$expectedExit, [switch]$probeStartup) {
    $stream = if ($native.exit -eq 0) { $native.stdout } else { $native.stderr }
    $result = Read-MioNativeTerminal $stream
    if (-not $result) { throw "miocube returned no terminal JSON (exit $($native.exit))" }
    if ($probeStartup -and (Test-MioStartupUnavailable $native $result)) {
        return @{ startupUnavailable = $true }
    }
    if ($native.exit -ne $expectedExit -or $result.status -cne $kind) {
        throw "miocube expected exit $expectedExit/$kind, got $($native.exit)/$($result.status): $($result.message)"
    }
    $result
}
function Invoke-MioCli([string[]]$Arguments, [int]$ExpectedExit = 0, [switch]$ProbeStartup) {
    $kind = if ($ExpectedExit -ne 0) { 'error' } else {
        switch ($Arguments[0]) {
            'status' { 'status' }
            'peers' { 'peers' }
            'ping' { 'peer_ping' }
            'netcheck' { 'netcheck' }
            'acl' { 'acl' }
            'init' { 'ok' }
            'set' { 'ok' }
            'admin' { 'admin_action' }
            'serve' { if ($Arguments[1] -eq 'list') { 'serve' } else { 'ok' } }
            'forward' { if ($Arguments[1] -eq 'ls') { 'forwards' } else { 'ok' } }
            default { throw "missing terminal response contract for $($Arguments[0])" }
        }
    }
    $native = Invoke-MioNativeCli $cli ($Arguments + @('--service-name', 'MioCubeHostService', '--json'))
    Read-MioCliTerminal $native $kind $ExpectedExit -probeStartup:$ProbeStartup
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
        _service_prefix_ps(binding.install_dir) + "Assert-MioServicePath (Get-MioService)\n" +
        f"$expectedServicePid = {int(binding.target.service_pid or 0)}\n"
        "$ErrorActionPreference = 'Stop'\n" + body
    )
    return run_service_powershell_json(binding.target, script, timeout=timeout)


def _service_console(binding: HostBinding, body: str, *, timeout: int = 30, use_bridge: bool = True) -> dict:
    script = (
        "$ErrorActionPreference = 'Stop'\n"
        "if ((Get-Process -Id $PID).SessionId -ne 1) { throw 'Expected Console Session 1' }\n"
        f"$installDir = {_service_dir(binding)}\n" + body
    )
    return parse_exec_ps_json(
        exec_ps_on_host(binding.target, script, session1=True, sta=True, timeout=timeout, use_bridge=use_bridge),
        binding.target.name,
    )


def _poll_service(check, description: str, *, seconds: float = 20):
    found, last_error = _poll_result(check, timeout=seconds)
    if not found:
        raise RuntimeError(f"timed out waiting for {description}") from last_error
    return found


def _service_status(binding: HostBinding, *, console: bool = False, timeout: float = 45,
                    restarting: bool = False) -> dict | None:
    runner = _service_console if console else _service_admin
    if restarting:
        result = runner(binding, _SERVICE_PROCS_PS + _SERVICE_CLI_PS + """
Confirm-MioServiceProcess
$result = Invoke-MioCli @('status') -ProbeStartup
if ($result.startupUnavailable) { $result | ConvertTo-Json -Compress }
else {
    $svc = Get-CimInstance Win32_Service -Filter "Name='MioCubeHostService'"
    Confirm-MioServiceProcess
    $result.snapshot | ConvertTo-Json -Compress -Depth 10
}
""", timeout=timeout)
        if result.get("startupUnavailable"):
            return None
    else:
        result = runner(binding, _SERVICE_CLI_PS + """
$result = Invoke-MioCli @('status')
$result.snapshot | ConvertTo-Json -Compress -Depth 10
""", timeout=timeout)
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
        launch = _service_admin(current, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
if ($companions.Count -gt 1) { throw 'expected at most one installed Session 1 companion' }
$existing = $companions.Count -eq 1
if ($companions.Count -eq 0) {
""" + build_session1_launch_ps("$exe", "", "$installDir", session_id=1) + """
}
@{ existing = $existing } | ConvertTo-Json -Compress
""")

        def companion_pid(budget):
            result = _service_admin(current, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
if ($companions.Count -gt 1) { throw 'multiple installed Session 1 companions' }
@{ companionPid = $companions.ProcessId } | ConvertTo-Json -Compress
""", timeout=budget)
            return result.get("companionPid")

        pid = _poll_service(companion_pid, "the installed Session 1 companion")
        current = replace(current, target=replace(target, companion_pid=int(pid)))
        activate_hidden = "$true" if launch["existing"] else "$false"
        _service_console(current, f"""
$proc = Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop
$exe = Join-Path $installDir 'MioCube-Onboarding.exe'
if ($proc.SessionId -ne 1 -or $proc.Path -ne $exe) {{ throw 'validated companion changed' }}
if ({activate_hidden} -and $proc.MainWindowHandle -eq 0) {{
    # A non-tray launch hands off activation to the existing single instance.
    Start-Process -FilePath $exe -WorkingDirectory $installDir
}}
$clock = [Diagnostics.Stopwatch]::StartNew()
do {{
    $proc = Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop
    if ($proc.SessionId -ne 1 -or $proc.Path -ne $exe) {{ throw 'validated companion changed' }}
    if ($proc.MainWindowHandle -ne 0) {{ break }}
    Start-Sleep -Milliseconds 100
}} while ($clock.Elapsed.TotalSeconds -lt 12)
if ($proc.MainWindowHandle -eq 0) {{ throw 'open the validated MioCube companion on Console Session 1' }}
@{{ ready = $true }} | ConvertTo-Json -Compress
""")
        active.append(current)
        names[binding.target.name] = status.get("alias") or info["computer"]
    return active, names


def _cold_install(args, bindings, run_dir, evidence):
    with ExitStack() as stage:
        bundle = Path(stage.enter_context(tempfile.TemporaryDirectory(dir=run_dir, prefix="service-bundle-")))
        # Snapshot one published profile, including its pinned Wintun pair. Never
        # reconstruct a service bundle from loose binaries in Cargo's target/.
        with ExitStack() as reading:
            source = args.service_bundle
            if source is None:
                if ARTIFACTS.is_symlink():
                    raise RuntimeError(f"artifact store root must not be a symlink: {ARTIFACTS}")
                lock = reading.enter_context(_open_lock_nofollow(ARTIFACTS, ".pin.lock"))
                fcntl.flock(lock, fcntl.LOCK_EX)
                runs_dir = ARTIFACTS / "runs"
                if runs_dir.is_symlink():
                    raise RuntimeError(f"artifact collection must not be a symlink: {runs_dir}")
                if runs_dir.exists():
                    runs_fd = _open_dir_nofollow(runs_dir)
                    try:
                        pattern = f"win-nsh-{args.mode}-*"
                        for entry in sorted(os.listdir(runs_fd), reverse=True):
                            if not fnmatch.fnmatchcase(entry, pattern):
                                continue
                            try:
                                st = os.stat(entry, dir_fd=runs_fd, follow_symlinks=False)
                            except FileNotFoundError:
                                continue
                            if stat.S_ISDIR(st.st_mode) and not directory_is_active(
                                entry, dir_fd=runs_fd
                            ):
                                source = (runs_dir / entry).resolve()
                                break
                    finally:
                        os.close(runs_fd)
                if source is None:
                    raise FileNotFoundError(f"no published {args.mode} service bundle; provide --service-bundle")
            for path in service_bundle_files(source):
                dest = bundle / path.relative_to(source)
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, dest)
            media = source / "media-runtime"
            if not media.is_dir():
                media = DEFAULT_RUNTIME_DIR
            for name in REQUIRED_MEDIA_DLLS:
                dest = bundle / "media-runtime" / name
                if not dest.is_file():
                    dest.parent.mkdir(exist_ok=True)
                    shutil.copyfile(media / name, dest)
        service_bundle_files(bundle)  # Verify the snapshot before contacting either host.
        if not _distinct_machines(bindings):
            raise ValueError("both targets refer to the same Windows machine")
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

                restart_pid = host["machineState"]["restartedServicePid"]
                if not restart_pid or restart_pid == host["machineState"]["originalServicePid"]:
                    raise RuntimeError("cold-install did not obtain a new SCM PID")
                restarted = replace(installed, target=replace(installed.target, service_pid=restart_pid))

                def reopened(budget):
                    current = _service_status(restarted, restarting=True, timeout=budget)
                    return current if current and current.get("node_id") else None

                after = _poll_service(reopened, "restarted SCM PID to reopen its protected node", seconds=35)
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
   dpapiEnvelopeFiles = $sealed; restarted = $true; originalServicePid = $svc.ProcessId
   restartedServicePid = (Get-CimInstance Win32_Service -Filter "Name='MioCubeHostService'").ProcessId } | ConvertTo-Json -Compress
"""


def _agent_snapshot(binding: HostBinding, *, timeout: float = 45) -> dict:
    return _service_admin(binding, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
$agent = if ($agents.Count -eq 1) { $agents[0] } else { $null }
$sid = if ($agent) { (Invoke-CimMethod -InputObject $agent -MethodName GetOwnerSid).Sid } else { $null }
@{ servicePid = $svc.ProcessId; agentPid = $agent.ProcessId; agentSession = $agent.SessionId
   agentSid = $sid } | ConvertTo-Json -Compress
""", timeout=timeout)


_SAS_DESKTOP_PS = r"""
if (-not ('MioE2eDesktop' -as [type])) {
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class MioE2eDesktop {
    [DllImport("user32.dll", SetLastError=true)]
    static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint desired);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool GetUserObjectInformation(IntPtr handle, int index, StringBuilder value, int length, out int needed);
    public static string InputName() {
        IntPtr desktop = OpenInputDesktop(0, false, 1); // DESKTOP_READOBJECTS
        if (desktop == IntPtr.Zero) {
            int error = Marshal.GetLastWin32Error();
            if (error == 5) return "access_denied";
            throw new System.ComponentModel.Win32Exception(error);
        }
        try {
            var name = new StringBuilder(128);
            int needed;
            if (!GetUserObjectInformation(desktop, 2, name, 256, out needed))
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            return name.ToString();
        } finally { CloseDesktop(desktop); }
    }
}
'@
}
function Get-SasDesktop {
    $name = [MioE2eDesktop]::InputName()
    $logon = [bool](Get-Process LogonUI -ErrorAction SilentlyContinue | Where-Object SessionId -eq 1)
    if ($name -ieq 'Default') { return 'default' }
    if ($logon -and $name -in @('Winlogon', 'access_denied')) { return 'secure' }
    'transitioning'
}
"""


def _sas_desktop(binding, *, timeout=25, observe_seconds=0) -> dict:
    return _service_console(binding, _SAS_DESKTOP_PS + f"""
$watch = [Diagnostics.Stopwatch]::StartNew()
$stayedDefault = $true
do {{
    $desktop = Get-SasDesktop
    if ($desktop -eq 'secure') {{ break }}
    if ($desktop -ne 'default') {{ $stayedDefault = $false }}
    if ($watch.Elapsed.TotalSeconds -ge {observe_seconds}) {{ break }}
    Start-Sleep -Milliseconds 120
}} while ($true)
@{{ desktop = $desktop; stayedDefault = $stayedDefault }} | ConvertTo-Json -Compress
""", timeout=timeout)


def _send_sas_escape(viewer):
    _service_console(viewer, build_ui_helpers_ps() + """
Invoke-MioPhysicalUi {
    $window = Get-MioCubeMainWindow '桌面串流' -NoActivate
    Set-MioForeground $window.Hwnd
    $rect = Get-MioPhysicalWindowRect $window.Hwnd
    $width = $rect.Right - $rect.Left
    $height = $rect.Bottom - $rect.Top
    $pt = New-Object MioWin32Ui+POINT
    $found = $false
    foreach ($candidate in @(
        (0.50, 0.60), (0.38, 0.60), (0.62, 0.60),
        (0.50, 0.72), (0.38, 0.72), (0.62, 0.72),
        (0.50, 0.45), (0.38, 0.45), (0.62, 0.45),
        (0.25, 0.60), (0.75, 0.60), (0.25, 0.75), (0.75, 0.75)
    )) {
        $pt.X = [int]($rect.Left + $width * $candidate[0])
        $pt.Y = [int]($rect.Top + $height * $candidate[1])
        # The viewer's Escape guard requires the exact viewport HWND.
        if ([MioWin32Ui]::WindowFromPoint($pt) -eq $window.Hwnd) {
            $found = $true
            break
        }
    }
    if (-not $found) { throw 'viewer viewport is occluded at all candidate points' }
    if (-not [MioWin32Ui]::SetCursorPos($pt.X, $pt.Y)) { throw 'could not move cursor into viewer' }
    Start-Sleep -Milliseconds 150
    if (-not ([MioWin32Ui]::GetForegroundWindow() -eq $window.Hwnd)) { throw 'viewer lost focus before Escape' }
    if (-not ([MioWin32Ui]::WindowFromPoint($pt) -eq $window.Hwnd)) { throw 'viewer viewport became occluded before Escape' }
    [MioWin32Ui]::keybd_event(0x1B, 0x01, 0, [UIntPtr]::Zero)
    try { Start-Sleep -Milliseconds 50 }
    finally { [MioWin32Ui]::keybd_event(0x1B, 0x01, 2, [UIntPtr]::Zero) }
    @{ sentEscape = $true } | ConvertTo-Json -Compress
}
""")


def _exercise_service_sas(host: HostBinding, viewer: HostBinding, codec: str) -> dict:
    if _sas_desktop(host)["desktop"] != "default":
        raise RuntimeError("expected the default input desktop before the SAS probe")
    _wait_stream_alive(viewer, codec)
    entered = False

    def dismiss():
        # The click can execute without a reply. Observe on the host for the
        # entire entry window, and accept non-entry only if Default stayed active.
        state = _sas_desktop(host, timeout=30, observe_seconds=0 if entered else 16)
        if state["desktop"] == "default" and state["stayedDefault"]:
            return
        if state["desktop"] != "secure":
            _poll_service(lambda budget: _sas_desktop(host, timeout=budget)["desktop"] == "secure",
                          "pending SAS to reach the secure desktop", seconds=16)
        escape_error = None
        for _ in range(2):
            try:
                _send_sas_escape(viewer)
            except Exception as error:
                escape_error = error
            try:
                _poll_service(lambda budget: _sas_desktop(host, timeout=budget)["desktop"] == "default",
                              "Default input desktop after viewer Escape", seconds=12)
                return
            except RuntimeError as error:
                escape_error = error if escape_error is None else escape_error
        raise RuntimeError("the viewer did not dismiss SAS to the Default input desktop") from escape_error

    with _fixture_cleanup() as cleanup:
        cleanup(dismiss)
        ui_click(viewer.target, text="发送 Ctrl+Alt+Del")
        replied, _ = _poll_ui(viewer.target, lambda d: "已发送 Ctrl+Alt+Del" in d.get("texts", []), timeout=15)
        if not replied:
            raise RuntimeError("the service did not acknowledge the viewer's SAS request")
        entered = _sas_desktop(host, timeout=25, observe_seconds=12)["desktop"] == "secure"
        if not entered:
            raise RuntimeError("the acknowledged SAS did not reach the secure desktop")
        during = _secure_desktop_presentations(viewer, codec, host)
    resumed = _verify_resumed_sas_video(host, viewer, codec)
    return {
        "acknowledged": True,
        "mediaOnSecureDesktop": during["samples"][-1],
        "secureDesktopPresentations": during,
        "escapeResumedMedia": resumed,
    }


def _secure_desktop_presentations(viewer, codec, host) -> dict:
    # Each FPS estimate counts GPU presentations over the preceding second.
    # Take disjoint samples after entry; equal counters can represent distinct frames.
    sample_after = time.monotonic() + 1.1
    samples = []

    def advance(budget):
        nonlocal sample_after
        if time.monotonic() < sample_after:
            return None
        desktop, dump = _parallel_two(
            lambda: _sas_desktop(host, timeout=budget),
            lambda: ui_dump(viewer.target, timeout=budget),
        )
        if desktop["desktop"] != "secure":
            raise RuntimeError("secure desktop dismissed before the presentation check completed")
        for line in dump.get("texts", []):
            if matches_stream_codec(line, codec) and parse_stream_media_line(line)["fps"] > 0:
                samples.append(line)
                sample_after = time.monotonic() + 1.1
                if len(samples) == 2:
                    return {"samples": samples,
                            "presentedFramesAtLeast": sum(parse_stream_media_line(t)["fps"] for t in samples)}
                break
        return None

    return _poll_service(advance, "advancing viewer presentations on the SAS secure desktop", seconds=25)


def _verify_resumed_sas_video(host, viewer, codec):
    # The viewer overlay exposes a trailing FPS rate, not a cumulative sequence.
    # A two-colour challenge on the restored host desktop proves the displayed
    # video itself progressed after Escape, even if the old FPS text was cached.
    colors = ("Blue", "Yellow") if uuid.uuid4().int & 1 else ("Yellow", "Blue")
    rgb = {"Blue": (0, 0, 255), "Yellow": (255, 255, 0)}
    paint = build_ui_helpers_ps() + rf"""
Invoke-MioPhysicalUi {{
    $f = New-Object Windows.Forms.Form
    try {{
        $screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
        $f.FormBorderStyle = 'None'
        $f.ShowInTaskbar = $false
        $f.TopMost = $true
        $f.StartPosition = 'Manual'
        $f.Bounds = [Drawing.Rectangle]::new(
            [int]($screen.Width * 0.26), [int]($screen.Height * 0.26),
            [int]($screen.Width * 0.48), [int]($screen.Height * 0.48))
        foreach ($color in @({ps_quote(colors[0])}, {ps_quote(colors[1])})) {{
            $f.BackColor = [Drawing.Color]::FromName($color)
            if (-not $f.Visible) {{ $f.Show() }}
            $f.Refresh()
            $watch = [Diagnostics.Stopwatch]::StartNew()
            while ($watch.Elapsed.TotalSeconds -lt 7) {{
                [Windows.Forms.Application]::DoEvents()
                Start-Sleep -Milliseconds 50
            }}
        }}
        @{{ painted = $true }} | ConvertTo-Json -Compress
    }} finally {{ $f.Dispose() }}
}}
"""
    expected = ", ".join("'{}'".format(",".join(map(str, rgb[c]))) for c in colors)
    watch = build_ui_helpers_ps() + rf"""
Invoke-MioPhysicalUi {{
    $window = Get-MioCubeMainWindow '桌面串流' -NoActivate
    Set-MioForeground $window.Hwnd
    $r = Get-MioPhysicalWindowRect $window.Hwnd
    $width = $r.Right - $r.Left
    $height = $r.Bottom - $r.Top
    $pt = New-Object MioWin32Ui+POINT
    $found = $false
    # Keep the sample boxes inside the painted area despite letterboxing and the title bar.
    :sample foreach ($candidate in @(
        (0.50, 0.50), (0.38, 0.50), (0.62, 0.50),
        (0.50, 0.62), (0.38, 0.62), (0.62, 0.62),
        (0.50, 0.40), (0.38, 0.40), (0.62, 0.40)
    )) {{
        $cx = [int]($r.Left + $width * $candidate[0])
        $cy = [int]($r.Top + $height * $candidate[1])
        $x = $cx - 16
        $y = $cy - 16
        $right = $x + 31
        $bottom = $y + 31
        foreach ($probe in @(($cx, $cy), ($x, $y), ($right, $y), ($x, $bottom), ($right, $bottom))) {{
            $pt.X = $probe[0]
            $pt.Y = $probe[1]
            if (-not ([MioWin32Ui]::WindowFromPoint($pt) -eq $window.Hwnd)) {{
                continue sample
            }}
        }}
        $found = $true
        break
    }}
    if (-not $found) {{ throw 'viewer video sample area is occluded by another window' }}
    $colors = @({expected})
    $hit = 0
    $bmp = [Drawing.Bitmap]::new(32, 32)
    $graphics = [Drawing.Graphics]::FromImage($bmp)
    try {{
        $clock = [Diagnostics.Stopwatch]::StartNew()
        while ($hit -lt $colors.Count -and $clock.Elapsed.TotalSeconds -lt 24) {{
            if ([MioWin32Ui]::GetForegroundWindow() -ne $window.Hwnd) {{ throw 'viewer lost foreground' }}
            $graphics.CopyFromScreen($x, $y, 0, 0, $bmp.Size)
            $rgb = $colors[$hit].Split(',')
            $count = 0
            foreach ($px in @(4, 16, 28)) {{
                foreach ($py in @(4, 16, 28)) {{
                    $p = $bmp.GetPixel($px, $py)
                    if ([Math]::Abs($p.R - [int]$rgb[0]) -le 35 -and
                        [Math]::Abs($p.G - [int]$rgb[1]) -le 35 -and
                        [Math]::Abs($p.B - [int]$rgb[2]) -le 35) {{ $count++ }}
                }}
            }}
            if ($count -ge 8) {{ $hit++ }}
            Start-Sleep -Milliseconds 100
        }}
        if ($hit -ne $colors.Count) {{ throw 'viewer did not present both post-Escape host frames in order' }}
        @{{ presentedFramesAtLeast = $hit }} | ConvertTo-Json -Compress
    }} finally {{ $graphics.Dispose(); $bmp.Dispose() }}
}}
"""
    _, shown = _parallel_two(
        lambda: _service_console(host, paint, timeout=28),
        lambda: _service_console(viewer, watch, timeout=33),
    )
    return {**shown, "codec": codec, "hostColors": list(colors)}


def _close_service_viewer(viewer):
    _service_console(viewer, build_ui_helpers_ps() + """
$proc = Get-Process -Id $MioCubeCompanionPid
$root = [Windows.Automation.AutomationElement]::RootElement
$condition = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$proc.Id)
$windows = $root.FindAll([Windows.Automation.TreeScope]::Children, $condition)
foreach ($w in $windows) {
    if (-not $w.Current.Name.Contains('桌面串流')) { continue }
    $hwnd = [IntPtr]$w.Current.NativeWindowHandle
    if (-not $hwnd -or -not [MioWin32Ui]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {
        throw 'could not close the fixture stream viewer'
    }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ([MioWin32Ui]::IsWindow($hwnd)) {
        if ($watch.Elapsed.TotalSeconds -ge 10) { throw 'fixture viewer did not close' }
        Start-Sleep -Milliseconds 100
    }
}
@{ closed = $true } | ConvertTo-Json -Compress
""", timeout=24)


def _desktop_agent(args, bindings, run_dir, evidence):
    active, names = _service_layout(bindings)
    for binding in active:
        def system_agent(budget):
            info = _agent_snapshot(binding, timeout=budget)
            return info if info["agentSession"] == 1 and info["agentSid"] == "S-1-5-18" else None

        before = _poll_service(system_agent, "SYSTEM desktop agent in Console Session 1")
        _service_admin(binding, _SERVICE_PROCS_PS + f"""
Confirm-MioServiceProcess
$owned = @($agents | Where-Object ProcessId -eq {int(before['agentPid'])})
if ($owned.Count -ne 1) {{ throw 'agent changed before the supervision check' }}
Stop-Process -Id $owned[0].ProcessId -Force
@{{ stopped = $true }} | ConvertTo-Json -Compress
""")
        def supervised(budget):
            info = system_agent(budget)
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
    evidence["drag"] = {}
    _exercise_service_drag(*active, names, evidence["drag"])
    evidence["serviceLogs"] = {}
    for binding in active:
        evidence["serviceLogs"][binding.target.name] = _service_admin(binding, r"""
$logs = Join-Path $env:ProgramData 'MioCube\logs'
$runtime = Join-Path $logs ('service-runtime-' + $expectedServicePid + '.log')
if (-not (Select-String -LiteralPath $runtime -SimpleMatch 'SERVICE_RUNNING' -Quiet)) {
    throw 'current Session 0 startup log is missing'
}
$files = @(Get-Item -LiteralPath $runtime) +
    @(Get-ChildItem -LiteralPath $logs -Filter "link-*-$expectedServicePid.log" -File)
$ole = '(?i)\bOLE\b.{0,80}(fail|error|unsupported|unavailable)|(?:fail|error).{0,80}(?:\bOLE\b|RegisterDragDrop)|local.{0,15}\bOLE\b|\bOLE\b.{0,40}fallback|CLIPBRD_E_|0x800401d0'
$hits = @($files | Select-String -Pattern $ole)
@{ pid = $expectedServicePid; files = @($files.Name); oleErrorOrFallbackCount = $hits.Count } | ConvertTo-Json -Compress
""")
        if evidence["serviceLogs"][binding.target.name]["oleErrorOrFallbackCount"] != 0:
            raise RuntimeError(f"[{binding.target.name}] Session 0 log contains OLE errors or local fallback")


_DRAG_EXPLORER_PS = r"""
function Get-DragExplorer($root, $excluded) {
    $shell = New-Object -ComObject Shell.Application
    try {
        foreach ($win in @($shell.Windows())) {
            try {
                $hwnd = [long]$win.HWND
                if ($hwnd -notin $excluded -and $win.Document.Folder.Self.Path -ieq $root) { $hwnd }
            } catch [Runtime.InteropServices.COMException] {
                # An unrelated shell window may disappear during enumeration.
            } finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($win) }
        }
    } finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }
}
"""

# The service has no API to restore an absent layout (or an arbitrary layout version).
# Read its actual persisted state and restore offline on BOTH peers, so neither
# restarts with a higher fixture revision to advertise to the other.
_DRAG_LAYOUT_PATH_PS = r"""
$state = Join-Path $env:ProgramData 'MioCube'
if ($svc.PathName -match '(?i)\s--data-dir(?:\s+|=)(?:"([^"]+)"|(\S+))') {
    $state = if ($Matches[1]) { $Matches[1] } else { $Matches[2] }
}
$node = Join-Path $state 'node'
if (-not (Test-Path -LiteralPath $node -PathType Container)) { $node = $state }
$layoutFile = Join-Path $node 'desktop-input.json'
$bytes = if (Test-Path -LiteralPath $layoutFile -PathType Leaf) {
    [Convert]::ToBase64String([IO.File]::ReadAllBytes($layoutFile))
} else { $null }
"""


def _snapshot_drag_layout(binding, tag):
    return _service_admin(binding, _SERVICE_PROCS_PS + "Confirm-MioServiceProcess\n" + _DRAG_LAYOUT_PATH_PS + _SERVICE_CLI_PS + f"""
$status = (Invoke-MioCli @('status')).snapshot
if ($status.stage -ne 'running' -or -not $status.node_id) {{ throw 'layout fixture requires a running node' }}
$backup = Join-Path $node {ps_quote(tag + '.layout.xml')}
$snapshot = @{{ path = $layoutFile; exists = [bool]$bytes; bytes = $bytes; nodeId = $status.node_id }}
Export-Clixml -InputObject $snapshot -LiteralPath ($backup + '.new')
[IO.File]::Move(($backup + '.new'), $backup)
@{{ path = $layoutFile; backup = $backup }} | ConvertTo-Json -Compress
""")


def _restore_drag_layouts(snapshots, changed):
    if not snapshots:
        return

    def stop(binding, snapshot):
        return _service_admin(binding, _SERVICE_PROCS_PS + f"""
$backup = {ps_quote(snapshot['backup'])}
$saved = Import-Clixml -LiteralPath $backup
$service = Get-Service -Name 'MioCubeHostService'
if ($service.Status -eq 'Running') {{
    Confirm-MioServiceProcess
    Stop-Service -InputObject $service
}}
$service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(25))
@{{ stopped = $true }} | ConvertTo-Json -Compress
""", timeout=40)

    def restore(binding, snapshot):
        return _service_admin(binding, f"""
if ((Get-Service -Name 'MioCubeHostService').Status -ne 'Stopped') {{ throw 'cannot restore a live layout file' }}
$saved = Import-Clixml -LiteralPath {ps_quote(snapshot['backup'])}
if ($saved.path -ne {ps_quote(snapshot['path'])}) {{ throw 'layout backup path mismatch' }}
if ($saved.exists) {{
    $temp = {ps_quote(snapshot['backup'] + '.restore')}
    [IO.File]::WriteAllBytes($temp, [Convert]::FromBase64String($saved.bytes))
    if (Test-Path -LiteralPath $saved.path) {{ [IO.File]::Replace($temp, $saved.path, [NullString]::Value) }}
    else {{ [IO.File]::Move($temp, $saved.path) }}
}} elseif (Test-Path -LiteralPath $saved.path) {{ Remove-Item -LiteralPath $saved.path -Force }}
@{{ restored = $true }} | ConvertTo-Json -Compress
""")

    def start(binding, snapshot):
        return _service_admin(binding, """
$service = Get-Service -Name 'MioCubeHostService'
if ($service.Status -ne 'Running') { Start-Service -InputObject $service }
$service.WaitForStatus('Running', [TimeSpan]::FromSeconds(25))
@{ started = $true } | ConvertTo-Json -Compress
""", timeout=40)

    def check(binding, snapshot):
        current = replace(binding, target=replace(binding.target, service_pid=None))
        def ready(budget):
            result = _service_admin(
                current, _SERVICE_PROCS_PS + "Confirm-MioServiceProcess\n" + _DRAG_LAYOUT_PATH_PS + _SERVICE_CLI_PS + f"""
$result = Invoke-MioCli @('status') -ProbeStartup
$saved = Import-Clixml -LiteralPath {ps_quote(snapshot['backup'])}
if ($result.snapshot.node_id -and $result.snapshot.node_id -cne $saved.nodeId) {{
    throw 'service reopened a different node during layout reconciliation'
}}
@{{ ready = $result.snapshot.stage -ceq 'running'; restored = $bytes -ceq $saved.bytes
   servicePid = $svc.ProcessId }} | ConvertTo-Json -Compress
""", timeout=budget,
            )
            return result if result["ready"] else None
        if not _poll_service(ready, 'restored SCM service and saved layout', seconds=35)["restored"]:
            raise RuntimeError(f"[{binding.target.name}] original desktop-input.json was not restored")

    def remove(binding, snapshot):
        _service_admin(binding, f"""
Remove-Item -LiteralPath {ps_quote(snapshot['backup'])} -Force
@{{ removed = $true }} | ConvertTo-Json -Compress
""")

    def phase(fn):
        errors = []
        with ThreadPoolExecutor(max_workers=len(snapshots)) as pool:
            futures = {pool.submit(fn, binding, snap): (binding, snap) for binding, snap in snapshots}
            for future, (binding, snap) in futures.items():
                try:
                    future.result()
                except Exception as error:
                    errors.append(f"{binding.target.name} ({snap['backup']}): {error}")
        return errors

    if changed:
        errors = phase(stop)
        errors.extend(phase(restore))
        errors.extend(phase(start))
        if not errors:
            errors.extend(phase(check))
        if errors:
            raise RuntimeError("layout reconciliation retained its backups: " + "; ".join(errors))
    if errors := phase(remove):
        raise RuntimeError("could not retire layout backups: " + "; ".join(errors))


def _drag_safe_y(source: dict, receiver: dict) -> int:
    pane = receiver["pane"]
    if any(screen["left"] or screen["top"] for screen in (source, receiver)):
        raise RuntimeError("drag fixture requires a single display at physical origin (0,0) on each host")
    low = max(pane["top"] + 60, 120)
    high = min(pane["bottom"] - 60, min(source["height"], receiver["height"]) - 140)
    if low >= high or pane["right"] - pane["left"] <= 144:
        raise RuntimeError(f"no safe physical drop interior in {source=} {receiver=}")
    return min(high - 1, max(low + 1, int(source["height"] * 0.55)))


def _drag_pane_hit(point: dict, destination: dict) -> bool:
    pane = destination["pane"]
    return (point["foregroundHwnd"] == destination["hwnd"]
            and point["overExplorer"] and pane["left"] + 72 < point["x"] < pane["right"] - 72
            and pane["top"] + 45 < point["y"] < pane["bottom"] - 45)


def _prepare_drag_explorer(binding, tag, filename=None):
    return _service_console(binding, build_ui_helpers_ps() + _DRAG_EXPLORER_PS + rf"""
Invoke-MioPhysicalUi {{
    if ([Windows.Forms.Screen]::AllScreens.Length -ne 1) {{ throw 'drag fixture requires one monitor per host' }}
    $root = {_temp_fixture(tag)}
    $null = New-Item -ItemType Directory -Path $root
    $shell = New-Object -ComObject Shell.Application
    try {{ $excluded = @($shell.Windows() | ForEach-Object {{ [long]$_.HWND }}) }}
    finally {{ [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }}
    $manifest = $root + '.windows.json'
    ConvertTo-Json -InputObject @{{ excluded = $excluded; hwnd = 0 }} -Compress |
        Set-Content -LiteralPath $manifest -Encoding UTF8
    {("[IO.File]::WriteAllText((Join-Path $root " + ps_quote(filename) + "), " + ps_quote(tag) + ")") if filename else ""}
    Start-Process explorer.exe -ArgumentList ('/n,"' + $root + '"')
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {{
        $owned = @(Get-DragExplorer $root $excluded)
        if ($owned.Count -eq 1) {{ break }}
        if ($owned.Count -gt 1) {{ throw 'multiple fixture Explorer windows opened' }}
        Start-Sleep -Milliseconds 100
    }} while ($clock.Elapsed.TotalSeconds -lt 9)
    if ($owned.Count -ne 1) {{ throw 'a new fixture Explorer window did not open' }}
    $handle = [IntPtr]$owned[0]
    if (-not [MioWin32Ui]::SetProp($handle, {ps_quote(tag)}, [IntPtr]1)) {{
        throw 'could not mark the fixture-owned Explorer window'
    }}
    ConvertTo-Json -InputObject @{{ excluded = $excluded; hwnd = $handle.ToInt64() }} -Compress |
        Set-Content -LiteralPath ($manifest + '.new') -Encoding UTF8
    [IO.File]::Replace(($manifest + '.new'), $manifest, [NullString]::Value)
    Set-MioForeground $handle 3
    $window = [Windows.Automation.AutomationElement]::FromHandle($handle)
    $scope = [Windows.Automation.TreeScope]::Descendants
    $condition = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ClassNameProperty, 'UIItemsView')
    $clock.Restart()
    do {{
        $view = $window.FindFirst($scope, $condition)
        if ($view -and -not $view.Current.IsOffscreen) {{ break }}
        Start-Sleep -Milliseconds 100
    }} while ($clock.Elapsed.TotalSeconds -lt 5)
    if (-not $view) {{ throw 'Explorer UIItemsView is missing' }}
    $rect = $view.Current.BoundingRectangle
    if ($view.Current.IsOffscreen -or $rect.IsEmpty -or $rect.Width -le 0 -or $rect.Height -le 0 -or
        [MioWin32Ui]::GetForegroundWindow() -ne $handle) {{ throw 'Explorer UIItemsView is not visible in foreground' }}
    $screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
    @{{ hwnd = $handle.ToInt64(); width = $screen.Width; height = $screen.Height; left = $screen.Left; top = $screen.Top
        pane = @{{ left = [int][Math]::Ceiling($rect.Left); top = [int][Math]::Ceiling($rect.Top)
                  right = [int][Math]::Floor($rect.Right); bottom = [int][Math]::Floor($rect.Bottom) }} }} |
        ConvertTo-Json -Compress -Depth 4
}}
""", use_bridge=False)


def _drag_receiver_cursor(receiver, hwnd, timeout=30):
    return _service_console(receiver, build_ui_helpers_ps() + f"""
Invoke-MioPhysicalUi {{
    $point = New-Object MioWin32Ui+POINT
    if (-not [MioWin32Ui]::GetCursorPos([ref]$point)) {{ throw 'cannot query receiver cursor' }}
    @{{ x = $point.X; y = $point.Y; foregroundHwnd = [MioWin32Ui]::GetForegroundWindow().ToInt64()
        overExplorer = [MioWin32Ui]::GetAncestor([MioWin32Ui]::WindowFromPoint($point), 2) -eq [IntPtr]{hwnd}
        buttonDown = [MioWin32Ui]::GetAsyncKeyState(1) -lt 0 }} | ConvertTo-Json -Compress
}}
""", timeout=timeout)


def _start_physical_drag(source, src, filename, approach):
    return _service_console(source, build_ui_helpers_ps() + rf"""
Invoke-MioPhysicalUi {{
    Add-Type -AssemblyName WindowsBase
    $handle = [IntPtr]{src['hwnd']}
    Set-MioForeground $handle 3
    $window = [Windows.Automation.AutomationElement]::FromHandle($handle)
    $name = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::NameProperty, {ps_quote(filename)})
    $listItem = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::ListItem)
    $file = $window.FindFirst([Windows.Automation.TreeScope]::Descendants,
        [Windows.Automation.AndCondition]::new($name, $listItem))
    if (-not $file -or $file.Current.IsOffscreen) {{ throw 'exact fixture file ListItem is not visible' }}
    [Windows.Point]$pt = [Windows.Point]::new(0, 0)
    if (-not $file.TryGetClickablePoint([ref]$pt)) {{
        $rect = $file.Current.BoundingRectangle
        if ($rect.IsEmpty -or $rect.Width -le 0 -or $rect.Height -le 0 -or
            [double]::IsInfinity($rect.Left) -or [double]::IsNaN($rect.Left)) {{
            throw 'fixture ListItem has no physical hit point'
        }}
        $pt = [Windows.Point]::new($rect.Left + [Math]::Min(120.0, $rect.Width / 2.0), $rect.Top + $rect.Height / 2.0)
    }}
    if ([MioWin32Ui]::GetAsyncKeyState(1) -lt 0 -or
        -not [MioWin32Ui]::SetCursorPos([int]$pt.X, [int]$pt.Y)) {{ throw 'could not position the source cursor safely' }}
    try {{
        [MioWin32Ui]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
        # Reach the shared physical row inside the source before moving along it.
        $stagingX = [Math]::Min({approach['x']} - 40, [int]$pt.X + 32)
        for ($i = 1; $i -le 10; $i++) {{
            $row = [int]($pt.Y + ({approach['y']} - $pt.Y) * $i / 10)
            if (-not [MioWin32Ui]::SetCursorPos($stagingX, $row)) {{ throw 'source vertical approach failed' }}
            Start-Sleep -Milliseconds 35
        }}
        for ($i = 1; $i -le 18; $i++) {{
            $x = [int]($stagingX + ({approach['x']} - $stagingX) * $i / 18)
            if (-not [MioWin32Ui]::SetCursorPos($x, {approach['y']})) {{ throw 'source horizontal approach failed' }}
            Start-Sleep -Milliseconds 35
        }}
    }} catch {{
        [MioWin32Ui]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
        throw
    }}
    $cursor = New-Object MioWin32Ui+POINT
    if (-not [MioWin32Ui]::GetCursorPos([ref]$cursor) -or
        $cursor.X -ne {approach['x']} -or $cursor.Y -ne {approach['y']}) {{
        throw 'source cursor did not reach the physical approach point'
    }}
    @{{ x = $cursor.X; y = $cursor.Y }} | ConvertTo-Json -Compress
}}
""")


def _forward_drag_motion(source, delta, count, timeout):
    return _service_console(source, build_ui_helpers_ps() + f"""
if ([MioWin32Ui]::GetAsyncKeyState(1) -ge 0) {{ throw 'source released the drag early' }}
for ($i = 0; $i -lt {count}; $i++) {{
    [MioWin32Ui]::mouse_event(1, {delta}, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 36
}}
@{{ moved = $true }} | ConvertTo-Json -Compress
""", timeout=timeout)


def _drag_focus_cleanup(source, receiver, dest, tag):
    _service_console(source, build_ui_helpers_ps() + """
if ([MioWin32Ui]::GetAsyncKeyState(1) -lt 0) {
    [MioWin32Ui]::keybd_event(0x1B, 0x01, 0, [UIntPtr]::Zero)
    [MioWin32Ui]::keybd_event(0x1B, 0x01, 2, [UIntPtr]::Zero)
    [MioWin32Ui]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
}
@{ released = [MioWin32Ui]::GetAsyncKeyState(1) -ge 0 } | ConvertTo-Json -Compress
""")
    _open_fixture_tab(source, "键鼠共享")
    ui_click(source.target, text="一键强制释放／归还键鼠")
    for binding, hwnd in ((source, 0), (receiver, dest["hwnd"])):
        _open_fixture_tab(binding, "键鼠共享")
        idle, _ = _poll_ui(binding.target, lambda d: any(
            t.startswith("待命 · ") for t in d.get("texts", [])))
        if not idle or _drag_receiver_cursor(binding, hwnd)["buttonDown"]:
            raise RuntimeError(f"[{binding.target.name}] {tag} did not release drag focus and LButton")


def _cleanup_drag_fixture(binding, tag):
    _service_console(binding, build_ui_helpers_ps() + _DRAG_EXPLORER_PS + rf"""
$root = {_temp_fixture(tag)}
$manifest = $root + '.windows.json'
if (Test-Path -LiteralPath $manifest) {{
    $owned = Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json
    $clock = [Diagnostics.Stopwatch]::StartNew()
    # Resolve a late launch by both its unique path and the pre-launch HWND inventory.
    do {{
        $handles = @(Get-DragExplorer $root $owned.excluded)
        if ($owned.hwnd -and [MioWin32Ui]::GetProp([IntPtr][long]$owned.hwnd, {ps_quote(tag)}) -eq [IntPtr]1) {{
            $handles += $owned.hwnd
        }}
        $handles = @($handles | Where-Object {{ $_ -and $_ -notin $owned.excluded }} | Sort-Object -Unique)
        if ($handles.Count -gt 0 -or $clock.Elapsed.TotalSeconds -ge 9) {{ break }}
        Start-Sleep -Milliseconds 150
    }} while ($true)
    foreach ($value in $handles) {{
        $handle = [IntPtr][long]$value
        if ([MioWin32Ui]::IsWindow($handle) -and
            -not [MioWin32Ui]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {{
            throw "could not close fixture Explorer window $value"
        }}
    }}
    $clock.Restart()
    foreach ($value in $handles) {{
        while ([MioWin32Ui]::IsWindow([IntPtr][long]$value)) {{
            if ($clock.Elapsed.TotalSeconds -ge 5) {{ throw "fixture Explorer window $value did not close" }}
            Start-Sleep -Milliseconds 100
        }}
    }}
}}
if (Test-Path -LiteralPath $root) {{ Remove-Item -LiteralPath $root -Recurse -Force }}
foreach ($path in @($manifest, ($manifest + '.new'))) {{
    if (Test-Path -LiteralPath $path) {{ Remove-Item -LiteralPath $path -Force }}
}}
@{{ cleaned = $true }} | ConvertTo-Json -Compress
""", timeout=28)


_BYTE_EQUAL_PS = r"""
function Test-MioExactBytes([string]$path, [byte[]]$expected) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $false }
    $actual = [IO.File]::ReadAllBytes($path)
    if ($actual.Length -ne $expected.Length) { return $false }
    for ($i = 0; $i -lt $expected.Length; $i++) {
        if ($actual[$i] -ne $expected[$i]) { return $false }
    }
    $true
}
"""


def _exercise_service_drag(source: HostBinding, receiver: HostBinding, names: dict, evidence=None) -> dict:
    with _fixture_cleanup() as cleanup:
        return _run_service_drag(source, receiver, names, cleanup, evidence)


def _run_service_drag(source, receiver, names, cleanup, evidence=None):
    receipt = {} if evidence is None else evidence
    tag = "miocube-e2e-drag-" + uuid.uuid4().hex[:12]
    filename = tag + "-payload"  # No extension for Explorer to hide, and distinct from its parent.
    layout = []
    layout_changed = []
    cleanup(lambda: _restore_drag_layouts(layout, layout_changed))
    receipt["layoutBackup"] = {}
    for binding in (source, receiver):
        snapshot = _snapshot_drag_layout(binding, tag)
        receipt["layoutBackup"][binding.target.name] = snapshot["backup"]
        layout.append((binding, snapshot))
    _prepare_product_ui(source, cleanup, diagnostics=True)
    _prepare_product_ui(receiver, cleanup)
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

    _set_debug(source, True)
    _open_fixture_tab(source, "键鼠共享")
    receiver_name = names[receiver.target.name]
    selected = f"已选 {receiver_name}"
    # Selecting the exact peer resets its numeric offset field; the direction action saves 0.
    texts = ui_dump(source.target).get("texts", [])
    ui_click(source.target, text=selected if selected in texts else receiver_name)
    ready, dump = _poll_ui(source.target, lambda d: _layout_status(d["texts"]) and all(label in d.get("texts", []) for label in (
        selected, "右侧", f"禁止 {receiver_name} 控制此设备",
    )))
    if not ready:
        raise RuntimeError(f"could not select the right-side layout for {receiver_name}")
    previous = _layout_status(dump["texts"]).split(" · ", 1)[0]
    layout_changed.append(True)  # A lost reply can still save the layout.
    ui_click(source.target, text="右侧")
    synced, _ = _poll_ui(source.target, lambda d: (
        "已保存的边缘偏移：0 像素" in d.get("texts", []) and any(
            t.startswith("布局 v") and t.endswith(" · 已同步") and t.split(" · ", 1)[0] != previous
            for t in d.get("texts", [])
        )
    ), timeout=25)
    if not synced:
        raise RuntimeError("right-side zero-offset DesktopInput layout did not sync")

    _set_debug(source, False)
    _enable_fixture_setting(receiver, "文件传输", "开启文件接收", "关闭文件接收", cleanup)
    _allow_fixture_files_sender(receiver, names[source.target.name], cleanup)
    cleanup(_cleanup_drag_fixture, receiver, tag)
    dest = _prepare_drag_explorer(receiver, tag)
    cleanup(_cleanup_drag_fixture, source, tag)
    src = _prepare_drag_explorer(source, tag, filename)
    approach = {"x": src["width"] - 2, "y": _drag_safe_y(src, dest)}
    receipt.update(sourceApproach=approach, receiverUIItemsView=dest["pane"], receiverForegroundHwnd=dest["hwnd"])
    original_cursor = _drag_receiver_cursor(receiver, dest["hwnd"])
    cleanup(_drag_focus_cleanup, source, receiver, dest, tag)
    receipt["sourceApproach"] = _start_physical_drag(source, src, filename, approach)

    # A small source movement crosses the seam. Read the resulting receiver
    # position before sending the larger batches; no local receiver input.
    _forward_drag_motion(source, 5, 1, 12)
    def enter(budget):
        point = _drag_receiver_cursor(receiver, dest["hwnd"], budget)
        if (point["foregroundHwnd"] == dest["hwnd"] and 0 <= point["x"] < 100 and
                abs(point["y"] - approach["y"]) <= 2 and
                (point["x"], point["y"]) != (original_cursor["x"], original_cursor["y"])):
            return point
        return None

    entry = _poll_service(enter, "cursor to cross the real drag seam", seconds=15)
    receipt["receiverEntry"] = entry
    def advance(budget):
        deadline = time.monotonic() + budget
        before = _drag_receiver_cursor(receiver, dest["hwnd"], remaining_time(deadline))
        if _drag_pane_hit(before, dest):
            return before
        if before["x"] >= dest["pane"]["right"] - 72 or abs(before["y"] - approach["y"]) > 2:
            raise RuntimeError(f"forwarded cursor missed the receiver pane: {before}")
        # Keep each batch short and choose the next relative move from actual progress.
        gap = dest["pane"]["left"] + 100 - before["x"]
        try:
            _forward_drag_motion(source, 12, max(1, min(8, gap // 18)), remaining_time(deadline))
        except (PsTransportError, subprocess.TimeoutExpired) as error:
            raise RuntimeError("forwarded drag movement outcome is unknown; canceling the fixture drag") from error
        return None

    release = _poll_service(advance, "forwarded cursor inside Explorer UIItemsView", seconds=45)
    receipt["receiverRelease"] = release
    time.sleep(0.35)  # Let Explorer process the remote DragOver before sending LButton up.
    _service_console(source, build_ui_helpers_ps() + """
if ([MioWin32Ui]::GetAsyncKeyState(1) -ge 0) { throw 'source lost LButton before drop' }
[MioWin32Ui]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
@{ buttonUp = $true } | ConvertTo-Json -Compress
""")

    def verify_drop(budget):
        return _service_console(receiver, _BYTE_EQUAL_PS + rf"""
$path = Join-Path {_temp_fixture(tag)} {ps_quote(filename)}
$match = Test-MioExactBytes $path ([Text.Encoding]::UTF8.GetBytes({ps_quote(tag)}))
@{{ exactDropBytes = $match }} | ConvertTo-Json -Compress
""", timeout=budget)["exactDropBytes"]

    _poll_service(verify_drop, "the exact drag payload in the receiver Explorer folder", seconds=30)
    receipt.update(direction="initiator-right-to-peer", exactDropBytes=True)
    return receipt


_CONN4_DETACHED_PS = r"""
# A real Conn #1 client (kernel-authenticated PID/Session ID), deliberately
# without the file-data sibling lease, asks to enable file reception.
$access = [IO.Pipes.PipeAccessRights]0x12019b
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'MioCube.User.MioCubeHostService', $access,
    [IO.Pipes.PipeOptions]::Asynchronous, [Security.Principal.TokenImpersonationLevel]::Identification,
    [System.IO.HandleInheritability]::None)
$clock = [Diagnostics.Stopwatch]::StartNew()
function Remaining-McipMs {
    $left = 5000 - [int]$clock.ElapsedMilliseconds
    if ($left -le 0) { throw 'MCIP frame deadline expired' }
    $left
}
function Write-Mcip($frame) {
    $bytes = [Text.Encoding]::UTF8.GetBytes(($frame | ConvertTo-Json -Compress -Depth 8))
    [byte[]]$packet = [byte[]](77,67,73,80,1,0,1,0) + [BitConverter]::GetBytes([uint32]$bytes.Length) + $bytes
    $write = $pipe.WriteAsync($packet, 0, $packet.Length)
    if (-not $write.Wait((Remaining-McipMs))) { throw 'MCIP write timed out' }
}
function Read-McipBytes([int]$count) {
    $bytes = New-Object byte[] $count
    for ($offset = 0; $offset -lt $count; ) {
        $read = $pipe.ReadAsync($bytes, $offset, $count - $offset)
        if (-not $read.Wait((Remaining-McipMs))) { throw 'MCIP frame read timed out' }
        $received = $read.Result
        if ($received -le 0) { throw "MCIP frame truncated at $offset of $count bytes" }
        $offset += $received
    }
    ,$bytes
}
function Read-Mcip {
    [byte[]]$header = Read-McipBytes 12
    if ([BitConverter]::ToString($header, 0, 8) -ne '4D-43-49-50-01-00-01-00') { throw 'invalid MCIP header' }
    $len = [BitConverter]::ToUInt32($header, 8)
    if ($len -lt 2 -or $len -gt 262144) { throw "invalid MCIP declared length $len" }
    [byte[]]$payload = Read-McipBytes ([int]$len)
    [Text.UTF8Encoding]::new($false, $true).GetString($payload) | ConvertFrom-Json
}
try {
    $pipe.Connect(1500)
    [uint32]$pidFromPipe = 0
    if (-not [MioE2ePipe]::GetNamedPipeServerProcessId($pipe.SafePipeHandle, [ref]$pidFromPipe) -or
        $pidFromPipe -ne $MioCubeServicePid) { throw 'detached Conn #1 is not served by the original SCM PID' }
    Write-Mcip @{ type='hello'; role='user_companion'; pid=$PID; session_id=1; protocol_version=1 }
    $welcome = Read-Mcip
    if ($welcome.type -eq 'shutdown' -and $welcome.reason -like 'another MioCube companion UI is already attached*') {
        @{ code = 'companion_detaching'; servicePid = $pidFromPipe } | ConvertTo-Json -Compress
        return
    }
    if ($welcome.type -ne 'welcome' -or $welcome.active_console_session -ne 1 -or $welcome.service_pid -ne $pidFromPipe) {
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
    stopped = None

    def restore_companion():
        restored, _ = _service_layout([receiver])
        replacement = restored[0]
        if (stopped and (replacement.target.companion_pid == stopped["companionPid"] or
                         replacement.target.service_pid != stopped["servicePid"])):
            raise RuntimeError("replacement companion is not a new process under the original SCM PID")
        with _fixture_cleanup() as restore:
            _prepare_product_ui(replacement, restore)
            _open_fixture_tab(replacement, "文件传输")
            # This label requires a live Conn #4 attachment, not just a window.
            location = _detect_peer_receive_dir(replacement)
        attached = _service_admin(replacement, _SERVICE_PROCS_PS + rf"""
Confirm-MioServiceProcess
if ($companions.Count -ne 1 -or $companions[0].ProcessId -ne {replacement.target.companion_pid}) {{
    throw 'the companion changed during the live Conn #4 probe'
}}
@{{ servicePid = $svc.ProcessId; companionPid = $companions[0].ProcessId }} | ConvertTo-Json -Compress
""")
        evidence["companionRestored"] = {**attached, "conn4ReceiveDirectory": location}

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

        started = time.monotonic()

        def detached(budget):
            result = _service_console(receiver, _PIPE_SERVER_PID_PS + _CONN4_DETACHED_PS, timeout=min(budget, 12))
            if result["servicePid"] != stopped["servicePid"]:
                raise RuntimeError("service changed while the companion was stopped")
            return result if result["code"] == "NO_INTERACTIVE_COMPANION" else None

        denied = _poll_service(detached, "service to release the terminated companion lease", seconds=35)
        evidence["detached"] = {**denied, "leaseReleaseSeconds": round(time.monotonic() - started, 2)}


_CLI_DENIAL_PS = r"""
$snapshot = (Invoke-MioCli @('status')).snapshot
if ($snapshot.host_mode -ne 'windows_service' -or $snapshot.access_tier -ne 'read_only') {
    throw 'expected successful read-only status on the service CLI pipe'
}
$peers = Invoke-MioCli @('peers')
if (@($peers.peers | Where-Object node_id -CEQ $expectedPeer).Count -ne 1) {
    throw 'read-only peers output omitted the fixture peer'
}
# Handle 0 is not allocated; authorization must reject this before lookup.
$operatorDenial = (Invoke-MioCli @('forward', 'rm', '0') 4).code
$adminDenial = (Invoke-MioCli @('set', '--clear-operator') 4).code
if ($operatorDenial -cne 'permission_denied' -or $adminDenial -cne 'permission_denied') {
    throw 'mutation failed without the permission_denied code'
}
@{ token = $token; nodeId = $snapshot.node_id; tier = $snapshot.access_tier
   denial = $operatorDenial; operatorExit = 4; adminDenial = $adminDenial; adminExit = 4 } |
    ConvertTo-Json -Compress -Depth 5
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


def _prepare_service_ui_operators(bindings: list[HostBinding], cleanup):
    _console_preflight(bindings)
    for binding in bindings:
        original = _service_status(binding)["operator"]
        console = _service_console(binding, _CLI_PHYSICAL_TOKEN_PS + "$token | ConvertTo-Json -Compress")
        if original != console["sid"]:
            cleanup(_set_service_operator, binding, original)
            _set_service_operator(binding, console["sid"])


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


_CLI_TOKEN_PS = _WTS_PROBE_PS + r"""
# WindowsIdentity.Groups omits the logon SID; query the access token directly.
if (-not ('MioE2eToken' -as [type])) {
Add-Type @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class MioE2eToken {
    const int TokenLogonSid = 28;
    const int ERROR_INSUFFICIENT_BUFFER = 122;
    const int ERROR_NOT_FOUND = 1168;

    [DllImport("advapi32.dll", SetLastError=true)]
    static extern bool GetTokenInformation(SafeAccessTokenHandle token, int infoClass,
        IntPtr buffer, int bufferSize, out int returnSize);
    [DllImport("advapi32.dll", ExactSpelling=true, SetLastError=true)]
    static extern bool ConvertSidToStringSidW(IntPtr sid, out IntPtr text);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr memory);

    public static string GetLogonSid(SafeAccessTokenHandle token) {
        int bytes;
        if (GetTokenInformation(token, TokenLogonSid, IntPtr.Zero, 0, out bytes)) return null;
        int error = Marshal.GetLastWin32Error();
        if (error == ERROR_NOT_FOUND) return null;
        if (error != ERROR_INSUFFICIENT_BUFFER) throw new Win32Exception(error);

        IntPtr buffer = Marshal.AllocHGlobal(bytes);
        try {
            if (!GetTokenInformation(token, TokenLogonSid, buffer, bytes, out bytes)) {
                error = Marshal.GetLastWin32Error();
                if (error == ERROR_NOT_FOUND) return null;
                throw new Win32Exception(error);
            }
            if (Marshal.ReadInt32(buffer) == 0) return null;
            // TOKEN_GROUPS starts with a DWORD count, then the pointer-aligned Groups[0].Sid.
            IntPtr sid = Marshal.ReadIntPtr(buffer, IntPtr.Size);
            IntPtr text;
            if (!ConvertSidToStringSidW(sid, out text))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try { return Marshal.PtrToStringUni(text); }
            finally { LocalFree(text); }
        } finally { Marshal.FreeHGlobal(buffer); }
    }
}
'@
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    $token = @{
        sid = $identity.User.Value
        sessionId = (Get-Process -Id $PID).SessionId
        consoleSessionId = [MioE2eWts]::WTSGetActiveConsoleSessionId()
        administratorsEnabled = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
        batch = $principal.IsInRole([Security.Principal.SecurityIdentifier]::new('S-1-5-3'))
        remoteInteractive = $principal.IsInRole([Security.Principal.SecurityIdentifier]::new('S-1-5-14'))
        interactive = $principal.IsInRole([Security.Principal.SecurityIdentifier]::new('S-1-5-4'))
        consoleLogon = $principal.IsInRole([Security.Principal.SecurityIdentifier]::new('S-1-2-1'))
        logonSid = [MioE2eToken]::GetLogonSid($identity.AccessToken)
    }
    $token.rdp = [MioE2eWts]::IsRdp($token.sessionId)
} finally { $identity.Dispose() }
"""

_CLI_PHYSICAL_TOKEN_PS = _CLI_TOKEN_PS + r"""
if ($token.sessionId -ne 1 -or $token.sessionId -ne $token.consoleSessionId -or
    -not $token.interactive -or $token.remoteInteractive -or $token.rdp -or
    $token.administratorsEnabled -or
    -not $token.consoleLogon -or $token.logonSid -notlike 'S-1-5-5-*') {
    throw 'CLI probe requires a non-elevated physical-console logon token'
}
"""

_PIPE_SERVER_PID_PS = r"""
if (-not ('MioE2ePipe' -as [type])) {
Add-Type @'
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class MioE2ePipe {
    [DllImport("kernel32.dll", SetLastError=true)]
    public static extern bool GetNamedPipeServerProcessId(SafePipeHandle pipe, out uint pid);
}
'@
}
"""

_CLI_DACL_RULES_PS = r"""
function Confirm-MioCliDacl($sd) {
    if (-not ($sd.ControlFlags -band [Security.AccessControl.ControlFlags]::DiscretionaryAclProtected) -or
        $null -eq $sd.DiscretionaryAcl -or $sd.DiscretionaryAcl.Count -ne 2) {
        throw 'CLI pipe must have a protected, two-entry DACL'
    }
    $grants = @{}
    foreach ($ace in $sd.DiscretionaryAcl) {
        if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
            $ace.AceFlags -ne [Security.AccessControl.AceFlags]::None -or
            $grants.ContainsKey($ace.SecurityIdentifier.Value)) { throw 'unexpected CLI pipe ACE' }
        $grants[$ace.SecurityIdentifier.Value] = $ace.AccessMask
    }
    if ($grants['S-1-5-18'] -notin @(0x10000000, 0x001f01ff) -or
        $grants['S-1-5-11'] -ne 0x0012019b -or ($grants['S-1-5-11'] -band 0x4)) {
        throw 'CLI pipe does not grant exactly SYSTEM full and Authenticated Users client access'
    }
    $grants
}
"""


_CLI_DACL_PS = _SERVICE_PROCS_PS + _PIPE_SERVER_PID_PS + _CLI_DACL_RULES_PS + r"""
Confirm-MioServiceProcess
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', 'MioCube.Cli.MioCubeHostService',
    [IO.Pipes.PipeAccessRights]0x0012019b, [IO.Pipes.PipeOptions]::None,
    [Security.Principal.TokenImpersonationLevel]::Identification, [IO.HandleInheritability]::None)
try {
    $pipe.Connect(3000)
    [uint32]$serverPid = 0
    if (-not [MioE2ePipe]::GetNamedPipeServerProcessId($pipe.SafePipeHandle, [ref]$serverPid) -or
        $serverPid -ne $svc.ProcessId) { throw 'live CLI pipe is not served by the verified SCM PID' }
    $sd = [Security.AccessControl.RawSecurityDescriptor]::new(
        $pipe.GetAccessControl().GetSecurityDescriptorBinaryForm(), 0)
    $grants = Confirm-MioCliDacl $sd
    @{ servicePid = $serverPid; protected = $true; grants = $grants
       sddl = $sd.GetSddlForm([Security.AccessControl.AccessControlSections]::Access) } |
        ConvertTo-Json -Compress -Depth 4
} finally { $pipe.Dispose() }
"""


def _cli_denial_body(peer_id: str) -> str:
    return f"$expectedPeer = {ps_quote(peer_id)}\n" + _SERVICE_CLI_PS + _CLI_DENIAL_PS


_LSA_RIGHTS_PS = r"""
if (-not ("MioE2eLsa" -as [type])) {
Add-Type @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.Principal;

public static class MioE2eLsa {
    private const uint PolicyAccess = 0x00000810; // POLICY_LOOKUP_NAMES | POLICY_CREATE_ACCOUNT
    private const int StatusObjectNameNotFound = unchecked((int)0xC0000034);

    [StructLayout(LayoutKind.Sequential)]
    private struct LSA_UNICODE_STRING {
        public ushort Length;
        public ushort MaximumLength;
        public IntPtr Buffer;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct LSA_OBJECT_ATTRIBUTES {
        public int Length;
        public IntPtr RootDirectory;
        public IntPtr ObjectName;
        public uint Attributes;
        public IntPtr SecurityDescriptor;
        public IntPtr SecurityQualityOfService;
    }

    [DllImport("advapi32.dll")]
    private static extern int LsaOpenPolicy(IntPtr systemName, ref LSA_OBJECT_ATTRIBUTES attributes,
        uint desiredAccess, out IntPtr policy);

    [DllImport("advapi32.dll")]
    private static extern int LsaAddAccountRights(IntPtr policy, byte[] sid,
        ref LSA_UNICODE_STRING rights, uint count);

    [DllImport("advapi32.dll")]
    private static extern int LsaRemoveAccountRights(IntPtr policy, byte[] sid,
        [MarshalAs(UnmanagedType.U1)] bool allRights, ref LSA_UNICODE_STRING rights, uint count);

    [DllImport("advapi32.dll")]
    private static extern int LsaClose(IntPtr policy);

    [DllImport("advapi32.dll")]
    private static extern uint LsaNtStatusToWinError(int status);

    public static void Grant(string sid, string right) { ChangeRight(sid, right, true); }
    public static void Revoke(string sid, string right) { ChangeRight(sid, right, false); }

    private static void ChangeRight(string sid, string right, bool grant) {
        var account = new SecurityIdentifier(sid);
        var sidBytes = new byte[account.BinaryLength];
        account.GetBinaryForm(sidBytes, 0);
        var attributes = new LSA_OBJECT_ATTRIBUTES { Length = Marshal.SizeOf(typeof(LSA_OBJECT_ATTRIBUTES)) };
        IntPtr policy;
        int status = LsaOpenPolicy(IntPtr.Zero, ref attributes, PolicyAccess, out policy);
        if (status != 0) throw new Win32Exception((int)LsaNtStatusToWinError(status));

        try {
            var rights = new LSA_UNICODE_STRING {
                Length = (ushort)(right.Length * 2),
                MaximumLength = (ushort)((right.Length + 1) * 2),
                Buffer = Marshal.StringToHGlobalUni(right)
            };
            try {
                status = grant ? LsaAddAccountRights(policy, sidBytes, ref rights, 1)
                    : LsaRemoveAccountRights(policy, sidBytes, false, ref rights, 1);
                if (status != 0 && (grant || status != StatusObjectNameNotFound))
                    throw new Win32Exception((int)LsaNtStatusToWinError(status));
            } finally { Marshal.FreeHGlobal(rights.Buffer); }
        } finally { LsaClose(policy); }
    }
}
'@
}
"""


def _remove_cli_fixture_user(binding: HostBinding, account: str) -> None:
    _service_admin(binding, _LSA_RIGHTS_PS + f"""
$user = Get-LocalUser -Name {ps_quote(account)} -ErrorAction SilentlyContinue
if ($user) {{
    try {{
        # ProfSvc can keep the profile loaded after the last batch process exits.
        $owner = "$env:COMPUTERNAME\\$($user.Name)"
        $clock = [Diagnostics.Stopwatch]::StartNew()
        do {{
            try {{
                $running = Get-Process -IncludeUserName | Where-Object UserName -EQ $owner |
                    Select-Object -First 1
                if ($running) {{ throw "fixture user still owns process $($running.Id)" }}
                $profile = Get-CimInstance Win32_UserProfile -Filter "SID='$($user.SID.Value)'"
                if ($profile) {{
                    if ($profile.Special -or $profile.Loaded) {{ throw 'fixture user profile is still in use' }}
                    Remove-CimInstance -InputObject $profile -ErrorAction Stop
                }}
                $profileError = $null
                break
            }} catch {{
                $profileError = $_
            }}
            $sleepMs = [Math]::Min(500, 15000 - $clock.ElapsedMilliseconds)
            if ($sleepMs -gt 0) {{ Start-Sleep -Milliseconds $sleepMs }}
        }} while ($clock.ElapsedMilliseconds -lt 15000)
        if ($profileError) {{ throw $profileError }}
    }} finally {{
        try {{
            [MioE2eLsa]::Revoke($user.SID.Value, "SeBatchLogonRight")
        }} finally {{ Remove-LocalUser -SID $user.SID }}
    }}
}}
if (Get-LocalUser -Name {ps_quote(account)} -ErrorAction SilentlyContinue) {{ throw 'fixture user still exists' }}
@{{ removed = $true }} | ConvertTo-Json -Compress
""")


def _create_cli_fixture_user(binding: HostBinding, account: str, password: str) -> str:
    result = _service_admin(binding, _LSA_RIGHTS_PS + f"""
$password = ConvertTo-SecureString {ps_quote(password)} -AsPlainText -Force
$user = New-LocalUser -Name {ps_quote(account)} -Password $password -Description 'MioCube CLI E2E batch fixture'
$users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
if (-not (Get-LocalGroupMember -SID $users | Where-Object SID -EQ $user.SID)) {{
    Add-LocalGroupMember -SID $users -Member $user
}}
[MioE2eLsa]::Grant($user.SID.Value, "SeBatchLogonRight")
@{{ sid = $user.SID.Value }} | ConvertTo-Json -Compress
""")
    return result["sid"]


def _service_rdp_denial(binding: HostBinding, peer_id: str) -> dict:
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
    return _scheduled_cli_denial(binding, peer_id, rdp["account"], rdp["sid"], session_id=rdp["id"])


_CLI_BATCH_LAUNCHER_PS = r"""
$ErrorActionPreference = 'Stop'
$passwordFile = Join-Path $PSScriptRoot 'password.txt'
$launchStatus = Join-Path $PSScriptRoot 'launch.json'
try {
    try { $password = [IO.File]::ReadAllText($passwordFile) }
    finally { Remove-Item -LiteralPath $passwordFile -Force }
    Add-Type @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class MioE2eBatchProbe {
    const int LOGON32_LOGON_BATCH = 4;
    const uint WAIT_OBJECT_0 = 0;
    const uint WAIT_TIMEOUT = 258;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct STARTUPINFO {
        public int cb;
        public string lpReserved, lpDesktop, lpTitle;
        public uint dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public ushort wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION {
        public IntPtr hProcess, hThread;
        public uint dwProcessId, dwThreadId;
    }

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    static extern bool LogonUserW(string user, string domain, string password, int logonType, int provider,
        out IntPtr token);
    [DllImport("userenv.dll", SetLastError = true)]
    static extern bool CreateEnvironmentBlock(out IntPtr env, IntPtr token, bool inherit);
    [DllImport("userenv.dll")]
    static extern bool DestroyEnvironmentBlock(IntPtr env);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    static extern bool CreateProcessAsUserW(IntPtr token, string app, StringBuilder cmdLine,
        IntPtr processAttributes, IntPtr threadAttributes, bool inheritHandles, uint flags, IntPtr env,
        string currentDirectory, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint WaitForSingleObject(IntPtr handle, uint timeout);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool TerminateProcess(IntPtr process, uint exitCode);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetExitCodeProcess(IntPtr process, out uint exitCode);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);

    static Win32Exception Failed(string api) {
        int error = Marshal.GetLastWin32Error();
        return new Win32Exception(error, api + " failed (" + error + "): " + new Win32Exception(error).Message);
    }

    public static void Run(string user, string password, string app, string command) {
        IntPtr token;
        if (!LogonUserW(user, ".", password, LOGON32_LOGON_BATCH, 0, out token))
            throw Failed("LogonUserW");

        PROCESS_INFORMATION pi;
        try {
            IntPtr env;
            if (!CreateEnvironmentBlock(out env, token, false)) throw Failed("CreateEnvironmentBlock");
            try {
                var si = new STARTUPINFO { cb = Marshal.SizeOf(typeof(STARTUPINFO)), lpDesktop = "" };
                var cmdLine = new StringBuilder(command);
                // CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
                if (!CreateProcessAsUserW(token, app, cmdLine, IntPtr.Zero, IntPtr.Zero, false,
                        0x08000400u, env, null, ref si, out pi))
                    throw Failed("CreateProcessAsUserW");
            } finally { DestroyEnvironmentBlock(env); }
        } finally { CloseHandle(token); }

        CloseHandle(pi.hThread);
        try {
            uint wait = WaitForSingleObject(pi.hProcess, 20000);
            if (wait == WAIT_TIMEOUT) {
                if (!TerminateProcess(pi.hProcess, 1)) throw Failed("TerminateProcess");
                if (WaitForSingleObject(pi.hProcess, 2000) != WAIT_OBJECT_0)
                    throw new TimeoutException("batch CLI probe did not exit after termination");
                throw new TimeoutException("batch CLI probe exceeded its 20-second limit");
            }
            if (wait != WAIT_OBJECT_0) throw Failed("WaitForSingleObject");
            uint exitCode;
            if (!GetExitCodeProcess(pi.hProcess, out exitCode)) throw Failed("GetExitCodeProcess");
            if (exitCode != 0) throw new InvalidOperationException("batch CLI probe exited with code " + exitCode);
        } finally { CloseHandle(pi.hProcess); }
    }
}
'@
    $app = Join-Path $PSHOME 'powershell.exe'
    $probe = Join-Path (Split-Path -Parent $PSScriptRoot) 'probe.ps1'
    $command = '"{0}" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "{1}"' -f $app, $probe
    [MioE2eBatchProbe]::Run($account, $password, $app, $command)
    $status = @{ ok = $true }
} catch {
    $status = @{ error = $_.Exception.GetBaseException().Message }
}
[IO.File]::WriteAllText(($launchStatus + '.new'), ($status | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
[IO.File]::Move(($launchStatus + '.new'), $launchStatus)
"""


def _scheduled_cli_denial(binding, peer_id, account, sid, *, password=None, session_id=None) -> dict:
    batch = session_id is None
    child = (
        f"$installDir = {_service_dir(binding)}\n" + _CLI_TOKEN_PS +
        f"""
if ($token.sid -cne {ps_quote(sid)} -or $token.administratorsEnabled -or
    $token.sessionId -eq $token.consoleSessionId) {{ throw 'unexpected scheduled CLI token' }}
""" + ("""
if (-not $token.batch -or $token.interactive -or $token.remoteInteractive -or $token.rdp) { throw 'expected a noninteractive batch logon' }
""" if batch else f"""
if (-not $token.rdp -or -not $token.interactive -or -not $token.remoteInteractive -or $token.sessionId -ne {int(session_id)}) {{
    throw 'expected the selected non-elevated RDP logon'
}}
""") + _cli_denial_body(peer_id)
    )
    stage_launcher = temp_setup = read_launcher_status = ""
    if batch:
        # Schedule SYSTEM, not the fixture user: a password task would load the
        # fixture profile on LTSC. The launcher creates only its Batch token.
        launcher = f"$account = {ps_quote(account)}\n" + _CLI_BATCH_LAUNCHER_PS
        stage_launcher = f"""
    $secretDir = Join-Path $root 'launcher'
    $null = New-Item -ItemType Directory -Path $secretDir
    & icacls.exe $secretDir /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw 'could not restrict access to the batch CLI launcher' }}
    $launcher = Join-Path $secretDir 'launch.ps1'
    $launchStatus = Join-Path $secretDir 'launch.json'
    [IO.File]::WriteAllText($launcher, {ps_quote(launcher)}, [Text.UTF8Encoding]::new($true))
    [IO.File]::WriteAllText((Join-Path $secretDir 'password.txt'), {ps_quote(password)}, [Text.UTF8Encoding]::new($false))
"""
        temp_setup = """    $env:TEMP = Join-Path $resultDir 'tmp'
    $env:TMP = $env:TEMP
    $null = New-Item -ItemType Directory -Path $env:TEMP -Force
"""
        read_launcher_status = """
    $launchResult = Get-Content -LiteralPath $launchStatus -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($launchResult.error) { throw "batch CLI launcher: $($launchResult.error)" }
    if (-not (Test-Path -LiteralPath $out)) { throw 'batch CLI probe exited without publishing a result' }
"""
    task_user = "'S-1-5-18'" if batch else ps_quote(account)
    logon_type = 5 if batch else 3
    action_script = "$launcher" if batch else "$script"
    register_user = task_user if batch else "$def.Principal.UserId"
    run = "$task.Run($null)" if batch else f"$task.RunEx($null, 4, {int(session_id)}, $null)"
    receipt = "$launchStatus" if batch else "$out"
    finished = f"(Test-Path -LiteralPath {receipt})" + ("" if batch else " -and $task.State -ne 4")
    return _service_admin(binding, rf"""
$root = Join-Path $env:ProgramData ('MioCube-E2E-Cli-' + [guid]::NewGuid().ToString('N'))
$script = Join-Path $root 'probe.ps1'
$resultDir = Join-Path $root 'result'
$out = Join-Path $resultDir 'out.json'
$taskName = Split-Path -Leaf $root
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')
$task = $null
try {{
    $null = New-Item -ItemType Directory -Path $root
    & icacls.exe $root /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' {ps_quote('*' + sid + ':(OI)(CI)RX')} | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw 'could not grant the fixture user read access to its CLI probe' }}
    $null = New-Item -ItemType Directory -Path $resultDir
    & icacls.exe $resultDir /grant:r {ps_quote('*' + sid + ':(OI)(CI)M')} | Out-Null
    if ($LASTEXITCODE -ne 0) {{ throw 'could not grant the fixture user write access to its result directory' }}
    $body = {ps_quote(child)}
    $wrapped = @'
$ErrorActionPreference = 'Stop'
$resultDir = Join-Path $PSScriptRoot 'result'
$output = Join-Path $resultDir 'out.json'
try {{
{temp_setup}    $json = & {{
__PROBE_BODY__
    }}
}} catch {{
    $json = @{{ error = "$_" }} | ConvertTo-Json -Compress
}}
[IO.File]::WriteAllText(($output + '.new'), [string]$json, [Text.UTF8Encoding]::new($false))
[IO.File]::Move(($output + '.new'), $output)
'@
    $wrapped = $wrapped.Replace('__PROBE_BODY__', $body)
    [IO.File]::WriteAllText($script, $wrapped, [Text.UTF8Encoding]::new($true))
{stage_launcher}    $def = $scheduler.NewTask(0)
    $def.Principal.UserId = {task_user}
    $def.Principal.LogonType = {logon_type}
    $def.Principal.RunLevel = {1 if batch else 0}
    $def.Settings.DisallowStartIfOnBatteries = $false
    $def.Settings.StopIfGoingOnBatteries = $false
    $def.Settings.ExecutionTimeLimit = 'PT{35 if batch else 30}S'
    $action = $def.Actions.Create(0)
    $action.Path = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $action.Arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + {action_script} + '"'
    $task = $folder.RegisterTaskDefinition($taskName, $def, 2, {register_user}, $null, {logon_type}, $null)
    $null = {run}
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {{
        Start-Sleep -Milliseconds 100
        if ({finished}) {{ break }}
    }} while ($clock.Elapsed.TotalSeconds -lt {30 if batch else 20})
    if (-not (Test-Path -LiteralPath {receipt})) {{
        throw ('scheduled CLI probe did not publish (Task Scheduler result 0x{{0:X8}})' -f [int]$task.LastTaskResult)
    }}
{read_launcher_status}    $result = Get-Content -LiteralPath $out -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($result.error) {{ throw $result.error }}
    $result | ConvertTo-Json -Compress -Depth 5
}} finally {{
    try {{
        if ($task) {{
            try {{ if ($task.State -eq 4) {{ $task.Stop(0) }} }}
            finally {{ $folder.DeleteTask($taskName, 0) }}
        }}
    }} finally {{ if (Test-Path -LiteralPath $root) {{ Remove-Item -LiteralPath $root -Recurse -Force }} }}
}}
""", timeout=45 if batch else 40)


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


def _check_cli_denial(result, expected_node, expected_sid):
    if (result["nodeId"] != expected_node or result["token"]["sid"] != expected_sid or
            result["tier"] != "read_only" or result["operatorExit"] != 4 or result["adminExit"] != 4 or
            result["denial"] != "permission_denied" or result["adminDenial"] != "permission_denied"):
        raise RuntimeError(f"unexpected read-only CLI authorization result: {result}")


def _service_cli(args, bindings, run_dir, evidence):
    initiator, peer = bindings
    _console_preflight(bindings)
    process = _service_admin(initiator, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
@{ servicePid = $svc.ProcessId } | ConvertTo-Json -Compress
""")
    initiator = replace(initiator, target=replace(initiator.target, service_pid=process["servicePid"]))
    evidence["pipeDacl"] = _service_admin(initiator, _CLI_DACL_PS)
    admin = _service_status(initiator)
    remote = _service_status(peer)
    if admin["access_tier"] != "admin" or remote["access_tier"] != "admin":
        raise RuntimeError("elevated Windows operations tokens are required for the admin and fixture probes")
    if admin["stage"] != "running" or remote["stage"] != "running" or admin["network_id"] != remote["network_id"]:
        raise RuntimeError("CLI acceptance requires two running nodes on the same service fixture network")
    original_operator = admin["operator"]
    peer_id = remote["node_id"]
    account = "MioCli-" + uuid.uuid4().hex[:12]
    password = "Mio!" + uuid.uuid4().hex
    console = _service_console(initiator, _CLI_PHYSICAL_TOKEN_PS + "$token | ConvertTo-Json -Compress")
    with _fixture_cleanup() as cleanup:
        cleanup(_remove_cli_fixture_user, initiator, account)
        cleanup(_set_service_operator, initiator, original_operator)
        batch_sid = _create_cli_fixture_user(initiator, account, password)
        if batch_sid == console["sid"]:
            raise RuntimeError("batch fixture SID matches the physical-console account")
        _set_service_operator(initiator, console["sid"])
        positive = _service_console(initiator, _CLI_PHYSICAL_TOKEN_PS + _SERVICE_CLI_PS + """
@{ token = $token; status = (Invoke-MioCli @('status')).snapshot
   peers = (Invoke-MioCli @('peers')).peers } | ConvertTo-Json -Compress -Depth 10
""")
        status = positive["status"]
        if positive["token"] != console or status["access_tier"] != "operator" or status["node_id"] != admin["node_id"]:
            raise RuntimeError("matching physical-console token did not receive the operator tier on the service node")
        evidence["operator"] = daily = positive

        _set_service_operator(initiator, batch_sid)
        mismatch = _service_console(initiator, _CLI_PHYSICAL_TOKEN_PS + _cli_denial_body(peer_id))
        _check_cli_denial(mismatch, admin["node_id"], console["sid"])
        if mismatch["token"] != console:
            raise RuntimeError("SID-mismatch probe did not reuse the physical-console logon")
        evidence["nonOperator"] = {**mismatch, "configuredSid": batch_sid}

        batch = _scheduled_cli_denial(initiator, peer_id, account, batch_sid, password=password)
        _check_cli_denial(batch, admin["node_id"], batch_sid)
        if (batch["token"]["administratorsEnabled"] or not batch["token"]["batch"] or
                batch["token"]["interactive"] or batch["token"]["sessionId"] == console["sessionId"]):
            raise RuntimeError("matching batch SID did not run under a non-elevated non-console logon")
        evidence["batch"] = {**batch, "configuredSid": batch_sid}
        if args.require_rdp_session:
            rdp = _service_rdp_denial(initiator, peer_id)
            _check_cli_denial(rdp, admin["node_id"], rdp["token"]["sid"])
            evidence["rdp"] = rdp

        _set_service_operator(initiator, console["sid"])
        if not any(row["node_id"] == peer_id for row in daily["peers"]):
            raise RuntimeError("operator peers output omitted the fixture peer")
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
        _service_admin(initiator, _SERVICE_PROCS_PS + """
Confirm-MioServiceProcess
@{ servicePid = $svc.ProcessId } | ConvertTo-Json -Compress
""")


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
    unsafe_after = None
    for name in args.service_scenarios:
        started = time.monotonic()
        result = {"scenario": name, "ok": False, "checks": {}}
        try:
            if unsafe_after:
                raise RuntimeError(f"fixture reconciliation is required after {unsafe_after}; scenario not run")
            with _fixture_cleanup() as cleanup:
                if name in ("desktop-agent", "collab-conn3", "files-conn4"):
                    _prepare_service_ui_operators(bindings, cleanup)
                dispatch[name](args, bindings, run_dir, result["checks"])
            result["ok"] = True
        except Exception as error:
            result["error"] = str(error)
            if getattr(error, "__notes__", None):
                result["cleanupErrors"] = error.__notes__
            if isinstance(error, FixtureCleanupError) or any(
                n.startswith("fixture cleanup failed:") for n in getattr(error, "__notes__", ())
            ):
                unsafe_after = name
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
    parser.add_argument("--require-rdp-session", action="store_true",
                        help="Also verify a concurrent RDP logon in cli-localapi (multi-session Windows only).")
    return parser


def _distinct_machines(bindings: list[HostBinding]) -> bool:
    identities = {
        run_powershell_json(binding.target, r"""
@{ id = (Get-ItemPropertyValue -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Cryptography' -Name MachineGuid) } |
    ConvertTo-Json -Compress
""")["id"].lower()
        for binding in bindings
    }
    return len(identities) == len(bindings)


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
    cold = args.service_mode and args.service_scenarios == ["cold-install"]
    if not cold and not _distinct_machines(bindings):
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
                                **({"cleanupErrors": sub_exc.__notes__} if getattr(sub_exc, "__notes__", None) else {}),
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
