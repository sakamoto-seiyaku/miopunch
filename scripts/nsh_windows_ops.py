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
import atexit
import base64
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PureWindowsPath
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import zipfile

from build_windows_media_backend import DEFAULT_RUNTIME_DIR, FFMPEG_DLLS, build as build_media_runtime
from cargo_cache import ARTIFACTS, ROOT
from prepare_windows_wintun import WINTUN_DLL_SHA256, WINTUN_LICENSE_SHA256
from windows_interactive import OPTIONS as SSH_OPTIONS, quote as ps_quote

REQUIRED_MEDIA_DLLS = ("miocube_ffmpeg_bridge.dll", *FFMPEG_DLLS)
SERVICE_WINTUN_FILES = {
    "wintun.dll": WINTUN_DLL_SHA256,
    "WINTUN-LICENSE.txt": WINTUN_LICENSE_SHA256,
}
WSL_POWERSHELL = Path("/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe")
SKIP_WIN_USERS = {"Public", "Default", "Default User", "All Users"}
DEFAULT_INSTALL_SUBPATH = r"AppData\Local\Temp\miocube-manual-live"
DEFAULT_PAIRS_FILE = ARTIFACTS / "tools/windows-pairs.json"
SSH_CONTROL_DIR = Path("/tmp/miocube-ssh-cm")
PS_RESP_PREFIX = "__MIOCUBE_PS_RESP__ "
USE_PERSISTENT_SHELL = True
USE_SESSION1_BRIDGE = True


@dataclass(frozen=True)
class WindowsTarget:
    name: str
    transport: str  # "wsl" or "ssh"
    ssh_host: str | None = None
    companion_pid: int | None = None
    service_pid: int | None = None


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
        bindings = {}
        for host_name, cfg in host_map.items():
            cfg = cfg if isinstance(cfg, dict) else {}
            target = resolve_target(host_name)
            binding = HostBinding(
                target=target,
                data_dir=data_dir if data_dir is not None else cfg.get("dataDir"),
                install_dir=install_dir if install_dir is not None else cfg.get("installDir"),
            )
            if bindings.setdefault(target.name, binding) != binding:
                raise ValueError(f"pair {pair!r} has conflicting settings for host {target.name!r}")
        return list(bindings.values())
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
    normalized = name.strip().lower()
    if normalized in ("main", "local", "wsl"):
        return WindowsTarget(name="main", transport="wsl", ssh_host=None)
    return WindowsTarget(name=normalized, transport="ssh", ssh_host=normalized)


def parse_targets(raw: str) -> list[WindowsTarget]:
    targets = dict.fromkeys(resolve_target(part) for part in raw.split(",") if part.strip())
    if not targets:
        raise ValueError("at least one host is required")
    return list(targets)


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


def wsl_interop_env(run_wsl: Path = Path("/run/WSL")) -> dict[str, str]:
    """Return process env with a live WSL_INTEROP socket so stale shell sockets never hit UtilAcceptVsock."""
    env = dict(os.environ)
    cur = env.get("WSL_INTEROP")
    if cur and Path(cur).exists():
        return env
    if run_wsl.is_dir():
        candidates = []
        for path in run_wsl.glob("*_interop"):
            try:
                if not path.is_symlink():
                    candidates.append((path.stat().st_mtime, path))
            except OSError:
                continue
        if candidates:
            candidates.sort(key=lambda item: item[0], reverse=True)
            env["WSL_INTEROP"] = str(candidates[0][1])
    return env


def detect_wsl_user_home() -> Path:
    if WSL_POWERSHELL.is_file():
        proc = subprocess.run(
            ["rtk", "proxy", str(WSL_POWERSHELL), "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "$env:USERPROFILE"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=wsl_interop_env(),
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
    "$sb=[Text.StringBuilder]::new();"
    'while(($l=[Console]::In.ReadLine()) -ne $null -and $l -ne "."){[void]$sb.Append($l.Trim())};'
    "$b=$sb.ToString();"
    "$s=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b)).TrimStart([char]0xFEFF);"
    "& ([scriptblock]::Create($s))"
)

PERSISTENT_SHELL_COMMAND = (
    "[Console]::InputEncoding=[Text.Encoding]::UTF8;"
    "[Console]::OutputEncoding=[Text.Encoding]::UTF8;"
    "$OutputEncoding=[Text.Encoding]::UTF8;"
    "$ProgressPreference='SilentlyContinue';"
    "while($true){"
    "$line=[Console]::In.ReadLine();"
    "if($null -eq $line){break}"
    "if([string]::IsNullOrWhiteSpace($line)){continue}"
    "$req=$line|ConvertFrom-Json;"
    "if($req.op -eq 'exit'){"
    "try{if($global:MioS1Writer){$global:MioS1Writer.WriteLine('{\"op\":\"exit\"}')}}catch{}"
    "try{if($global:MioS1Client){$global:MioS1Client.Dispose()}}catch{}"
    "break}"
    "$id=[string]$req.id;$code=0;$outBuf=New-Object Text.StringBuilder;$errBuf=New-Object Text.StringBuilder;"
    "try{"
    "$ErrorActionPreference='Stop';$global:LASTEXITCODE=0;"
    "$s=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$req.b64)).TrimStart([char]0xFEFF);"
    "$sb=[scriptblock]::Create($s);"
    "foreach($it in (& $sb 2>&1)){"
    "if($it -is [Management.Automation.ErrorRecord]){[void]$errBuf.AppendLine(($it|Out-String).TrimEnd())}"
    "elseif($it -is [string]){[void]$outBuf.AppendLine($it)}"
    "elseif($null -ne $it){[void]$outBuf.AppendLine(($it|Out-String).TrimEnd())}"
    "}"
    "if($null -ne $global:LASTEXITCODE -and [int]$global:LASTEXITCODE -ne 0){$code=[int]$global:LASTEXITCODE}"
    "}catch{$code=1;[void]$errBuf.AppendLine(($_|Out-String).TrimEnd())}"
    "$resp=[ordered]@{id=$id;exit=$code;"
    "stdoutB64=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($outBuf.ToString().TrimEnd(\"`r\",\"`n\")));"
    "stderrB64=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($errBuf.ToString().TrimEnd(\"`r\",\"`n\")))"
    "}|ConvertTo-Json -Compress;"
    f"[Console]::Out.WriteLine('{PS_RESP_PREFIX}'+$resp);[Console]::Out.Flush()"
    "}"
)


def ssh_control_options(control_dir: Path = SSH_CONTROL_DIR) -> list[str]:
    """Return OpenSSH ControlMaster flags so repeated SSH commands reuse one multiplexed TCP/TLS link."""
    try:
        control_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(control_dir, 0o700)
    except OSError:
        pass
    return [
        "-o",
        "ControlMaster=auto",
        "-o",
        f"ControlPath={control_dir}/%C",
        "-o",
        "ControlPersist=10m",
    ]


def _multiplexed_ssh_options() -> list[str]:
    # Win32-OpenSSH can deadlock when PowerShell and Session-1 bridge channels share a mux.
    if os.environ.get("MIOCUBE_SSH_CONTROL_MASTER") != "1":
        return list(SSH_OPTIONS)
    # OpenSSH uses the first value it encounters for each option.
    inherited = [
        opt for flag, value in zip(SSH_OPTIONS[::2], SSH_OPTIONS[1::2])
        if value.split("=", 1)[0].lower() not in ("controlmaster", "controlpath", "controlpersist")
        for opt in (flag, value)
    ]
    return [*inherited, *ssh_control_options()]


class PsTransportError(RuntimeError):
    """The remote reply was lost; a submitted command may have run."""


def remaining_time(deadline: float) -> float:
    return max(0.0, deadline - time.monotonic())


def _rpc_budget(deadline: float, command: str) -> float:
    remaining = remaining_time(deadline)
    if not remaining:
        raise subprocess.TimeoutExpired(command, 0)
    return remaining


def _build_ps_command(target: WindowsTarget, ps_args: list[str]) -> list[str]:
    if target.transport == "wsl":
        if not WSL_POWERSHELL.is_file():
            raise RuntimeError(f"WSL Windows PowerShell not found at {WSL_POWERSHELL}")
        return ["rtk", "proxy", str(WSL_POWERSHELL), *ps_args]
    assert target.ssh_host is not None
    return [
        "rtk",
        "proxy",
        "ssh",
        *_multiplexed_ssh_options(),
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=4",
        target.ssh_host,
        "powershell.exe",
        *ps_args,
    ]


class _PersistentPsSession:
    """Reusable outer PowerShell process (over WSL interop or SSH) for a single host."""

    def __init__(self, target: WindowsTarget, sta: bool) -> None:
        self.target = target
        self.sta = sta
        self._lock = threading.Lock()
        self._proc: subprocess.Popen[str] | None = None
        self._queue: queue.Queue[str | None] | None = None
        self._stderr_lines: list[str] = []

    def _start(self) -> None:
        encoded = base64.b64encode(PERSISTENT_SHELL_COMMAND.encode("utf-16le")).decode("ascii")
        ps_args = ["-NoLogo", "-NoProfile", "-NonInteractive"]
        if self.sta:
            ps_args.append("-Sta")
        ps_args.extend(["-EncodedCommand", encoded])
        cmd = _build_ps_command(self.target, ps_args)
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=wsl_interop_env() if self.target.transport == "wsl" else None,
            bufsize=1,
        )
        out_q: queue.Queue[str | None] = queue.Queue()
        stderr_lines: list[str] = []

        def _pump_stdout() -> None:
            assert proc.stdout is not None
            try:
                for line in proc.stdout:
                    out_q.put(line)
            finally:
                out_q.put(None)

        def _pump_stderr() -> None:
            assert proc.stderr is not None
            for line in proc.stderr:
                stderr_lines.append(line)
                if len(stderr_lines) > 200:
                    del stderr_lines[:100]

        threading.Thread(target=_pump_stdout, daemon=True).start()
        threading.Thread(target=_pump_stderr, daemon=True).start()
        self._proc = proc
        self._queue = out_q
        self._stderr_lines = stderr_lines

    def close(self, *, force: bool = False) -> None:
        proc = self._proc
        self._proc = None
        self._queue = None
        if proc is None:
            return
        try:
            if force and proc.poll() is None:
                proc.kill()
            elif proc.poll() is None and proc.stdin is not None:
                proc.stdin.write('{"op":"exit"}\n')
                proc.stdin.flush()
                proc.stdin.close()
                proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                try:
                    if stream is not None:
                        stream.close()
                except Exception:
                    pass

    def run(self, script: str, *, timeout: int) -> subprocess.CompletedProcess[str]:
        with self._lock:
            if self._proc is None or self._proc.poll() is not None:
                self.close()
                self._start()
            assert self._proc is not None and self._proc.stdin is not None and self._queue is not None
            req_id = uuid.uuid4().hex[:12]
            payload = json.dumps(
                {
                    "id": req_id,
                    "op": "eval",
                    "b64": base64.b64encode(script.encode("utf-8")).decode("ascii"),
                },
                separators=(",", ":"),
            )
            try:
                self._proc.stdin.write(payload + "\n")
                self._proc.stdin.flush()
            except OSError as exc:
                self.close()
                raise PsTransportError(f"persistent shell write failed: {exc}") from exc

            deadline = time.monotonic() + timeout
            extra_out: list[str] = []
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    self.close(force=True)
                    raise subprocess.TimeoutExpired(cmd=f"persistent-ps:{self.target.name}", timeout=timeout)
                try:
                    line = self._queue.get(timeout=remaining)
                except queue.Empty:
                    self.close(force=True)
                    raise subprocess.TimeoutExpired(cmd=f"persistent-ps:{self.target.name}", timeout=timeout)
                if line is None:
                    rc = self._proc.poll() if self._proc is not None else 1
                    err_txt = "".join(self._stderr_lines).strip()
                    self.close(force=True)
                    return subprocess.CompletedProcess(
                        args=[self.target.name],
                        returncode=rc or 1,
                        stdout="".join(extra_out),
                        stderr=err_txt or "persistent PowerShell session closed unexpectedly",
                    )
                if line.startswith(PS_RESP_PREFIX):
                    resp = json.loads(line[len(PS_RESP_PREFIX):])
                    if resp.get("id") != req_id:
                        continue
                    stdout = base64.b64decode(resp.get("stdoutB64") or "").decode("utf-8", errors="replace")
                    stderr = base64.b64decode(resp.get("stderrB64") or "").decode("utf-8", errors="replace")
                    return subprocess.CompletedProcess(
                        args=[self.target.name],
                        returncode=int(resp.get("exit") or 0),
                        stdout=stdout,
                        stderr=stderr,
                    )
                extra_out.append(line)


_PS_POOL_LOCK = threading.Lock()
_PS_POOL: dict[tuple[str, bool], _PersistentPsSession] = {}


def close_persistent_sessions() -> None:
    with _PS_POOL_LOCK:
        sessions = list(_PS_POOL.values())
        _PS_POOL.clear()
    for sess in sessions:
        sess.close()
    with _SSH_BRIDGE_LOCK:
        bridges = list(_SSH_BRIDGE_POOL.values())
        _SSH_BRIDGE_POOL.clear()
    for bridge in bridges:
        bridge.close()


atexit.register(close_persistent_sessions)


def _get_persistent_session(target: WindowsTarget, sta: bool) -> _PersistentPsSession:
    key = (f"{target.transport}:{target.ssh_host or target.name}", sta)
    with _PS_POOL_LOCK:
        sess = _PS_POOL.get(key)
        if sess is None:
            sess = _PersistentPsSession(target, sta)
            _PS_POOL[key] = sess
        return sess


