---
name: windows-nsh-ops
description: >-
  Deploy, launch in interactive Console Session 1, stop, inspect logs, and run
  UI/COM verification against MioCube-Onboarding.exe on local WSL Windows
  (`main`) and remote SSH Windows hosts (`laptop`, `u22sz`). Activate whenever
  testing, deploying, or debugging Windows NSH collaboration, clipboard,
  desktop input, file transfer, or desktop streaming on real machines.
---

# Windows NSH Dual-Machine Operations & Verification

Never hand-write ad-hoc deployment or Session-1 Task Scheduler wrappers in `/tmp`.
Use the repository's unified CLI [nsh_windows_ops.py](../../../scripts/nsh_windows_ops.py),
which handles both the local WSL2 Windows host (`main` via `/mnt/c`) and remote
SSH hosts (`laptop`, `u22sz`) with prefix-matchable command shapes.

## Standard Commands

1. **Build binary (sandbox-safe, no Docker)**:
   ```sh
   # Daily functional iteration / E2E debugging (fast incremental; third-party deps are -O2):
   rtk proxy python3 scripts/build_nsh_windows.py --debug
   # Throughput / FPS performance benchmarks or final acceptance only:
   rtk proxy python3 scripts/build_nsh_windows.py --release
   ```
   If `media-runtime/` DLLs have not been staged yet, `nsh_windows_ops.py deploy`
   automatically invokes [build_windows_media_backend.py](../../../scripts/build_windows_media_backend.py)
   into `.artifacts/tools/windows-media-runtime/`.

