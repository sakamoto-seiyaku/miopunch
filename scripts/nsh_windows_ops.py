#!/usr/bin/env python3
"""Unified Windows NSH deployment, Session-1 launch, log inspection, and STA runner.

Supports both the local WSL2 Windows host (`main` via `/mnt/c` + `powershell.exe`)
and remote SSH Windows machines (e.g. `laptop`, `u22sz`) with identical semantics:
- Stops running `MioCube-Onboarding.exe` before overwriting binaries;
- Bundles `MioCube-Onboarding.exe` alongside the 5 required `media-runtime/*.dll` files;
- Launches GUI processes or UI automation into interactive Console Session 1 via an
  on-demand `Schedule.Service` task (`LogonType=3, RunLevel=0`) whose registration is
  immediately removed;
- Stages PowerShell scripts with UTF-8 BOM (`utf-8-sig`) and `-Sta` so Windows
  PowerShell 5.1 preserves Chinese UI labels and COM/Clipboard apartments.
"""

from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path, PureWindowsPath
import subprocess
import sys
import tempfile
import uuid
import zipfile

from build_windows_media_backend import DEFAULT_RUNTIME_DIR, FFMPEG_DLLS, build as build_media_runtime
from cargo_cache import ROOT
from windows_interactive import OPTIONS as SSH_OPTIONS, quote as ps_quote

REQUIRED_MEDIA_DLLS = ("miocube_ffmpeg_bridge.dll", *FFMPEG_DLLS)
WSL_POWERSHELL = Path("/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe")
SKIP_WIN_USERS = {"Public", "Default", "Default User", "All Users"}
DEFAULT_INSTALL_SUBPATH = r"AppData\Local\Temp\miocube-manual-live"


@dataclass(frozen=True)
class WindowsTarget:
    name: str
    transport: str  # "wsl" or "ssh"
    ssh_host: str | None = None


def resolve_target(name: str) -> WindowsTarget:
    normalized = name.strip()
    if normalized.lower() in ("main", "local", "wsl"):
        return WindowsTarget(name="main", transport="wsl", ssh_host=None)
    return WindowsTarget(name=normalized, transport="ssh", ssh_host=normalized)


def parse_targets(raw: str) -> list[WindowsTarget]:
    seen = []
    for part in raw.split(","):
        part = part.strip()
        if part and part not in [t.name for t in seen]:
            seen.append(resolve_target(part))
    if not seen:
        raise ValueError("at least one host is required")
    return seen


def sha256_file(path: Path) -> str:
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def encode_powershell(script: str) -> str:
    wrapped = (
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n"
        "$OutputEncoding = [System.Text.Encoding]::UTF8\n"
        "$ErrorActionPreference = 'Stop'\n"
        "$ProgressPreference = 'SilentlyContinue'\n"
        + script
    )
    return base64.b64encode(wrapped.encode("utf-16le")).decode("ascii")


def wsl_to_windows_path(path: Path) -> str:
    resolved = path.resolve()
    parts = resolved.parts
    if len(parts) >= 3 and parts[0] == "/" and parts[1] == "mnt" and len(parts[2]) == 1:
        drive = parts[2].upper() + ":"
        tail = "\\".join(parts[3:])
        return f"{drive}\\{tail}" if tail else f"{drive}\\"
    raise ValueError(f"path is not under /mnt/<drive>: {resolved}")


def windows_to_wsl_path(win_path: str) -> Path:
    parsed = PureWindowsPath(win_path)
    if not parsed.drive or len(parsed.drive) != 2 or parsed.drive[1] != ":":
        raise ValueError(f"expected absolute Windows drive path, got: {win_path}")
    drive = parsed.drive[0].lower()
    rel = Path(*parsed.parts[1:]) if len(parsed.parts) > 1 else Path()
    return Path("/mnt") / drive / rel


def detect_wsl_user_home() -> Path:
    users_dir = Path("/mnt/c/Users")
    candidates = [
        p for p in sorted(users_dir.iterdir())
        if p.is_dir() and p.name not in SKIP_WIN_USERS and (p / "AppData/Local/Temp").is_dir()
    ]
    if not candidates:
        raise RuntimeError("could not auto-detect Windows user directory under /mnt/c/Users")
    return candidates[0]