def _run_powershell_oneshot(
    target: WindowsTarget,
    script: str,
    *,
    sta: bool = False,
    timeout: float = 120,
    attempts: int = 1,
) -> subprocess.CompletedProcess[str]:
    # Feed UTF-8 script as pure-ASCII Base64 on stdin so cmd.exe's 8191-char
    # command-line limit and Windows OEM stdin codepage can never break execution.
    # Short lines avoid Win32-OpenSSH stdin stalls. A dot ends the frame without EOF.
    payload_b64 = base64.b64encode(script.encode("utf-8")).decode("ascii")
    payload_stdin = "\n".join(payload_b64[i:i + 512] for i in range(0, len(payload_b64), 512)) + "\n.\n"
    encoded_runner = base64.b64encode(STDIN_RUNNER_COMMAND.encode("utf-16le")).decode("ascii")
    ps_args = ["-NoLogo", "-NoProfile", "-NonInteractive"]
    if sta:
        ps_args.append("-Sta")
    ps_args.extend(["-EncodedCommand", encoded_runner])
    cmd = _build_ps_command(target, ps_args)
    proc: subprocess.CompletedProcess[str] | None = None
    deadline = time.monotonic() + timeout
    for attempt in range(attempts):
        try:
            proc = subprocess.run(
                cmd,
                input=payload_stdin,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=wsl_interop_env() if target.transport == "wsl" else None,
                timeout=_rpc_budget(deadline, target.name),
            )
        except subprocess.TimeoutExpired:
            if attempt + 1 >= attempts:
                raise
            time.sleep(min(0.3, remaining_time(deadline)))
            continue
        transient_ssh = target.transport == "ssh" and proc.returncode == 255
        transient_wsl = (
            target.transport == "wsl"
            and proc.returncode != 0
            and "UtilAcceptVsock" in (proc.stderr or "")
        )
        if (not transient_ssh and not transient_wsl) or attempt + 1 >= attempts:
            return proc
        time.sleep(min(0.3, remaining_time(deadline)))
    assert proc is not None
    return proc


def run_powershell(
    target: WindowsTarget,
    script: str,
    *,
    sta: bool = False,
    timeout: float = 120,
    read_only: bool = False,
    use_bridge: bool = True,
) -> subprocess.CompletedProcess[str]:
    deadline = time.monotonic() + timeout
    bridge = _get_open_ssh_bridge(target) if use_bridge and USE_PERSISTENT_SHELL and target.transport == "ssh" else None
    if bridge is not None:
        try:
            res = bridge.eval_script(script, timeout=_rpc_budget(deadline, target.name))
            return subprocess.CompletedProcess(
                args=[target.name], returncode=int(res.get("exit") or 0),
                stdout=str(res.get("stdout") or ""), stderr=str(res.get("stderr") or ""),
            )
        except (PsTransportError, subprocess.TimeoutExpired):
            if not read_only:
                raise
    if not use_bridge or target.transport != "wsl" or not USE_PERSISTENT_SHELL:
        return _run_powershell_oneshot(
            target, script, sta=sta, timeout=_rpc_budget(deadline, target.name),
            attempts=3 if read_only else 1,
        )
    sess = _get_persistent_session(target, sta)
    try:
        proc = sess.run(script, timeout=_rpc_budget(deadline, target.name))
    except (PsTransportError, subprocess.TimeoutExpired):
        if not read_only:
            raise
    else:
        if not read_only or "closed unexpectedly" not in (proc.stderr or ""):
            return proc
    return _run_powershell_oneshot(
        target, script, sta=sta, timeout=_rpc_budget(deadline, target.name), attempts=2,
    )


def run_powershell_json(
    target: WindowsTarget, script: str, *, sta: bool = False, timeout: float = 120,
    read_only: bool = False, use_bridge: bool = True,
) -> dict:
    proc = run_powershell(target, script, sta=sta, timeout=timeout, read_only=read_only, use_bridge=use_bridge)
    return _parse_powershell_json(target, proc)


def _parse_powershell_json(target: WindowsTarget, proc: subprocess.CompletedProcess[str]) -> dict:
    if proc.returncode == 255 and target.transport == "ssh":
        raise PsTransportError(f"[{target.name}] SSH reply unavailable: {(proc.stderr or proc.stdout).strip()}")
    if proc.returncode != 0:
        raise RuntimeError(
            f"[{target.name}] PowerShell exited {proc.returncode}: {(proc.stderr or proc.stdout).strip()}"
        )
    lines = [line.strip() for line in proc.stdout.lstrip("\ufeff").splitlines() if line.strip().startswith("{")]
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
$targetExe = if ($scopeDir) {{ [IO.Path]::GetFullPath((Join-Path $scopeDir 'MioCube-Onboarding.exe')) }} else {{ $null }}
$attempted = @()
Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | ForEach-Object {{
    $exe = if ($_.ExecutablePath) {{ try {{ [IO.Path]::GetFullPath($_.ExecutablePath) }} catch {{ $_.ExecutablePath }} }} else {{ $null }}
    if (-not $targetExe -or ($exe -and [string]::Equals($exe, $targetExe, [StringComparison]::OrdinalIgnoreCase))) {{
        Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
        $attempted += $_.ProcessId
    }}
}}
$deadline = [Diagnostics.Stopwatch]::StartNew()
$rem = @()
while ($deadline.Elapsed.TotalSeconds -lt 8) {{
    $rem = @(Get-CimInstance Win32_Process -Filter "Name = 'MioCube-Onboarding.exe'" | Where-Object {{
        $exe = if ($_.ExecutablePath) {{ try {{ [IO.Path]::GetFullPath($_.ExecutablePath) }} catch {{ $_.ExecutablePath }} }} else {{ $null }}
        -not $targetExe -or ($exe -and [string]::Equals($exe, $targetExe, [StringComparison]::OrdinalIgnoreCase))
    }})
    if ($rem.Count -eq 0) {{ break }}
    Start-Sleep -Milliseconds 200
}}
if ($rem.Count -gt 0) {{
    $alive = ($rem | ForEach-Object {{ $_.ProcessId }}) -join ','
    throw "failed to stop MioCube-Onboarding.exe within 8s (remaining PIDs: $alive)"
}}
[ordered]@{{ host = {ps_quote(target.name)}; stoppedPids = $attempted }} | ConvertTo-Json -Compress
"""
    return run_powershell_json(target, ps, timeout=30)


def deploy_host(
    target: WindowsTarget,
    binary: Path,
    expected_sha: str,
    media_dir: Path,
    install_dir: str | None,
) -> dict:
    if target.transport == "wsl":
        win_home = detect_wsl_user_home()
        dest_wsl = windows_to_wsl_path(install_dir) if install_dir else (win_home / "AppData/Local/Temp/miocube-manual-live")
        dest_win = install_dir or wsl_to_windows_path(dest_wsl)
        stop_info = stop_host(target, install_dir=dest_win)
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
    prep = run_powershell_json(
        target,
        f"""
