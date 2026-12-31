# MioCube Codebase Map

High-signal navigation map of the repository for agents and reviewers. For domain vocabulary start from [GLOSSARY.md](../../GLOSSARY.md); for irreversible architectural decisions see [docs/adr/README.md](../adr/README.md); for mandatory engineering rules see [CODING_STANDARDS.md](../../CODING_STANDARDS.md).

## 1. Top-Level Workspace Layout

| Path | Workspace / Role | Responsibility |
| --- | --- | --- |
| `src/` | Root package `miocube-native` ([Cargo.toml](../../Cargo.toml)) | Native Rust runtime, identity/admission/recovery, p2panda management sync, member transport & multipath/relay coordination, LocalAPI (`local_api/`, `unix_local_api.rs`, `windows_service/`), and all application services (files, clipboard, notifications, input, stream, forwarding, virtual network, web, terminal). |
| `crates/*` | Main workspace members | Shared pure types, OS-agnostic protocol core, CLI/daemon binary, mDNS discovery, and Windows Share IPC. |
| `browser-probe/` | Main workspace member (`miocube-browser`) | Browser WASM node SDK (`cdylib` + `rlib`), IndexedDB/OPFS/WebRTC JS bridges, and `browser_executor` queue probe. |
| `platform/windows-media/` | Main workspace member (`miocube-windows-media`) | Windows DXGI desktop capture and same-process FFmpeg hardware encode/decode bridge (AMD AMF, NVIDIA NVENC, Intel QSV, D3D11 decode; zero software fallback). See [README.md](../../platform/windows-media/README.md). |
| `tools/native/` | Main workspace member (`miocube-native-tools`) | Auxiliary binaries (`browser-probe-native`, `miocube-client`, `miocube-windows-stream`, `miocube-netlab`), excluded from default root package test selection. |
| `platform/nsh-onboarding/` | **Independent workspace** (`miocube-onboarding`) | Unified cross-platform NSH v0.6.1 UI v4 client host (`MioCube-Onboarding`) covering Windows, Linux (`linux-gui`), Browser (`web-host`), and Android (`platform/nsh-onboarding/android/` + `android-tests/`). Note: legacy empty `platform/android/` has been removed. |
| `platform/windows-share-shell/` | **Independent workspace** (`miocube-share-shell`) | Windows Explorer right-click share COM shell extension (`cdylib`). |
| `platform/linux/` & `platform/browser/` | Platform host runbooks & static web entry | Linux daemon/systemd/package guide ([platform/linux/README.md](../../platform/linux/README.md)) and self-hosted browser/PWA delivery guide ([platform/browser/README.md](../../platform/browser/README.md)). |
| `packaging/` | Distribution packaging | `packaging/windows/` (NSIS installer & Windows service wrapper), `packaging/linux/` (`.deb` / `.tar.gz`), `packaging/systemd/` (system & user units). |
| `vendor/` | `[patch.crates-io]` forks (11 crates) | 10 workspace vendored transport/sync crates + frozen `js-sys`. See [vendor/PATCH_LEDGER.md](../../vendor/PATCH_LEDGER.md). |
| `assets/icons/` | Single-source brand icons | 14 filter-free SVGs (`F2` light / `D3` dark / `M2` mono) + `tokens.json`. See [assets/icons/README.md](../../assets/icons/README.md). |
| `scripts/` | Build, cache, ops & verification drivers | Unified Cargo cache, cross-platform builds, Windows/Linux/Android ops, icon pipeline, legacy Plane wrapper, and docs checks. |
| `docs/` & `archive/` | Living docs vs. historical archive | Active ADRs, research, evidence summaries, and agent guides under `docs/`; superseded/historical records (including retired static specs) under [archive/README.md](../../archive/README.md). |

## 2. Main Workspace Crates (`crates/*`)

- `crates/miocube-types`: Pure data models and IPC/protocol types (`access`, `address`, `clipboard`, `desktop_input`, `desktop_stream`, `device`, `files`, `host_ipc`, `identity`, `links`, `profile_key`, `virtual_network`). No async runtime or transport dependencies; shared by native, CLI, WASM, and NSH hosts.
- `crates/miocube-core`: Platform-agnostic core protocol logic shared between `miocube-native` and `miocube-browser`—admission proofs & rotation, management authority & records, recovery cards, reliable business channels, path selection & maintenance policies, subtractive service ACL (`service_policy`), shared member relay, virtual network wire/routing core, desktop stream wire protocol, and WebRTC probe helpers.
- `crates/miocube-cli`: Cross-platform `miocube` binary (CLI + foreground daemon + Windows installer helper). Talks to LocalAPI over Unix domain socket or Windows named pipe.
- `crates/miocube-mdns`: Workspace leaf crate internalized from the retired `vendor/iroh-mdns-address-lookup` fork for LAN mDNS discovery.
- `crates/miocube-share-ipc`: Named-pipe IPC framing shared between `platform/windows-share-shell` and `platform/nsh-onboarding`.