def run_powershell(
    target: WindowsTarget,
    script: str,
    *,
    sta: bool = False,
    timeout: int = 120,
) -> subprocess.CompletedProcess[str]:
    encoded = encode_powershell(script)
    ps_args = ["-NoLogo", "-NoProfile", "-NonInteractive"]
    if sta:
        ps_args.append("-Sta")
    ps_args.extend(["-EncodedCommand", encoded])
    if target.transport == "wsl":
        if not WSL_POWERSHELL.is_file():
            raise RuntimeError(f"WSL Windows PowerShell not found at {WSL_POWERSHELL}")
        cmd = ["rtk", "proxy", str(WSL_POWERSHELL), *ps_args]
    else:
        assert target.ssh_host is not None
        cmd = ["rtk", "proxy", "ssh", *SSH_OPTIONS, target.ssh_host, "powershell.exe", *ps_args]
    return subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)


def run_powershell_json(target: WindowsTarget, script: str, *, sta: bool = False, timeout: int = 120) -> dict:
    proc = run_powershell(target, script, sta=sta, timeout=timeout)
    if proc.returncode != 0:
        raise RuntimeError(
            f"[{target.name}] PowerShell exited {proc.returncode}: {(proc.stderr or proc.stdout).strip()}"
        )
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip().startswith("{")]
    if not lines:
        raise RuntimeError(f"[{target.name}] expected JSON line on stdout, got: {proc.stdout!r}")
    return json.loads(lines[-1])


def ensure_media_runtime(runtime_dir: Path | None = None) -> Path:
    directory = (runtime_dir or DEFAULT_RUNTIME_DIR).resolve()
    if all((directory / name).is_file() for name in REQUIRED_MEDIA_DLLS):
        return directory
    build_media_runtime(output=None, runtime_dir=directory)
    missing = [name for name in REQUIRED_MEDIA_DLLS if not (directory / name).is_file()]
    if missing:
        raise RuntimeError(f"missing media-runtime DLLs in {directory}: {', '.join(missing)}")
    return directory


def resolve_binary(mode: str, explicit_binary: Path | None) -> Path:
    if explicit_binary is not None:
        binary = explicit_binary.resolve()
    else:
        profile = "release" if mode == "release" else "debug"
        binary = (ROOT / "target/x86_64-pc-windows-gnu" / profile / "MioCube-Onboarding.exe").resolve()
    if not binary.is_file():
        flag = "--release" if mode == "release" else "--debug"
        raise RuntimeError(
            f"binary not found at {binary}; build it first with `rtk proxy python3 scripts/build_nsh_windows.py {flag}`"
        )
    return binary


def build_status_ps(install_dir: str | None) -> str:
    install_expr = ps_quote(install_dir) if install_dir else "$null"
    return f"""
$installDir = if ({install_expr}) {{ {install_expr} }} else {{ Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live' }}
$procs = @(Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | ForEach-Object {{
    $p = Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue
    [ordered]@{{
        pid = $_.ProcessId
        sessionId = if ($p) {{ $p.SessionId }} else {{ $_.SessionId }}
        path = $_.ExecutablePath
        commandLine = $_.CommandLine
        hasWindow = if ($p) {{ [bool]($p.MainWindowHandle -ne 0) }} else {{ $false }}
    }}
}})
$profiles = @()
$defaultRoam = Join-Path $env:APPDATA 'org.miocube.onboarding'
if (Test-Path -LiteralPath (Join-Path $defaultRoam 'node')) {{
    $profiles += $defaultRoam
}}
Get-ChildItem -LiteralPath (Join-Path $env:LOCALAPPDATA 'Temp') -Directory -Filter 'miocube-*' -ErrorAction SilentlyContinue | ForEach-Object {{
    if (Test-Path -LiteralPath (Join-Path $_.FullName 'node')) {{
        $profiles += $_.FullName
    }}
    $nested = Join-Path $_.FullName 'appdata\\org.miocube.onboarding'
    if (Test-Path -LiteralPath (Join-Path $nested 'node')) {{
        $profiles += $nested
    }}
}}
$exePath = Join-Path $installDir 'MioCube-Onboarding.exe'
$exeSha = if (Test-Path -LiteralPath $exePath) {{ (Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash.ToLowerInvariant() }} else {{ $null }}
$mediaDir = Join-Path $installDir 'media-runtime'
$mediaDlls = if (Test-Path -LiteralPath $mediaDir) {{ @(Get-ChildItem -LiteralPath $mediaDir -Filter '*.dll' | Select-Object -ExpandProperty Name | Sort-Object) }} else {{ @() }}
$explorer = Get-Process -Name explorer -ErrorAction SilentlyContinue | Select-Object -First 1
[ordered]@{{
    computerName = $env:COMPUTERNAME
    userName = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    interactiveSessionId = if ($explorer) {{ $explorer.SessionId }} else {{ $null }}
    installDir = $installDir
    binaryPresent = [bool]$exeSha
    binarySha256 = $exeSha
    mediaDlls = $mediaDlls
    running = $procs
    discoveredProfiles = $profiles
}} | ConvertTo-Json -Compress -Depth 5
"""