$installDir = if ({ps_quote(install_dir) if install_dir else '$null'}) {{ {ps_quote(install_dir or '')} }} else {{ Join-Path $env:LOCALAPPDATA 'Temp\\miocube-manual-live' }}
New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$exePath = Join-Path $installDir 'MioCube-Onboarding.exe'
$existingExeSha = if (Test-Path -LiteralPath $exePath) {{ (Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash.ToLowerInvariant() }} else {{ '' }}
$mediaHashes = @{{}}
$mediaDir = Join-Path $installDir 'media-runtime'
if (Test-Path -LiteralPath $mediaDir) {{
    Get-ChildItem -LiteralPath $mediaDir -Filter '*.dll' -File -ErrorAction SilentlyContinue | ForEach-Object {{
        $mediaHashes[$_.Name] = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }}
}}
$zipPath = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-stage-' + [guid]::NewGuid().ToString('N') + '.zip')
[ordered]@{{ installDir = $installDir; zipPath = $zipPath; existingExeSha = $existingExeSha; mediaHashes = $mediaHashes }} | ConvertTo-Json -Compress -Depth 4
""",
        timeout=45,
    )
    remote_media = prep.get("mediaHashes") or {}
    if not isinstance(remote_media, dict):
        remote_media = {}
    need_exe = prep.get("existingExeSha") != expected_sha
    missing_dlls = [
        item
        for item in sorted(media_dir.iterdir())
        if item.is_file() and remote_media.get(item.name) != sha256_file(item)
    ]
    stop_info = stop_host(target, install_dir=prep["installDir"])
    if not need_exe and not missing_dlls:
        return {
            "host": target.name,
            "installDir": prep["installDir"],
            "binarySha256": expected_sha,
            "mediaDllCount": len(REQUIRED_MEDIA_DLLS),
            "stoppedPids": stop_info["stoppedPids"],
        }
    with tempfile.TemporaryDirectory(prefix="miocube-win-stage-") as tmp:
        bundle = Path(tmp) / "bundle.zip"
        with zipfile.ZipFile(bundle, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
            if need_exe:
                zf.write(binary, arcname="MioCube-Onboarding.exe")
            for item in missing_dlls:
                zf.write(item, arcname=f"media-runtime/{item.name}")
        bundle_sha = sha256_file(bundle)
        remote_zip = prep["zipPath"].replace("\\", "/")
        scp_cmd = ["rtk", "proxy", "scp", *_multiplexed_ssh_options(), str(bundle), f"{target.ssh_host}:{remote_zip}"]
        try:
            scp = subprocess.run(scp_cmd, capture_output=True, text=True, timeout=600)
            if scp.returncode != 0:
                raise RuntimeError(f"[{target.name}] scp failed: {scp.stderr.strip()}")
        except Exception:
            # scp can leave a partial upload; this path belongs only to this call.
            run_powershell_json(
                target,
                f"Remove-Item -LiteralPath {ps_quote(prep['zipPath'])} -Force -ErrorAction SilentlyContinue; @{{ removed = $true }} | ConvertTo-Json -Compress",
                timeout=30,
            )
            raise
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


SERVICE_NAME = "MioCubeHostService"

# Each service operation runs in a dedicated one-shot PowerShell process. Directory
# handles deny delete sharing for its lifetime (including SCM start and health check).
_SERVICE_PATH_PS = r"""
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.ComponentModel;
using System.Collections.Generic;
using System.Security.AccessControl;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class MioInstallPath {
    const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000, FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    const uint READ_CONTROL = 0x20000, READ_ATTRIBUTES = 0x80;
    static readonly Dictionary<string, SafeFileHandle> dirs =
        new Dictionary<string, SafeFileHandle>(StringComparer.OrdinalIgnoreCase);
    public static readonly string Root = Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles);
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFile(string path,uint access,uint share,IntPtr security,uint creation,uint flags,IntPtr template);
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern uint GetFinalPathNameByHandle(SafeFileHandle h,StringBuilder path,uint size,uint flags);
    [StructLayout(LayoutKind.Sequential)] struct Tag { public uint attributes, tag; }
    [StructLayout(LayoutKind.Sequential)] struct Identity { public ulong volume, lo, hi; }
    [DllImport("kernel32", SetLastError=true)]
    static extern bool GetFileInformationByHandleEx(SafeFileHandle h,int kind,out Tag data,uint size);
    [DllImport("kernel32", SetLastError=true)]
    static extern bool GetFileInformationByHandleEx(SafeFileHandle h,int kind,out Identity data,uint size);
    [DllImport("advapi32")] static extern uint GetSecurityInfo(SafeFileHandle h,int kind,uint flags,
        out IntPtr owner,out IntPtr group,out IntPtr dacl,out IntPtr sacl,out IntPtr descriptor);
    [DllImport("advapi32")] static extern uint GetSecurityDescriptorLength(IntPtr descriptor);
    [DllImport("kernel32")] static extern IntPtr LocalFree(IntPtr p);

    static bool Trusted(string sid) {
        return sid == "S-1-5-18" || sid == "S-1-5-32-544" ||
            sid == "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
    }
    static void CheckAcl(SafeFileHandle h,string path,bool volumeRoot) {
        IntPtr owner,group,dacl,sacl,sd;
        uint err = GetSecurityInfo(h,1,5,out owner,out group,out dacl,out sacl,out sd);
        if(err != 0) throw new Win32Exception((int)err,path);
        try {
            byte[] data = new byte[GetSecurityDescriptorLength(sd)];
            Marshal.Copy(sd,data,0,data.Length);
            var acl = new RawSecurityDescriptor(data,0);
            if(acl.Owner == null || !Trusted(acl.Owner.Value) || dacl == IntPtr.Zero || acl.DiscretionaryAcl == null)
                throw new IOException("Unprotected owner or DACL: " + path);
            // DELETE_CHILD belongs to the parent, even if its child's DACL denies deletion.
            // At the drive root creating unrelated names does not permit replacing Program Files.
            int writes = 0x500d0140 | (volumeRoot ? 0 : 0x16);
            foreach(GenericAce entry in acl.DiscretionaryAcl) {
                if ((entry.AceFlags & AceFlags.InheritOnly) != 0) continue;
                QualifiedAce ace = entry as QualifiedAce;
                if(ace == null || (ace.AceQualifier == AceQualifier.AccessAllowed &&
                    !Trusted(ace.SecurityIdentifier.Value) && (ace.AccessMask & writes) != 0))
                    throw new IOException("Untrusted write or replacement permission: " + path);
            }
        } finally { LocalFree(sd); }
    }

    // Validate the unnormalised path before parsing it; reject aliases that Win32
    // normalizes, alternate streams, UNC paths and relative components.
    public static string Check(string path,bool directory,bool allowMissing) {
        if (String.IsNullOrEmpty(Root) || !path.StartsWith(Root + "\\",StringComparison.OrdinalIgnoreCase))
            throw new IOException("Service path must be below known Program Files: " + path);
        string drive = Path.GetPathRoot(Root);
        string current = drive;
        string[] parts = path.Substring(drive.Length).Split('\\');
        for(int i = -1; i < parts.Length; ++i) {
            if(i >= 0) {
                string part = parts[i];
                if(part.Length == 0 || part.EndsWith(".") || part.EndsWith(" ") ||
                   part.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0 ||
                   System.Text.RegularExpressions.Regex.IsMatch(part,@"^(CON|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³])(\.|$)",
                       System.Text.RegularExpressions.RegexOptions.IgnoreCase))
                    throw new IOException("Unsafe install path component: " + part);
                current = Path.Combine(current,part);
            }
            bool isDir = i != parts.Length-1 || directory;
            SafeFileHandle h;
            if(dirs.TryGetValue(current,out h)) {
                if(!isDir) throw new IOException("Expected a file: " + current);
                continue;
            }
            h = CreateFile(current,READ_CONTROL|READ_ATTRIBUTES,3,IntPtr.Zero,3,
                FILE_FLAG_OPEN_REPARSE_POINT|FILE_FLAG_BACKUP_SEMANTICS,IntPtr.Zero);
            if(h.IsInvalid) {
                int err = Marshal.GetLastWin32Error();
                h.Dispose();
                if(allowMissing && (err == 2 || err == 3) && current.StartsWith(Root+"\\",StringComparison.OrdinalIgnoreCase))
                    continue;
                throw new Win32Exception(err,current);
            }
            try {
                Tag tag;
                if(!GetFileInformationByHandleEx(h,9,out tag,8)) throw new Win32Exception(Marshal.GetLastWin32Error(),current);
                if((tag.attributes & 0x400) != 0 || ((tag.attributes & 0x10) != 0) != isDir)
                    throw new IOException("Reparse point or wrong file type: " + current);
                // A short-name alias must not select a second transaction journal
                // for the same installation. Compare the normalized handle name.
                if(i >= 0) {
                    var name = new StringBuilder(32768);
                    uint n = GetFinalPathNameByHandle(h,name,(uint)name.Capacity,0);
                    if(n == 0) throw new Win32Exception(Marshal.GetLastWin32Error(),current);
                    if(n >= name.Capacity || !String.Equals(name.ToString(),@"\\?\" + current,StringComparison.OrdinalIgnoreCase))
                        throw new IOException("Use the full installation path: " + current);
                }
                CheckAcl(h,current,i == -1);
                if(isDir) { dirs.Add(current,h); h = null; }
                else {
                    Identity id;
                    if(!GetFileInformationByHandleEx(h,18,out id,24)) throw new Win32Exception(Marshal.GetLastWin32Error(),current);
                    return String.Format("{0:x16}:{1:x16}{2:x16}",id.volume,id.hi,id.lo);
                }
            } finally { if(h != null) h.Dispose(); }
        }
        return null;
    }
    public static void ReleaseTree(string path) {
        foreach(string key in new List<string>(dirs.Keys))
            if(key.Equals(path,StringComparison.OrdinalIgnoreCase) || key.StartsWith(path+"\\",StringComparison.OrdinalIgnoreCase)) {
                dirs[key].Dispose(); dirs.Remove(key);
            }
    }
}
'@
# Supply the DACL at creation, not after inheriting possibly unsafe child-only
# permissions. Private journals/backups and published binaries have different readers.
function New-MioDirectory([string]$path, [bool]$publicRead) {
    $null = [MioInstallPath]::Check($path,$true,$true)
    if (-not [IO.Directory]::Exists($path)) {
        $parent = Split-Path -Parent $path
        if (-not [IO.Directory]::Exists($parent)) { New-MioDirectory $parent $publicRead }
        $acl = New-Object Security.AccessControl.DirectorySecurity
        $sddl = 'O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)'
        if ($publicRead) { $sddl += '(A;OICI;GRGX;;;BU)' }
        $acl.SetSecurityDescriptorSddlForm($sddl)
        [IO.Directory]::CreateDirectory($path,$acl) | Out-Null
    }
    $null = [MioInstallPath]::Check($path,$true,$false)
}
function New-MioFile([string]$path, [bool]$publicRead) {
    # Even an elevated account can have its individual SID as its default owner.
    # Create files with their intended owner before journals or payloads are visible.
    $acl = New-Object Security.AccessControl.FileSecurity
    $sddl = 'O:BAG:BAD:P(A;;FA;;;BA)(A;;FA;;;SY)'
    if ($publicRead) { $sddl += '(A;;GRGX;;;BU)' }
    $acl.SetSecurityDescriptorSddlForm($sddl)
    [IO.FileStream]::new($path,[IO.FileMode]::CreateNew,[Security.AccessControl.FileSystemRights]::Write,
        [IO.FileShare]::None,65536,[IO.FileOptions]::None,$acl)
}
function Copy-MioFile([string]$source, [string]$destination) {
    $outputFile = New-MioFile $destination $false
    try {
        $inputFile = [IO.File]::OpenRead($source)
        try { $inputFile.CopyTo($outputFile) } finally { $inputFile.Dispose() }
        $outputFile.Flush($true)
    } finally { $outputFile.Dispose() }
}
function Assert-MioTree([string]$path) {
    $null = [MioInstallPath]::Check($path,$true,$true)
    if (-not [IO.Directory]::Exists($path)) { return }
    foreach ($child in [IO.Directory]::EnumerateFileSystemEntries($path)) {
        if ([IO.Directory]::Exists($child)) { Assert-MioTree $child }
        else { $null = [MioInstallPath]::Check($child,$false,$false) }
    }
}
"""

_SERVICE_LOOKUP_PS = rf"""
function Get-MioService {{
    Get-CimInstance Win32_Service -Filter "Name='{SERVICE_NAME}'" -ErrorAction Stop
}}

function Assert-MioServicePath($service) {{
    if (-not $service) {{ return }}
    $command = $service.PathName.Trim()
    if ($command -match '^"([^"]+)"(?:\s|$)') {{
        $registered = $Matches[1]
    }} elseif ($command -match '^([^\s"]*?\\MioCube-Onboarding\.exe)(?:\s|$)') {{
        $registered = $Matches[1]
    }} else {{
        throw 'cannot identify the registered MioCube service executable'
    }}
    $registeredId = [MioInstallPath]::Check($registered,$false,$false)
    if ($registeredId -ne [MioInstallPath]::Check($exe,$false,$false)) {{ throw 'SCM file identity mismatch' }}
    if ($registered -notmatch '^(?:[A-Za-z]:\\|\\\\)' -or
        -not [IO.Path]::GetFullPath($registered).Equals($exe, [StringComparison]::OrdinalIgnoreCase)) {{
        throw 'installed service executable does not match the requested directory'
    }}
}}

function Invoke-MioServiceRegistration([string]$flag) {{
    $p = Start-Process -FilePath $exe -ArgumentList $flag -Wait -PassThru
    if ($p.ExitCode -ne 0) {{ throw "$flag failed with exit $($p.ExitCode)" }}
}}
"""

NATIVE_CLI_UTF8_PS = r"""
function Invoke-MioNativeCli([string]$path, [string[]]$arguments, [int]$timeoutMs = 85000) {
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $path
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false, $true)
    $psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false, $true)
    $argv = foreach ($arg in $arguments) {
        # Windows argv: escape quotes and double preceding/trailing backslashes inside quotes.
        '"' + (($arg -creplace '(\\*)"', '$1$1\"') -creplace '(\\+)$', '$1$1') + '"'
    }
    $psi.Arguments = $argv -join ' '
    $proc = [Diagnostics.Process]::Start($psi)
    try {
        $stdout = $proc.StandardOutput.ReadToEndAsync()
        $stderr = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit($timeoutMs)) { throw "native CLI $($arguments[0]) timed out" }
        @{ exit = $proc.ExitCode; stdout = $stdout.GetAwaiter().GetResult()
           stderr = $stderr.GetAwaiter().GetResult() }
    } finally {
        try { if (-not $proc.HasExited) { $proc.Kill() } }
        finally { $proc.Dispose() }
    }
}

function Read-MioNativeTerminal([string]$stream) {
    $line = ($stream -split '\r?\n' | Where-Object { $_.Trim() } | Select-Object -Last 1)
    if (-not $line) { return $null }
    $line | ConvertFrom-Json
}

function Test-MioStartupUnavailable($native, $response) {
    $native.exit -eq 3 -and $response.status -ceq 'error' -and $response.code -ceq 'unavailable' -and
        $response.message -cmatch '^cannot connect to LocalAPI at .*MioCube\.Cli\.MioCubeHostService: .*\(os error (2|231)\)$'
}
"""

_SERVICE_STATUS_PS = NATIVE_CLI_UTF8_PS + r"""
function Get-MioServiceStatus([switch]$WaitForPipe) {
    $registered = Get-MioService
    $state = if ($registered) { $registered.State } else { 'NotInstalled' }
    $status = $null
    if ($state -eq 'Running') {
        Assert-MioServicePath $registered
        if (-not (Test-Path -LiteralPath $cli -PathType Leaf)) { throw "missing $cli" }
        $clock = [Diagnostics.Stopwatch]::StartNew()
        do {
            $native = Invoke-MioNativeCli $cli @('status', '--service-name', 'MioCubeHostService', '--json') 4000
            $status = Read-MioNativeTerminal $native.stdout
            if ($status) { break }
            $errorResponse = Read-MioNativeTerminal $native.stderr
            if (-not $WaitForPipe -or -not (Test-MioStartupUnavailable $native $errorResponse)) { break }
            Start-Sleep -Milliseconds 180
        } while ($clock.Elapsed.TotalSeconds -lt 20)
        $snapshot = $status.snapshot
        if ($status.status -cne 'status' -or $snapshot.host_mode -ne 'windows_service' -or
            -not (($native.exit -eq 0 -and $snapshot.stage -and $snapshot.stage -ne 'unconfigured') -or
                  ($native.exit -eq 3 -and $snapshot.stage -eq 'unconfigured'))) {
            throw "miocube status --json returned no valid service snapshot (exit $($native.exit)): $($errorResponse.message)"
        }
    }
    [ordered]@{ service = $state; status = $status }
}
"""


def _service_prefix_ps(install_dir: str | None, *, under_deploy_lock: bool = False) -> str:
    directory = ps_quote(install_dir) if install_dir else "(Join-Path ([MioInstallPath]::Root) 'MioCube')"
    return "$ErrorActionPreference = 'Stop'\n" + _SERVICE_PATH_PS + rf"""
$installDir = {directory}
{'' if under_deploy_lock else 'Assert-MioTree $installDir'}
$exe = Join-Path $installDir 'MioCube-Onboarding.exe'
$cli = Join-Path $installDir 'miocube.exe'
""" + _SERVICE_LOOKUP_PS


def build_service_control_ps(action: str, install_dir: str | None) -> str:
    """Build service commands for an elevated Windows operations session."""
    prefix = _service_prefix_ps(install_dir)
    if action in ("install-service", "uninstall-service"):
        return prefix + f"""
$service = Get-MioService
Assert-MioServicePath $service
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {{ throw "missing $exe" }}
Invoke-MioServiceRegistration '--{action}'
[ordered]@{{ action = '{action}'; exitCode = 0 }} | ConvertTo-Json -Compress
"""
    if action != "service-status":
        raise ValueError(f"unknown service action: {action}")
    return prefix + _SERVICE_STATUS_PS + "Get-MioServiceStatus | ConvertTo-Json -Compress -Depth 20\n"


def run_service_powershell_json(target: WindowsTarget, script: str, *, timeout: int = 120) -> dict:
    # Never use the medium-integrity UI bridge or replay a machine-state mutation.
    proc = _run_powershell_oneshot(target, script, timeout=timeout, attempts=1)
    return _parse_powershell_json(target, proc)


def service_control_host(target: WindowsTarget, action: str, install_dir: str | None) -> dict:
    return run_service_powershell_json(target, build_service_control_ps(action, install_dir))


def service_bundle_files(bundle_dir: Path) -> list[Path]:
    binary = bundle_dir / "MioCube-Onboarding.exe"
    if not binary.is_file():
        raise FileNotFoundError(f"missing service binary: {binary}")
    cli = bundle_dir / "miocube.exe"
    if not cli.is_file():
        raise FileNotFoundError(f"missing miocube.exe required for service readiness verification: {cli}")
    files = [binary, cli]
    wintun_paths = {bundle_dir / name: digest for name, digest in SERVICE_WINTUN_FILES.items()}
    for path, digest in wintun_paths.items():
        if not path.is_file():
            raise FileNotFoundError(f"incomplete Wintun service bundle: missing {path}")
        if sha256_file(path) != digest:
            raise ValueError(f"Wintun service bundle SHA-256 mismatch: {path}")
        files.append(path)
    media = bundle_dir / "media-runtime"
    if media.is_dir():
        files.extend(sorted(item for item in media.iterdir() if item.is_file()))
    return files


_COLD_INSTALL_PS = r"""
$stateDir = Join-Path $env:ProgramData 'MioCube'
function Assert-ColdFixture($service) {
    if ($service -or (Test-Path -LiteralPath $stateDir)) {
        throw 'cold-install requires an unregistered service and no existing MioCube machine state'
    }
}