## 3. Vendored Dependencies (`vendor/*`)

MioCube maintains **11** local `[patch.crates-io]` crates (10 included in main workspace `members`, plus frozen `js-sys`):

| Crate | Upstream Base | Role & Boundary |
| --- | --- | --- |
| `iroh` | `1.6.0` | Restricted admission endpoints, fused member sessions, multipath selection, QAD/STUN observation, physical-NIC bypass, and per-route relay backpressure (`vendor/iroh/UPSTREAM.md`). |
| `iroh-relay` | `1.6.0` | Relay v3 client/server with BBRv3 QAD config, `ObservationDialAddresses`, registration barrier, and dial IP filter (`vendor/iroh-relay/PATCH_NOTES.md`). |
| `noq-proto` & `noq` | `1.6.0` | QUIC multipath same-path `PATH_ACK`, `StreamAffinity`, member credit, tag-purgeable VN datagrams, and sub-base PLPMTU anti-collapse (`vendor/noq-proto/PATCH_NOTES.md`, `vendor/noq/PATCH_NOTES.md`). |
| `netwatch` | `0.20.3` | Address scope classification (`PrivateLan`/`Public`/`Overlay`), multi-VPN egress routing, physical-NIC interface binding, and Android interface snapshots (`vendor/netwatch/PATCH_NOTES.md`). |
| `portmapper` | `0.20.3` | `PCP → NAT-PMP → UPnP` priority order, live config hot-switch, and strict WAN IPv4 validation (`vendor/portmapper/PATCH_NOTES.md`). |
| `swarm-discovery` | `0.6.6` | Hot interface add/remove, loopback filtering, peer deduplication, and IPv6 `ENOBUFS` eviction (`vendor/swarm-discovery/PATCH_NOTES.md`). |
| `p2panda-auth` | `0.8.2` | Shared `Arc` HAMT member snapshots and causal pre-state checked validation (`vendor/p2panda-auth/PATCH_NOTES.md`). |
| `p2panda-net` | `0.8.2` | `EndpointAccess::{Ordinary, Restricted}`, shared `AddressBook` SQLite store, synchronized `SyncHandle::close`, and `miocube-mdns` bridge (`vendor/p2panda-net/PATCH_NOTES.md`). |
| `p2panda-sync` | `0.8.2` | `native-sqlite` WASM isolation and bidirectional `PendingSend` / rendezvous deadlock fixes (`vendor/p2panda-sync/PATCH_NOTES.md`). |
| `js-sys` | `0.3.106` (frozen) | Browser microtask executor (`10 ms` work budget bound to `wasm-bindgen 0.2.129`) and TypedArray/Promise fixes (`vendor/js-sys/UPSTREAM.md`). |

All patch deltas, thin-hook targets, and guarding tests are tracked in [vendor/PATCH_LEDGER.md](../../vendor/PATCH_LEDGER.md).

## 4. NSH UI v4 vs. `*_v3.rs` Navigation (`platform/nsh-onboarding/src/`)

Entry point: `lib.rs` (APP_ID `org.miocube.onboarding`) and `main.rs` (`host-runtime` desktop entry). Always keep both default `host-runtime` and `--no-default-features` (pure UI snapshot tests) compilable.

### Active UI v4 Modules

- **Theme & design tokens:** `theme_v4.rs` (`AppearanceMode`, `AccentPreset`, `PlatformSkin::{FluentWin11, Material3Android, AppleDesktop}`, `ThemeConfig`), `ui_kit.rs` (`UiPalette`, shared primitives), `ui_icons.rs`, `ui_preferences.rs`.
- **Platform shells & settings:**
  - Windows 11 Fluent 2: `shell_win11_v4.rs`, `inspector_win11_v4.rs`, `settings_win11_v4.rs`.
  - Android 16 Material 3 Expressive: `shell_android_v4.rs`, `sheet_android_v4.rs`, `settings_android_v4.rs` (Android Kotlin/Java/Gradle project lives under `platform/nsh-onboarding/android/`).
  - Cross-platform / Apple Desktop overlays & settings: `settings_sheet_v4.rs`, `shell_overlays_v4.rs`.
- **Three lenses:**
  - Daily lens: `daily_lens_v4.rs`, `daily_sheets_v4.rs` (zero protocol jargon).
  - Dev lens: `dev_lens_v4.rs` (forwarding, web preview, remote terminal, technical views).
  - Mesh lens: `mesh_lens_v4.rs` (virtual network, L1/L3 routes, relay/path visibility).