def stop_host(target: WindowsTarget, install_dir: str | None = None) -> dict:
    filter_clause = ps_quote(install_dir) if install_dir else "$null"
    ps = f"""
$scopeDir = {filter_clause}
$stopped = @()
Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | ForEach-Object {{
    if (-not $scopeDir -or ($_.ExecutablePath -and $_.ExecutablePath.StartsWith($scopeDir, [StringComparison]::OrdinalIgnoreCase))) {{
        Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
        $stopped += $_.ProcessId
    }}
}}
$deadline = [Diagnostics.Stopwatch]::StartNew()
while ($deadline.Elapsed.TotalSeconds -lt 8) {{
    $rem = @(Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | Where-Object {{
        -not $scopeDir -or ($_.ExecutablePath -and $_.ExecutablePath.StartsWith($scopeDir, [StringComparison]::OrdinalIgnoreCase))
    }})
    if ($rem.Count -eq 0) {{ break }}
    Start-Sleep -Milliseconds 200
}}
[ordered]@{{ host = {ps_quote(target.name)}; stoppedPids = $stopped }} | ConvertTo-Json -Compress
"""
    return run_powershell_json(target, ps, timeout=30)


def deploy_host(
    target: WindowsTarget,
    binary: Path,
    expected_sha: str,
    media_dir: Path,
    install_dir: str | None,
) -> dict:
    stop_info = stop_host(target, install_dir=install_dir)
    if target.transport == "wsl":
        win_home = detect_wsl_user_home()
        dest_wsl = windows_to_wsl_path(install_dir) if install_dir else (win_home / "AppData/Local/Temp/miocube-manual-live")
        dest_win = install_dir or wsl_to_windows_path(dest_wsl)
        media_dest = dest_wsl / "media-runtime"
        media_dest.mkdir(parents=True, exist_ok=True)
        exe_dest = dest_wsl / "MioCube-Onboarding.exe"
        exe_dest.write_bytes(binary.read_bytes())
        for item in media_dir.iterdir():
            if item.is_file():
                (media_dest / item.name).write_bytes(item.read_bytes())
        actual_sha = sha256_file(exe_dest)
        if actual_sha != expected_sha:
            raise RuntimeError(f"[main] SHA-256 mismatch after copy: {actual_sha} != {expected_sha}")
        return {
            "host": target.name,
            "installDir": dest_win,
            "binarySha256": actual_sha,
            "mediaDllCount": len(REQUIRED_MEDIA_DLLS),
            "stoppedPids": stop_info["stoppedPids"],
        }

    assert target.ssh_host is not None
    with tempfile.TemporaryDirectory(prefix="miocube-win-stage-") as tmp:
        bundle = Path(tmp) / "bundle.zip"
        with zipfile.ZipFile(bundle, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=1) as zf:
            zf.write(binary, arcname="MioCube-Onboarding.exe")
            for item in sorted(media_dir.iterdir()):
                if item.is_file():
                    zf.write(item, arcname=f"media-runtime/{item.name}")
        bundle_sha = sha256_file(bundle)
        prep = run_powershell_json(
            target,
            f"""
$installDir = if ({ps_quote(install_dir) if install_dir else '$null'}) {{ {ps_quote(install_dir or '')} }} else {{ Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live' }}
New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$zipPath = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-stage-' + [guid]::NewGuid().ToString('N') + '.zip')
[ordered]@{{ installDir = $installDir; zipPath = $zipPath }} | ConvertTo-Json -Compress
""",
            timeout=30,
        )
        remote_zip = prep["zipPath"].replace("\\", "/")
        scp_cmd = ["rtk", "proxy", "scp", *SSH_OPTIONS, str(bundle), f"{target.ssh_host}:{remote_zip}"]
        scp = subprocess.run(scp_cmd, capture_output=True, text=True, timeout=300)
        if scp.returncode != 0:
            raise RuntimeError(f"[{target.name}] scp failed: {scp.stderr.strip()}")
        unpack = run_powershell_json(
            target,
            f"""
$zip = {ps_quote(prep['zipPath'])}
$installDir = {ps_quote(prep['installDir'])}
try {{
    $zipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($zipHash -ne {ps_quote(bundle_sha)}) {{ throw "bundle sha256 mismatch: $zipHash" }}
    Expand-Archive -LiteralPath $zip -DestinationPath $installDir -Force
    $exeHash = (Get-FileHash -LiteralPath (Join-Path $installDir 'MioCube-Onboarding.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($exeHash -ne {ps_quote(expected_sha)}) {{ throw "exe sha256 mismatch: $exeHash" }}
    [ordered]@{{
        host = {ps_quote(target.name)}
        installDir = $installDir
        binarySha256 = $exeHash
        mediaDllCount = @(Get-ChildItem -LiteralPath (Join-Path $installDir 'media-runtime') -Filter '*.dll').Count
    }} | ConvertTo-Json -Compress
}} finally {{
    Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
}}
""",
            timeout=120,
        )
        unpack["stoppedPids"] = stop_info["stoppedPids"]
        return unpack