function Save-InstallRegistry {
    foreach ($entry in @(
        @{ key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'; name = 'SoftwareSASGeneration' },
        @{ key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'; name = 'MioCube' }
    )) {
        $key = Get-Item -LiteralPath $entry.key
        if ($key.GetValueNames() -contains $entry.name) {
            $entry.kind = [string]$key.GetValueKind($entry.name)
            $entry.value = $key.GetValue($entry.name, $null, 'DoNotExpandEnvironmentNames')
        }
        $entry
    }
}
"""


_SERVICE_ROLLBACK_PS = rf"""
function Stop-MioService {{
    $registered = Get-MioService
    if (-not $registered) {{ return }}
    Assert-MioServicePath $registered
    $current = Get-Service -Name '{SERVICE_NAME}' -ErrorAction Stop
    $process = $null
    try {{
        if ($registered.ProcessId) {{
            $process = Get-Process -Id $registered.ProcessId -ErrorAction SilentlyContinue
        }}
        if ($current.Status -ne 'Stopped') {{
            Stop-Service -InputObject $current -ErrorAction Stop
            $current.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
        }}
        # Wintun remains mapped until the old process actually exits.
        if ($process -and -not $process.WaitForExit(30000)) {{
            throw 'MioCube service process did not exit after SCM stopped it'
        }}
    }} finally {{
        if ($process) {{ $process.Dispose() }}
        $current.Dispose()
    }}
    $true
}}

function Get-MioStartup($service) {{
    if (-not $service) {{ return $null }}
    switch ($service.StartMode) {{
        'Auto' {{ if ($service.DelayedAutoStart) {{ 'delayed-auto' }} else {{ 'auto' }} }}
        'Manual' {{ 'demand' }}
        'Disabled' {{ 'disabled' }}
        default {{ throw "unexpected SCM start mode: $($service.StartMode)" }}
    }}
}}

function Set-MioStartup([string]$mode) {{
    & (Join-Path ([Environment]::SystemDirectory) 'sc.exe') config '{SERVICE_NAME}' start= $mode | Out-Null
    if ($LASTEXITCODE -ne 0 -or (Get-MioStartup (Get-MioService)) -ne $mode) {{
        throw "SCM did not apply start mode $mode"
    }}
}}

function Restore-MioDeploy($journal) {{
    $errors = New-Object 'System.Collections.Generic.List[string]'
    $quiescent = $true
    $registrationPending = $false
    try {{
        if ($journal.hadService -or $journal.registrationAttempted) {{
            $quiescent = $false
            $registered = Get-MioService
            $missingStoppedImage = $false
            if ($registered) {{
                # ReplaceFile may leave the destination missing on a filesystem
                # error. Only a stopped original registration, still pointing at
                # the journaled command, may enter file recovery in that state.
                $missingStoppedImage = $journal.hadService -and $registered.State -eq 'Stopped' -and
                    $registered.PathName -ceq $journal.command -and -not [IO.File]::Exists($exe)
                if (-not $missingStoppedImage) {{ Assert-MioServicePath $registered }}
                Set-MioStartup 'disabled'
            }} elseif ($journal.hadService) {{ throw 'original SCM registration missing' }}
            if ($missingStoppedImage) {{ $present = $true }} else {{ $present = Stop-MioService }}
            $quiescent = $true
            if ($present -and -not $journal.hadService) {{
                $registrationPending = $true
                Invoke-MioServiceRegistration '--uninstall-service'
                $clock = [Diagnostics.Stopwatch]::StartNew()
                while (Get-MioService) {{
                    if ($clock.Elapsed.TotalSeconds -ge 8) {{ throw 'SCM registration still exists after uninstall' }}
                    Start-Sleep -Milliseconds 150
                }}
                $registrationPending = $false
            }}
        }}
    }} catch {{ $errors.Add("SCM: $_") }}
    foreach ($item in $journal.changed) {{
        try {{
            if (-not $quiescent -or ($registrationPending -and $item.dest -ieq $exe)) {{ continue }}
            if ($item.existed) {{
                if ((Get-FileHash -LiteralPath $item.saved).Hash -ne $item.oldHash) {{ throw 'backup hash mismatch' }}
                if ([IO.File]::Exists($item.original)) {{
                    if ([MioInstallPath]::Check($item.original,$false,$false) -ne $item.oldId) {{ throw 'backup identity mismatch' }}
                    if ([IO.File]::Exists($item.dest)) {{
                        [IO.File]::Replace($item.original,$item.dest,[NullString]::Value)
                    }} else {{ [IO.File]::Move($item.original,$item.dest) }}
                }}
                if ([MioInstallPath]::Check($item.dest,$false,$false) -ne $item.oldId -or
                    (Get-FileHash -LiteralPath $item.dest).Hash -ne $item.oldHash) {{ throw 'restored file differs from original' }}
            }}
            elseif (Test-Path -LiteralPath $item.dest) {{ Remove-Item -LiteralPath $item.dest -Force }}
        }} catch {{ $errors.Add("file $($item.dest): $_") }}
    }}
    if ($journal.cold -and $journal.registry) {{
        try {{
            if ($quiescent -and (Test-Path -LiteralPath $stateDir)) {{ Remove-Item -LiteralPath $stateDir -Recurse -Force }}
        }} catch {{ $errors.Add("state directory: $_") }}
        $hivePrefix = 'HKLM:\'
        foreach ($entry in $journal.registry) {{
            try {{
                if (-not $entry.key.StartsWith($hivePrefix, [StringComparison]::OrdinalIgnoreCase)) {{
                    throw "expected an HKLM registry key in the rollback journal: '$($entry.key)'"
                }}
                $subKey = $entry.key.Substring($hivePrefix.Length)
                $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($subKey, $true)
                if ($null -eq $key) {{ throw 'key not found or not writable' }}
                try {{
                    if ($entry.kind) {{
                        $key.SetValue($entry.name, $entry.value, [Microsoft.Win32.RegistryValueKind]$entry.kind)
                    }} else {{
                        $key.DeleteValue($entry.name, $false)
                    }}
                }} finally {{ $key.Dispose() }}
            }} catch {{ $errors.Add("registry $($entry.key) / $($entry.name): $_") }}
        }}
    }}
    foreach ($dir in ($journal.createdDirs | Sort-Object Length -Descending)) {{
        try {{
            if ($quiescent -and -not $registrationPending -and (Test-Path -LiteralPath $dir)) {{
                [MioInstallPath]::ReleaseTree($dir)
                [IO.Directory]::Delete($dir)
            }}
        }} catch {{ $errors.Add("directory $dir : $_") }}
    }}
    if ($errors.Count) {{ throw ($errors -join '; ') }}
    if ($journal.hadService) {{
        $registered = Get-MioService
        Assert-MioServicePath $registered
        if ($registered.PathName -cne $journal.command -or $registered.StartName -ne $journal.account) {{
            throw 'original SCM image or service account changed; backup retained'
        }}
        Set-MioStartup $journal.startMode
        if ($journal.wasRunning) {{
            if ($journal.startMode -eq 'disabled') {{ Set-MioStartup 'demand' }}
            try {{
                Start-Service -Name '{SERVICE_NAME}'
                (Get-Service -Name '{SERVICE_NAME}').WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
            }} finally {{ if ($journal.startMode -eq 'disabled') {{ Set-MioStartup 'disabled' }} }}
        }}
    }}
}}
"""


def preflight_cold_service_host(target: WindowsTarget, install_dir: str | None) -> None:
    run_service_powershell_json(
        target, _service_prefix_ps(install_dir) + _COLD_INSTALL_PS +
        "Assert-ColdFixture (Get-MioService)\n@{ cold = $true } | ConvertTo-Json -Compress\n",
    )


_SERVICE_DEPLOY_LOCK_PS = r"""
$deployLock = [Threading.Mutex]::new($false, 'Global\MioCube.WindowsOps.ServiceDeploy')
$locked = $false
try {
    try { $locked = $deployLock.WaitOne(90000) }
    catch [Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'another service deploy or rollback is still active' }
    if ($work.Equals($installDir,[StringComparison]::OrdinalIgnoreCase) -or
        $installDir.StartsWith($work+'\',[StringComparison]::OrdinalIgnoreCase) -or
        $work.StartsWith($installDir+'\',[StringComparison]::OrdinalIgnoreCase)) { throw 'installation overlaps transaction area' }
    Assert-MioTree $installDir
    Assert-MioTree $work
    function Remove-MioTransaction {
        # Detach the complete journal before recursive deletion. A crash during
        # cleanup cannot present an incomplete backup as a recoverable install.
        [MioInstallPath]::ReleaseTree($work)
        $retired = $work + '.retired-' + [guid]::NewGuid().ToString('N')
        [IO.Directory]::Move($work, $retired)
        Remove-Item -LiteralPath $retired -Recurse -Force
    }
"""
_SERVICE_DEPLOY_UNLOCK_PS = """
} finally {
    if ($locked) { $deployLock.ReleaseMutex() }
    $deployLock.Dispose()
}
"""


def _service_work_ps(work_name: str) -> str:
    # Store recovery outside the install directory: that directory may not exist yet.
    identity = ""
    if work_name == ".deploy-service":
        identity = """
$keyHash = [Security.Cryptography.SHA256]::Create()
try { $key = $keyHash.ComputeHash([Text.Encoding]::UTF8.GetBytes($installDir.ToUpperInvariant())) }
finally { $keyHash.Dispose() }
$work += '-' + [BitConverter]::ToString($key).Replace('-','')
"""
    return (f"$work = Join-Path ([MioInstallPath]::Root) {ps_quote('MioCube' + work_name)}\n"
            + identity + "$journalFile = Join-Path $work 'journal.xml'\n")



def finish_cold_service_host(
    target: WindowsTarget, install_dir: str | None, cold_run: str, *, rollback: bool,
) -> None:
    restore = """
if (-not (Test-Path -LiteralPath $journalFile -PathType Leaf)) {
    if (Test-Path -LiteralPath $work) { throw "missing deployment journal; retained $work" }
    @{ finished = $false } | ConvertTo-Json -Compress
    return
}
try {
    $journal = Import-Clixml -LiteralPath $journalFile
    if ($journal.installDir -ne $installDir) { throw 'journal belongs to a different install directory' }
    if ($journal.phase -ne 'staging') { Restore-MioDeploy $journal }
} catch { throw "cold-install rollback failed: $_; backup retained at $work" }
""" if rollback else """
if (-not (Test-Path -LiteralPath $journalFile -PathType Leaf)) { throw 'cold-install journal not found' }
$journal = Import-Clixml -LiteralPath $journalFile
if ($journal.installDir -ne $installDir -or $journal.phase -ne 'verified') { throw 'cold-install journal is not verified for this directory' }
"""
    run_service_powershell_json(
        target, _service_prefix_ps(install_dir, under_deploy_lock=True) + _COLD_INSTALL_PS + _SERVICE_ROLLBACK_PS
        + _service_work_ps(".deploy-" + cold_run) + _SERVICE_DEPLOY_LOCK_PS + restore
        + "Remove-MioTransaction\n"
        + "@{ finished = $true } | ConvertTo-Json -Compress\n" + _SERVICE_DEPLOY_UNLOCK_PS,
        timeout=200,
    )


def build_deploy_service_ps(
    install_dir: str | None, remote_zip: str, bundle_sha: str, work_name: str, *, cold: bool,
) -> str:
    # These are fixed bundle names and hexadecimal digests, not user input.
    wintun_hashes = "; ".join(
        f"'{name}' = '{digest}'" for name, digest in SERVICE_WINTUN_FILES.items()
    )
    return (
        _service_prefix_ps(install_dir, under_deploy_lock=True) + _SERVICE_STATUS_PS + _COLD_INSTALL_PS + _SERVICE_ROLLBACK_PS
        + _service_work_ps(work_name) + _SERVICE_DEPLOY_LOCK_PS + rf"""
$zip = {ps_quote(remote_zip)}
$cold = {'$true' if cold else '$false'}
if (Test-Path -LiteralPath $work) {{
    if ($cold) {{ throw "unfinished cold deployment at $work" }}
    if (Test-Path -LiteralPath $journalFile -PathType Leaf) {{
        $previous = Import-Clixml -LiteralPath $journalFile
        if ($previous.installDir -ne $installDir -or $previous.cold) {{ throw "unexpected transaction at $work" }}
        switch ($previous.phase) {{
            'applying' {{ Restore-MioDeploy $previous }}
            'verified' {{ }} # durable commit, cleanup was interrupted
            'staging' {{ }}  # no install mutation yet
            default {{ throw "unknown deployment phase at $work" }}
        }}
    }} else {{ throw "missing deployment journal; retained $work" }}
    Remove-MioTransaction
}}
$service = Get-MioService
Assert-MioServicePath $service
if ($cold) {{ Assert-ColdFixture $service }}
if ($service -and $service.State -notin @('Running','Stopped')) {{ throw 'service is transitioning; retry once settled' }}
$staged = Join-Path $work 'staged'
$backup = Join-Path $work 'backup'
$wintunHashes = @{{ {wintun_hashes} }}
function Assert-DeployWintun($directory) {{
    foreach ($entry in $wintunHashes.GetEnumerator()) {{
        $path = Join-Path $directory $entry.Key
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {{ throw "missing Wintun file: $path" }}
        if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant() -ne $entry.Value) {{
            throw "Wintun SHA-256 mismatch: $path"
        }}
    }}
}}
$journal = @{{
    phase = 'staging'
    cold = $cold
    startMode = Get-MioStartup $service
    command = $service.PathName
    account = $service.StartName
    installDir = $installDir
    hadService = [bool]$service
    registrationAttempted = -not $service
    wasRunning = $service -and $service.State -ne 'Stopped'
    changed = New-Object System.Collections.ArrayList
    createdDirs = New-Object System.Collections.ArrayList
    registry = if ($cold) {{ @(Save-InstallRegistry) }} else {{ $null }}
}}
function Publish-DeployJournal {{
    $pendingJournal = $journalFile + '.new'
    (New-MioFile $pendingJournal $false).Dispose()
    Export-Clixml -InputObject $journal -LiteralPath $pendingJournal -Depth 8
    $flush = [IO.File]::Open($pendingJournal,'Open','ReadWrite','None')
    try {{ $flush.Flush($true) }} finally {{ $flush.Dispose() }}
    if (Test-Path -LiteralPath $journalFile) {{ [IO.File]::Replace($pendingJournal, $journalFile, [NullString]::Value) }}
    else {{ [IO.File]::Move($pendingJournal, $journalFile) }}
}}
$keepWork = $false
$verification = $null
try {{
    $new = $work + '.new-' + [guid]::NewGuid().ToString('N')
    New-MioDirectory $new $false
    $journalFile = Join-Path $new 'journal.xml'
    Publish-DeployJournal
    [MioInstallPath]::ReleaseTree($new)
    [IO.Directory]::Move($new,$work)
    $journalFile = Join-Path $work 'journal.xml'
    Assert-MioTree $work
    $keepWork = $true
    $sealedZip = Join-Path $work 'package.zip'
    Copy-MioFile $zip $sealedZip
    if ((Get-FileHash -LiteralPath $sealedZip).Hash.ToLowerInvariant() -ne {ps_quote(bundle_sha)}) {{ throw 'service bundle transfer integrity check failed' }}
    New-MioDirectory $staged $true
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $package = [IO.Compression.ZipFile]::OpenRead($sealedZip)
    try {{
        foreach ($entry in $package.Entries) {{
            # The sender archives regular files with relative POSIX names.
            if ($entry.FullName -match '(^/|/$|//|\\|:|(^|/)\.\.?(/|$))') {{ throw 'invalid service bundle entry' }}
            $path = Join-Path $staged $entry.FullName.Replace('/','\')
            New-MioDirectory (Split-Path -Parent $path) $true
            $null = [MioInstallPath]::Check($path,$false,$true)
            $file = New-MioFile $path $true
            try {{
                $inputFile = $entry.Open()
                try {{ $inputFile.CopyTo($file) }} finally {{ $inputFile.Dispose() }}
                $file.Flush($true)
            }} finally {{ $file.Dispose() }}
        }}
    }} finally {{ $package.Dispose() }}
    Assert-MioTree $staged
    Assert-DeployWintun $staged
    # Journal every extracted file, including the two root-level Wintun files.
    foreach ($file in Get-ChildItem -LiteralPath $staged -Recurse -File) {{
        $relative = $file.FullName.Substring($staged.Length).TrimStart('\')
        $dest = Join-Path $installDir $relative
        $saved = Join-Path $backup $relative
        $oldId = [MioInstallPath]::Check($dest,$false,$true)
        $oldHash = $null
        $existed = Test-Path -LiteralPath $dest -PathType Leaf
        if ($existed) {{
            New-MioDirectory (Split-Path -Parent $saved) $false
            Copy-MioFile $dest $saved
            $oldHash = (Get-FileHash -LiteralPath $dest).Hash
            if ((Get-FileHash -LiteralPath $saved).Hash -ne $oldHash) {{ throw "invalid backup: $dest" }}
        }}
        $null = $journal.changed.Add(@{{ source = $file.FullName; dest = $dest; saved = $saved; existed = $existed
            original = (Join-Path (Join-Path $work 'originals') $relative); oldHash = $oldHash; oldId = $oldId
            newId = [MioInstallPath]::Check($file.FullName,$false,$false); newHash = (Get-FileHash -LiteralPath $file.FullName).Hash }})
        $parent = Split-Path -Parent $dest
        while (-not (Test-Path -LiteralPath $parent)) {{
            if ($journal.createdDirs -notcontains $parent) {{ $null = $journal.createdDirs.Add($parent) }}
            $parent = Split-Path -Parent $parent
        }}
    }}
    # All backups and rollback decisions are durable before touching the installed state.
    $journal.phase = 'applying'
    Publish-DeployJournal
    try {{
        if ($journal.hadService) {{ Set-MioStartup 'disabled' }}
        if ($journal.hadService) {{ Stop-MioService | Out-Null }}
        foreach ($item in $journal.changed) {{
            New-MioDirectory (Split-Path -Parent $item.dest) $true
            if ($item.existed) {{
                New-MioDirectory (Split-Path -Parent $item.original) $false
                [IO.File]::Replace($item.source,$item.dest,$item.original)
            }} else {{ [IO.File]::Move($item.source,$item.dest) }}
            if ([MioInstallPath]::Check($item.dest,$false,$false) -ne $item.newId -or
                (Get-FileHash -LiteralPath $item.dest).Hash -ne $item.newHash) {{ throw "installed identity or bytes differ: $($item.dest)" }}
        }}
        Assert-DeployWintun $installDir
        if ($journal.registrationAttempted) {{
            Invoke-MioServiceRegistration '--install-service'
        }}
        $registered = Get-MioService
        if (-not $registered) {{ throw 'SCM registration missing after deployment' }}
        Assert-MioServicePath $registered
        if ($journal.hadService) {{ Set-MioStartup 'demand' }}
        Start-Service -Name '{SERVICE_NAME}'
        (Get-Service -Name '{SERVICE_NAME}').WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
        $verification = Get-MioServiceStatus -WaitForPipe
        if ($verification.service -ne 'Running') {{ throw 'SCM service stopped before readiness verification' }}
        if ($journal.hadService) {{ Set-MioStartup $journal.startMode }}
        $journal.phase = 'verified'
        Publish-DeployJournal
        $keepWork = $cold
    }} catch {{
        $failure = $_
        try {{
            Restore-MioDeploy $journal
            $keepWork = $false
        }} catch {{
            $keepWork = $true
            throw "deployment failed: $failure; rollback failed: $_; backup retained at $work"
        }}
        throw $failure
    }}
}} finally {{
    if (-not $keepWork -and (Test-Path -LiteralPath $work)) {{
        Remove-MioTransaction
    }}
}}
$tunProbeError = $null
$tunEnabled = $null
$tunRunning = $null
try {{
    $probe = Invoke-MioNativeCli $cli @('route','status','--service-name','{SERVICE_NAME}','--json') 4000
    if ($probe.exit -ne 0) {{ throw "route status exited $($probe.exit)" }}
    $network = (Read-MioNativeTerminal $probe.stdout).network_status
    if ($null -eq $network.enabled -or $null -eq $network.running) {{ throw 'route status did not report driver state' }}
    $tunEnabled = $network.enabled
    $tunRunning = $network.running
}} catch {{ $tunProbeError = $_.Exception.Message }}
[ordered]@{{ installDir = $installDir; service = 'Running'; scmReady = $true; wintunFilesVerified = $true
    tunEnabled = $tunEnabled; tunRunning = $tunRunning; tunProbeError = $tunProbeError; verification = $verification; journal = if ($cold) {{ $journalFile }} }} | ConvertTo-Json -Compress -Depth 20
""" + _SERVICE_DEPLOY_UNLOCK_PS
    )


def deploy_service_host(
    target: WindowsTarget, bundle_dir: Path, install_dir: str | None, *, cold_run: str | None = None,
) -> dict:
    files = service_bundle_files(bundle_dir)
    prep = run_service_powershell_json(target, """
$zip = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-stage-' + [guid]::NewGuid().ToString('N') + '.zip')
[ordered]@{ zipPath = $zip } | ConvertTo-Json -Compress
""")
    remote_zip = prep["zipPath"]
    failure = None
    try:
        with tempfile.TemporaryDirectory(prefix="miocube-service-stage-") as temp:
            archive = Path(temp) / "bundle.zip"
            with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zf:
                for item in files:
                    zf.write(item, arcname=item.relative_to(bundle_dir).as_posix())
            if target.transport == "wsl":
                shutil.copyfile(archive, windows_to_wsl_path(remote_zip))
            else:
                assert target.ssh_host is not None
                command = ["rtk", "proxy", "scp", *_multiplexed_ssh_options(), str(archive),
                           f"{target.ssh_host}:{remote_zip.replace(chr(92), '/')}"]
                # At least 256 KiB/s of compressed traffic plus setup/latency headroom.
                upload_timeout = 60 + (archive.stat().st_size + 262143) // 262144
                result = subprocess.run(command, capture_output=True, text=True, timeout=upload_timeout)
                if result.returncode:
                    raise RuntimeError(f"[{target.name}] scp failed: {result.stderr.strip()}")
            script = build_deploy_service_ps(
                install_dir, remote_zip, sha256_file(archive), ".deploy-" + cold_run if cold_run else ".deploy-service",
                cold=cold_run is not None,
            )
            deployed = run_service_powershell_json(target, script, timeout=240)
    except BaseException as error:
        failure = error
        raise
    finally:
        try:
            removed = run_service_powershell_json(
                target,
                f"$zip = {ps_quote(remote_zip)}; "
                "if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force -ErrorAction Stop }; "
                "@{ removed = -not (Test-Path -LiteralPath $zip) } | ConvertTo-Json -Compress",
                timeout=45,
            )
            if removed.get("removed") is not True:
                raise RuntimeError("staging ZIP still exists")
            if failure is None:
                deployed["uploadRemoved"] = True
        except Exception as error:
            if failure is None:
                deployed["uploadRemoved"] = False
                deployed["uploadCleanupError"] = f"{remote_zip}: {error}"
            else:
                failure.add_note(f"[{target.name}] service upload cleanup for {remote_zip}: {error}")
    return deployed


def build_session1_launch_ps(exe_expr: str, args_str: str, workdir_expr: str, *, session_id: int | None = None) -> str:
    task_name = "miocube-s1-" + uuid.uuid4().hex[:12]
    launch = "$registered.Run($null)" if session_id is None else f"$registered.RunEx($null, 4, {session_id}, $null)"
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
    $null = {launch}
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
    return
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
    return run_powershell_json(target, ps, timeout=45, read_only=True)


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
        elif isinstance(detail.get("pathDetails"), list) or isinstance(detail.get("paths"), list):
            candidates = (
                detail.get("pathDetails")
                if isinstance(detail.get("pathDetails"), list)
                else detail.get("paths")
            )
            for p in candidates:
                if isinstance(p, dict) and p.get("selected"):
                    selected_kind = p.get("kind") or selected_kind
                    selected_path_id = p.get("pathId") or p.get("id") or selected_path_id
                    if isinstance(p.get("transport"), dict):
                        t = p["transport"]
                        transport = t.get("transport") or transport
                        address_scope = (
                            t.get("addressScope")
                            or t.get("ipScope")
                            or p.get("addressScope")
                            or address_scope
                        )
                    elif p.get("addressScope"):
                        address_scope = p.get("addressScope")
                    stats = p.get("stats") if isinstance(p.get("stats"), dict) else {}
                    if stats.get("minRttUs") is not None:
                        min_rtt_us = stats.get("minRttUs")
                    if stats.get("rttUs") is not None:
                        rtt_us = stats.get("rttUs")
                    elif p.get("rttUs") is not None:
                        rtt_us = p.get("rttUs")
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
                event_filter='"event":"member-',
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
            "computerName": st.get("computerName"),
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


def _exec_ps_oneshot_session1(
    target: WindowsTarget,
    body: str,
    *,
    sta: bool,
    timeout: float,
) -> dict:
    payload_b64 = base64.b64encode(body.encode("utf-8-sig")).decode("ascii")
    if timeout <= 6:
        raise subprocess.TimeoutExpired(f"Session-1 task staging: {target.name}", timeout)
    execution_seconds = int(timeout - 5)
    task_name = "miocube-ps-" + uuid.uuid4().hex[:12]
    runner = f"""
$stem = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-s1ps-' + [guid]::NewGuid().ToString('N'))
$userPs1 = $stem + '.user.ps1'
$wrapPs1 = $stem + '.wrap.ps1'
$outFile = $stem + '.stdout.txt'
$errFile = $stem + '.stderr.txt'
$codeFile = $stem + '.exit.txt'
$task = $null
$taskName = {ps_quote(task_name)}
try {{
$stem64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($stem))
[IO.File]::WriteAllBytes($userPs1, [Convert]::FromBase64String({ps_quote(payload_b64)}))
$wrapBody = @"
`$ErrorActionPreference = 'Stop'
`$stem = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('$stem64'))
`$out = `$stem + '.stdout.txt'
`$err = `$stem + '.stderr.txt'
`$code = `$stem + '.exit.txt'
if ((Get-Process -Id `$PID).SessionId -ne 1) {{ throw 'scheduled probe is not in Session 1' }}
try {{
    & (`$stem + '.user.ps1') > `$out 2> `$err
    `$ec = if (`$null -ne `$LASTEXITCODE) {{ `$LASTEXITCODE }} else {{ 0 }}
}} catch {{
    Add-Content -LiteralPath `$err -Value (`$_ | Out-String)
    `$ec = 1
}}
[IO.File]::WriteAllText((`$code + '.new'), [string]`$ec, [Text.Encoding]::ASCII)
[IO.File]::Move((`$code + '.new'), `$code)
"@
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
$def.Settings.ExecutionTimeLimit = 'PT{execution_seconds}S'
$action = $def.Actions.Create(0)
$action.Path = Join-Path $env:WINDIR 'System32\\WindowsPowerShell\\v1.0\\powershell.exe'
$action.Arguments = '-NoLogo -NoProfile {'-Sta ' if sta else ''}-WindowStyle Hidden -ExecutionPolicy Bypass -File "' + $wrapPs1 + '"'
$task = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
    $inst = $task.RunEx($null, 4, 1, $null)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt {execution_seconds}) {{
        if (Test-Path -LiteralPath $codeFile) {{ break }}
        Start-Sleep -Milliseconds 150
    }}
    if (-not (Test-Path -LiteralPath $codeFile)) {{
        try {{ $task.Stop(0) }} catch {{}}
        throw 'Session-1 PowerShell script timed out'
    }}
    $exitCode = [int](Get-Content -LiteralPath $codeFile -Raw).Trim()
    $stdout = if (Test-Path -LiteralPath $outFile) {{ (Get-Content -LiteralPath $outFile -Raw) }} else {{ '' }}
    $stderr = if (Test-Path -LiteralPath $errFile) {{ (Get-Content -LiteralPath $errFile -Raw) }} else {{ '' }}
    [ordered]@{{
        host = {ps_quote(target.name)}
        exit = $exitCode
        stdout = if ($stdout) {{ $stdout.TrimEnd() }} else {{ '' }}
        stderr = if ($stderr) {{ $stderr.TrimEnd() }} else {{ '' }}
    }} | ConvertTo-Json -Compress
}} finally {{
    try {{
        if ($task) {{
            try {{ if ($task.State -eq 4) {{ $task.Stop(0) }} }}
            finally {{ $folder.DeleteTask($taskName, 0) }}
        }}
    }} finally {{
        Remove-Item -LiteralPath $userPs1,$wrapPs1,$outFile,$errFile,$codeFile,($codeFile + '.new') -Force -ErrorAction SilentlyContinue
    }}
}}
"""
    return run_powershell_json(target, runner, timeout=timeout, use_bridge=False)


def build_session1_worker_ps(pipe_name: str) -> str:
    """Run-scoped Session-1 -Sta PowerShell bridge over a 1-to-1 user-ACL Named Pipe.

    Exits immediately on pipe EOF or `{"op":"exit"}` so no background daemon persists
    after the driving Python command finishes.
    """
    return (
        build_ui_helpers_ps()
        + f"""
Add-Type -AssemblyName System.Core
$pipeName = {ps_quote(pipe_name)}
$utf8 = New-Object System.Text.UTF8Encoding($false)
$pipeSec = New-Object System.IO.Pipes.PipeSecurity
$me = [Security.Principal.WindowsIdentity]::GetCurrent().User
$rule = New-Object System.IO.Pipes.PipeAccessRule(
    $me,
    [System.IO.Pipes.PipeAccessRights]::FullControl,
    [System.Security.AccessControl.AccessControlType]::Allow
)
$pipeSec.AddAccessRule($rule)
$sessionId = (Get-Process -Id $PID).SessionId
$server = New-Object System.IO.Pipes.NamedPipeServerStream(
    $pipeName,
    [System.IO.Pipes.PipeDirection]::InOut,
    1,
    [System.IO.Pipes.PipeTransmissionMode]::Byte,
    [System.IO.Pipes.PipeOptions]::Asynchronous,
    65536,
    65536,
    $pipeSec
)
try {{
    $ar = $server.BeginWaitForConnection($null, $null)
    if (-not $ar.AsyncWaitHandle.WaitOne(30000)) {{
        return
    }}
    $server.EndWaitForConnection($ar)
    $sr = New-Object System.IO.StreamReader($server, $utf8, $false, 65536, $true)
    $sw = New-Object System.IO.StreamWriter($server, $utf8, 65536, $true)
    $sw.NewLine = "`n"
    $sw.AutoFlush = $true
    try {{
        $hello = [ordered]@{{ ready = $true; pid = $PID; sessionId = $sessionId; pipeName = $pipeName }} | ConvertTo-Json -Compress
        $sw.WriteLine($hello)
        while ($true) {{
            $reqLine = $sr.ReadLine()
            if ($null -eq $reqLine) {{ break }}
            if ([string]::IsNullOrWhiteSpace($reqLine)) {{ continue }}
            $req = $reqLine | ConvertFrom-Json
            $op = [string]$req.op
            if ($op -eq 'exit') {{ break }}
            $reqId = [string]$req.id
            $exitCode = 0
            $outBuf = New-Object System.Text.StringBuilder
            $errBuf = New-Object System.Text.StringBuilder
            try {{
                $ErrorActionPreference = 'Stop'
                $global:LASTEXITCODE = 0
                $scriptText = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$req.b64)).TrimStart([char]0xFEFF)
                $sb = [scriptblock]::Create($scriptText)
                foreach ($item in (& $sb 2>&1)) {{
                    if ($item -is [System.Management.Automation.ErrorRecord]) {{
                        [void]$errBuf.AppendLine(($item | Out-String).TrimEnd())
                    }} elseif ($item -is [string]) {{
                        [void]$outBuf.AppendLine($item)
                    }} elseif ($null -ne $item) {{
                        [void]$outBuf.AppendLine(($item | Out-String).TrimEnd())
                    }}
                }}
                if ($null -ne $global:LASTEXITCODE -and [int]$global:LASTEXITCODE -ne 0) {{
                    $exitCode = [int]$global:LASTEXITCODE
                }}
            }} catch {{
                $exitCode = 1
                [void]$errBuf.AppendLine(($_ | Out-String).TrimEnd())
            }}
            $resp = [ordered]@{{
                id = $reqId
                pid = $PID
                sessionId = $sessionId
                exit = $exitCode
                stdoutB64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($outBuf.ToString().TrimEnd("`r", "`n")))
                stderrB64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($errBuf.ToString().TrimEnd("`r", "`n")))
            }} | ConvertTo-Json -Compress
            $sw.WriteLine($resp)
        }}
    }} finally {{
        $sr.Dispose()
        $sw.Dispose()
    }}
}} finally {{
    try {{ $server.Dispose() }} catch {{}}
    if ($PSCommandPath) {{
        Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
    }}
}}
"""
    )


def build_session1_bridge_open_ps(pipe_name: str, *, boot_seconds: int = 15) -> str:
    """Outer PS snippet that opens (or reuses) the 1-to-1 Session-1 Named Pipe bridge for this run."""
    worker_b64 = base64.b64encode(build_session1_worker_ps(pipe_name).encode("utf-8-sig")).decode("ascii")
    task_name = "miocube-s1run-" + uuid.uuid4().hex[:10]
    return f"""