2. **Host/profile pairs (`.artifacts/tools/windows-pairs.json`, gitignored)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py pair list
   rtk proxy python3 scripts/nsh_windows_ops.py pair set main-laptop \
     --host-spec 'main=C:\Users\stati\AppData\Local\Temp\miocube-manual-profile-ca5b37736b78' \
     --host-spec 'laptop=C:\Users\stati\AppData\Local\Temp\miocube-manual-profile-ca5b37736b78'
   ```
   All multi-host subcommands (`status`, `deploy`, `start`, `stop`, `logs`, `doctor`)
   accept `--pair <name>` to resolve per-host `--data-dir` / `--install-dir` cleanly
   (including heterogeneous usernames such as `laptop` `stati` + `u22sz` `zy`).

3. **Preflight & live status (`BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py status --pair main-laptop
   ```
   Reports `interactiveSessionId`, running `MioCube-Onboarding.exe` PIDs +
   session IDs, deployed binary SHA-256, `media-runtime` DLL count, and
   discovered onboarded `--data-dir` profiles.

4. **Deploy (auto-stripped temp copy) + launch into Console Session 1 (`BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py deploy --pair main-laptop --release --start
   ```
   - `deploy` strips COFF symbols on a temporary staging copy (`llvm-strip --strip-all`,
     shrinking release exe from ~137 MiB to ~89 MiB while keeping full unstripped symbols
     intact under `target/`; pass `--no-strip` to upload verbatim).
   - `deploy` stops running `MioCube-Onboarding.exe` inside the install directory before
     copying the binary and all 5 `media-runtime/*.dll` files, verifies SHA-256 on target,
     and when `--start` is set launches both hosts into Console Session 1 in parallel.

5. **Dual-machine health check (`doctor`, `BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py doctor --pair main-laptop --wait-direct 15
   ```
   Verifies on all hosts in the pair: single Session-1 PID alive, identical binary
   SHA-256, all 5 media DLLs present, 0 new `panic-*.log` since launch, and active
   `link-*-<pid>.log` converged to a `direct` path (`exit 0` when healthy).

6. **Inspect `link-*.log` / `panic-*.log` (`BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py logs --pair main-laptop --tail 50
   rtk proxy python3 scripts/nsh_windows_ops.py logs --pair main-laptop --event link-throughput --tail 20
   rtk proxy python3 scripts/nsh_windows_ops.py logs --pair main-laptop --kind panic
   ```
   When `--data-dir` / `--pair` is omitted, `logs` inspects the running
   `MioCube-Onboarding.exe` command line first to follow the active profile.
   Key structured events in `link-*.log`: `member-path`,
   `link-throughput`, `clipboard_file_failure`, `desktop_input_perf_tx` / `rx`.

7. **Inspect, click, or screenshot the live Session-1 UI (`BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py ui dump --host main
   rtk proxy python3 scripts/nsh_windows_ops.py ui click --host main --text "链路信息"
   rtk proxy python3 scripts/nsh_windows_ops.py ui click --host main --text "Ping" --after "LAPTOP"
   rtk proxy python3 scripts/nsh_windows_ops.py ui screenshot --host main --out .artifacts/runs/main.png
   ```
   Uses `TreeWalker::RawViewWalker` + `InvokePattern`/`SelectionItemPattern` inside
   interactive Console `Session 1` with `-Sta` and UTF-8 BOM. Use `--after <anchor>`
   to disambiguate per-peer buttons when multiple devices are listed.

8. **Run reusable dual-machine E2E feature debugging scenarios (`BypassSandbox: true`)**:
   ```sh
   # Daily fast smoke across all 5 scenarios (~27s: 2 MiB + 2.0s link probe, skips screenshots):
   rtk proxy python3 scripts/nsh_windows_e2e.py --pair main-laptop --scenario all --smoke
   # Single-scenario iteration (~8-10s):
   rtk proxy python3 scripts/nsh_windows_e2e.py --pair main-laptop --scenario stream
   # Full evidence run with 16 MiB paste + screenshots (~35s; add --link-modes / --stream-host both / --stream-codecs / --stream-fullscreen for release sweeps):
   rtk proxy python3 scripts/nsh_windows_e2e.py --pair main-laptop --scenario all --file-mb 16 --screenshots
   # Single-feature iteration (optionally chained with --deploy --debug/--release, --restart, or --reverse):
   rtk proxy python3 scripts/nsh_windows_e2e.py --pair main-laptop --deploy --debug --scenario clipboard --file-mb 16
   ```
   Supported `--scenario` values: `link`, `clipboard`, `files`, `input`, `stream`,
   `core` (`link,clipboard,files,input`), `all` (`core + stream`), or comma-separated
   subsets. Useful speed knobs: `--smoke` (sets 2 MiB + `--link-seconds 2.0` + no
   screenshots) and `--link-seconds <float>` (default `5.0`):
   - `link`: Ping + continuous throughput probes across `--link-modes` (default
     `channel-1`; valid: `channel-1`, `channel-4`, `raw-tcp-1`, `raw-tcp-4`).
   - `clipboard`: plain text, lossless 4x4 RGBA PNG, `HTML Format` (`CF_HTML`),
     zero-spool COM virtual file paste (`--file-mb`), and peer revocation
     (`禁止 <peer>` stop-leak check + clean `允许 <peer>` restore).
   - `files`: `--share` multi-file + nested empty subdir SHA-256 & UI action check
     (`打开文件夹` / `打开所在目录`), plus duplicate-name collision safety
     (`name.txt` -> `name (2).txt`, `打开文件` / `打开所在目录`).
   - `input`: bidirectional visibility, one-click force-reclaim control
     (`一键强制释放／归还键鼠`), layout save sync (`编辑屏幕摆放` -> `保存布局`),
     and sanitized diagnostic summary (`0` secret leaks).
   - `stream`: host display wake (`SetThreadExecutionState` + 1px relative move),
     per-codec hardware encode/decode checks via `--stream-codecs` (default `h264`;
     valid: `h264,hevc,av1`), optional `--stream-fullscreen` (`F11` fullscreen +
     `Ctrl+Alt+~` hotkey + clean windowed restore), `DesktopInput` auto-suspend &
     restore, and `--stream-host {initiator,peer,both}` (`both` exercises NVENC/AMF
     in both directions).
   Results, logs, and screenshots automatically rotate inside
   `.artifacts/runs/win-e2e-*` (keeping 3 newest runs).

9. **Run-scoped Session-1 bridge & SSH multiplexing (zero background daemons)**:
   - `nsh_windows_ops.py` automatically multiplexes SSH via `ControlMaster`
     (`/tmp/miocube-ssh-cm/%C`, `ControlPersist=10m`), keeps one outer persistent
     PowerShell shell per host for the lifetime of a Python run, and attaches a
     single run-scoped Session-1 `-Sta` bridge (`MioCube.OpsRun.<id>`, user-SID
     Named Pipe ACL, `UIAutomation` + `MioWin32Ui` preloaded once).
   - When the E2E or CLI process exits (normal exit or Ctrl+C), the pipe/tunnel
     closes and the Session-1 helper exits immediately — zero leftover background daemons.

10. **Run ad-hoc UIAutomation / Clipboard / OLE COM PowerShell (`BypassSandbox: true`)**:
    ```sh
    rtk proxy python3 scripts/nsh_windows_ops.py exec-ps --host laptop --session1 --sta --script /path/to/probe.ps1
    ```
    Stages scripts with UTF-8 BOM (`utf-8-sig`), runs in `-Sta` apartment inside
    interactive Console `Session 1`, deletes the temporary Scheduled Task
    registration in `finally`, and cleans up staged files.

11. **Clean shutdown**:
    ```sh
    rtk proxy python3 scripts/nsh_windows_ops.py stop --pair main-laptop
    ```

## Hard Windows Invariants (Why Direct SSH Commands Fail)

- **Never launch GUI or UI probes directly over SSH (`Session 0`)**: OpenSSH on
  Windows runs in non-interactive `Session 0`, where clipboard (`OleGetClipboard`),
  DXGI Desktop Duplication, Win32 low-level input hooks, and UIAutomation cannot
  access the user desktop. Always go through `nsh_windows_ops.py start` or
  `exec-ps --session1`.
- **Verify `Session 1` is unlocked (`LogonUI.exe` absent) before Clipboard / Stream / Input E2E**:
  Even with an active `Session 1` user process, an OS lock screen (`LogonUI.exe` running in
  `Session 1`) blocks `OpenClipboard` (`CLIPBRD_E_CANT_OPEN`) and DXGI `DuplicateOutput`
  (`DXGI_ERROR_ACCESS_DENIED`) at the Windows kernel boundary. Preflight candidate hosts
  (`Get-Process LogonUI -ErrorAction SilentlyContinue`); if `main` is locked, run E2E on an
  unlocked `Session 1` pair (e.g. `laptop` + `u22sz`) rather than treating lock-screen denial
  as a product bug.
- **Always keep `-Sta` enabled for Clipboard / OLE `IDataObject`**: MTA PowerShell
  silently fails or returns empty results on `Clipboard::ContainsData`,
  `OleGetClipboard`, and `IStream::CopyTo`.
- **UTF-8 BOM is mandatory for PowerShell 5.1**: Files without BOM are parsed in
  the system ANSI codepage (GBK/CP936), corrupting Chinese UI control names such
  as `链路信息`, `停止测速`, `剪贴板`, `桌面串流`. `exec-ps` writes `utf-8-sig` automatically.
- **Localized Shell Paste**: `Shell.Application` `InvokeVerb('Paste')` is a no-op
  on Chinese Windows 11, and `IDropTarget::Drop` expects drag formats rather than
  clipboard virtual-file offers. Drive programmatic virtual-file paste via
  `OleGetClipboard` -> `IDataObjectAsyncCapability::StartOperation` ->
  `FileGroupDescriptorW` + `FileContents` (`TYMED_ISTREAM`) -> `IStream::CopyTo` ->
  `EndOperation`.
- **UIPI boundary**: Unelevated `MioCube-Onboarding.exe` (`RunLevel=0`) cannot
  inject `SendInput` into elevated Administrator / UAC windows on the controlled
  peer (`DesktopInput` triggers automatic UIPI stall focus release).