def build_session1_launch_ps(exe_expr: str, args_str: str, workdir_expr: str) -> str:
    task_name = "miocube-s1-" + uuid.uuid4().hex[:12]
    return f"""
$exePath = {exe_expr}
if (-not (Test-Path -LiteralPath $exePath)) {{ throw "missing executable: $exePath" }}
$workDir = {workdir_expr}
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\\')
$def = $scheduler.NewTask(0)
$def.Principal.UserId = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$def.Principal.LogonType = 3
$def.Principal.RunLevel = 0
$def.Settings.Enabled = $true
$def.Settings.AllowDemandStart = $true
$def.Settings.DisallowStartIfOnBatteries = $false
$def.Settings.StopIfGoingOnBatteries = $false
$def.Settings.ExecutionTimeLimit = 'PT0S'
$action = $def.Actions.Create(0)
$action.Path = $exePath
$action.Arguments = {ps_quote(args_str)}
$action.WorkingDirectory = $workDir
$taskName = {ps_quote(task_name)}
$registered = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
try {{
    $null = $registered.Run($null)
    Start-Sleep -Milliseconds 1500
}} finally {{
    try {{ $folder.DeleteTask($taskName, 0) }} catch {{}}
}}
"""


def start_host(
    target: WindowsTarget,
    *,
    install_dir: str | None,
    data_dir: str | None,
    extra_args: list[str],
) -> dict:
    stop_host(target, install_dir=install_dir)
    app_args = []
    if data_dir:
        app_args.extend(["--data-dir", data_dir])
    app_args.extend(extra_args)
    cmdline = subprocess.list2cmdline(app_args)
    dir_expr = (
        ps_quote(install_dir)
        if install_dir
        else "Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live'"
    )
    ps = (
        f"$dir = {dir_expr}\n"
        + build_session1_launch_ps("Join-Path $dir 'MioCube-Onboarding.exe'", cmdline, "$dir")
        + f"""
$proc = Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | Where-Object {{
    $_.ExecutablePath -and $_.ExecutablePath.StartsWith($dir, [StringComparison]::OrdinalIgnoreCase)
}} | Sort-Object CreationDate -Descending | Select-Object -First 1
if (-not $proc) {{ throw 'MioCube-Onboarding.exe did not stay alive after Session-1 launch' }}
$live = Get-Process -Id $proc.ProcessId -ErrorAction SilentlyContinue
if ($live -and $live.SessionId -eq 0) {{ throw 'process launched in Session 0 instead of interactive desktop' }}
[ordered]@{{
    host = {ps_quote(target.name)}
    pid = $proc.ProcessId
    sessionId = if ($live) {{ $live.SessionId }} else {{ $proc.SessionId }}
    installDir = $dir
    arguments = {ps_quote(cmdline)}
}} | ConvertTo-Json -Compress
"""
    )
    return run_powershell_json(target, ps, timeout=45)