if ($global:MioS1Client -and $global:MioS1Client.IsConnected) {{
    [ordered]@{{ ready = $true; reused = $true; pid = $global:MioS1Pid; sessionId = $global:MioS1SessionId }} | ConvertTo-Json -Compress
    return
}}
Add-Type -AssemblyName System.Core
$pipeName = {ps_quote(pipe_name)}
$workerPath = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-s1run-' + $pipeName + '.ps1')
$task = $null
$client = $null
$ready = $false
try {{
[IO.File]::WriteAllBytes($workerPath, [Convert]::FromBase64String({ps_quote(worker_b64)}))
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
$action.Arguments = '-NoLogo -NoProfile -Sta -WindowStyle Hidden -ExecutionPolicy Bypass -File "' + $workerPath + '"'
$taskName = {ps_quote(task_name)}
$task = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
$null = $task.RunEx($null, 4, 1, $null)
$swBoot = [Diagnostics.Stopwatch]::StartNew()
while ($swBoot.Elapsed.TotalSeconds -lt {boot_seconds}) {{
    $cand = New-Object System.IO.Pipes.NamedPipeClientStream('.', $pipeName, [System.IO.Pipes.PipeDirection]::InOut)
    try {{
        $cand.Connect(250)
        $client = $cand
        break
    }} catch {{
        $cand.Dispose()
        Start-Sleep -Milliseconds 100
    }}
}}
if ($null -eq $client) {{
    throw "failed to connect to run-scoped Session-1 bridge on $pipeName"
}}
$utf8 = New-Object System.Text.UTF8Encoding($false)
$reader = New-Object System.IO.StreamReader($client, $utf8, $false, 65536, $true)
$writer = New-Object System.IO.StreamWriter($client, $utf8, 65536, $true)
$writer.NewLine = "`n"
$writer.AutoFlush = $true
$helloTask = $reader.ReadLineAsync()
if (-not $helloTask.Wait(15000)) {{
    $client.Dispose()
    throw 'timed out waiting for Session-1 bridge handshake'
}}
$hello = $helloTask.Result | ConvertFrom-Json
$global:MioS1Client = $client
$global:MioS1Reader = $reader
$global:MioS1Writer = $writer
$global:MioS1Pid = $hello.pid
$global:MioS1SessionId = $hello.sessionId
[ordered]@{{ ready = $true; reused = $false; pid = $hello.pid; sessionId = $hello.sessionId; pipeName = $pipeName }} | ConvertTo-Json -Compress
$ready = $true
}} finally {{
    try {{
        if ($task) {{
            try {{ if (-not $ready -and $task.State -eq 4) {{ $task.Stop(0) }} }}
            finally {{ $folder.DeleteTask($taskName, 0) }}
        }}
    }} finally {{
        if (-not $ready) {{
            if ($client) {{ $client.Dispose() }}
            if (Test-Path -LiteralPath $workerPath) {{ Remove-Item -LiteralPath $workerPath -Force }}
        }}
    }}
}}
"""


def build_session1_bridge_eval_ps(body_b64: str, timeout_seconds: int) -> str:
    """Tiny outer PS snippet forwarding one eval payload over the already-open Session-1 pipe."""
    req_id = uuid.uuid4().hex[:12]
    req_json = json.dumps({"id": req_id, "op": "eval", "b64": body_b64}, separators=(",", ":"))
    return f"""
