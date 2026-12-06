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
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
import zipfile

from build_windows_media_backend import DEFAULT_RUNTIME_DIR, FFMPEG_DLLS, build as build_media_runtime
from cargo_cache import ARTIFACTS, ROOT
from windows_interactive import OPTIONS as SSH_OPTIONS, quote as ps_quote

REQUIRED_MEDIA_DLLS = ("miocube_ffmpeg_bridge.dll", *FFMPEG_DLLS)
WSL_POWERSHELL = Path("/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe")
SKIP_WIN_USERS = {"Public", "Default", "Default User", "All Users"}
DEFAULT_INSTALL_SUBPATH = r"AppData\Local\Temp\miocube-manual-live"
DEFAULT_PAIRS_FILE = ARTIFACTS / "tools/windows-pairs.json"


@dataclass(frozen=True)
class WindowsTarget:
    name: str
    transport: str  # "wsl" or "ssh"
    ssh_host: str | None = None


@dataclass(frozen=True)
class HostBinding:
    target: WindowsTarget
    data_dir: str | None = None
    install_dir: str | None = None


def load_pairs(path: Path = DEFAULT_PAIRS_FILE) -> dict:
    if not path.is_file():
        return {}
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"invalid pairs file (expected JSON object): {path}")
    return data


def save_pairs(pairs: dict, path: Path = DEFAULT_PAIRS_FILE) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(pairs, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def parse_host_spec(raw: str, default_install_dir: str | None = None) -> tuple[str, dict]:
    if "=" not in raw:
        raise ValueError(f"expected HOST=DATA_DIR[|INSTALL_DIR], got: {raw}")
    host_name, rhs = raw.split("=", 1)
    host = resolve_target(host_name).name
    if "|" in rhs:
        data_dir, install_dir = rhs.split("|", 1)
    else:
        data_dir, install_dir = rhs, default_install_dir
    data_dir = data_dir.strip() or None
    install_dir = install_dir.strip() if isinstance(install_dir, str) and install_dir.strip() else None
    entry: dict[str, str] = {}
    if data_dir:
        entry["dataDir"] = data_dir
    if install_dir:
        entry["installDir"] = install_dir
    return host, entry


def resolve_bindings(
    *,
    pair: str | None,
    hosts: str | None,
    data_dir: str | None = None,
    install_dir: str | None = None,
    pairs_file: Path = DEFAULT_PAIRS_FILE,
) -> list[HostBinding]:
    if pair:
        pairs = load_pairs(pairs_file)
        if pair not in pairs:
            known = ", ".join(sorted(pairs)) or "<none>"
            raise ValueError(f"unknown pair {pair!r} in {pairs_file} (known: {known})")
        entry = pairs[pair]
        host_map = entry.get("hosts") if isinstance(entry, dict) else None
        if not isinstance(host_map, dict) or not host_map:
            raise ValueError(f"pair {pair!r} has no hosts defined in {pairs_file}")
        bindings = []
        for host_name, cfg in host_map.items():
            cfg = cfg if isinstance(cfg, dict) else {}
            bindings.append(
                HostBinding(
                    target=resolve_target(host_name),
                    data_dir=data_dir if data_dir is not None else cfg.get("dataDir"),
                    install_dir=install_dir if install_dir is not None else cfg.get("installDir"),
                )
            )
        return bindings
    targets = parse_targets(hosts or "main,laptop")
    return [HostBinding(target=t, data_dir=data_dir, install_dir=install_dir) for t in targets]


def prepare_deploy_binary(binary: Path, *, strip: bool, stage_dir: Path) -> tuple[Path, int, int, bool]:
    source_bytes = binary.stat().st_size
    if not strip:
        return binary, source_bytes, source_bytes, False
    strip_bin = shutil.which("llvm-strip") or shutil.which("x86_64-w64-mingw32-strip")
    if strip_bin is None:
        return binary, source_bytes, source_bytes, False
    staged = stage_dir / binary.name
    shutil.copy2(binary, staged)
    proc = subprocess.run(
        ["rtk", "proxy", strip_bin, "--strip-all", str(staged)],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"strip failed ({strip_bin}): {(proc.stderr or proc.stdout).strip()}")
    return staged, source_bytes, staged.stat().st_size, True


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
    if WSL_POWERSHELL.is_file():
        proc = subprocess.run(
            ["rtk", "proxy", str(WSL_POWERSHELL), "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "$env:USERPROFILE"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=15,
        )
        if proc.returncode == 0:
            win_home = proc.stdout.strip().splitlines()[-1].strip() if proc.stdout.strip() else ""
            if win_home:
                return windows_to_wsl_path(win_home)
    users_dir = Path("/mnt/c/Users")
    candidates = []
    for p in sorted(users_dir.iterdir()):
        try:
            if p.is_dir() and p.name not in SKIP_WIN_USERS and (p / "AppData/Local/Temp").is_dir():
                candidates.append(p)
        except OSError:
            continue
    if not candidates:
        raise RuntimeError("could not auto-detect Windows user directory under /mnt/c/Users")
    return candidates[0]


STDIN_RUNNER_COMMAND = (
    "[Console]::OutputEncoding=[Text.Encoding]::UTF8;"
    "$OutputEncoding=[Text.Encoding]::UTF8;"
    "$ErrorActionPreference='Stop';"
    "$ProgressPreference='SilentlyContinue';"
    "$b=[Console]::In.ReadLine().Trim();"
    "$s=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b));"
    "& ([scriptblock]::Create($s))"
)


def run_powershell(
    target: WindowsTarget,
    script: str,
    *,
    sta: bool = False,
    timeout: int = 120,
) -> subprocess.CompletedProcess[str]:
    # Feed UTF-8 script as pure-ASCII Base64 on stdin so cmd.exe's 8191-char
    # command-line limit and Windows OEM stdin codepage can never break execution.
    payload_b64 = base64.b64encode(script.encode("utf-8")).decode("ascii") + "\n"
    encoded_runner = base64.b64encode(STDIN_RUNNER_COMMAND.encode("utf-16le")).decode("ascii")
    ps_args = ["-NoLogo", "-NoProfile", "-NonInteractive"]
    if sta:
        ps_args.append("-Sta")
    ps_args.extend(["-EncodedCommand", encoded_runner])
    if target.transport == "wsl":
        if not WSL_POWERSHELL.is_file():
            raise RuntimeError(f"WSL Windows PowerShell not found at {WSL_POWERSHELL}")
        cmd = ["rtk", "proxy", str(WSL_POWERSHELL), *ps_args]
    else:
        assert target.ssh_host is not None
        cmd = [
            "rtk",
            "proxy",
            "ssh",
            *SSH_OPTIONS,
            "-o",
            "ServerAliveInterval=10",
            "-o",
            "ServerAliveCountMax=4",
            target.ssh_host,
            "powershell.exe",
            *ps_args,
        ]
    attempts = 3
    proc: subprocess.CompletedProcess[str] | None = None
    for attempt in range(attempts):
        try:
            proc = subprocess.run(
                cmd,
                input=payload_b64,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            if attempt + 1 >= attempts:
                raise
            time.sleep(1.5)
            continue
        transient_ssh = target.transport == "ssh" and proc.returncode == 255
        transient_wsl = (
            target.transport == "wsl"
            and proc.returncode != 0
            and "UtilAcceptVsock" in (proc.stderr or "")
        )
        if (not transient_ssh and not transient_wsl) or attempt + 1 >= attempts:
            return proc
        time.sleep(1.5)
    assert proc is not None
    return proc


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
        if not (exe_dest.is_file() and sha256_file(exe_dest) == expected_sha):
            if exe_dest.exists():
                exe_dest.chmod(0o666)
                exe_dest.unlink()
            exe_dest.write_bytes(binary.read_bytes())
        for item in media_dir.iterdir():
            if item.is_file():
                dst = media_dest / item.name
                if dst.is_file() and sha256_file(dst) == sha256_file(item):
                    continue
                if dst.exists():
                    dst.chmod(0o666)
                    dst.unlink()
                dst.write_bytes(item.read_bytes())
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
    Get-ChildItem -LiteralPath $installDir -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object {{
        if ($_.IsReadOnly) {{ $_.IsReadOnly = $false }}
    }}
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
    pid: int | None = None,
) -> dict:
    prefix = "panic-*.log" if kind == "panic" else "link-*.log"
    data_expr = ps_quote(data_dir) if data_dir else "$null"
    event_expr = ps_quote(event_filter) if event_filter else "$null"
    pid_expr = str(int(pid)) if pid is not None else "$null"
    ps = f"""
$explicitDir = {data_expr}
$eventFilter = {event_expr}
$targetPid = {pid_expr}
$roots = @()
if ($explicitDir) {{
    $roots += $explicitDir
}} else {{
    # Prefer --data-dir from any currently running MioCube-Onboarding.exe process.
    Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" -ErrorAction SilentlyContinue | ForEach-Object {{
        if ($_.CommandLine -and ($_.CommandLine -match '--data-dir\\s+(?:"([^"]+)"|(\\S+))')) {{
            $d = if ($Matches[1]) {{ $Matches[1] }} else {{ $Matches[2] }}
            if ($d -and ($roots -notcontains $d)) {{ $roots += $d }}
        }}
    }}
    if ($roots.Count -eq 0) {{
        $roots += (Join-Path $env:APPDATA 'org.miocube.onboarding')
        Get-ChildItem -LiteralPath (Join-Path $env:LOCALAPPDATA 'Temp') -Directory -Filter 'miocube-*' -ErrorAction SilentlyContinue | ForEach-Object {{
            $roots += $_.FullName
            $roots += (Join-Path $_.FullName 'appdata\\org.miocube.onboarding')
        }}
    }}
}}
$candidates = @()
foreach ($r in $roots) {{
    $logDir = Join-Path $r 'logs'
    if (Test-Path -LiteralPath $logDir) {{
        $candidates += Get-ChildItem -LiteralPath $logDir -File -Filter {ps_quote(prefix)} -ErrorAction SilentlyContinue
    }}
}}
$latest = $null
if ($targetPid -and $candidates.Count -gt 0) {{
    $pidSuffix = '-' + $targetPid + '.log'
    $latest = $candidates | Where-Object {{ $_.Name.EndsWith($pidSuffix, [StringComparison]::OrdinalIgnoreCase) }} | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
}}
if (-not $latest) {{
    $latest = $candidates | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
}}
$panicFiles = @($roots | ForEach-Object {{
    $ld = Join-Path $_ 'logs'
    if (Test-Path -LiteralPath $ld) {{ Get-ChildItem -LiteralPath $ld -File -Filter 'panic-*.log' -ErrorAction SilentlyContinue }}
}})
$panicCount = $panicFiles.Count
$latestPanicUtc = if ($panicCount -gt 0) {{
    ($panicFiles | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1).LastWriteTimeUtc.ToString('o')
}} else {{ $null }}
if (-not $latest) {{
    [ordered]@{{
        host = {ps_quote(target.name)}
        logFile = $null
        panicFileCount = $panicCount
        latestPanicUtc = $latestPanicUtc
        lines = @()
    }} | ConvertTo-Json -Compress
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
    createdUtc = $latest.CreationTimeUtc.ToString('o')
    lastWriteUtc = $latest.LastWriteTimeUtc.ToString('o')
    panicFileCount = $panicCount
    latestPanicUtc = $latestPanicUtc
    lines = $cleanLines
}} | ConvertTo-Json -Compress -Depth 3
"""
    return run_powershell_json(target, ps, timeout=45)


def summarize_link_log_lines(lines: list[str]) -> dict:
    """Parse structured link-*.log JSON lines for active direct path & switch count."""
    switches = 0
    selected_kind = None
    selected_path_id = None
    address_scope = None
    transport = None
    min_rtt_us = None
    rtt_us = None
    peer_count = 0
    peers_seen: set[str] = set()
    for raw in lines:
        raw = raw.strip()
        if not raw.startswith("{"):
            continue
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError:
            continue
        peer = obj.get("peer")
        if isinstance(peer, str) and peer:
            peers_seen.add(peer)
        event = obj.get("event")
        result = obj.get("result")
        detail = obj.get("detail") if isinstance(obj.get("detail"), dict) else {}
        if (event == "member-path" and result == "selected") or event == "selected-path-changed":
            switches += 1
            selected_kind = detail.get("kind") or detail.get("toKind") or selected_kind
            selected_path_id = detail.get("pathId") or detail.get("toPathId") or selected_path_id
            if isinstance(detail.get("transport"), dict):
                t = detail["transport"]
                transport = t.get("transport") or transport
                address_scope = t.get("addressScope") or t.get("ipScope") or detail.get("addressScope") or address_scope
            elif detail.get("addressScope"):
                address_scope = detail.get("addressScope")
            stats = detail.get("stats") if isinstance(detail.get("stats"), dict) else {}
            if stats.get("minRttUs") is not None:
                min_rtt_us = stats.get("minRttUs")
            if stats.get("rttUs") is not None:
                rtt_us = stats.get("rttUs")
        elif isinstance(detail.get("paths"), list):
            for p in detail["paths"]:
                if isinstance(p, dict) and p.get("selected"):
                    selected_kind = p.get("kind") or selected_kind
                    selected_path_id = p.get("pathId") or selected_path_id
                    address_scope = p.get("addressScope") or address_scope
                    if isinstance(p.get("transport"), dict):
                        transport = p["transport"].get("transport") or transport
                    stats = p.get("stats") if isinstance(p.get("stats"), dict) else {}
                    if stats.get("minRttUs") is not None:
                        min_rtt_us = stats.get("minRttUs")
                    if stats.get("rttUs") is not None:
                        rtt_us = stats.get("rttUs")
    peer_count = len(peers_seen)
    return {
        "peersSeen": peer_count,
        "pathSwitches": switches,
        "selectedKind": selected_kind,
        "selectedPathId": selected_path_id,
        "addressScope": address_scope,
        "transport": transport,
        "minRttUs": min_rtt_us,
        "rttUs": rtt_us,
    }


def evaluate_doctor_once(bindings: list[HostBinding]) -> dict:
    with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
        st_futs = {
            b.target.name: pool.submit(run_powershell_json, b.target, build_status_ps(b.install_dir), timeout=45)
            for b in bindings
        }
        statuses = {name: fut.result() for name, fut in st_futs.items()}

    log_futs = {}
    with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
        for b in bindings:
            st = statuses[b.target.name]
            running = st.get("running") or []
            pid = running[0].get("pid") if len(running) == 1 else None
            log_futs[b.target.name] = pool.submit(
                fetch_logs,
                b.target,
                data_dir=b.data_dir,
                kind="link",
                tail=200,
                event_filter="member-path",
                pid=pid,
            )
        logs = {name: fut.result() for name, fut in log_futs.items()}

    issues: list[str] = []
    hosts_report: dict[str, dict] = {}
    shas: set[str] = set()
    for b in bindings:
        name = b.target.name
        st = statuses[name]
        lg = logs[name]
        running = st.get("running") or []
        media = set(st.get("mediaDlls") or [])
        missing_media = sorted(set(REQUIRED_MEDIA_DLLS) - media)
        sha = st.get("binarySha256")
        if sha:
            shas.add(sha)
        else:
            issues.append(f"[{name}] missing MioCube-Onboarding.exe")
        if missing_media:
            issues.append(f"[{name}] missing media DLLs: {', '.join(missing_media)}")
        if len(running) != 1:
            issues.append(f"[{name}] expected 1 running MioCube-Onboarding.exe, found {len(running)}")
            pid, sid = None, None
        else:
            pid = running[0].get("pid")
            sid = running[0].get("sessionId")
            if not sid or sid == 0:
                issues.append(f"[{name}] running in Session {sid} instead of interactive Session 1")

        summary = summarize_link_log_lines(lg.get("lines") or [])
        log_file = lg.get("logFile")
        created_utc = lg.get("createdUtc")
        latest_panic_utc = lg.get("latestPanicUtc")
        new_panic = bool(created_utc and latest_panic_utc and latest_panic_utc >= created_utc)
        if not log_file:
            issues.append(f"[{name}] no link-*.log found for active run")
        elif pid is not None and not str(log_file).lower().endswith(f"-{pid}.log"):
            issues.append(f"[{name}] active PID {pid} has not produced its own link log yet (latest: {log_file})")
        if new_panic:
            issues.append(f"[{name}] new panic-*.log detected since launch ({latest_panic_utc})")
        if summary["selectedKind"] != "direct":
            issues.append(f"[{name}] selected path is {summary['selectedKind']!r}, not 'direct'")
        hosts_report[name] = {
            "pid": pid,
            "sessionId": sid,
            "interactiveSessionId": st.get("interactiveSessionId"),
            "binarySha256": sha,
            "mediaDllCount": len(media),
            "logFile": log_file,
            "newPanic": new_panic,
            **summary,
        }
    if len(shas) > 1:
        issues.append(f"binarySha256 mismatch across hosts: {sorted(shas)}")
    return {"healthy": len(issues) == 0, "issues": issues, "hosts": hosts_report}


def run_doctor(bindings: list[HostBinding], *, wait_direct: int) -> dict:
    started = time.monotonic()
    deadline = started + max(0, wait_direct)
    last = evaluate_doctor_once(bindings)
    while not last["healthy"] and time.monotonic() < deadline:
        time.sleep(2.0)
        last = evaluate_doctor_once(bindings)
    last["elapsedSeconds"] = round(time.monotonic() - started, 2)
    return last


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


def build_ui_helpers_ps() -> str:
    return r"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class MioWin32Ui {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, UIntPtr dwExtraInfo);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
}
"@ -ErrorAction SilentlyContinue

function Get-MioCubeMainWindow([string]$windowContains = $null) {
    $procs = @(Get-Process -Name 'MioCube-Onboarding' -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Sort-Object StartTime -Descending)
    if ($procs.Count -eq 0) {
        throw 'no running MioCube-Onboarding window found in Session 1'
    }
    $p = $procs[0]
    $cond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        [int]$p.Id
    )
    $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll(
        [System.Windows.Automation.TreeScope]::Children,
        $cond
    )
    $chosen = $null
    if (-not [string]::IsNullOrEmpty($windowContains)) {
        for ($i = 0; $i -lt $wins.Count; $i++) {
            $cand = $wins.Item($i)
            $t = ''
            try { $t = [string]$cand.Current.Name } catch {}
            if ($t.Contains($windowContains)) {
                $chosen = $cand
                break
            }
        }
        if ($null -eq $chosen) {
            throw "no MioCube window matching '$windowContains' found for pid $($p.Id)"
        }
    } else {
        for ($i = 0; $i -lt $wins.Count; $i++) {
            $cand = $wins.Item($i)
            $t = ''
            try { $t = [string]$cand.Current.Name } catch {}
            if ($t -eq 'MioCube') {
                $chosen = $cand
                break
            }
        }
        if ($null -eq $chosen) {
            for ($i = 0; $i -lt $wins.Count; $i++) {
                $cand = $wins.Item($i)
                $t = ''
                try { $t = [string]$cand.Current.Name } catch {}
                if (-not $t.Contains('桌面串流')) {
                    $chosen = $cand
                    break
                }
            }
        }
        if ($null -eq $chosen) {
            $chosen = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
        }
    }
    if ($null -eq $chosen) {
        throw "AutomationElement lookup failed for pid $($p.Id)"
    }
    $hwnd = [IntPtr]$chosen.Current.NativeWindowHandle
    if ($hwnd -eq [IntPtr]::Zero) {
        $hwnd = $p.MainWindowHandle
    }
    [MioWin32Ui]::ShowWindow($hwnd, 9) | Out-Null
    [MioWin32Ui]::SetForegroundWindow($hwnd) | Out-Null
    Start-Sleep -Milliseconds 150
    return @{ Proc = $p; Root = $chosen; Hwnd = $hwnd; Title = [string]$chosen.Current.Name }
}

