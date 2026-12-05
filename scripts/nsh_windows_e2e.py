#!/usr/bin/env python3
"""Reusable dual-machine Windows NSH feature-debugging & E2E verification runner.

Drives real running `MioCube-Onboarding.exe` instances across two Windows hosts
(e.g. `--pair main-laptop` or `--pair laptop-u22sz`) through Console Session 1
UIAutomation, Win32 OLE/STA clipboard, `--share` IPC handoff, and structured
`link-*.log` / `panic-*.log` verification.

Scenarios:
- `link`      : direct path health, live Ping rounds, and continuous `通道 1流`
                throughput probe with manual `停止测速`.
- `clipboard` : plain-text relay + zero-spool virtual file paste (`OleGetClipboard`
                -> `IDataObjectAsyncCapability::StartOperation` -> `IStream::CopyTo`)
                with bit-exact SHA-256 and `%TEMP%\\MioCube-Clipboard-*.tmp` check.
- `files`     : real `--data-dir <profile> --share <dir>` handoff -> send to peer
                -> verify received directory tree & SHA-256 on disk.
- `input`     : DesktopInput tab status, peer monitor geometry sync, and sanitized
                diagnostic summary clipboard copy check.
- `stream`    : DesktopStream host allow -> viewer hardware decode (`d3d11va` / FPS /
                kbps) -> verify same-peer `已因桌面串流暂停` -> clean viewer close.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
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
from nsh_windows_ops import (
    DEFAULT_PAIRS_FILE,
    HostBinding,
    build_status_ps,
    deploy_host,
    ensure_media_runtime,
    exec_ps_on_host,
    fetch_logs,
    parse_exec_ps_json,
    prepare_deploy_binary,
    resolve_binary,
    resolve_bindings,
    run_doctor,
    run_powershell_json,
    sha256_file,
    start_host,
    stop_host,
    ui_click,
    ui_dump,
    ui_screenshot,
)
from windows_interactive import quote as ps_quote

ALL_SCENARIOS = ("link", "clipboard", "files", "input", "stream")
CORE_SCENARIOS = ("link", "clipboard", "files", "input")
DEFAULT_KEEP_RUNS = 3
SECRET_PATTERNS = ("token=", "secret=", "private_key", "Bearer ", "sk-")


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


def allocate_run_dir(runs_root: Path | None = None, *, keep: int = DEFAULT_KEEP_RUNS) -> Path:
    root = (runs_root or (ARTIFACTS / "runs")).resolve()
    root.mkdir(parents=True, exist_ok=True)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_dir = root / f"win-e2e-{stamp}-{uuid.uuid4().hex[:6]}"
    run_dir.mkdir(parents=True, exist_ok=False)
    existing = sorted(
        (p for p in root.iterdir() if p.is_dir() and p.name.startswith("win-e2e-")),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    for stale in existing[max(1, keep) :]:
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


def _ensure_toggle_on(binding: HostBinding, *, tab: str, enable_button: str) -> bool:
    ui_click(binding.target, text=tab)
    dump = ui_dump(binding.target)
    if any(t == enable_button for t in dump.get("texts") or []):
        ui_click(binding.target, text=enable_button)
        time.sleep(0.8)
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
if ([System.Windows.Forms.Clipboard]::ContainsText()) {
    $txt = [System.Windows.Forms.Clipboard]::GetText()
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
) -> dict:
    peer_name = names[peer.target.name]
    ui_click(initiator.target, text="链路信息")
    dump0 = ui_dump(initiator.target)
    anchor = _find_anchor(dump0, peer_name)

    # Stop any leftover active ping or throughput run before starting cleanly.
    if any(t == "停止 Ping" for t in dump0.get("texts") or []):
        try:
            ui_click(initiator.target, text="停止 Ping", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            ui_click(initiator.target, text="停止 Ping")
        time.sleep(0.4)
    if any(t == "停止测速" for t in dump0.get("texts") or []):
        try:
            ui_click(initiator.target, text="停止测速", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            ui_click(initiator.target, text="停止测速")
        time.sleep(0.4)

    # 1. Live Ping verification
    ui_click(initiator.target, text="Ping", after_text=anchor, after_exact=bool(anchor))
    ping_line = None
    shot_ping = None
    try:
        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline:
            time.sleep(1.2)
            d = ui_dump(initiator.target)
            hits = [t for t in d.get("texts") or [] if "Ping #" in t and "成功" in t]
            if hits:
                ping_line = hits[0]
                break
        shot_ping = _maybe_shot(screenshots, initiator, run_dir, "link-ping.png")
    finally:
        try:
            ui_click(initiator.target, text="停止 Ping", after_text=anchor, after_exact=bool(anchor))
        except RuntimeError:
            pass
    if not ping_line:
        raise RuntimeError(f"Ping did not record a successful round on {initiator.target.name}")

    # 2. Continuous `通道 1流` throughput probe + manual `停止测速`
    before_logs = fetch_logs(
        initiator.target,
        data_dir=initiator.data_dir,
        kind="link",
        tail=200,
        event_filter="link-throughput",
    )
    before_count = len(before_logs.get("lines") or [])

    ui_click(initiator.target, text="通道 1流", after_text=anchor, after_exact=bool(anchor))
    try:
        time.sleep(5.5)
        shot_probe = _maybe_shot(screenshots, initiator, run_dir, "link-throughput.png")
    finally:
        ui_click(initiator.target, text="停止测速", after_text=anchor, after_exact=bool(anchor))

    tp_record = None
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        time.sleep(1.0)
        after_logs = fetch_logs(
            initiator.target,
            data_dir=initiator.data_dir,
            kind="link",
            tail=200,
            event_filter="link-throughput",
        )
        lines = after_logs.get("lines") or []
        if len(lines) > before_count:
            for raw in reversed(lines[before_count:]):
                try:
                    obj = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                if obj.get("event") == "link-throughput":
                    tp_record = obj
                    break
            if tp_record is not None:
                break

    if tp_record is None:
        raise RuntimeError("link-throughput log event not recorded after stopping 通道 1流")
    detail = tp_record.get("detail") or {}
    mbps = float(detail.get("mbps") or 0.0)
    elapsed_ms = int(detail.get("elapsedMs") or 0)
    path_switches = int(detail.get("pathSwitches") or 0)
    if mbps <= 0.0:
        raise RuntimeError(f"channel-1 throughput reported non-positive mbps: {detail}")
    selected_path = detail.get("selectedPath")
    if selected_path is None:
        for ep in detail.get("endPaths") or []:
            if ep.get("selected"):
                selected_path = ep.get("pathId")
                break
    return {
        "ok": True,
        "peerAnchor": anchor,
        "pingLine": ping_line,
        "throughput": {
            "mode": detail.get("mode"),
            "mbps": round(mbps, 2),
            "elapsedMs": elapsed_ms,
            "pathSwitches": path_switches,
            "selectedPath": selected_path,
            "result": tp_record.get("result"),
        },
        "screenshots": [s for s in (shot_ping, shot_probe) if s],
    }


def run_clipboard_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    run_dir: Path,
    *,
    file_mb: int,
    screenshots: bool,
) -> dict:
    toggled = {
        initiator.target.name: {
            "clipboard": _ensure_toggle_on(initiator, tab="剪贴板", enable_button="开启剪贴板接力"),
            "files": _ensure_toggle_on(initiator, tab="分享文件", enable_button="开启文件接收"),
        },
        peer.target.name: {
            "clipboard": _ensure_toggle_on(peer, tab="剪贴板", enable_button="开启剪贴板接力"),
            "files": _ensure_toggle_on(peer, tab="分享文件", enable_button="开启文件接收"),
        },
    }
    ui_click(initiator.target, text="剪贴板")
    ui_click(peer.target, text="剪贴板")
    time.sleep(1.0)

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
if (-not $ok) {{ throw 'Clipboard.SetText failed after retries' }}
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
        time.sleep(0.5)
    if received_text != nonce:
        raise RuntimeError(f"clipboard text relay mismatch: expected {nonce!r}, got {received_text!r}")

    # 2. Zero-spool virtual file paste (`CF_HDROP` -> `OleGetClipboard` + `IStream::CopyTo`)
    tag = f"miocube-e2e-clip-{uuid.uuid4().hex[:8]}"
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
Remove-Item -LiteralPath $dstDir -Recurse -Force -ErrorAction SilentlyContinue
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
    try:
        paste_info = parse_exec_ps_json(
            exec_ps_on_host(peer.target, paste_ps, session1=True, sta=True, timeout=max(90, int(file_mb) * 2 + 45)),
            peer.target.name,
        )
    finally:
        cleanup_ps = f"Remove-Item -LiteralPath {ps_quote(src_info['dir'])} -Recurse -Force -ErrorAction SilentlyContinue; '[ok]'"
        try:
            exec_ps_on_host(initiator.target, cleanup_ps, session1=False, sta=False, timeout=20)
        except Exception:
            pass

    shot_init = _maybe_shot(screenshots, initiator, run_dir, "clipboard-initiator.png")
    shot_peer = _maybe_shot(screenshots, peer, run_dir, "clipboard-peer.png")

    if paste_info["sha256"] != src_info["sha256"]:
        raise RuntimeError(f"clipboard file SHA-256 mismatch: {paste_info['sha256']} != {src_info['sha256']}")
    if paste_info.get("spoolsDuringPaste") or paste_info.get("spoolsAfterPaste"):
        raise RuntimeError(
            f"unexpected temp spool file during sequential clipboard paste: "
            f"during={paste_info.get('spoolsDuringPaste')}, after={paste_info.get('spoolsAfterPaste')}"
        )

    return {
        "ok": True,
        "toggledOn": toggled,
        "textRelay": {"nonce": nonce, "matched": True},
        "virtualFilePaste": {
            "bytes": paste_info["copiedBytes"],
            "seconds": paste_info["seconds"],
            "mbPerSec": paste_info["mbPerSec"],
            "shaMatch": True,
            "sha256": paste_info["sha256"],
            "spoolsDuringPaste": paste_info["spoolsDuringPaste"],
            "spoolsAfterPaste": paste_info["spoolsAfterPaste"],
        },
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


def _detect_peer_receive_dir(peer: HostBinding) -> str:
    dump = ui_dump(peer.target)
    for text in dump.get("texts") or []:
        m = re.search(r"([A-Za-z]:\\[^\r\n]+)", text)
        if m:
            candidate = m.group(1).strip()
            if "Downloads" in candidate or "接收" in text or "目录" in text:
                return candidate
    res = run_powershell_json(
        peer.target,
        "[ordered]@{ dir = (Join-Path $env:USERPROFILE 'Downloads') } | ConvertTo-Json -Compress",
        timeout=20,
    )
    return str(res["dir"])


def run_files_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    file_mb: int,
    screenshots: bool,
) -> dict:
    peer_name = names[peer.target.name]
    _ensure_toggle_on(initiator, tab="分享文件", enable_button="开启文件接收")
    _ensure_toggle_on(peer, tab="分享文件", enable_button="开启文件接收")
    receive_dir = _detect_peer_receive_dir(peer)

    tag = f"miocube-e2e-share-{uuid.uuid4().hex[:8]}"
    share_mb = max(1, min(int(file_mb), 8))
    size_bytes = share_mb * 1024 * 1024
    note_text = f"miocube-files-e2e-{uuid.uuid4().hex}"
    install_expr = (
        ps_quote(initiator.install_dir)
        if initiator.install_dir
        else "Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live'"
    )
    data_expr = ps_quote(initiator.data_dir) if initiator.data_dir else "$null"

    stage_and_share_ps = f"""