if (-not $global:MioS1Client -or -not $global:MioS1Client.IsConnected) {{
    throw 'S1_BRIDGE_DISCONNECTED'
}}
$timeoutMs = {max(1, int(timeout_seconds * 1000))}
$global:MioS1Writer.WriteLine({ps_quote(req_json)})
$readTask = $global:MioS1Reader.ReadLineAsync()
if (-not $readTask.Wait($timeoutMs)) {{
    try {{ if ($global:MioS1Pid) {{ Stop-Process -Id $global:MioS1Pid -Force -ErrorAction SilentlyContinue }} }} catch {{}}
    try {{ $global:MioS1Client.Dispose() }} catch {{}}
    $global:MioS1Client = $null
    throw "Session-1 bridge request timed out after {int(timeout_seconds)}s"
}}
$respLine = $readTask.Result
if ([string]::IsNullOrWhiteSpace($respLine)) {{
    try {{ $global:MioS1Client.Dispose() }} catch {{}}
    $global:MioS1Client = $null
    throw 'S1_BRIDGE_DISCONNECTED'
}}
Write-Output $respLine
"""


def build_ssh_session1_tcp_worker_ps(port_file: str, auth_token: str) -> str:
    """Run-scoped Session-1 -Sta PowerShell bridge over 127.0.0.1:0 + single-use token (for `ssh -W`).

    Accepts exactly one authenticated client connection, serves eval JSON lines, and
    exits immediately on EOF or `{"op":"exit"}` with zero background residue.
    """
    return (
        build_ui_helpers_ps()
        + f"""