function Walk-UiElements([System.Windows.Automation.AutomationElement]$root) {
    $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
    $list = New-Object System.Collections.Generic.List[object]
    $stack = New-Object System.Collections.Generic.Stack[System.Windows.Automation.AutomationElement]
    $stack.Push($root)
    $visited = 0
    while ($stack.Count -gt 0 -and $visited -lt 2500) {
        $el = $stack.Pop()
        $visited++
        try {
            $name = [string]$el.Current.Name
            $ctype = if ($el.Current.ControlType) { $el.Current.ControlType.ProgrammaticName -replace '^ControlType\.', '' } else { '' }
            $rect = $el.Current.BoundingRectangle
            $canInvoke = $false
            $canSelect = $false
            try { $canInvoke = [bool]$el.GetCurrentPropertyValue([System.Windows.Automation.AutomationElement]::IsInvokePatternAvailableProperty) } catch {}
            try { $canSelect = [bool]$el.GetCurrentPropertyValue([System.Windows.Automation.AutomationElement]::IsSelectionItemPatternAvailableProperty) } catch {}
            $rObj = if ([double]::IsInfinity($rect.Left) -or [double]::IsNaN($rect.Left)) {
                $null
            } else {
                [ordered]@{
                    x = [int][Math]::Round($rect.Left)
                    y = [int][Math]::Round($rect.Top)
                    w = [int][Math]::Round($rect.Width)
                    h = [int][Math]::Round($rect.Height)
                }
            }
            [void]$list.Add([pscustomobject]@{
                Element = $el
                Name = $name
                ControlType = $ctype
                CanInvoke = $canInvoke
                CanSelect = $canSelect
                Rect = $rObj
            })
        } catch {}
        $children = New-Object System.Collections.Generic.List[System.Windows.Automation.AutomationElement]
        try {
            $child = $walker.GetFirstChild($el)
            while ($null -ne $child) {
                [void]$children.Add($child)
                $child = $walker.GetNextSibling($child)
            }
        } catch {}
        for ($i = $children.Count - 1; $i -ge 0; $i--) {
            $stack.Push($children[$i])
        }
    }
    return $list
}
"""


def parse_exec_ps_json(result: dict, host: str) -> dict:
    if int(result.get("exit") or 0) != 0:
        raise RuntimeError(
            f"[{host}] Session-1 PS failed (exit={result.get('exit')}): "
            f"{result.get('stderr') or result.get('stdout') or ''}"
        )
    stdout = result.get("stdout") or ""
    lines = [line.strip() for line in stdout.splitlines() if line.strip().startswith("{")]
    if not lines:
        raise RuntimeError(f"[{host}] expected JSON output from Session-1 PS, got: {stdout!r}")
    return json.loads(lines[-1])


def ui_dump(
    target: WindowsTarget,
    *,
    window_contains: str | None = None,
    timeout: int = 45,
) -> dict:
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    body = build_ui_helpers_ps() + f"""
$w = Get-MioCubeMainWindow {win_expr}
$items = Walk-UiElements $w.Root
$rect = New-Object MioWin32Ui+RECT
[void][MioWin32Ui]::GetWindowRect($w.Hwnd, [ref]$rect)
$controls = @()
$texts = @()
foreach ($it in $items) {{
    $n = ($it.Name -replace "\\r?\\n", " ").Trim()
    if (-not $n) {{ continue }}
    $texts += $n
    $controls += [ordered]@{{
        name = $n
        controlType = $it.ControlType
        canInvoke = $it.CanInvoke
        canSelect = $it.CanSelect
        rect = $it.Rect
    }}
}}
[ordered]@{{
    host = {ps_quote(target.name)}
    pid = $w.Proc.Id
    windowTitle = $w.Title
    rect = [ordered]@{{
        x = $rect.Left
        y = $rect.Top
        w = $rect.Right - $rect.Left
        h = $rect.Bottom - $rect.Top
    }}
    controlCount = $controls.Count
    texts = $texts
    controls = $controls
}} | ConvertTo-Json -Compress -Depth 5
"""
    res = exec_ps_on_host(target, body, session1=True, sta=True, timeout=timeout)
    return parse_exec_ps_json(res, target.name)


def ui_click(
    target: WindowsTarget,
    *,
    text: str,
    contains: bool = False,
    after_text: str | None = None,
    after_exact: bool = False,
    window_contains: str | None = None,
    index: int = 0,
    timeout: int = 45,
) -> dict:
    after_expr = ps_quote(after_text) if after_text else "$null"
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    contains_expr = "$true" if contains else "$false"
    after_exact_expr = "$true" if after_exact else "$false"
    body = build_ui_helpers_ps() + f"""
