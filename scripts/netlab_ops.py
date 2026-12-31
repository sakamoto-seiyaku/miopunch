#!/usr/bin/env python3
"""Fast build, hot-deploy, bootstrap, and multi-host log capture for miocube-netlab.

All operations stay strictly inside isolated `miocube-netlab` directories and
never touch production MioCubeHostService or MioCube-Onboarding.exe processes.
"""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

from pin_artifact import create_artifact_directory, prune_runs

ROOT = Path(__file__).resolve().parent.parent
ARTIFACTS = ROOT / ".artifacts"
STAGE_DIR = ARTIFACTS / "netlab-stage"
WINDOWS_TARGET = "x86_64-pc-windows-gnu"

DEFAULT_HOSTS = {
    "main-wsl": {
        "kind": "local-linux",
        "dir": str(STAGE_DIR / "local-main-wsl"),
        "alias": "netlab-main-wsl",
    },
    "main-win": {
        "kind": "local-win-stage",
        "dir": "/mnt/c/Temp/miocube-netlab",
        "win_dir": r"C:\Temp\miocube-netlab",
        "alias": "netlab-main-win",
    },
    "laptop": {
        "kind": "ssh-win",
        "ssh": "laptop",
        "alias": "netlab-laptop",
    },
    "u22sz-ts": {
        "kind": "ssh-win",
        "ssh": "u22sz-ts",
        "alias": "netlab-u22sz",
    },
    "u22sz": {
        "kind": "ssh-win",
        "ssh": "u22sz",
        "alias": "netlab-u22sz",
    },
}

_WIN_DIR_CACHE: dict[str, str] = {}


def ps_quote(value: str) -> str:
    """Safely single-quote a literal string for PowerShell."""
    return "'" + value.replace("'", "''") + "'"


def resolve_ssh_win_dir(cfg: dict) -> str:
    """Resolve the isolated remote temp directory dynamically when not configured."""
    if cfg.get("win_dir"):
        return cfg["win_dir"]
    ssh_host = cfg["ssh"]
    if ssh_host in _WIN_DIR_CACHE:
        return _WIN_DIR_CACHE[ssh_host]
    r = run_ps(ssh_host, "Join-Path ([IO.Path]::GetTempPath()) 'miocube-netlab'", timeout=20)
    if r.returncode != 0:
        raise RuntimeError(f"resolve temp dir on {ssh_host} failed: {decode_out(r.stderr)}")
    resolved = decode_out(r.stdout).strip().splitlines()[-1].strip()
    if not resolved:
        raise RuntimeError(f"empty temp dir from {ssh_host}")
    _WIN_DIR_CACHE[ssh_host] = resolved
    return resolved


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run_ps(ssh_host: str, script: str, timeout: int = 120) -> subprocess.CompletedProcess:
    full = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n" + script
    enc = base64.b64encode(full.encode("utf-16le")).decode("ascii")
    return subprocess.run(
        [
            "ssh",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "BatchMode=yes",
            ssh_host,
            "powershell",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            enc,
        ],
        capture_output=True,
        timeout=timeout,
    )


def decode_out(data: bytes) -> str:
    return data.decode("utf-8", errors="replace")


def build_binary(target: str, release: bool, strip: bool) -> Path:
    STAGE_DIR.mkdir(parents=True, exist_ok=True)
    cmd = [
        sys.executable,
        str(ROOT / "scripts" / "cargo_cache.py"),
        "run",
        "--",
        "build",
        "--locked",
        "--offline",
        "-p",
        "miocube-native-tools",
        "--bin",
        "miocube-netlab",
    ]
    if target == "windows":
        cmd.extend(["--target", WINDOWS_TARGET])
    if release:
        cmd.append("--release")

    print(f"[build] {' '.join(cmd)}", flush=True)
    proc = subprocess.run(cmd, cwd=ROOT)
    if proc.returncode != 0:
        raise SystemExit(proc.returncode)

    profile = "release" if release else "debug"
    if target == "windows":
        src = ROOT / "target" / WINDOWS_TARGET / profile / "miocube-netlab.exe"
        staged = STAGE_DIR / "miocube-netlab.exe"
    else:
        src = ROOT / "target" / profile / "miocube-netlab"
        staged = STAGE_DIR / "miocube-netlab"

    shutil.copy2(src, staged)
    if strip and shutil.which("llvm-strip"):
        subprocess.run(["llvm-strip", "--strip-all", str(staged)], check=False)
    size_mib = staged.stat().st_size / (1024 * 1024)
    digest = sha256_file(staged)
    print(f"[build] staged={staged} size={size_mib:.2f} MiB sha256={digest[:16]}", flush=True)
    return staged


