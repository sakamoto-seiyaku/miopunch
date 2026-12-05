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
   rtk proxy python3 scripts/build_nsh_windows.py --release
   # Or faster debug build during iteration:
   rtk proxy python3 scripts/build_nsh_windows.py --debug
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

7. **Run UIAutomation / Clipboard / OLE COM PowerShell (`BypassSandbox: true`)**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py exec-ps --host laptop --session1 --sta --script /path/to/probe.ps1
   ```
   Stages scripts with UTF-8 BOM (`utf-8-sig`), runs in `-Sta` apartment inside
   interactive Console `Session 1`, deletes the temporary Scheduled Task
   registration in `finally`, and cleans up staged files.

8. **Clean shutdown**:
   ```sh
   rtk proxy python3 scripts/nsh_windows_ops.py stop --pair main-laptop
   ```

## Hard Windows Invariants (Why Direct SSH Commands Fail)

- **Never launch GUI or UI probes directly over SSH (`Session 0`)**: OpenSSH on
  Windows runs in non-interactive `Session 0`, where clipboard (`OleGetClipboard`),
  DXGI Desktop Duplication, Win32 low-level input hooks, and UIAutomation cannot
  access the user desktop. Always go through `nsh_windows_ops.py start` or
  `exec-ps --session1`.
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
