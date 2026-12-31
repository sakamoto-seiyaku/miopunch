# MioCube Coding Standards

This document defines MioCube's repository-specific engineering standards. During `/code-review`, the **Standards** axis applies these rules above the generic smell baseline; where a rule here states an explicit MioCube invariant, it overrides generic heuristics.

## 1. Naming & Domain Terminology

- **Product vs. technical identifiers:** Use **MioCube** in user-facing interfaces and documentation. Use `miocube` for crate names, binaries, CLI commands, protocols, and code identifiers. Retain the legacy name only in archived Plane issue keys (`MIOPUNCH-*`) and historical paths such as `/home/js/Git/miopunch`.
- **Canonical glossary language:** Use the exact terms defined in [GLOSSARY.md](GLOSSARY.md) across code symbols, user-visible copy, error messages, tests, and docs. Never introduce synonyms listed under `_Avoid_` in the glossary (for example, do not conflate `Operator` with `Admin`, `Node identity` with `Display name` / IP, or `Desktop stream session` with `Business channel` / `Cross-screen input`).
- **No leaked internal jargon in daily UI:** End-user text in the Daily lens must stay in plain product terms (see Section 4).

## 2. Deep Modules, Seams & Test Boundaries

Align module design and testing with deep-module and behavior-first discipline:

- **Prefer deep modules over pass-through wrappers:** Hide transport coordination, multipath state machines, ACL evaluation, and OS-specific host plumbing behind small, cohesive interfaces with explicit invariants. Avoid shallow wrappers that mirror internal data structures or only forward calls without encapsulating complexity.
- **Earn every seam:** Introduce a trait, adapter, or indirection seam only when at least two concrete adapters exist (for example, native vs. browser, or real OS host vs. deterministic test fake). Inject dependencies rather than constructing hidden global singletons; prefer returning typed results over implicit side effects.
- **Test behavior at module interfaces and real user entry points:** Verify observable behavior through public module interfaces and minimal real entry points (UI snapshot/host, LocalAPI/CLI, real transport/service paths) rather than pinning private helper mechanics.
- **Never weaken acceptance assertions:** Do not relax, bypass, or delete existing acceptance assertions or regression guards to make a failing check pass. Fix the product defect, or—when a requirement intentionally changed—update the owning ADR in [docs/adr/README.md](docs/adr/README.md) or Cartographer spec (`MIO-*`) in the same change.

## 3. Rust Engineering, Async & Concurrency Discipline

- **No blind `.unwrap()` / `.expect()` on production paths:** Production code in background services, desktop/mobile hosts, protocol loops, and callbacks must not panic on untrusted input, transient I/O errors, or platform-state races. Return structured `Result` errors (using `thiserror`) or perform bounded fallback/degradation. Reserve `.unwrap()` / `.expect()` for tests or locally proven compile-time invariants accompanied by an explicit reason.
- **Never hold `std::sync` locks across `.await`:** Do not hold a `std::sync::MutexGuard` or `RwLockGuard` across any `.await` point. Keep critical sections minimal: clone or extract the needed snapshot, drop the guard, then perform async I/O or channel operations.
- **Bounded queues and explicit backpressure:** Every cross-node channel, remote-input queue, and relay/forwarding buffer must be explicitly bounded and propagate backpressure. Do not use `unbounded_channel` to buffer untrusted or remote-driven traffic.
- **Member session & transport invariants:**
  - Preserve the single `read_datagram` dispatch loop per member session, symmetric same-path `PATH_ACK`, and path-qualification/exclusion rules before sending business traffic.
  - Keep modifications under `vendor/*` minimal and isolated behind thin hooks; any `vendor/*` change must update the corresponding `UPSTREAM.md` / `PATCH_NOTES*.md` and [vendor/PATCH_LEDGER.md](vendor/PATCH_LEDGER.md) with its guarding regression test.
- **Platform `cfg` isolation & FFI safety:**
  - Isolate OS-specific code cleanly behind target `cfg` gates (Windows Win32/Service/Session 1, Android JNI/VpnService, Linux/macOS, browser `wasm32`) so platform-only crates never leak into unrelated target graphs (for example, keep SQLite out of `wasm32`).
  - Guard every C/FFI, Windows COM/Win32, and Android JNI callback boundary with `catch_unwind` (profiles keep `panic = "unwind"`); never unwind across FFI. Manage GDI, D3D11, Win32 handles, and raw file descriptors exclusively through RAII wrappers.

## 4. NSH UI v4, Theme & Information Layering