$portFile = {ps_quote(port_file)}
$authToken = {ps_quote(auth_token)}
$utf8 = New-Object System.Text.UTF8Encoding($false)
$sessionId = (Get-Process -Id $PID).SessionId
$listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, 0)
$listener.Start()
$port = $listener.LocalEndpoint.Port
try {{
    [IO.File]::WriteAllText(($portFile + '.new'), [string]$port, [Text.Encoding]::ASCII)
    [IO.File]::Move(($portFile + '.new'), $portFile)
    $acceptTask = $listener.AcceptTcpClientAsync()
    if (-not $acceptTask.Wait(20000)) {{
        return
    }}
    $client = $acceptTask.Result
    $listener.Stop()
    try {{
        $client.NoDelay = $true
        $stream = $client.GetStream()
        $sr = New-Object System.IO.StreamReader($stream, $utf8, $false, 65536, $true)
        $sw = New-Object System.IO.StreamWriter($stream, $utf8, 65536, $true)
        $sw.NewLine = "`n"
        $sw.AutoFlush = $true
        try {{
            $authTask = $sr.ReadLineAsync()
            if (-not $authTask.Wait(10000)) {{ return }}
            $authLine = $authTask.Result
            if ($null -eq $authLine) {{ return }}
            $auth = $authLine | ConvertFrom-Json
            if ([string]$auth.token -ne $authToken) {{ return }}
            $hello = [ordered]@{{ ready = $true; pid = $PID; sessionId = $sessionId; port = $port }} | ConvertTo-Json -Compress
            $sw.WriteLine($hello)
            while ($true) {{
                $reqLine = $sr.ReadLine()
                if ($null -eq $reqLine) {{ break }}
                if ([string]::IsNullOrWhiteSpace($reqLine)) {{ continue }}
                $req = $reqLine | ConvertFrom-Json
                $op = [string]$req.op
                if ($op -eq 'exit') {{ break }}
                $reqId = [string]$req.id
                $exitCode = 0
                $outBuf = New-Object System.Text.StringBuilder
                $errBuf = New-Object System.Text.StringBuilder
                try {{
                    $ErrorActionPreference = 'Stop'
                    $global:LASTEXITCODE = 0
                    $scriptText = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$req.b64)).TrimStart([char]0xFEFF)
                    $sb = [scriptblock]::Create($scriptText)
                    foreach ($item in (& $sb 2>&1)) {{
                        if ($item -is [System.Management.Automation.ErrorRecord]) {{
                            [void]$errBuf.AppendLine(($item | Out-String).TrimEnd())
                        }} elseif ($item -is [string]) {{
                            [void]$outBuf.AppendLine($item)
                        }} elseif ($null -ne $item) {{
                            [void]$outBuf.AppendLine(($item | Out-String).TrimEnd())
                        }}
                    }}
                    if ($null -ne $global:LASTEXITCODE -and [int]$global:LASTEXITCODE -ne 0) {{
                        $exitCode = [int]$global:LASTEXITCODE
                    }}
                }} catch {{
                    $exitCode = 1
                    [void]$errBuf.AppendLine(($_ | Out-String).TrimEnd())
                }}
                $resp = [ordered]@{{
                    id = $reqId
                    pid = $PID
                    sessionId = $sessionId
                    exit = $exitCode
                    stdoutB64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($outBuf.ToString().TrimEnd("`r", "`n")))
                    stderrB64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($errBuf.ToString().TrimEnd("`r", "`n")))
                }} | ConvertTo-Json -Compress
                $sw.WriteLine($resp)
            }}
        }} finally {{
            $sr.Dispose()
            $sw.Dispose()
        }}
    }} finally {{
        try {{ $client.Close() }} catch {{}}
    }}
}} finally {{
    try {{ $listener.Stop() }} catch {{}}
    Remove-Item -LiteralPath $portFile,($portFile + '.new') -Force -ErrorAction SilentlyContinue
    if ($PSCommandPath) {{
        Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
    }}
}}
"""
    )


class _SshSession1Bridge:
    """Direct `ssh -W 127.0.0.1:<port>` tunnel to a run-scoped Session-1 -Sta worker (~4ms RTT)."""

    def __init__(self, target: WindowsTarget) -> None:
        self.target = target
        self._lock = threading.Lock()
        self._proc: subprocess.Popen[str] | None = None
        self._queue: queue.Queue[str | None] | None = None
        self._stderr_lines: list[str] = []
        self.pid: int | None = None
        self.session_id: int | None = None

    def _is_alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def close(self, *, force: bool = False) -> None:
        proc = self._proc
        self._proc = None
        self._queue = None
        self.pid = None
        self.session_id = None
        if proc is None:
            return
        try:
            if force and proc.poll() is None:
                proc.kill()
            elif proc.poll() is None and proc.stdin is not None:
                proc.stdin.write('{"op":"exit"}\n')
                proc.stdin.flush()
                proc.stdin.close()
                proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                try:
                    if stream is not None:
                        stream.close()
                except Exception:
                    pass

    def ensure_open(self, *, timeout: float = 30) -> dict:
        deadline = time.monotonic() + timeout
        if not self._lock.acquire(timeout=remaining_time(deadline)):
            raise subprocess.TimeoutExpired(f"Session-1 bridge startup:{self.target.name}", timeout)
        try:
            if self._is_alive():
                return {
                    "host": self.target.name,
                    "ready": True,
                    "reused": True,
                    "pid": self.pid,
                    "sessionId": self.session_id,
                }
            self.close()
            assert self.target.ssh_host is not None
            stale_runs: list[str] = []
            for attempt in range(3):
                run_id = uuid.uuid4().hex[:12]
                auth_token = uuid.uuid4().hex
                placeholder_port = f"__MIOCUBE_PORT_FILE_{run_id}__"
                worker_template = build_ssh_session1_tcp_worker_ps(placeholder_port, auth_token)
                placeholder_b64 = base64.b64encode(placeholder_port.encode("utf-8")).decode("ascii")
                worker_b64 = base64.b64encode(worker_template.encode("utf-8")).decode("ascii")
                task_name = "miocube-s1tcp-" + run_id[:10]
                attempt_timeout = min(15.0, _rpc_budget(deadline, self.target.name))
                publish_seconds = max(1, int(attempt_timeout - 2))
                # The remote script may have started before the SSH reply was lost.
                # Clean up only this bridge's timed-out attempts before staging a new worker.
                stale_run_expr = ", ".join(ps_quote(stale_run) for stale_run in stale_runs)
                boot_ps = f"""
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\\')
foreach ($staleRun in @({stale_run_expr})) {{
    $staleTaskName = 'miocube-s1tcp-' + $staleRun.Substring(0, 10)
    $staleTask = $folder.GetTasks(1) | Where-Object Name -EQ $staleTaskName
    if ($staleTask) {{
        try {{ if ($staleTask.State -eq 4) {{ $staleTask.Stop(0) }} }}
        finally {{ $folder.DeleteTask($staleTaskName, 0) }}
    }}
    $staleStem = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-s1tcp-' + $staleRun)
    foreach ($path in @(($staleStem + '.ps1'), ($staleStem + '.port'), ($staleStem + '.port.new'))) {{
        try {{ Remove-Item -LiteralPath $path -Force }}
        catch [Management.Automation.ItemNotFoundException] {{}}
    }}
}}
$stem = Join-Path $env:LOCALAPPDATA ('Temp\\miocube-s1tcp-' + {ps_quote(run_id)})
$workerPath = $stem + '.ps1'
$portFile = $stem + '.port'
$task = $null
$published = $false
try {{
$body = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String({ps_quote(worker_b64)}))
$body = $body.Replace('{placeholder_b64}', [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($portFile)))
[IO.File]::WriteAllText($workerPath, $body, (New-Object System.Text.UTF8Encoding($true)))
$def = $scheduler.NewTask(0)
$def.Principal.UserId = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$def.Principal.LogonType = 3
$def.Principal.RunLevel = 0
$def.Settings.DisallowStartIfOnBatteries = $false
$def.Settings.StopIfGoingOnBatteries = $false
$def.Settings.ExecutionTimeLimit = 'PT0S'
$action = $def.Actions.Create(0)
$action.Path = Join-Path $env:WINDIR 'System32\\WindowsPowerShell\\v1.0\\powershell.exe'
$action.Arguments = '-NoLogo -NoProfile -Sta -WindowStyle Hidden -ExecutionPolicy Bypass -File "' + $workerPath + '"'
$taskName = {ps_quote(task_name)}
$task = $folder.RegisterTaskDefinition($taskName, $def, 2, $null, $null, 3, $null)
$null = $task.RunEx($null, 4, 1, $null)
$sw = [Diagnostics.Stopwatch]::StartNew()
while ($sw.Elapsed.TotalSeconds -lt {publish_seconds}) {{
    if (Test-Path -LiteralPath $portFile) {{
        $txt = (Get-Content -LiteralPath $portFile -Raw -ErrorAction SilentlyContinue)
        if ($txt -and $txt.Trim() -match '^\\d+$') {{
            $published = $true
            [ordered]@{{ port = [int]$txt.Trim() }} | ConvertTo-Json -Compress
            return
        }}
    }}
    Start-Sleep -Milliseconds 100
}}
throw 'Session-1 TCP bridge did not publish a loopback port within {publish_seconds}s'
}} finally {{
    try {{
        if ($task) {{
            try {{ if (-not $published -and $task.State -eq 4) {{ $task.Stop(0) }} }}
            finally {{ $folder.DeleteTask($taskName, 0) }}
        }}
    }} finally {{
        if (-not $published) {{
            foreach ($path in @($workerPath, $portFile, ($portFile + '.new'))) {{
                if (Test-Path -LiteralPath $path) {{ Remove-Item -LiteralPath $path -Force }}
            }}
        }}
    }}
}}
"""
                try:
                    result = _run_powershell_oneshot(self.target, boot_ps, timeout=attempt_timeout, attempts=1)
                except subprocess.TimeoutExpired:
                    if attempt == 2 or not remaining_time(deadline):
                        raise
                    stale_runs.append(run_id)
                else:
                    boot = _parse_powershell_json(self.target, result)
                    break
            port = int(boot["port"])
            _rpc_budget(deadline, self.target.name)
            cmd = [
                "rtk",
                "proxy",
                "ssh",
                *_multiplexed_ssh_options(),
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=4",
                "-W",
                f"127.0.0.1:{port}",
                self.target.ssh_host,
            ]
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                bufsize=1,
            )
            out_q: queue.Queue[str | None] = queue.Queue()
            stderr_lines: list[str] = []

            def _pump_stdout() -> None:
                assert proc.stdout is not None
                try:
                    for line in proc.stdout:
                        out_q.put(line)
                finally:
                    out_q.put(None)

            def _pump_stderr() -> None:
                assert proc.stderr is not None
                for line in proc.stderr:
                    stderr_lines.append(line)
                    if len(stderr_lines) > 200:
                        del stderr_lines[:100]

            threading.Thread(target=_pump_stdout, daemon=True).start()
            threading.Thread(target=_pump_stderr, daemon=True).start()
            self._proc = proc
            self._queue = out_q
            self._stderr_lines = stderr_lines

            assert proc.stdin is not None
            proc.stdin.write(json.dumps({"token": auth_token}, separators=(",", ":")) + "\n")
            proc.stdin.flush()
            try:
                hello_line = out_q.get(timeout=min(15, _rpc_budget(deadline, self.target.name)))
            except (queue.Empty, subprocess.TimeoutExpired) as exc:
                self.close(force=True)
                raise PsTransportError(f"[{self.target.name}] timed out waiting for ssh -W Session-1 handshake") from exc
            if not hello_line:
                err_txt = "".join(stderr_lines).strip()
                self.close()
                raise RuntimeError(f"[{self.target.name}] ssh -W Session-1 bridge closed during handshake: {err_txt}")
            hello = json.loads(hello_line)
            if not hello.get("ready") or hello.get("sessionId") != 1:
                self.close()
                raise RuntimeError(f"[{self.target.name}] unexpected Session-1 handshake: {hello!r}")
            self.pid = hello.get("pid")
            self.session_id = hello.get("sessionId")
            return {
                "host": self.target.name,
                "ready": True,
                "reused": False,
                "pid": self.pid,
                "sessionId": self.session_id,
            }
        finally:
            self._lock.release()

    def is_open(self) -> bool:
        proc = self._proc
        return proc is not None and proc.poll() is None

    def eval_script(self, body: str, *, timeout: int) -> dict:
        deadline = time.monotonic() + timeout
        self.ensure_open(timeout=_rpc_budget(deadline, self.target.name))
        with self._lock:
            assert self._proc is not None and self._proc.stdin is not None and self._queue is not None
            req_id = uuid.uuid4().hex[:12]
            req = json.dumps(
                {
                    "id": req_id,
                    "op": "eval",
                    "b64": base64.b64encode(body.encode("utf-8")).decode("ascii"),
                },
                separators=(",", ":"),
            )
            try:
                self._proc.stdin.write(req + "\n")
                self._proc.stdin.flush()
            except OSError as exc:
                self.close(force=True)
                raise PsTransportError(f"[{self.target.name}] Session-1 bridge write failed: {exc}") from exc

            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    self.close(force=True)
                    raise PsTransportError(f"[{self.target.name}] Session-1 bridge request timed out after {timeout}s")
                try:
                    line = self._queue.get(timeout=remaining)
                except queue.Empty as exc:
                    self.close(force=True)
                    raise PsTransportError(f"[{self.target.name}] Session-1 bridge request timed out after {timeout}s") from exc
                if line is None:
                    err_txt = "".join(self._stderr_lines).strip()
                    self.close(force=True)
                    raise PsTransportError(f"[{self.target.name}] Session-1 bridge closed unexpectedly: {err_txt}")
                line = line.strip()
                if not line.startswith("{"):
                    continue
                resp = json.loads(line)
                if resp.get("id") != req_id:
                    continue
                return {
                    "host": self.target.name,
                    "exit": int(resp.get("exit") or 0),
                    "stdout": base64.b64decode(resp.get("stdoutB64") or "").decode("utf-8", errors="replace"),
                    "stderr": base64.b64decode(resp.get("stderrB64") or "").decode("utf-8", errors="replace"),
                    "workerPid": resp.get("pid"),
                    "sessionId": resp.get("sessionId"),
                }


_SSH_BRIDGE_LOCK = threading.Lock()
_SSH_BRIDGE_POOL: dict[str, _SshSession1Bridge] = {}


def _get_open_ssh_bridge(target: WindowsTarget) -> _SshSession1Bridge | None:
    key = target.ssh_host or target.name
    with _SSH_BRIDGE_LOCK:
        bridge = _SSH_BRIDGE_POOL.get(key)
    if bridge is not None and bridge.is_open():
        return bridge
    return None


def _get_ssh_bridge(target: WindowsTarget) -> _SshSession1Bridge:
    key = target.ssh_host or target.name
    with _SSH_BRIDGE_LOCK:
        bridge = _SSH_BRIDGE_POOL.get(key)
        if bridge is None:
            bridge = _SshSession1Bridge(target)
            _SSH_BRIDGE_POOL[key] = bridge
        return bridge


def ensure_session1_bridge(target: WindowsTarget, *, timeout: int = 30) -> dict:
    """Ensure the current Python process has an open run-scoped Session-1 bridge to `target`."""
    if target.transport == "ssh":
        return _get_ssh_bridge(target).ensure_open(timeout=timeout)
    pipe_name = "MioCube.OpsRun." + uuid.uuid4().hex[:12]
    data = run_powershell_json(target, build_session1_bridge_open_ps(pipe_name), timeout=timeout)
    return {
        "host": target.name,
        "ready": bool(data.get("ready")),
        "reused": bool(data.get("reused")),
        "pid": data.get("pid"),
        "sessionId": data.get("sessionId"),
    }


def exec_ps_on_host(
    target: WindowsTarget,
    body: str,
    *,
    session1: bool,
    sta: bool,
    timeout: float,
    use_bridge: bool = True,
    read_only: bool = False,
) -> dict:
    deadline = time.monotonic() + timeout
    if session1 and target.companion_pid is not None:
        body = f"$MioCubeCompanionPid = {int(target.companion_pid)}\n" + body
        if target.service_pid is not None:
            body = f"$MioCubeServicePid = {int(target.service_pid)}\n" + body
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
        return run_powershell_json(target, runner, sta=sta, timeout=_rpc_budget(deadline, target.name),
                                   use_bridge=use_bridge, read_only=read_only)

    if use_bridge and USE_PERSISTENT_SHELL and USE_SESSION1_BRIDGE:
        if target.transport == "ssh":
            bridge = _get_ssh_bridge(target)
            try:
                return bridge.eval_script(body, timeout=_rpc_budget(deadline, target.name))
            except (PsTransportError, subprocess.TimeoutExpired):
                if not read_only:
                    raise
        else:
            body_utf8_b64 = base64.b64encode(body.encode("utf-8")).decode("ascii")
            budget = _rpc_budget(deadline, target.name)
            open_ps = build_session1_bridge_open_ps(
                "MioCube.OpsRun." + uuid.uuid4().hex[:12], boot_seconds=max(1, min(15, int(budget - 3))),
            )
            eval_ps = build_session1_bridge_eval_ps(body_utf8_b64, max(0.001, budget - 0.3))
            try:
                raw = run_powershell_json(target, "& {\n" + open_ps + "\n} | Out-Null\n" + eval_ps, timeout=budget)
            except RuntimeError as error:
                if not read_only or "S1_BRIDGE_DISCONNECTED" not in str(error):
                    raise
            else:
                return {
                    "host": target.name,
                    "exit": int(raw.get("exit") or 0),
                    "stdout": base64.b64decode(raw.get("stdoutB64") or "").decode("utf-8", errors="replace"),
                    "stderr": base64.b64decode(raw.get("stderrB64") or "").decode("utf-8", errors="replace"),
                    "workerPid": raw.get("pid"),
                    "sessionId": raw.get("sessionId"),
                }
    return _exec_ps_oneshot_session1(target, body, sta=sta, timeout=_rpc_budget(deadline, target.name))


def build_ui_helpers_ps() -> str:
    return r"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
if (-not ('MioWin32Ui' -as [type])) {
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class MioWin32Ui {
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint thread, uint other, bool attach);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll", SetLastError=true)] public static extern bool SetCursorPos(int X, int Y);
    [DllImport("user32.dll", SetLastError=true)] public static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT point);
    [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr hwnd, uint flags);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hwnd);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool SetProp(IntPtr hwnd, string key, IntPtr value);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr GetProp(IntPtr hwnd, string key);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wp, IntPtr lp);
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
    [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, UIntPtr dwExtraInfo);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
}
"@ -ErrorAction SilentlyContinue
}

function Invoke-MioPhysicalUi([scriptblock]$body) {
    $previous = [MioWin32Ui]::SetThreadDpiAwarenessContext([IntPtr](-4))
    if ($previous -eq [IntPtr]::Zero) { throw 'could not set per-monitor-v2 DPI context' }
    try { & $body }
    finally {
        if ([MioWin32Ui]::SetThreadDpiAwarenessContext($previous) -eq [IntPtr]::Zero) {
            throw 'could not restore the UI thread DPI context'
        }
    }
}

function Set-MioForeground([IntPtr]$hwnd, [int]$show = 9) {
    [MioWin32Ui]::ShowWindow($hwnd, $show) | Out-Null
    if ([MioWin32Ui]::GetForegroundWindow() -ne $hwnd) {
        $activated = [MioWin32Ui]::SetForegroundWindow($hwnd)
        if (-not $activated) {
            $foreground = [MioWin32Ui]::GetForegroundWindow()
            $other = [MioWin32Ui]::GetWindowThreadProcessId($foreground, [IntPtr]::Zero)
            $thread = [MioWin32Ui]::GetCurrentThreadId()
            if ($other -and $other -ne $thread -and [MioWin32Ui]::AttachThreadInput($thread, $other, $true)) {
                try { [MioWin32Ui]::SetForegroundWindow($hwnd) | Out-Null }
                finally { [void][MioWin32Ui]::AttachThreadInput($thread, $other, $false) }
            }
        }
        Start-Sleep -Milliseconds 120
    }
    if ([MioWin32Ui]::GetForegroundWindow() -ne $hwnd) { throw "window $hwnd did not take foreground" }
}

function Get-MioPhysicalWindowRect([IntPtr]$hwnd) {
    $rect = New-Object MioWin32Ui+RECT
    if (-not [MioWin32Ui]::GetWindowRect($hwnd, [ref]$rect) -or
        $rect.Right -le $rect.Left -or $rect.Bottom -le $rect.Top) {
        throw "could not measure window $hwnd"
    }
    $rect
}

function Get-MioCubeMainWindow([string]$windowContains = $null, [switch]$NoActivate) {
    if ($null -ne $MioCubeCompanionPid) {
        if ($null -ne $MioCubeServicePid) {
            $service = Get-Process -Id $MioCubeServicePid -ErrorAction Stop
            if ($service.SessionId -ne 0 -or $service.ProcessName -ne 'MioCube-Onboarding') {
                throw "validated service PID $MioCubeServicePid is not in Session 0"
            }
        }
        $p = Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop
        if ($p.SessionId -ne 1 -or $p.ProcessName -ne 'MioCube-Onboarding' -or $p.MainWindowHandle -eq 0) {
            throw "validated companion PID $MioCubeCompanionPid has no Session 1 MioCube window"
        }
    } else {
        $p = Get-Process -Name 'MioCube-Onboarding' -ErrorAction SilentlyContinue |
            Where-Object { $_.SessionId -eq 1 -and $_.MainWindowHandle -ne 0 } |
            Sort-Object StartTime -Descending | Select-Object -First 1
        if (-not $p) { throw 'no running MioCube-Onboarding window found in Session 1' }
    }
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
    if (-not $NoActivate -and [MioWin32Ui]::GetForegroundWindow() -ne $hwnd) {
        [MioWin32Ui]::ShowWindow($hwnd, 9) | Out-Null
        [MioWin32Ui]::SetForegroundWindow($hwnd) | Out-Null
        Start-Sleep -Milliseconds 120
    }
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
    stdout = (result.get("stdout") or "").lstrip("\ufeff")
    lines = [line.strip() for line in stdout.splitlines() if line.strip().startswith("{")]
    if not lines:
        raise RuntimeError(f"[{host}] expected JSON output from Session-1 PS, got: {stdout!r}")
    return json.loads(lines[-1])


def _ensure_ui_helpers_ps() -> str:
    return (
        "if (-not (Get-Command Get-MioCubeMainWindow -ErrorAction SilentlyContinue)) {\n"
        + build_ui_helpers_ps()
        + "\n}\n"
    )


def ui_dump(
    target: WindowsTarget,
    *,
    window_contains: str | None = None,
    timeout: int = 45,
) -> dict:
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    body = _ensure_ui_helpers_ps() + f"""
Invoke-MioPhysicalUi {{
$w = Get-MioCubeMainWindow {win_expr} -NoActivate
$items = Walk-UiElements $w.Root
$rect = Get-MioPhysicalWindowRect $w.Hwnd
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
}}
"""
    res = exec_ps_on_host(target, body, session1=True, sta=True, timeout=timeout, read_only=True)
    return parse_exec_ps_json(res, target.name)


def ui_click(
    target: WindowsTarget,
    *,
    text: str,
    contains: bool = False,
    after_text: str | None = None,
    after_exact: bool = False,
    stop_at: str | None = None,
    window_contains: str | None = None,
    index: int = 0,
    timeout: int = 45,
) -> dict:
    after_expr = ps_quote(after_text) if after_text else "$null"
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    stop_expr = ps_quote(stop_at) if stop_at else "$null"
    contains_expr = "$true" if contains else "$false"
    after_exact_expr = "$true" if after_exact else "$false"
    body = _ensure_ui_helpers_ps() + f"""