- **Causal connection checkup:** `diag_slots.rs` (causal DAG `N0..N3` + orthogonal `N4`, fact-over-probe, persistent dismiss) and `diagnostics.rs` (`sanitize_diagnostic_text`).
- **Host runtime & platform bridges:** `node/` (`runtime.rs`, `command_loop.rs`, `backend.rs`, `backend/{service_ipc,standalone_api,file_selection}.rs`, `linux_companion.rs`, `web_backend.rs`), `android_bridge/` (`jni.rs`, `downloads.rs`, `lease.rs`, `notifications.rs`), `android_stream_{host,viewer}.rs`, `desktop_stream/`, `desktop_input.rs`, `clipboard.rs`, `windows_share.rs`, `web_host.rs`, `launch.rs`, `links.rs`, `shares.rs`, `file_picker.rs`, `terminal_launch.rs`.

### Status of `*_v3.rs` Modules

- **Still actively mounted by v4:**
  - `onboarding_v3.rs` — first-run create/join flows and QR pairing dialogs.
  - `notifications_v3.rs` — cross-device notification drawer state and feed presentation.
  - `recovery_v3.rs` — recovery-card export and explicit acknowledgement flows (reused by Android/web settings).
- **Shared state-derivation helpers only:**
  - `devices_v3.rs` — pure helper functions (such as `device_connection`, `host_ready`, `device_name`, `inbound_decision`) still called by `inspector_win11_v4.rs`, `dev_lens_v4.rs`, `diag_slots.rs`, and `settings_android_v4.rs`.
- **Legacy views kept only for existing tests / incremental cleanup:**
  - `cross_v3.rs`, `device_detail_v3.rs`, `device_services_v3.rs`, `network_v3.rs`, `settings_v3.rs` — retained for a few shared helper functions and legacy regression coverage in `ui_refresh_tests.rs`. **Do not add new UI features or pages to `*_v3.rs`**; land all new UI work in `*_v4.rs`.

## 5. Key Scripts (`scripts/`)

| Script | Purpose |
| --- | --- |
| `scripts/cargo_cache.py` | Single cache-leased entry point for `quick`, `fast-test`, `cross-check`, `run`, `gate`, `inspect`, `prune`, `cleanup-incremental`. |
| `scripts/build_nsh_windows.py` | Host mingw-w64 + lld Windows build for `MioCube-Onboarding.exe` & `miocube.exe` (`--check`, `--debug`, `--fast-release`, `--release`). |
| `scripts/build_windows_installer.py` | Builds the Windows NSIS installer and service bundle from `packaging/windows/`. |
| `scripts/build_nsh_android.py` | Builds arm64 Android Rust `cdylib` + Kotlin/D8 APK (`platform/nsh-onboarding/android/`). |
| `scripts/build_nsh_linux.py` | Builds Linux CLI/daemon (+ optional `--with-gui`) and `.tar.gz` / `.deb` packages. |
| `scripts/build_browser_client.py` & `scripts/package_browser_host.py` | Builds WASM SDK / NSH Web App and packages self-hosted static archives. |
| `scripts/prepare_windows_media_ffmpeg.py` & `scripts/build_windows_media_backend.py` | Cross-builds pinned LGPLv3 FFmpeg 8.1 SDK and `miocube_ffmpeg_bridge.dll`. |
| `scripts/nsh_windows_ops.py` & `scripts/nsh_windows_e2e.py` | Interactive Console Session 1 deployment, inspection, and E2E verification on Windows hosts. |
| `scripts/generate_app_icons.py` & `scripts/test_app_icons.py` | Single-source icon rasterization (`assets/icons/` → `miocube.ico`) and regression verification. |
| `scripts/plane.py` | Historical read-only Plane CLI wrapper (superseded by global `cartographer-ops` skill for team `MIO`; see `docs/agents/issue-tracker.md`). |
| `scripts/verify.py` | Layered L1/L2/L3 verification driver. |
| `scripts/check_docs_integrity.py` | Read-only documentation link, anchor, forbidden-path, and ADR index integrity gate (when present). |

## 6. Documentation & Archive Map

- `docs/adr/` ([README.md](../adr/README.md)) — Flat `NNNN-slug.md` architectural decision records grouped by the 5 domain modules (`Identity`, `Network`, `Services`, `Client & Hosts`, `Architecture & Security`).
- `docs/research/` ([README.md](../research/README.md)) — Primary technical studies (advisory, not product decisions).
- `docs/evidence/` ([README.md](../evidence/README.md)) — Lightweight baseline summaries and threshold JSONs referenced by active ADRs and `vendor/*/UPSTREAM.md` (bulk raw logs/pcaps/prototypes live on Git branch `archive/evidence-and-prototypes-2026-12-25`).
- `docs/agents/` — Agent workflow contracts: [domain.md](domain.md), [codebase-map.md](codebase-map.md), [issue-tracker.md](issue-tracker.md), [triage-labels.md](triage-labels.md), [wayfinding.md](wayfinding.md), [build-cache.md](build-cache.md).
- `archive/` ([README.md](../../archive/README.md)) — Superseded ADRs (`archive/adr-superseded/`), retired static specs (`archive/specs-retired-2026-12-31/`), 2026 ticket notes (`archive/notes-2026/`), design history, and retired Go/OpenSpec implementations (`archive/legacy-go-openspec-2026-09-28/`).