- **Theme tokens only—no hardcoded light colors:** Inside `platform/nsh-onboarding`, never add hardcoded light-mode color literals or call `UiPalette::light()` directly in views or components. Always resolve colors from the active `ui.palette()` / `ThemeConfig` (`platform/nsh-onboarding/src/theme_v4.rs`), respecting `AppearanceMode` (`System` / `Light` / `Dark`), `AccentPreset`, and `PlatformSkin` (`FluentWin11`, `Material3Android`, `AppleDesktop`).
- **Maintain dual-feature compilation:** Any change in `platform/nsh-onboarding` must compile cleanly under both the default `host-runtime` feature and `--no-default-features` (pure UI snapshot/layout test mode).
- **Daily lens jargon ban:** The Daily lens (`daily_lens_v4.rs` / `daily_sheets_v4.rs`) must never surface raw protocol jargon (`netcheck`, `QAD`, `DERP`, `PLPMTU`, `ICE`, `QUIC`, raw relay URLs, or low-level probe counters). Sink technical diagnostics into L2 **技术参数** or the Dev / Mesh lenses (`dev_lens_v4.rs`, `mesh_lens_v4.rs`).
- **Put new UI work in v4 modules:** Build new shells, views, and sheets in `*_v4.rs` modules; do not expand legacy `*_v3.rs` pages (see [Codebase Map](docs/agents/codebase-map.md)).
- **Enforce UI v4 design laws across every lens:** All lenses (Daily, Dev, Mesh, Settings, Day-0) must uphold [ADR-0022](docs/adr/0022-native-shell-ux.md) and `.agents/skills/miocube-ui-design/SKILL.md`—visual restraint without explanatory text walls or CRUD admin-table bloat, progressive disclosure into native secondary containers, and silent healthy states (no always-on telemetry clutter).
- **Strict outbound/inbound separation & zero duplication:** Never mix outbound peer controls with inbound host-access switches in the same flat list, never duplicate the same control or permission switches within one viewport, and never add decorative or redundant buttons (e.g., extra `[看桌面]`, shields on cards, or `恢复默认` on 2-row controls).
- **Preserve interaction logic during platform localization:** Never silently alter interaction flow, entry ownership, or business capability when refining `FluentWin11`, `Material3Android`, or `AppleDesktop` skins, and never regress one platform's native chrome back into another platform's idioms (e.g., turning Win11 inline SplitView/full-page Settings into Apple sheets, or Android M3 Expressive cards/48dp targets into iOS layouts).
- **Human-readable, accurate product copy:** Reject both verbose microcopy walls and cryptic/misattributed labels (never invent ambiguous shorthand or mislabel third-party services as official; keep scope wording accurate across all MioCube capabilities).

## 5. Security, Access Control & Privacy Invariants

- **Network-key pre-filtering & restricted admission:** Public inbound endpoints must enforce network-key pre-filtering and restricted handshake admission. Never expose business stream handles or accept TLS 0-RTT / early-data business payloads before admission succeeds; enforce 256-bit TLS 1.3 traffic cipher suites on protected links.
- **ACL & immediate revocation:** Formal member services follow subtractive ACL (`members: true` when the service master switch is enabled, with explicit `denied` taking precedence); time-limited guests remain strictly Default Deny. Revocation, network departure, or session switching must immediately sever active flows and invalidate active stream leases.
- **Zeroize secrets and protect credentials:** Wrap genesis root private keys, recovery passphrases, admission secrets, and relay `auth_token` values in `zeroize` / `Zeroizing`. Never emit secrets into logs, diagnostic bundles, public invitations, or plaintext `RelayUrl` strings.
- **Local IPC permission checks:**
  - Windows named pipes must enforce explicit non-inheriting DACL permissions matching the `ReadOnly` / `Operator` / `Admin` contract.
  - Unix/Linux local API sockets must enforce per-request kernel peer-UID checks and directory pinning via `PinnedDirectory` (`src/unix_local_api.rs`) to prevent symlink swaps and directory-permission bypasses.
- **Mandatory diagnostic redaction:** All exported logs, checkup reports, and diagnostic text must pass through redaction (such as `sanitize_diagnostic_text`), stripping keys, recovery codes, invitations, admission secrets, `auth_token`, and exact public IP/port pairs.

## 6. Build, Cache & Verification Gate

- Never invoke raw `cargo` or `rtk test`, never write ad-hoc build/deploy scripts under `/tmp`, and never alternate `cargo` builds across multiple worktrees sharing `target/`.
- Route all inner-loop checks, parallel tests, Windows/Android/Linux/WASM builds, and pre-commit gates through `scripts/cargo_cache.py` and the repository build scripts documented in [Build and Cache Rules](docs/agents/build-cache.md) and [AGENTS.md](AGENTS.md).
- Keep repository Markdown free of broken relative links, `.artifacts/` or `/tmp/` links, and hardcoded LAN tracker URLs (reference Cartographer items as `MIO-NNN` and archived historical Plane items as `MIOPUNCH-NNN`).