Invoke-MioPhysicalUi {{
$needle = {ps_quote(text)}
$contains = {contains_expr}
$afterText = {after_expr}
$afterExact = {after_exact_expr}
$targetIndex = {int(index)}
$stop = {stop_expr}
$w = Get-MioCubeMainWindow {win_expr} -NoActivate
$items = Walk-UiElements $w.Root
$seenAfter = [string]::IsNullOrEmpty($afterText)
$matchedControls = @()
foreach ($it in $items) {{
    $n = ($it.Name -replace "\\r?\\n", " ").Trim()
    if (-not $n) {{ continue }}
    if (-not $seenAfter) {{
        $anchorHit = if ($afterExact) {{ $n -ceq $afterText }} else {{ $n.Contains($afterText) }}
        if ($anchorHit) {{ $seenAfter = $true }}
        continue
    }}
    if ($stop -and $n -cmatch $stop) {{ break }}
    $hit = if ($contains) {{ $n.Contains($needle) }} else {{ $n -ceq $needle }}
    if ($hit) {{ $matchedControls += $it }}
}}
if ($matchedControls.Count -eq 0 -and -not [string]::IsNullOrEmpty($afterText)) {{
    throw "UI control not found after '$afterText': $needle"
}}
if ($matchedControls.Count -le $targetIndex) {{
    throw "UI control not found (matches=$($matchedControls.Count), index=$targetIndex): $needle"
}}
$chosen = $matchedControls[$targetIndex]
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
    Set-MioForeground $w.Hwnd
    if (-not [MioWin32Ui]::SetCursorPos($cx, $cy)) {{ throw "could not move cursor to '$needle'" }}
    Start-Sleep -Milliseconds 60
    $point = New-Object MioWin32Ui+POINT
    if (-not [MioWin32Ui]::GetCursorPos([ref]$point) -or $point.X -ne $cx -or $point.Y -ne $cy -or
        [MioWin32Ui]::GetAncestor([MioWin32Ui]::WindowFromPoint($point), 2) -ne $w.Hwnd -or
        [MioWin32Ui]::GetForegroundWindow() -ne $w.Hwnd) {{
        throw "cursor did not reach '$needle' in the foreground window"
    }}
    Add-Type -AssemblyName WindowsBase
    $hit = [Windows.Automation.AutomationElement]::FromPoint([Windows.Point]::new($cx, $cy))
    $walker = [Windows.Automation.TreeWalker]::RawViewWalker
    while ($hit -and -not $hit.Equals($chosen.Element)) {{ $hit = $walker.GetParent($hit) }}
    if (-not $hit) {{ throw "another UI element covers '$needle'" }}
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
    matchCount = $matchedControls.Count
}} | ConvertTo-Json -Compress
}}
"""
    res = exec_ps_on_host(target, body, session1=True, sta=True, timeout=timeout)
    return parse_exec_ps_json(res, target.name)


# Opaque 24 bpp surface for screenshots: D3D11 flip-model swap chains created with
# `DXGI_ALPHA_MODE_IGNORE` leave the alpha byte at 0, so a `Format32bppArgb` PrintWindow
# capture would come out as transparent/white blocks in the PNG.
SCREENSHOT_PIXEL_FORMAT = "Format24bppRgb"
_SCREENSHOT_BITMAP_PS = (
    "New-Object System.Drawing.Bitmap({w}, {h}, "
    f"[System.Drawing.Imaging.PixelFormat]::{SCREENSHOT_PIXEL_FORMAT})"
)


def build_ui_screenshot_ps(
    target_name: str, *, full_screen: bool = False, window_contains: str | None = None
) -> str:
    full_expr = "$true" if full_screen else "$false"
    win_expr = ps_quote(window_contains) if window_contains else "$null"
    body = _ensure_ui_helpers_ps() + f"""
Invoke-MioPhysicalUi {{
$fullScreen = {full_expr}
$bmp = $null
$rectObj = $null
if ($fullScreen) {{
    $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = {_SCREENSHOT_BITMAP_PS.format(w="$bounds.Width", h="$bounds.Height")}
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bmp.Size)
    $g.Dispose()
    $rectObj = [ordered]@{{ x = $bounds.Left; y = $bounds.Top; w = $bounds.Width; h = $bounds.Height }}
}} else {{
    $w = Get-MioCubeMainWindow {win_expr}
    $r = Get-MioPhysicalWindowRect $w.Hwnd
    $width = [Math]::Max(1, $r.Right - $r.Left)
    $height = [Math]::Max(1, $r.Bottom - $r.Top)
    $bmp = {_SCREENSHOT_BITMAP_PS.format(w="$width", h="$height")}
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $printed = [MioWin32Ui]::PrintWindow($w.Hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    if (-not $printed) {{
        Set-MioForeground $w.Hwnd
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
    host = {ps_quote(target_name)}
    rect = $rectObj
    bytes = $bytes.Length
    pngBase64 = [Convert]::ToBase64String($bytes)
}} | ConvertTo-Json -Compress
}}
"""
    return body


def ui_screenshot(
    target: WindowsTarget,
    *,
    out_path: Path,
    full_screen: bool = False,
    window_contains: str | None = None,
    timeout: int = 45,
) -> dict:
    body = build_ui_screenshot_ps(target.name, full_screen=full_screen, window_contains=window_contains)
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

    for action in ("install-service", "uninstall-service", "service-status"):
        command = sub.add_parser(action, help=f"{action} on Windows hosts (requires elevated session for install/uninstall)")
        add_target_args(command)
    service_deploy = sub.add_parser("deploy-service", help="install or update a Windows service from a bundle")
    add_target_args(service_deploy)
    service_deploy.add_argument(
        "--bundle-dir", type=Path, required=True,
        help="directory containing MioCube-Onboarding.exe, miocube.exe, optional media-runtime and the Wintun pair",
    )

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
                if host_map.setdefault(h, cfg) != cfg:
                    parser.error(f"conflicting settings for host {h!r}")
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
        body = args.code if args.code is not None else args.script.read_text(encoding="utf-8-sig")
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
    if args.action in ("install-service", "uninstall-service", "service-status", "deploy-service"):
        # Pair install directories normally point to user-mode deployments; service
        # operations use the explicit override or protected Program Files default.
        with ThreadPoolExecutor(max_workers=len(bindings)) as pool:
            if args.action == "deploy-service":
                futures = {b.target.name: pool.submit(deploy_service_host, b.target, args.bundle_dir, args.install_dir) for b in bindings}
            else:
                futures = {b.target.name: pool.submit(service_control_host, b.target, args.action, args.install_dir) for b in bindings}
            report = {name: future.result() for name, future in futures.items()}
    elif args.action == "status":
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