def host_cfg(name: str) -> dict:
    overrides = os.environ.get("MIOCUBE_NETLAB_HOSTS")
    hosts = dict(DEFAULT_HOSTS)
    if overrides:
        hosts.update(json.loads(overrides))
    if name not in hosts:
        raise SystemExit(f"unknown host '{name}'; valid: {', '.join(hosts)}")
    return hosts[name]


def stop_host(name: str) -> str:
    cfg = host_cfg(name)
    if cfg["kind"] == "local-linux":
        subprocess.run(["pkill", "-x", "miocube-netlab"], check=False)
        return f"{name}: stopped local linux netlab"
    if cfg["kind"] == "local-win-stage":
        return f"{name}: local-win-stage (no WSLInterop process control)"
    ps = (
        "Get-Process -Name 'miocube-netlab' -ErrorAction SilentlyContinue | "
        "ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }; "
        "'stopped'"
    )
    r = run_ps(cfg["ssh"], ps, timeout=20)
    return f"{name}: rc={r.returncode} {decode_out(r.stdout).strip()}"


def deploy_one(name: str, win_bin: Path | None, linux_bin: Path | None) -> str:
    cfg = host_cfg(name)
    kind = cfg["kind"]
    if kind == "local-linux":
        if linux_bin is None:
            return f"{name}: skipped (no linux binary)"
        dest_dir = Path(cfg["dir"])
        dest_dir.mkdir(parents=True, exist_ok=True)
        dest = dest_dir / "miocube-netlab"
        shutil.copy2(linux_bin, dest)
        os.chmod(dest, 0o755)
        return f"{name}: copied {dest} ({sha256_file(dest)[:12]})"

    if win_bin is None:
        return f"{name}: skipped (no windows binary)"
    want_sha = sha256_file(win_bin)

    if kind == "local-win-stage":
        dest_dir = Path(cfg["dir"])
        dest_dir.mkdir(parents=True, exist_ok=True)
        dest = dest_dir / "miocube-netlab.exe"
        if dest.is_file() and sha256_file(dest) == want_sha:
            return f"{name}: up-to-date ({want_sha[:12]})"
        shutil.copy2(win_bin, dest)
        return f"{name}: copied to {dest} ({want_sha[:12]})"

    ssh_host = cfg["ssh"]
    win_dir = resolve_ssh_win_dir(cfg)
    win_exe = f"{win_dir}\\miocube-netlab.exe"
    ps_check = f"""
New-Item -ItemType Directory -Force -Path {ps_quote(win_dir)} | Out-Null
Get-Process -Name 'miocube-netlab' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath {ps_quote(win_exe)}) {{
    (Get-FileHash -Algorithm SHA256 -LiteralPath {ps_quote(win_exe)}).Hash.ToLowerInvariant()
}} else {{
    'MISSING'
}}
"""
    r = run_ps(ssh_host, ps_check, timeout=30)
    if r.returncode != 0:
        raise RuntimeError(f"{name} precheck failed: {decode_out(r.stderr)}")
    cur_sha = decode_out(r.stdout).strip().splitlines()[-1].strip() if r.stdout else "MISSING"
    if cur_sha == want_sha:
        return f"{name}: up-to-date ({want_sha[:12]})"

    scp_dest = f"{ssh_host}:{win_exe.replace(chr(92), '/')}"
    t0 = time.monotonic()
    r_scp = subprocess.run(
        ["scp", "-C", "-o", "ConnectTimeout=10", "-o", "BatchMode=yes", str(win_bin), scp_dest],
        capture_output=True,
        timeout=180,
    )
    if r_scp.returncode != 0:
        raise RuntimeError(f"{name} scp failed: {decode_out(r_scp.stderr)}")
    elapsed = time.monotonic() - t0
    return f"{name}: uploaded in {elapsed:.1f}s ({want_sha[:12]})"