$needle = {ps_quote(text)}
$contains = {contains_expr}
$afterText = {after_expr}
$afterExact = {after_exact_expr}
$targetIndex = {int(index)}
$w = Get-MioCubeMainWindow {win_expr}
$items = Walk-UiElements $w.Root
$seenAfter = [string]::IsNullOrEmpty($afterText)
$matches = @()
foreach ($it in $items) {{
    $n = ($it.Name -replace "\\r?\\n", " ").Trim()
    if (-not $n) {{ continue }}
    if (-not $seenAfter) {{
        $anchorHit = if ($afterExact) {{ $n -eq $afterText }} else {{ $n.Contains($afterText) }}
        if ($anchorHit) {{ $seenAfter = $true }}
        continue
    }}
    $hit = if ($contains) {{ $n.Contains($needle) }} else {{ $n -eq $needle }}
    if ($hit) {{ $matches += $it }}
}}
if ($matches.Count -eq 0 -and -not [string]::IsNullOrEmpty($afterText)) {{
    throw "UI control not found after '$afterText': $needle"
}}
if ($matches.Count -le $targetIndex) {{
    throw "UI control not found (matches=$($matches.Count), index=$targetIndex): $needle"
}}
$chosen = $matches[$targetIndex]
$method = $null
if ($chosen.CanInvoke) {{
    $pat = $chosen.Element.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
    $pat.Invoke()
    $method = 'invoke'
}} elseif ($chosen.CanSelect) {{
    $pat = $chosen.Element.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
    $pat.Select()
    $method = 'select'
}} elseif ($chosen.Rect -and $chosen.Rect.w -gt 0 -and $chosen.Rect.h -gt 0) {{
    $cx = $chosen.Rect.x + [int]($chosen.Rect.w / 2)
    $cy = $chosen.Rect.y + [int]($chosen.Rect.h / 2)
    [MioWin32Ui]::SetCursorPos($cx, $cy) | Out-Null
    Start-Sleep -Milliseconds 60
    [MioWin32Ui]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
    [MioWin32Ui]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
    $method = 'mouse'
}} else {{
    throw "UI control '$($chosen.Name)' has no Invoke/Select pattern or valid rect"
}}
Start-Sleep -Milliseconds 200
[ordered]@{{
    host = {ps_quote(target.name)}
    clicked = ($chosen.Name -replace "\\r?\\n", " ").Trim()
    controlType = $chosen.ControlType
    method = $method
    matchCount = $matches.Count
}} | ConvertTo-Json -Compress
"""
    res = exec_ps_on_host(target, body, session1=True, sta=True, timeout=timeout)
    return parse_exec_ps_json(res, target.name)


def ui_screenshot(
    target: WindowsTarget,
    *,
    out_path: Path,
    full_screen: bool = False,
    window_contains: str | None = None,
    timeout: int = 45,
) -> dict:
    full_expr = "$true" if full_screen else "$false"
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    body = build_ui_helpers_ps() + f"""
$fullScreen = {full_expr}
$bmp = $null
$rectObj = $null
if ($fullScreen) {{
    $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bmp.Size)
    $g.Dispose()
    $rectObj = [ordered]@{{ x = $bounds.Left; y = $bounds.Top; w = $bounds.Width; h = $bounds.Height }}
}} else {{
    $w = Get-MioCubeMainWindow {win_expr}
    $r = New-Object MioWin32Ui+RECT
    [void][MioWin32Ui]::GetWindowRect($w.Hwnd, [ref]$r)
    $width = [Math]::Max(1, $r.Right - $r.Left)
    $height = [Math]::Max(1, $r.Bottom - $r.Top)
    $bmp = New-Object System.Drawing.Bitmap($width, $height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $printed = [MioWin32Ui]::PrintWindow($w.Hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    if (-not $printed) {{
        $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
    }}
    $g.Dispose()
    $rectObj = [ordered]@{{ x = $r.Left; y = $r.Top; w = $width; h = $height }}
}}
$ms = New-Object System.IO.MemoryStream
$bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
$bytes = $ms.ToArray()
$ms.Dispose()
$bmp.Dispose()
[ordered]@{{
    host = {ps_quote(target.name)}
    rect = $rectObj
    bytes = $bytes.Length
    pngBase64 = [Convert]::ToBase64String($bytes)
}} | ConvertTo-Json -Compress
"""
    res = exec_ps_on_host(target, body, session1=True, sta=True, timeout=timeout)
    data = parse_exec_ps_json(res, target.name)
    png_bytes = base64.b64decode(data.pop("pngBase64"))
    out_path = out_path.resolve()
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(png_bytes)
    data["outPath"] = str(out_path)
    return data


def add_target_args(p: argparse.ArgumentParser, *, with_install_dir: bool = True) -> None:
    p.add_argument("--pair", help="named host/profile pair from .artifacts/tools/windows-pairs.json")
    p.add_argument("--hosts", help="comma-separated targets (default: main,laptop when --pair is omitted)")
    p.add_argument("--pairs-file", type=Path, default=DEFAULT_PAIRS_FILE, help=argparse.SUPPRESS)
    if with_install_dir:
        p.add_argument("--install-dir", help="Windows install directory override")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)

    pair_cmd = sub.add_parser("pair", help="manage local private host/profile pairs (.artifacts/tools/windows-pairs.json)")
    pair_cmd.add_argument("--pairs-file", type=Path, default=DEFAULT_PAIRS_FILE, help=argparse.SUPPRESS)
    pair_sub = pair_cmd.add_subparsers(dest="pair_action", required=True)
    pair_sub.add_parser("list", help="list configured pairs")
    pair_set = pair_sub.add_parser("set", help="define or update a named host/profile pair")
    pair_set.add_argument("name", help="pair name (e.g. main-laptop, laptop-u22sz)")
    pair_set.add_argument("--host-spec", action="append", required=True,
                          help="HOST=DATA_DIR[|INSTALL_DIR] (repeatable)")
    pair_set.add_argument("--install-dir", help="shared install directory for hosts in this pair")
    pair_rm = pair_sub.add_parser("remove", help="delete a named pair")
    pair_rm.add_argument("name")

    status = sub.add_parser("status", help="inspect Console Session 1, running PIDs, binary SHA-256, and profiles")
    add_target_args(status)

    deploy = sub.add_parser("deploy", help="stop old process and stage MioCube-Onboarding.exe + media-runtime DLLs")
    add_target_args(deploy)
    deploy.add_argument("--binary", type=Path, help="explicit MioCube-Onboarding.exe path")
    deploy.add_argument("--media-dir", type=Path, help="explicit media-runtime directory")
    mode = deploy.add_mutually_exclusive_group()
    mode.add_argument("--release", action="store_const", const="release", dest="mode")
    mode.add_argument("--debug", action="store_const", const="debug", dest="mode")
    deploy.set_defaults(mode="release")
    deploy.add_argument("--strip", action="store_true", default=True,
                        help="strip COFF symbols on a temporary staging copy before upload (default: true)")
    deploy.add_argument("--no-strip", action="store_false", dest="strip",
                        help="upload unstripped binary verbatim")
    deploy.add_argument("--start", action="store_true", help="launch into Console Session 1 immediately after deploy")
    deploy.add_argument("--data-dir", help="override --data-dir passed when --start is set")

    start = sub.add_parser("start", help="launch MioCube-Onboarding.exe into interactive Console Session 1")
    add_target_args(start)
    start.add_argument("--data-dir", help="Windows profile directory override passed to --data-dir")
    start.add_argument("extra", nargs=argparse.REMAINDER, help="additional CLI flags after `--`")

    stop = sub.add_parser("stop", help="terminate running MioCube-Onboarding.exe processes cleanly")
    add_target_args(stop)

    logs = sub.add_parser("logs", help="fetch latest link-*.log or panic-*.log lines")
    add_target_args(logs, with_install_dir=False)
    logs.add_argument("--data-dir", help="specific Windows profile directory override")
    logs.add_argument("--kind", choices=("link", "panic"), default="link")
    logs.add_argument("--tail", type=int, default=40)
    logs.add_argument("--event", help="substring/event filter (e.g. link-throughput, selected-path-changed)")

    doctor = sub.add_parser("doctor", help="verify Session 1 liveness, matching SHA-256, 0 new panics, and direct convergence")
    add_target_args(doctor)
    doctor.add_argument("--data-dir", help="specific Windows profile directory override")
    doctor.add_argument("--wait-direct", type=int, default=15,
                        help="seconds to wait for both hosts to converge to a direct path (default: 15)")

    exec_ps = sub.add_parser("exec-ps", help="run UTF-8-BOM PowerShell on a Windows host (optional Session 1 + STA)")
    exec_ps.add_argument("--host", required=True, help="single target (main, laptop, u22sz, ...)")
    src = exec_ps.add_mutually_exclusive_group(required=True)
    src.add_argument("--code", help="inline PowerShell snippet")
    src.add_argument("--script", type=Path, help="local .ps1 file to stage with UTF-8 BOM")
    exec_ps.add_argument("--session1", action="store_true", help="execute inside interactive Console Session 1")
    exec_ps.add_argument("--sta", action="store_true", default=True, help="enable -Sta apartment (default: true)")
    exec_ps.add_argument("--no-sta", action="store_false", dest="sta")
    exec_ps.add_argument("--timeout", type=int, default=90)

    ui_cmd = sub.add_parser("ui", help="inspect, click, or screenshot live MioCube-Onboarding.exe in Session 1")
    ui_sub = ui_cmd.add_subparsers(dest="ui_action", required=True)
    ui_dump_cmd = ui_sub.add_parser("dump", help="dump visible window title, rect, texts, and controls")
    ui_dump_cmd.add_argument("--host", required=True, help="single target (main, laptop, u22sz, ...)")
    ui_dump_cmd.add_argument("--window", help="optional title substring (default: main 'MioCube' control window)")
    ui_dump_cmd.add_argument("--timeout", type=int, default=45)
    ui_click_cmd = ui_sub.add_parser("click", help="invoke/select a UI control by Chinese/ASCII label")
    ui_click_cmd.add_argument("--host", required=True, help="single target (main, laptop, u22sz, ...)")
    ui_click_cmd.add_argument("--text", required=True, help="control label to match")
    ui_click_cmd.add_argument("--contains", action="store_true", help="match substring instead of exact label")
    ui_click_cmd.add_argument("--after", help="only match controls appearing after an anchor label (multi-peer disambiguation)")
    ui_click_cmd.add_argument("--after-exact", action="store_true", help="require exact match on --after anchor label")
    ui_click_cmd.add_argument("--window", help="optional title substring (default: main 'MioCube' control window)")
    ui_click_cmd.add_argument("--index", type=int, default=0, help="0-based index among matched controls")
    ui_click_cmd.add_argument("--timeout", type=int, default=45)
    ui_shot_cmd = ui_sub.add_parser("screenshot", help="capture MioCube window (or full screen) PNG locally")
    ui_shot_cmd.add_argument("--host", required=True, help="single target (main, laptop, u22sz, ...)")
    ui_shot_cmd.add_argument("--out", type=Path, required=True, help="local PNG destination path")
    ui_shot_cmd.add_argument("--window", help="optional title substring (e.g. '桌面串流' to capture the stream viewer window)")
    ui_shot_cmd.add_argument("--full-screen", action="store_true", help="capture entire virtual desktop instead of app window")
    ui_shot_cmd.add_argument("--timeout", type=int, default=45)

    args = parser.parse_args(argv)
    if args.action == "pair":
        pairs = load_pairs(args.pairs_file)
        if args.pair_action == "list":
            print(json.dumps(pairs, indent=2, ensure_ascii=False))
            return 0
        if args.pair_action == "set":
            host_map = {}
            for raw in args.host_spec:
                h, cfg = parse_host_spec(raw, default_install_dir=args.install_dir)
                host_map[h] = cfg
            pairs[args.name] = {"hosts": host_map}
            save_pairs(pairs, args.pairs_file)
            print(json.dumps({args.name: pairs[args.name]}, indent=2, ensure_ascii=False))
            return 0
        removed = pairs.pop(args.name, None)
        save_pairs(pairs, args.pairs_file)
        print(json.dumps({"removed": args.name, "existed": removed is not None}, indent=2, ensure_ascii=False))
        return 0

    if args.action == "exec-ps":
        target = resolve_target(args.host)
        body = args.code if args.code is not None else args.script.read_text(encoding="utf-8")
        result = exec_ps_on_host(target, body, session1=args.session1, sta=args.sta, timeout=args.timeout)
        print(json.dumps(result, indent=2, ensure_ascii=False))
        return int(result.get("exit") or 0)

    if args.action == "ui":
        target = resolve_target(args.host)
        if args.ui_action == "dump":
            result = ui_dump(target, window_contains=args.window, timeout=args.timeout)
        elif args.ui_action == "click":
            result = ui_click(
                target,
                text=args.text,
                contains=args.contains,
                after_text=args.after,
                after_exact=args.after_exact,
                window_contains=args.window,
                index=args.index,
                timeout=args.timeout,
            )
        else:
            result = ui_screenshot(
                target,
                out_path=args.out,
                full_screen=args.full_screen,
                window_contains=args.window,
                timeout=args.timeout,
            )
        print(json.dumps(result, indent=2, ensure_ascii=False))
        return 0

    bindings = resolve_bindings(
        pair=args.pair,
        hosts=args.hosts,
        data_dir=getattr(args, "data_dir", None),
        install_dir=getattr(args, "install_dir", None),
        pairs_file=args.pairs_file,
    )
    if args.action == "status":
        with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
            futures = {
                b.target.name: pool.submit(run_powershell_json, b.target, build_status_ps(b.install_dir), timeout=45)
                for b in bindings
            }
            report = {name: fut.result() for name, fut in futures.items()}
    elif args.action == "stop":
        with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
            futures = {b.target.name: pool.submit(stop_host, b.target, b.install_dir) for b in bindings}
            report = {name: fut.result() for name, fut in futures.items()}
    elif args.action == "deploy":
        source_binary = resolve_binary(args.mode, args.binary)
        media_dir = ensure_media_runtime(args.media_dir)
        with tempfile.TemporaryDirectory(prefix="miocube-strip-stage-") as strip_tmp:
            deploy_bin, src_bytes, dep_bytes, was_stripped = prepare_deploy_binary(
                source_binary, strip=args.strip, stage_dir=Path(strip_tmp)
            )
            expected_sha = sha256_file(deploy_bin)
            with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
                futures = {
                    b.target.name: pool.submit(deploy_host, b.target, deploy_bin, expected_sha, media_dir, b.install_dir)
                    for b in bindings
                }
                report = {name: fut.result() for name, fut in futures.items()}
            for item in report.values():
                item["sourceBytes"] = src_bytes
                item["deployedBytes"] = dep_bytes
                item["stripped"] = was_stripped
        if args.start:
            with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
                started = {
                    b.target.name: pool.submit(
                        start_host, b.target, install_dir=b.install_dir, data_dir=b.data_dir, extra_args=[]
                    )
                    for b in bindings
                }
                for name, fut in started.items():
                    report[name]["started"] = fut.result()
    elif args.action == "start":
        extra = args.extra[1:] if args.extra[:1] == ["--"] else args.extra
        with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
            futures = {
                b.target.name: pool.submit(
                    start_host, b.target, install_dir=b.install_dir, data_dir=b.data_dir, extra_args=extra
                )
                for b in bindings
            }
            report = {name: fut.result() for name, fut in futures.items()}
    elif args.action == "doctor":
        report = run_doctor(bindings, wait_direct=args.wait_direct)
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 0 if report["healthy"] else 1
    else:
        with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
            futures = {
                b.target.name: pool.submit(
                    fetch_logs,
                    b.target,
                    data_dir=b.data_dir,
                    kind=args.kind,
                    tail=args.tail,
                    event_filter=args.event,
                )
                for b in bindings
            }
            report = {name: fut.result() for name, fut in futures.items()}

    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