$root = Join-Path $env:LOCALAPPDATA ('Temp\\' + {ps_quote(tag)})
$sub = Join-Path $root 'sub'
New-Item -ItemType Directory -Force -Path $sub | Out-Null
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
$exe = Join-Path $installDir 'MioCube-Onboarding.exe'
$argsList = @()
$dataDir = {data_expr}
if ($dataDir) {{ $argsList += @('--data-dir', $dataDir) }}
$argsList += @('--share', $root)
$proc = Start-Process -FilePath $exe -ArgumentList $argsList -WorkingDirectory $installDir -PassThru -Wait
[ordered]@{{
    dir = $root
    folderName = {ps_quote(tag)}
    binSha = $binSha
    noteSha = $noteSha
    shareExit = $proc.ExitCode
}} | ConvertTo-Json -Compress
"""
    src_info = parse_exec_ps_json(
        exec_ps_on_host(initiator.target, stage_and_share_ps, session1=True, sta=True, timeout=60),
        initiator.target.name,
    )
    if int(src_info.get("shareExit") or 0) != 0:
        raise RuntimeError(f"--share handoff exited with {src_info['shareExit']}")

    # Wait for `"发送给 <peer>"` button on initiator UI and click it.
    send_label = f"发送给 {peer_name}"
    clicked_send = None
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        dump = ui_dump(initiator.target)
        hit = next((t for t in dump.get("texts") or [] if t.startswith("发送给 ") and peer_name.lower() in t.lower()), None)
        if hit:
            ui_click(initiator.target, text=hit)
            clicked_send = hit
            break
        time.sleep(0.6)
    if not clicked_send:
        raise RuntimeError(f"button matching {send_label!r} did not appear after --share handoff")

    # Wait for received folder + exact SHA-256 on peer disk.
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
    Start-Sleep -Milliseconds 500
}}
if (-not $foundDir) {{ throw "received folder $folderName did not complete inside $recvRoot within 60s" }}
Start-Sleep -Milliseconds 600
$binSha = (Get-FileHash -LiteralPath (Join-Path $foundDir 'payload.bin') -Algorithm SHA256).Hash.ToLowerInvariant()
$noteSha = (Get-FileHash -LiteralPath (Join-Path $foundDir 'sub\\note.txt') -Algorithm SHA256).Hash.ToLowerInvariant()
Remove-Item -LiteralPath $foundDir -Recurse -Force -ErrorAction SilentlyContinue
[ordered]@{{
    receivedDir = $foundDir
    binSha = $binSha
    noteSha = $noteSha
}} | ConvertTo-Json -Compress
"""
    started = time.monotonic()
    try:
        recv_info = run_powershell_json(peer.target, verify_ps, timeout=80)
    finally:
        cleanup_ps = f"Remove-Item -LiteralPath {ps_quote(src_info['dir'])} -Recurse -Force -ErrorAction SilentlyContinue; '[ok]'"
        try:
            exec_ps_on_host(initiator.target, cleanup_ps, session1=False, sta=False, timeout=20)
        except Exception:
            pass
    elapsed = round(time.monotonic() - started, 2)

    shot_init = _maybe_shot(screenshots, initiator, run_dir, "files-initiator.png")
    shot_peer = _maybe_shot(screenshots, peer, run_dir, "files-peer.png")

    if recv_info["binSha"] != src_info["binSha"] or recv_info["noteSha"] != src_info["noteSha"]:
        raise RuntimeError(f"files SHA-256 mismatch: src={src_info}, recv={recv_info}")

    return {
        "ok": True,
        "clickedSend": clicked_send,
        "receiveDir": receive_dir,
        "bytes": size_bytes,
        "elapsedSeconds": elapsed,
        "binShaMatch": True,
        "noteShaMatch": True,
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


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
    toggled = {
        initiator.target.name: _ensure_toggle_on(initiator, tab="键鼠共享", enable_button="开启键鼠共享"),
        peer.target.name: _ensure_toggle_on(peer, tab="键鼠共享", enable_button="开启键鼠共享"),
    }
    time.sleep(1.0)
    d_init = ui_dump(initiator.target)
    d_peer = ui_dump(peer.target)

    init_texts = d_init.get("texts") or []
    peer_texts = d_peer.get("texts") or []
    init_sees_peer = any(peer_name.lower() in t.lower() for t in init_texts)
    peer_sees_init = any(init_name.lower() in t.lower() for t in peer_texts)

    ui_click(initiator.target, text="复制诊断摘要")
    time.sleep(0.4)
    summary_text = _read_clipboard_text(initiator)
    leaked = [pat for pat in SECRET_PATTERNS if pat.lower() in summary_text.lower()]
    if not summary_text.strip():
        raise RuntimeError("复制诊断摘要 produced empty clipboard text")
    if leaked:
        raise RuntimeError(f"diagnostic summary leaked sensitive token patterns: {leaked}")
    if not init_sees_peer or not peer_sees_init:
        raise RuntimeError(
            f"DesktopInput tab did not show paired device names (init_sees_peer={init_sees_peer}, peer_sees_init={peer_sees_init})"
        )

    shot_init = _maybe_shot(screenshots, initiator, run_dir, "input-initiator.png")
    shot_peer = _maybe_shot(screenshots, peer, run_dir, "input-peer.png")
    return {
        "ok": True,
        "toggledOn": toggled,
        "initSeesPeer": init_sees_peer,
        "peerSeesInit": peer_sees_init,
        "diagnosticSummaryChars": len(summary_text),
        "diagnosticSecretLeaks": leaked,
        "screenshots": [s for s in (shot_init, shot_peer) if s],
    }


def run_stream_scenario(
    initiator: HostBinding,
    peer: HostBinding,
    names: dict[str, str],
    run_dir: Path,
    *,
    screenshots: bool,
) -> dict:
    init_name = names[initiator.target.name]
    peer_name = names[peer.target.name]

    # Host = initiator, Viewer = peer
    ui_click(initiator.target, text="桌面串流")
    host_dump = ui_dump(initiator.target)
    host_anchor = _find_anchor(host_dump, peer_name)
    granted_access = False
    try:
        ui_click(initiator.target, text="开启被控授权", after_text=host_anchor, after_exact=bool(host_anchor))
        granted_access = True
        time.sleep(0.8)
    except RuntimeError:
        # Already allowed (`立即撤权` shown)
        pass

    viewer_opened = False
    media_line = None
    suspended_seen = False
    restored_seen = False
    shot_control = None
    shot_viewer = None
    try:
        ui_click(peer.target, text="桌面串流")
        v_dump = ui_dump(peer.target)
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
                time.sleep(0.5)
        # Prefer H.264 for fastest universal hardware lock
        try:
            ui_click(peer.target, text="H.264", after_text="观看端", after_exact=True)
            time.sleep(0.3)
        except RuntimeError:
            pass
        ui_click(peer.target, text="打开观看窗口", after_text="观看端", after_exact=True)
        viewer_opened = True

        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            time.sleep(1.5)
            d = ui_dump(peer.target)
            for t in d.get("texts") or []:
                if "FPS" in t and "kbps" in t:
                    media_line = t
                    break
            if media_line:
                break
        if not media_line:
            raise RuntimeError("desktop stream viewer did not report active FPS/kbps media metrics within 25s")
        shot_control = _maybe_shot(screenshots, peer, run_dir, "stream-control.png")
        try:
            shot_viewer = _maybe_shot(
                screenshots, peer, run_dir, "stream-viewer.png", window_contains="桌面串流"
            )
        except Exception:
            shot_viewer = None

        # Verify same-peer DesktopInput auto-suspension while viewer is open
        ui_click(peer.target, text="键鼠共享")
        time.sleep(0.5)
        di_dump = ui_dump(peer.target)
        suspended_seen = any("已因桌面串流暂停" in t for t in di_dump.get("texts") or [])

        # Close viewer cleanly and verify suspension clears
        ui_click(peer.target, text="桌面串流")
        time.sleep(0.3)
        ui_click(peer.target, text="关闭观看窗口")
        viewer_opened = False
        time.sleep(1.0)
        ui_click(peer.target, text="键鼠共享")
        time.sleep(0.5)
        di_after = ui_dump(peer.target)
        restored_seen = not any("已因桌面串流暂停" in t for t in di_after.get("texts") or [])
    finally:
        if viewer_opened:
            try:
                ui_click(peer.target, text="桌面串流")
                ui_click(peer.target, text="关闭观看窗口")
            except Exception:
                pass
        if granted_access:
            try:
                ui_click(initiator.target, text="桌面串流")
                ui_click(initiator.target, text="立即撤权", after_text=host_anchor, after_exact=bool(host_anchor))
            except Exception:
                pass

    if not suspended_seen or not restored_seen:
        raise RuntimeError(
            f"DesktopInput arbitration mismatch during stream: suspended={suspended_seen}, restored={restored_seen}"
        )
    return {
        "ok": True,
        "streamHost": initiator.target.name,
        "streamViewer": peer.target.name,
        "mediaLine": media_line,
        "desktopInputSuspended": suspended_seen,
        "desktopInputRestored": restored_seen,
        "screenshots": [s for s in (shot_control, shot_viewer) if s],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", help="named host/profile pair from .artifacts/tools/windows-pairs.json")
    parser.add_argument("--hosts", help="comma-separated two hosts (first=initiator, second=peer)")
    parser.add_argument("--pairs-file", type=Path, default=DEFAULT_PAIRS_FILE, help=argparse.SUPPRESS)
    parser.add_argument(
        "--scenario",
        default="core",
        help="scenarios to run: core (link,clipboard,files,input), all (+stream), or comma-separated list",
    )
    parser.add_argument("--deploy", action="store_true", help="deploy & start both hosts before running scenarios")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--release", action="store_const", const="release", dest="mode")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode")
    parser.set_defaults(mode="release")
    parser.add_argument("--restart", action="store_true", help="stop & start both hosts before running scenarios")
    parser.add_argument("--file-mb", type=int, default=16, help="virtual clipboard file size in MiB (default: 16)")
    parser.add_argument("--screenshots", action="store_true", help="capture Session-1 window screenshots into run dir")
    parser.add_argument("--reverse", action="store_true", help="swap initiator and peer order")
    parser.add_argument(
        "--stream-host",
        choices=("initiator", "peer"),
        default="initiator",
        help="which side acts as desktop stream host (default: initiator; use 'peer' when peer has AMF hardware encoder)",
    )
    parser.add_argument("--wait-direct", type=int, default=25, help="seconds to wait for direct path convergence")
    parser.add_argument("--keep-runs", type=int, default=DEFAULT_KEEP_RUNS, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)

    scenarios = parse_scenarios(args.scenario)
    bindings = resolve_bindings(pair=args.pair, hosts=args.hosts, pairs_file=args.pairs_file)
    if len(bindings) != 2:
        raise SystemExit(f"nsh_windows_e2e.py requires exactly 2 hosts, got {len(bindings)}")
    if args.reverse:
        bindings = [bindings[1], bindings[0]]
    initiator, peer = bindings[0], bindings[1]
    run_dir = allocate_run_dir(keep=args.keep_runs)

    report: dict = {
        "runDir": str(run_dir),
        "initiator": initiator.target.name,
        "peer": peer.target.name,
        "scenarios": scenarios,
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

    report["preDoctor"] = run_doctor(bindings, wait_direct=args.wait_direct)
    if not report["preDoctor"]["healthy"]:
        (run_dir / "summary.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 1

    names = _host_computer_names(bindings)
    report["computerNames"] = names
    all_ok = True
    for name in scenarios:
        t0 = time.monotonic()
        try:
            if name == "link":
                res = run_link_scenario(initiator, peer, names, run_dir, screenshots=args.screenshots)
            elif name == "clipboard":
                res = run_clipboard_scenario(initiator, peer, run_dir, file_mb=args.file_mb, screenshots=args.screenshots)
            elif name == "files":
                res = run_files_scenario(initiator, peer, names, run_dir, file_mb=args.file_mb, screenshots=args.screenshots)
            elif name == "input":
                res = run_input_scenario(initiator, peer, names, run_dir, screenshots=args.screenshots)
            else:
                stream_host, stream_viewer = (peer, initiator) if args.stream_host == "peer" else (initiator, peer)
                res = run_stream_scenario(stream_host, stream_viewer, names, run_dir, screenshots=args.screenshots)
            res["seconds"] = round(time.monotonic() - t0, 2)
            report["results"][name] = res
        except Exception as exc:
            all_ok = False
            report["results"][name] = {
                "ok": False,
                "seconds": round(time.monotonic() - t0, 2),
                "error": str(exc),
            }

    report["postDoctor"] = run_doctor(bindings, wait_direct=10)
    report["totalSeconds"] = round(time.monotonic() - started, 2)
    report["ok"] = all_ok and bool(report["postDoctor"]["healthy"])
    (run_dir / "summary.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