def fetch_logs(
    target: WindowsTarget,
    *,
    data_dir: str | None,
    kind: str,
    tail: int,
    event_filter: str | None,
) -> dict:
    prefix = "panic-*.log" if kind == "panic" else "link-*.log"
    data_expr = ps_quote(data_dir) if data_dir else "$null"
    event_expr = ps_quote(event_filter) if event_filter else "$null"
    ps = f"""
$explicitDir = {data_expr}
$eventFilter = {event_expr}
$roots = @()
if ($explicitDir) {{
    $roots += $explicitDir
}} else {{
    $roots += (Join-Path $env:APPDATA 'org.miocube.onboarding')
    Get-ChildItem -LiteralPath (Join-Path $env:LOCALAPPDATA 'Temp') -Directory -Filter 'miocube-*' -ErrorAction SilentlyContinue | ForEach-Object {{
        $roots += $_.FullName
        $roots += (Join-Path $_.FullName 'appdata\\org.miocube.onboarding')
    }}
}}
$candidates = @()
foreach ($r in $roots) {{
    $logDir = Join-Path $r 'logs'
    if (Test-Path -LiteralPath $logDir) {{
        $candidates += Get-ChildItem -LiteralPath $logDir -File -Filter {ps_quote(prefix)} -ErrorAction SilentlyContinue
    }}
}}
$latest = $candidates | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
$panicCount = @($roots | ForEach-Object {{
    $ld = Join-Path $_ 'logs'
    if (Test-Path -LiteralPath $ld) {{ Get-ChildItem -LiteralPath $ld -File -Filter 'panic-*.log' -ErrorAction SilentlyContinue }}
}}).Count
if (-not $latest) {{
    [ordered]@{{ host = {ps_quote(target.name)}; logFile = $null; panicFileCount = $panicCount; lines = @() }} | ConvertTo-Json -Compress
    exit 0
}}
$fs = [IO.File]::Open($latest.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
$sr = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
$allLines = New-Object System.Collections.Generic.List[string]
try {{
    while ($null -ne ($ln = $sr.ReadLine())) {{
        if (-not $eventFilter -or $ln.Contains($eventFilter)) {{
            [void]$allLines.Add($ln)
        }}
    }}
}} finally {{
    $sr.Dispose()
    $fs.Dispose()
}}
$startIdx = [Math]::Max(0, $allLines.Count - {int(tail)})
$cleanLines = @()
for ($idx = $startIdx; $idx -lt $allLines.Count; $idx++) {{
    $cleanLines += [string]$allLines[$idx]
}}
[ordered]@{{
    host = {ps_quote(target.name)}
    logFile = $latest.FullName
    lastWriteUtc = $latest.LastWriteTimeUtc.ToString('o')
    panicFileCount = $panicCount
    lines = $cleanLines
}} | ConvertTo-Json -Compress -Depth 3
"""
    return run_powershell_json(target, ps, timeout=45)


