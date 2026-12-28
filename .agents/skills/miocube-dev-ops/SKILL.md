---
name: miocube-dev-ops
description: >-
  Operational runbook for MioCube repository builds, cache maintenance,
  Cartographer tracker commands, Antigravity sandbox boundaries, and
  multi-agent /swarm execution. Activate when coordinating /swarm workers,
  operating Cartographer MIO issues, building cross-platform artifacts, or
  resolving sandbox/cache issues.
---

# MioCube Build, Sandbox, Cartographer & Swarm Runbook

## 1. Prefix-Matchable Repository Entry Points

Always invoke repository Python entry points directly (without `bash -c`, shell
functions, environment-variable prefixes, `$(...)`, or `&&` chains) so
Antigravity's prefix-based **Always Allow** approvals remain valid across calls:

- **Inner-loop check (1–5s, `BypassSandbox: false`)**:
  - `rtk proxy python3 scripts/cargo_cache.py quick`
  - `rtk proxy python3 scripts/cargo_cache.py quick --nsh`
  - `rtk proxy python3 scripts/cargo_cache.py quick --win`
  - `rtk proxy python3 scripts/cargo_cache.py quick --wasm`
- **Batched tests (`BypassSandbox: false`)**:
  - `rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline --lib --test <t1> --test <t2>`
- **Windows NSH & Media builds (`BypassSandbox: false`, no Docker)**:
  - `rtk proxy python3 scripts/build_nsh_windows.py --debug` (or `--release`, `--with-share-shell`)
  - `rtk proxy python3 scripts/build_windows_media_backend.py`
- **Pre-commit full check matrix (`BypassSandbox: false`)**:
  - `rtk proxy python3 scripts/cargo_cache.py gate --with-windows`
- **Layered verification harness (`scripts/verify.py`)**:
  - Manifest & crate DAG invariant (`BypassSandbox: false`): `rtk proxy python3 scripts/verify.py manifest`
  - L1 unit + Node UI tests (`BypassSandbox: true`, socket/DNS tests need host network stack): `rtk proxy python3 scripts/verify.py l1`
  - L2 sharded integration tests (`BypassSandbox: true`): `rtk proxy python3 scripts/verify.py l2 --jobs 6`
  - L3 browser/NAT/MQTT lab suites (`BypassSandbox: true`): `rtk proxy python3 scripts/verify.py l3`
- **Cache inspection & pruning (`BypassSandbox: false`)**:
  - `rtk proxy python3 scripts/cargo_cache.py inspect`
  - `rtk proxy python3 scripts/cargo_cache.py prune`
- **Cartographer issue tracker (`BypassSandbox: true`, team `MIO`)**:
  - `rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue get MIO-33`
  - `rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue timeline MIO-33`
  - See `docs/agents/issue-tracker.md` and global `cartographer-ops` skill (`archive/plane-miopunch-export/` holds read-only historical Plane `MIOPUNCH-*` tickets).
- **Windows dual-machine ops (`BypassSandbox: true`)**:
  - See the `windows-nsh-ops` skill (`rtk proxy python3 scripts/nsh_windows_ops.py ...`).
- **Linux netns / NAT / portmap topology labs**:
  - Located under `scripts/labs/` (referenced by `#[ignore]` integration tests).

## 2. Antigravity Sandbox & `/swarm` Role Division

- **Standard Sandbox (`BypassSandbox: false`)** has full read/write access to workspace
  source files, `target/`, `.artifacts/`, and `/tmp`, including Linux `mold` and
  host Windows `mingw-w64 + lld` compilation. However, `.git/` is read-only inside
  the sandbox and LAN/external network access is disabled.
- **Background `/swarm` workers & subagents cannot prompt for `BypassSandbox: true`**:
  - Workers MUST stay 100% in `BypassSandbox: false`: research, code edits,
    `cargo_cache.py` / `build_nsh_windows.py` builds & unit tests, and read-only
    `rtk git status` / `rtk git diff`.
  - **Multi-worker `workspace: "inherit"` parallel fix waves**: assign each worker a
    **strictly disjoint file whitelist** and explicitly forbid `cargo` / `cargo_cache.py` /
    `verify.py` inside worker briefs so concurrent workers never contend on the Cargo
    `target/` lock. Harvest and `swarm(action="kill")` each worker upon completion, then
    run one unified `cargo_cache.py` / `verify.py` build-and-test pass from the coordinator.
  - The **Coordinator (main thread)** exclusively executes `BypassSandbox: true`
    steps: `rtk git add` / `rtk git commit`, `cartographer-ops.sh` issue/comment updates,
    `scripts/verify.py l1|l2|l3`, and `scripts/nsh_windows_ops.py` real-machine verification.

## 3. Anti-Loop & Two-Axis Review Cadence

- **Never alternate `cargo` across diverging worktrees** sharing `target/`:
  `cargo_cache.py` and `build_nsh_windows.py` now refuse to run inside linked
  git worktrees by default (override only with `--allow-worktree-build`).
  Parallelize read-only scouting, no-Cargo code drafting, and read-only reviews;
  run Cargo compilation/tests on the primary checkout per wave.
- **Failure diagnostics**: non-zero `cargo_cache.py` and `build_nsh_windows.py`
  runs automatically print the compiler/test failure tail to stderr alongside
  the receipt JSON path—no extra log-read turn needed for routine compile errors.
- **Two-axis `/code-review`**: spawn two fresh-context read-only reviewers in
  parallel (`Standards` + `Spec`) only after local checks/tests pass. Aggregate
  all valid findings from both axes into **one consolidated batch fix** rather
  than fixing one item per review round.
- **`vendor/` thin-hook baseline**: upstream crates.io snapshots live on the local
  `vendor-upstream` orphan branch; audit patches with `rtk git diff vendor-upstream -- vendor/<crate>`
  and keep [vendor/PATCH_LEDGER.md](../../../vendor/PATCH_LEDGER.md) synchronized whenever hooks change.