def cmd_deploy(args: argparse.Namespace) -> int:
    hosts = [h.strip() for h in args.hosts.split(",") if h.strip()]
    need_win = any(host_cfg(h)["kind"] != "local-linux" for h in hosts)
    need_linux = any(host_cfg(h)["kind"] == "local-linux" for h in hosts)

    win_bin = STAGE_DIR / "miocube-netlab.exe"
    linux_bin = STAGE_DIR / "miocube-netlab"
    if args.build or (need_win and not win_bin.is_file()):
        if need_win:
            win_bin = build_binary("windows", args.release, not args.no_strip)
    if args.build or (need_linux and not linux_bin.is_file()):
        if need_linux:
            linux_bin = build_binary("linux", args.release, not args.no_strip)

    with ThreadPoolExecutor(max_workers=len(hosts) or 1) as ex:
        futs = [
            ex.submit(deploy_one, h, win_bin if need_win else None, linux_bin if need_linux else None)
            for h in hosts
        ]
        for fut in futs:
            print("[deploy]", fut.result(), flush=True)
    return 0


def reset_data_dir(name: str) -> None:
    cfg = host_cfg(name)
    if cfg["kind"] == "local-linux":
        data = Path(cfg["dir"]) / "data"
        if data.exists():
            shutil.rmtree(data)
        data.parent.mkdir(parents=True, exist_ok=True)
        return
    if cfg["kind"] == "local-win-stage":
        data = Path(cfg["dir"]) / "data"
        if data.exists():
            shutil.rmtree(data)
        data.parent.mkdir(parents=True, exist_ok=True)
        return
    win_data = f"{resolve_ssh_win_dir(cfg)}\\data"
    ps = f"""
Get-Process -Name 'miocube-netlab' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath {ps_quote(win_data)}) {{ Remove-Item -Recurse -Force -LiteralPath {ps_quote(win_data)} }}
"""
    r = run_ps(cfg["ssh"], ps, timeout=30)
    if r.returncode != 0:
        raise RuntimeError(f"reset {name} failed: {decode_out(r.stderr)}")