def exec_ps_on_host(
    target: WindowsTarget,
    body: str,
    *,
    session1: bool,
    sta: bool,
    timeout: int,
) -> dict:
    # Stage with UTF-8 BOM (`utf-8-sig`) so Windows PowerShell 5.1 preserves CJK literals.
    payload_b64 = base64.b64encode(body.encode("utf-8-sig")).decode("ascii")
    if not session1:
        runner = f"""
$tmpPs1 = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-exec-' + [guid]::NewGuid().ToString('N') + '.ps1')
[IO.File]::WriteAllBytes($tmpPs1, [Convert]::FromBase64String({ps_quote(payload_b64)}))
try {{
    $out = & powershell.exe -NoLogo -NoProfile {'-Sta' if sta else ''} -ExecutionPolicy Bypass -File $tmpPs1 2>&1 | Out-String
    [ordered]@{{ host = {ps_quote(target.name)}; exit = $LASTEXITCODE; output = $out.TrimEnd() }} | ConvertTo-Json -Compress
}} finally {{
    Remove-Item -LiteralPath $tmpPs1 -Force -ErrorAction SilentlyContinue
}}
"""
        return run_powershell_json(target, runner, sta=sta, timeout=timeout + 15)

    task_name = "miocube-ps-" + uuid.uuid4().hex[:12]
    runner = f"""
$stem = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-s1ps-' + [guid]::NewGuid().ToString('N'))
$userPs1 = $stem + '.user.ps1'
$wrapPs1 = $stem + '.wrap.ps1'
$outFile = $stem + '.stdout.txt'
$errFile = $stem + '.stderr.txt'
$codeFile = $stem + '.exit.txt'
[IO.File]::WriteAllBytes($userPs1, [Convert]::FromBase64String({ps_quote(payload_b64)}))
$wrapBody = @"
`$ErrorActionPreference = 'Stop'
try {{
    & {ps_quote('$userPs1')} > '$outFile' 2> '$errFile'
    `$ec = if (`$null -ne `$LASTEXITCODE) {{ `$LASTEXITCODE }} else {{ 0 }}
    Set-Content -LiteralPath '$codeFile' -Value `$ec -Encoding ASCII
}} catch {{
    Add-Content -LiteralPath '$errFile' -Value (`$_ | Out-String) -Encoding UTF8
    Set-Content -LiteralPath '$codeFile' -Value 1 -Encoding ASCII
}}
"@.Replace("'$userPs1'", "'" + $userPs1.Replace("'", "''") + "'")
[IO.File]::WriteAllText($wrapPs1, $wrapBody, (New-Object System.Text.UTF8Encoding($true)))
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\\')
$def = $scheduler.NewTask(0)
$def.Principal.UserId = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$def.Principal.LogonType = 3
$def.Principal.RunLevel = 0
$def.Settings.DisallowStartIfOnBatteries = $false
$def.Settings.StopIfGoingOnBatteries = $false
$def.Settings.ExecutionTimeLimit = 'PT0S'
$action = $def.Actions.Create(0)
$action.Path = Join-Path $env:WINDIR 'System32\\WindowsPowerShell\\v1.0\\powershell.exe'
$action.Arguments = '-NoLogo -NoProfile {'-Sta ' if sta else ''}-WindowStyle Hidden -ExecutionPolicy Bypass -File "' + $wrapPs1 + '"'
$taskName = {ps_quote(task_name)}
$task = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
try {{
    $inst = $task.Run($null)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt {int(timeout)}) {{
        if (Test-Path -LiteralPath $codeFile) {{ break }}
        Start-Sleep -Milliseconds 200
    }}
    if (-not (Test-Path -LiteralPath $codeFile)) {{
        try {{ $task.Stop(0) }} catch {{}}
        throw 'Session-1 PowerShell script timed out'
    }}
    $exitCode = [int](Get-Content -LiteralPath $codeFile -Raw).Trim()
    $stdout = if (Test-Path -LiteralPath $outFile) {{ (Get-Content -LiteralPath $outFile -Raw -Encoding UTF8) }} else {{ '' }}
    $stderr = if (Test-Path -LiteralPath $errFile) {{ (Get-Content -LiteralPath $errFile -Raw -Encoding UTF8) }} else {{ '' }}
    [ordered]@{{
        host = {ps_quote(target.name)}
        exit = $exitCode
        stdout = if ($stdout) {{ $stdout.TrimEnd() }} else {{ '' }}
        stderr = if ($stderr) {{ $stderr.TrimEnd() }} else {{ '' }}
    }} | ConvertTo-Json -Compress
}} finally {{
    try {{ $folder.DeleteTask($taskName, 0) }} catch {{}}
    Remove-Item -LiteralPath $userPs1,$wrapPs1,$outFile,$errFile,$codeFile -Force -ErrorAction SilentlyContinue
}}
"""
    return run_powershell_json(target, runner, timeout=timeout + 20)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)

    status = sub.add_parser("status", help="inspect Console Session 1, running PIDs, binary SHA-256, and profiles")
    status.add_argument("--hosts", default="main,laptop", help="comma-separated targets (e.g. main,laptop,u22sz)")
    status.add_argument("--install-dir", help="Windows install directory override")

    deploy = sub.add_parser("deploy", help="stop old process and stage MioCube-Onboarding.exe + media-runtime DLLs")
    deploy.add_argument("--hosts", default="main,laptop")
    deploy.add_argument("--install-dir", help="Windows install directory override")
    deploy.add_argument("--binary", type=Path, help="explicit MioCube-Onboarding.exe path")
    deploy.add_argument("--media-dir", type=Path, help="explicit media-runtime directory")
    mode = deploy.add_mutually_exclusive_group()
    mode.add_argument("--release", action="store_const", const="release", dest="mode")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode")
    deploy.set_defaults(mode="release")
    deploy.add_argument("--start", action="store_true", help="launch into Console Session 1 immediately after deploy")
    deploy.add_argument("--data-dir", help="optional --data-dir passed when --start is set")

    start = sub.add_parser("start", help="launch MioCube-Onboarding.exe into interactive Console Session 1")
    start.add_argument("--hosts", default="main,laptop")
    start.add_argument("--install-dir", help="Windows install directory override")
    start.add_argument("--data-dir", help="Windows profile directory passed to --data-dir")
    start.add_argument("extra", nargs=argparse.REMAINDER, help="additional CLI flags after `--`")

    stop = sub.add_parser("stop", help="terminate running MioCube-Onboarding.exe processes cleanly")
    stop.add_argument("--hosts", default="main,laptop")
    stop.add_argument("--install-dir", help="only stop processes under this Windows directory")

    logs = sub.add_parser("logs", help="fetch latest link-*.log or panic-*.log lines")
    logs.add_argument("--hosts", default="main,laptop")
    logs.add_argument("--data-dir", help="specific Windows profile directory")
    logs.add_argument("--kind", choices=("link", "panic"), default="link")
    logs.add_argument("--tail", type=int, default=40)
    logs.add_argument("--event", help="substring/event filter (e.g. link-throughput, selected-path-changed)")

    exec_ps = sub.add_parser("exec-ps", help="run UTF-8-BOM PowerShell on a Windows host (optional Session 1 + STA)")
    exec_ps.add_argument("--host", required=True, help="single target (main, laptop, u22sz, ...)")
    src = exec_ps.add_mutually_exclusive_group(required=True)
    src.add_argument("--code", help="inline PowerShell snippet")
    src.add_argument("--script", type=Path, help="local .ps1 file to stage with UTF-8 BOM")
    exec_ps.add_argument("--session1", action="store_true", help="execute inside interactive Console Session 1")
    exec_ps.add_argument("--sta", action="store_true", default=True, help="enable -Sta apartment (default: true)")
    exec_ps.add_argument("--no-sta", action="store_false", dest="sta")
    exec_ps.add_argument("--timeout", type=int, default=90)

    args = parser.parse_args(argv)
    if args.action == "exec-ps":
        target = resolve_target(args.host)
        body = args.code if args.code is not None else args.script.read_text(encoding="utf-8")
        result = exec_ps_on_host(target, body, session1=args.session1, sta=args.sta, timeout=args.timeout)
        print(json.dumps(result, indent=2, ensure_ascii=False))
        return int(result.get("exit") or 0)

    targets = parse_targets(args.hosts)
    if args.action == "status":
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = {
                t.name: pool.submit(run_powershell_json, t, build_status_ps(args.install_dir), timeout=45)
                for t in targets
            }
            report = {name: fut.result() for name, fut in futures.items()}
    elif args.action == "stop":
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = {t.name: pool.submit(stop_host, t, args.install_dir) for t in targets}
            report = {name: fut.result() for name, fut in futures.items()}
    elif args.action == "deploy":
        binary = resolve_binary(args.mode, args.binary)
        expected_sha = sha256_file(binary)
        media_dir = ensure_media_runtime(args.media_dir)
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = {
                t.name: pool.submit(deploy_host, t, binary, expected_sha, media_dir, args.install_dir)
                for t in targets
            }
            report = {name: fut.result() for name, fut in futures.items()}
        if args.start:
            with ThreadPoolExecutor(max_workers=len(targets)) as pool:
                started = {
                    t.name: pool.submit(
                        start_host, t, install_dir=args.install_dir, data_dir=args.data_dir, extra_args=[]
                    )
                    for t in targets
                }
                for name, fut in started.items():
                    report[name]["started"] = fut.result()
    elif args.action == "start":
        extra = args.extra[1:] if args.extra[:1] == ["--"] else args.extra
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = {
                t.name: pool.submit(
                    start_host, t, install_dir=args.install_dir, data_dir=args.data_dir, extra_args=extra
                )
                for t in targets
            }
            report = {name: fut.result() for name, fut in futures.items()}
    else:
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = {
                t.name: pool.submit(
                    fetch_logs,
                    t,
                    data_dir=args.data_dir,
                    kind=args.kind,
                    tail=args.tail,
                    event_filter=args.event,
                )
                for t in targets
            }
            report = {name: fut.result() for name, fut in futures.items()}

    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