def start_genesis_init(
    name: str,
    serve_secs: int,
    https_observes: list[str] | None = None,
    policy_relays: list[str] | None = None,
) -> tuple[subprocess.Popen, str]:
    cfg = host_cfg(name)
    extra_cli: list[str] = []
    for u in https_observes or []:
        extra_cli.extend(["--https-observe", u])
    for u in policy_relays or []:
        extra_cli.extend(["--policy-relay", u])
    if cfg["kind"] == "local-linux":
        exe = Path(cfg["dir"]) / "miocube-netlab"
        data = Path(cfg["dir"]) / "data"
        inv_file = Path(cfg["dir"]) / "invite.txt"
        if inv_file.exists():
            inv_file.unlink()
        proc = subprocess.Popen(
            [
                str(exe),
                "init",
                "--dir",
                str(data),
                "--name",
                cfg["alias"],
                "--invite-out",
                str(inv_file),
                "--serve",
                "--duration",
                str(serve_secs),
                "--no-ping",
                *extra_cli,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if inv_file.is_file() and inv_file.read_text().strip().startswith("miocube://"):
                return proc, inv_file.read_text().strip()
            if proc.poll() is not None:
                out, err = proc.communicate()
                raise RuntimeError(f"genesis {name} exited early: {out}\n{err}")
            time.sleep(0.5)
        raise RuntimeError(f"timed out waiting for invite from {name}")

    if cfg["kind"] != "ssh-win":
        raise RuntimeError(f"genesis cannot be {cfg['kind']}")

    win_dir = resolve_ssh_win_dir(cfg)
    win_exe = f"{win_dir}\\miocube-netlab.exe"
    win_data = f"{win_dir}\\data"
    win_inv = f"{win_dir}\\invite.txt"
    extra_ps = (" " + " ".join(ps_quote(a) for a in extra_cli)) if extra_cli else ""
    ps_serve = f"""
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Remove-Item -Force -LiteralPath {ps_quote(win_inv)} -ErrorAction SilentlyContinue
& {ps_quote(win_exe)} init --dir {ps_quote(win_data)} --name {ps_quote(cfg['alias'])} --invite-out {ps_quote(win_inv)} --serve --duration {ps_quote(str(serve_secs))} --no-ping{extra_ps}
"""
    enc = base64.b64encode(ps_serve.encode("utf-16le")).decode("ascii")
    proc = subprocess.Popen(
        [
            "ssh",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "BatchMode=yes",
            cfg["ssh"],
            "powershell",
            "-NoProfile",
            "-EncodedCommand",
            enc,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    invite = ""
    deadline = time.time() + 35
    collected_out: list[str] = []
    assert proc.stdout is not None
    while time.time() < deadline:
        line = proc.stdout.readline()
        if line:
            collected_out.append(line)
            if line.startswith("[INVITE] "):
                invite = line[len("[INVITE] "):].strip()
                break
        elif proc.poll() is not None:
            err = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"genesis init {name} exited early: {''.join(collected_out)}\n{err}")
        else:
            time.sleep(0.1)
    if not invite:
        proc.terminate()
        raise RuntimeError(f"timed out waiting for invite from {name}: {''.join(collected_out)}")
    return proc, invite


def join_peer(name: str, invite: str) -> str:
    cfg = host_cfg(name)
    if cfg["kind"] == "local-linux":
        exe = Path(cfg["dir"]) / "miocube-netlab"
        data = Path(cfg["dir"]) / "data"
        r = subprocess.run(
            [str(exe), "join", "--dir", str(data), "--name", cfg["alias"], "--invite", invite],
            capture_output=True,
            text=True,
            timeout=60,
        )
        if r.returncode != 0:
            raise RuntimeError(f"join {name} failed: {r.stdout}\n{r.stderr}")
        return f"{name}: joined OK\n{r.stdout.strip()}"

    if cfg["kind"] == "local-win-stage":
        exe = Path(cfg["dir"]) / "miocube-netlab.exe"
        win_data = r"C:\Temp\miocube-netlab\data"
        r = subprocess.run(
            [str(exe), "join", "--dir", win_data, "--name", cfg["alias"], "--invite", invite],
            capture_output=True,
            text=True,
            timeout=75,
        )
        if r.returncode != 0:
            raise RuntimeError(f"join {name} failed: {r.stdout}\n{r.stderr}")
        return f"{name}: joined OK\n{r.stdout.strip()}"

    if cfg["kind"] != "ssh-win":
        return f"{name}: skipped ({cfg['kind']}); invite={invite}"

    win_dir = resolve_ssh_win_dir(cfg)
    win_exe = f"{win_dir}\\miocube-netlab.exe"
    win_data = f"{win_dir}\\data"
    win_inv = f"{win_dir}\\join-invite.txt"
    ps = f"""
Set-Content -LiteralPath {ps_quote(win_inv)} -Value {ps_quote(invite)} -Encoding Ascii
& {ps_quote(win_exe)} join --dir {ps_quote(win_data)} --name {ps_quote(cfg['alias'])} --invite {ps_quote(win_inv)}
exit $LASTEXITCODE
"""
    r = run_ps(cfg["ssh"], ps, timeout=75)
    if r.returncode != 0:
        raise RuntimeError(f"join {name} failed (rc={r.returncode}): {decode_out(r.stdout)}\n{decode_out(r.stderr)}")
    return f"{name}: joined OK\n{decode_out(r.stdout).strip()}"


def cmd_bootstrap(args: argparse.Namespace) -> int:
    peers = [h.strip() for h in args.peers.split(",") if h.strip()]
    all_hosts = [args.genesis] + [p for p in peers if p != args.genesis]
    if args.reset:
        for h in all_hosts:
            print(f"[bootstrap] resetting {h}...", flush=True)
            reset_data_dir(h)

    print(f"[bootstrap] initializing genesis on {args.genesis}...", flush=True)
    proc, invite = start_genesis_init(
        args.genesis,
        serve_secs=90,
        https_observes=args.https_observe,
        policy_relays=args.policy_relay,
    )
    print(f"[bootstrap] invite issued ({len(invite)} chars)", flush=True)
    inv_cache = STAGE_DIR / "last-invite.txt"
    STAGE_DIR.mkdir(parents=True, exist_ok=True)
    inv_cache.write_text(invite + "\n", encoding="utf-8")

    try:
        for p in peers:
            if p == args.genesis:
                continue
            print(f"[bootstrap] joining {p}...", flush=True)
            print(join_peer(p, invite), flush=True)
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        if host_cfg(args.genesis)["kind"] == "ssh-win":
            stop_host(args.genesis)
    print(f"[bootstrap] complete; invite saved at {inv_cache}", flush=True)
    return 0


def run_capture_one(name: str, args: argparse.Namespace, out_dir: Path) -> dict:
    cfg = host_cfg(name)
    host_out = out_dir / name
    host_out.mkdir(parents=True, exist_ok=True)
    extra = [
        "run",
        "--mode",
        args.mode,
        "--duration",
        str(args.duration),
        "--interval",
        str(args.interval),
        "--ping-interval",
        str(args.ping_interval),
        "--netcheck-interval",
        str(args.netcheck_interval),
    ]
    if args.concurrency is not None:
        extra.extend(["--concurrency", str(args.concurrency)])
    if args.ping_peer:
        extra.extend(["--ping-peer", args.ping_peer])
    if args.passive:
        extra.append("--passive")
    if args.no_ping:
        extra.append("--no-ping")
    if args.no_lan:
        extra.append("--no-lan")
    if args.no_member_relay:
        extra.append("--no-member-relay")
    if args.public_only:
        extra.append("--public-only")
    if args.prefer:
        extra.extend(["--prefer", args.prefer])
    for relay in args.relay or []:
        extra.extend(["--relay", relay])
    for stun in args.tcp_stun or []:
        extra.extend(["--tcp-stun", stun])
    if args.filter:
        extra.extend(["--filter", args.filter])

    if cfg["kind"] == "local-linux":
        exe = Path(cfg["dir"]) / "miocube-netlab"
        data = Path(cfg["dir"]) / "data"
        cmd = [str(exe), *extra[:1], "--dir", str(data), *extra[1:]]
        r = subprocess.run(cmd, capture_output=True, timeout=args.duration + 40)
        (host_out / "stdout.log").write_bytes(r.stdout)
        (host_out / "stderr.log").write_bytes(r.stderr)
        logs_dir = data.parent / "data-netlab-logs"
        for prefix in ("link-", "trace-"):
            files = sorted(logs_dir.glob(f"{prefix}*.log"), key=lambda p: p.stat().st_mtime)
            if files:
                shutil.copy2(files[-1], host_out / f"{prefix}latest.log")
        return {"host": name, "rc": r.returncode, "dir": str(host_out)}

    if cfg["kind"] == "local-win-stage":
        exe = Path(cfg["dir"]) / "miocube-netlab.exe"
        win_data = r"C:\Temp\miocube-netlab\data"
        cmd = [str(exe), *extra[:1], "--dir", win_data, *extra[1:]]
        r = subprocess.run(cmd, capture_output=True, timeout=args.duration + 40)
        (host_out / "stdout.log").write_bytes(r.stdout)
        (host_out / "stderr.log").write_bytes(r.stderr)
        logs_dir = Path(cfg["dir"]) / "data-netlab-logs"
        for prefix in ("link-", "trace-"):
            files = sorted(logs_dir.glob(f"{prefix}*.log"), key=lambda p: p.stat().st_mtime)
            if files:
                shutil.copy2(files[-1], host_out / f"{prefix}latest.log")
        return {"host": name, "rc": r.returncode, "dir": str(host_out)}

    if cfg["kind"] != "ssh-win":
        return {"host": name, "rc": 0, "skipped": cfg["kind"]}

    win_dir = resolve_ssh_win_dir(cfg)
    win_exe = f"{win_dir}\\miocube-netlab.exe"
    win_data = f"{win_dir}\\data"
    win_args = ["run", "--dir", win_data, *extra[1:]]
    ps_arg_list = ",".join(ps_quote(a) for a in win_args)
    ps = f"""
Get-Process -Name 'miocube-netlab' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
$out = {ps_quote(win_dir + '\\capture-stdout.log')}
$err = {ps_quote(win_dir + '\\capture-stderr.log')}
$p = Start-Process -FilePath {ps_quote(win_exe)} -ArgumentList @({ps_arg_list}) -WindowStyle Hidden -PassThru -RedirectStandardOutput $out -RedirectStandardError $err
$p.WaitForExit({(args.duration + 30) * 1000}) | Out-Null
if (-not $p.HasExited) {{ $p.Kill() }}
$logsDir = {ps_quote(win_dir + '\\data-netlab-logs')}
$latestLink = Get-ChildItem -Path $logsDir -Filter 'link-*.log' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$latestTrace = Get-ChildItem -Path $logsDir -Filter 'trace-*.log' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$zipPath = {ps_quote(win_dir + '\\capture-bundle.zip')}
if (Test-Path -LiteralPath $zipPath) {{ Remove-Item -Force -LiteralPath $zipPath }}
$stage = {ps_quote(win_dir + '\\capture-stage')}
if (Test-Path -LiteralPath $stage) {{ Remove-Item -Recurse -Force -LiteralPath $stage }}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
if (Test-Path -LiteralPath $out) {{ Copy-Item -LiteralPath $out -Destination (Join-Path $stage 'stdout.log') }}
if (Test-Path -LiteralPath $err) {{ Copy-Item -LiteralPath $err -Destination (Join-Path $stage 'stderr.log') }}
if ($latestLink) {{ Copy-Item -LiteralPath $latestLink.FullName -Destination (Join-Path $stage 'link-latest.log') }}
if ($latestTrace) {{ Copy-Item -LiteralPath $latestTrace.FullName -Destination (Join-Path $stage 'trace-latest.log') }}
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zipPath -CompressionLevel Optimal -Force
$b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes($zipPath))
@{{
    exitCode = $p.ExitCode
    bundleB64 = $b64
}} | ConvertTo-Json -Compress
"""
    r = run_ps(cfg["ssh"], ps, timeout=args.duration + 90)
    raw = decode_out(r.stdout).strip()
    meta = {}
    for line in reversed(raw.splitlines()):
        if line.strip().startswith("{"):
            meta = json.loads(line.strip())
            break
    if not meta:
        (host_out / "ps-raw.log").write_text(raw + "\n" + decode_out(r.stderr), encoding="utf-8")
        return {"host": name, "rc": r.returncode or 1, "error": "failed to parse remote capture metadata"}

    bundle_b64 = meta.get("bundleB64") or ""
    if bundle_b64:
        import zipfile
        local_zip = host_out / "capture-bundle.zip"
        local_zip.write_bytes(base64.b64decode(bundle_b64))
        with zipfile.ZipFile(local_zip, "r") as zf:
            zf.extractall(host_out)
        local_zip.unlink()
    return {"host": name, "rc": meta.get("exitCode", r.returncode), "dir": str(host_out)}


def cmd_capture(args: argparse.Namespace) -> int:
    hosts = [h.strip() for h in args.hosts.split(",") if h.strip()]
    out_dir = Path(args.out) if args.out else ARTIFACTS / "runs" / f"netlab-{time.time_ns()}-{os.getpid()}"
    with ExitStack() as active:
        if args.out:
            out_dir.mkdir(parents=True, exist_ok=True)
        else:
            create_artifact_directory(out_dir, active)
            prune_runs(store=ARTIFACTS, keep_runs=3)
        print(f"[capture] hosts={hosts} duration={args.duration}s out={out_dir}", flush=True)

        with ThreadPoolExecutor(max_workers=len(hosts) or 1) as ex:
            futs = [ex.submit(run_capture_one, h, args, out_dir) for h in hosts]
            results = [f.result() for f in futs]

        print("\n=== CAPTURE RESULTS ===")
        for res in results:
            print(json.dumps(res, ensure_ascii=False))
            hdir = Path(res["dir"]) if "dir" in res else None
            if hdir and (hdir / "stdout.log").is_file():
                lines = (hdir / "stdout.log").read_text(errors="replace").splitlines()
                print(f"--- {res['host']} stdout (last 25 lines) ---")
                for line in lines[-25:]:
                    print(" ", line)
    return 0


def run_oneshot_cli(name: str, cli_args: list[str], timeout_secs: int) -> dict:
    cfg = host_cfg(name)
    if cfg["kind"] == "local-linux":
        exe = Path(cfg["dir"]) / "miocube-netlab"
        r = subprocess.run([str(exe), *cli_args], capture_output=True, text=True, timeout=timeout_secs)
        return {"host": name, "rc": r.returncode, "stdout": r.stdout, "stderr": r.stderr}
    if cfg["kind"] == "local-win-stage":
        exe = Path(cfg["dir"]) / "miocube-netlab.exe"
        r = subprocess.run([str(exe), *cli_args], capture_output=True, text=True, timeout=timeout_secs)
        return {"host": name, "rc": r.returncode, "stdout": r.stdout, "stderr": r.stderr}
    if cfg["kind"] != "ssh-win":
        return {"host": name, "rc": 0, "stdout": f"skipped ({cfg['kind']})\n", "stderr": ""}
    win_exe = f"{resolve_ssh_win_dir(cfg)}\\miocube-netlab.exe"
    ps_args = " ".join(ps_quote(a) for a in cli_args)
    ps = f"& {ps_quote(win_exe)} {ps_args}\nexit $LASTEXITCODE\n"
    r = run_ps(cfg["ssh"], ps, timeout=timeout_secs)
    return {
        "host": name,
        "rc": r.returncode,
        "stdout": decode_out(r.stdout),
        "stderr": decode_out(r.stderr),
    }


def cmd_probe(args: argparse.Namespace) -> int:
    hosts = [h.strip() for h in args.hosts.split(",") if h.strip()]
    cli_args = ["probe", "--suite", args.suite, "--timeout", str(args.timeout)]
    for relay in args.relay or []:
        cli_args.extend(["--relay", relay])
    for stun in args.tcp_stun or []:
        cli_args.extend(["--tcp-stun", stun])
    if args.stderr_trace:
        cli_args.append("--stderr-trace")
    out_dir = Path(args.out) if args.out else ARTIFACTS / "runs" / f"netlab-probe-{time.time_ns()}-{os.getpid()}"
    with ExitStack() as active:
        if args.out:
            out_dir.mkdir(parents=True, exist_ok=True)
        else:
            create_artifact_directory(out_dir, active)
            prune_runs(store=ARTIFACTS, keep_runs=3)
        print(f"[probe] hosts={hosts} suite={args.suite} timeout={args.timeout}s out={out_dir}", flush=True)
        with ThreadPoolExecutor(max_workers=len(hosts) or 1) as ex:
            futs = [ex.submit(run_oneshot_cli, h, cli_args, max(45, args.timeout * 10)) for h in hosts]
            results = [f.result() for f in futs]
        for res in results:
            hdir = out_dir / res["host"]
            hdir.mkdir(parents=True, exist_ok=True)
            (hdir / "stdout.log").write_text(res["stdout"], encoding="utf-8")
            (hdir / "stderr.log").write_text(res["stderr"], encoding="utf-8")
            print(f"\n=== PROBE {res['host']} (rc={res['rc']}) ===")
            print(res["stdout"].rstrip())
            if res["stderr"].strip():
                print(f"--- {res['host']} stderr ---")
                print(res["stderr"].rstrip())
    return 0


def cmd_netcheck(args: argparse.Namespace) -> int:
    hosts = [h.strip() for h in args.hosts.split(",") if h.strip()]
    cli_args = ["netcheck", "--timeout", str(args.timeout)]
    for relay in args.relay or []:
        cli_args.extend(["--relay", relay])
    with ThreadPoolExecutor(max_workers=len(hosts) or 1) as ex:
        futs = [ex.submit(run_oneshot_cli, h, cli_args, max(30, args.timeout * 6)) for h in hosts]
        results = [f.result() for f in futs]
    for res in results:
        print(f"\n=== NETCHECK {res['host']} (rc={res['rc']}) ===")
        print(res["stdout"].rstrip())
        if res["stderr"].strip():
            print(f"--- {res['host']} stderr ---")
            print(res["stderr"].rstrip())
    return 0


def cmd_stop(args: argparse.Namespace) -> int:
    hosts = [h.strip() for h in args.hosts.split(",") if h.strip()]
    for h in hosts:
        print("[stop]", stop_host(h))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_build = sub.add_parser("build")
    p_build.add_argument("--target", choices=["windows", "linux", "both"], default="both")
    p_build.add_argument("--release", action="store_true")
    p_build.add_argument("--no-strip", action="store_true")

    p_dep = sub.add_parser("deploy")
    p_dep.add_argument("--hosts", default="main-wsl,laptop,u22sz-ts")
    p_dep.add_argument("--build", action="store_true")
    p_dep.add_argument("--release", action="store_true")
    p_dep.add_argument("--no-strip", action="store_true")

    p_boot = sub.add_parser("bootstrap")
    p_boot.add_argument("--genesis", default="laptop")
    p_boot.add_argument("--peers", default="u22sz-ts,main-wsl")
    p_boot.add_argument("--reset", action="store_true")
    p_boot.add_argument("--https-observe", action="append", default=[])
    p_boot.add_argument("--policy-relay", action="append", default=[])

    p_cap = sub.add_parser("capture")
    p_cap.add_argument("--hosts", default="laptop,u22sz-ts,main-wsl")
    p_cap.add_argument("--mode", default="full", choices=["full", "v4", "v6", "udp-v4", "udp-v6", "tcp-v4", "tcp-v6"])
    p_cap.add_argument("--passive", action="store_true")
    p_cap.add_argument("--concurrency", type=int, default=None)
    p_cap.add_argument("--ping-peer", default=None)
    p_cap.add_argument("--duration", type=int, default=45)
    p_cap.add_argument("--interval", type=int, default=3)
    p_cap.add_argument("--ping-interval", type=int, default=5)
    p_cap.add_argument("--netcheck-interval", type=int, default=30)
    p_cap.add_argument("--no-ping", action="store_true")
    p_cap.add_argument("--no-lan", action="store_true")
    p_cap.add_argument("--no-member-relay", action="store_true")
    p_cap.add_argument("--public-only", action="store_true")
    p_cap.add_argument("--prefer", choices=["quality", "direct", "relay"], default=None)
    p_cap.add_argument("--relay", action="append", default=[])
    p_cap.add_argument("--tcp-stun", action="append", default=[])
    p_cap.add_argument("--filter", default=None)
    p_cap.add_argument("--out", default=None)

    p_probe = sub.add_parser("probe")
    p_probe.add_argument("--hosts", default="laptop,u22sz-ts,main-wsl")
    p_probe.add_argument("--suite", default="all", choices=["all", "ifaces", "relay", "udp-qad", "udp-stun", "tcp-stun"])
    p_probe.add_argument("--timeout", type=int, default=10)
    p_probe.add_argument("--relay", action="append", default=[])
    p_probe.add_argument("--tcp-stun", action="append", default=[])
    p_probe.add_argument("--stderr-trace", action="store_true")
    p_probe.add_argument("--out", default=None)

    p_nc = sub.add_parser("netcheck")
    p_nc.add_argument("--hosts", default="laptop,u22sz-ts,main-wsl")
    p_nc.add_argument("--timeout", type=int, default=10)
    p_nc.add_argument("--relay", action="append", default=[])

    p_stop = sub.add_parser("stop")
    p_stop.add_argument("--hosts", default="main-wsl,laptop,u22sz-ts")

    args = parser.parse_args()
    if args.cmd == "build":
        if args.target in ("windows", "both"):
            build_binary("windows", args.release, not args.no_strip)
        if args.target in ("linux", "both"):
            build_binary("linux", args.release, not args.no_strip)
        return 0
    if args.cmd == "deploy":
        return cmd_deploy(args)
    if args.cmd == "bootstrap":
        return cmd_bootstrap(args)
    if args.cmd == "capture":
        return cmd_capture(args)
    if args.cmd == "probe":
        return cmd_probe(args)
    if args.cmd == "netcheck":
        return cmd_netcheck(args)
    if args.cmd == "stop":
        return cmd_stop(args)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
