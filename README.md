# MioCube

MioCube is a private peer-to-peer network for personal devices and small groups.
Members can transfer files, relay clipboard entries, synchronize cross-device
notifications, share desktop keyboard/mouse input and cross-screen drag-and-drop,
stream desktops with low-latency hardware codecs, forward TCP/UDP ports, browse
private web services, attach to remote terminals, and join a virtual network
(L1 virtual IP and L3 subnet routing).

This repository contains the Rust native runtime (`miocube-native`), shared
protocol crates, cross-platform `miocube` CLI/daemon, NSH v4 desktop/mobile/web
client host, browser/WASM SDK, Windows hardware media bridge, and vendored
transport/sync forks.

## Start here

- [Module specifications](docs/specs/README.md) — current product behavior across all five modules.
- [Application and dependency contract](docs/specs/architecture/dependencies.md) — how MioCube layers on top of `iroh`, `noq`, and `p2panda`.
- [Glossary](GLOSSARY.md) — canonical domain vocabulary and `_Avoid_` terms.
- [ADR index](docs/adr/README.md) — irreversible architectural trade-offs, including the [switch to NSH](docs/adr/0022-native-shell-ux.md).
- [Coding standards](CODING_STANDARDS.md) — repository-specific Rust, UI v4, security, and testing standards.
- [Codebase map](docs/agents/codebase-map.md) — directory layout of workspace crates, `vendor/*`, NSH UI v4 modules, and scripts.
- [Issue tracker guide](docs/agents/issue-tracker.md) — Cartographer team `MIO` user stories, dependencies, and acceptance work (historical Plane archive in `archive/plane-miopunch-export/`).

## Repository layout

- `src/` & `crates/` — `miocube-native` runtime, `miocube-types`, `miocube-core`, `miocube-cli` (`miocube`), `miocube-mdns`, and `miocube-share-ipc`.
- `platform/nsh-onboarding/` — unified NSH v4 client host (`MioCube-Onboarding`) for Windows, Android (`android/`), Linux (`linux-gui`), and Web (`web-host`).
- `platform/windows-media/` & `platform/windows-share-shell/` — Windows DXGI/FFmpeg hardware streaming bridge and Explorer right-click share extension.
- `browser-probe/` & `platform/browser/` — browser WASM node SDK (`miocube-browser`) and self-hosted web/PWA delivery.
- `packaging/` & `assets/icons/` — Windows NSIS / Linux `.deb` / `.tar.gz` / systemd packaging and single-source SVG icons ([assets/icons/README.md](assets/icons/README.md)).
- `vendor/` — locally patched upstream crates tracked in [vendor/PATCH_LEDGER.md](vendor/PATCH_LEDGER.md).

## Run or inspect a node

- [NSH client host](platform/nsh-onboarding/README.md): create or join a network, manage devices, and run Windows/Android/Web/Linux GUI hosts.
- [Linux daemon and CLI](platform/linux/README.md): run `miocube daemon` and operate services from the `miocube` CLI without a desktop shell.
- [Self-hosted browser entry](platform/browser/README.md): build and serve the NSH Web workbench or SDK-only browser host.

Primary technical studies live in [docs/research/README.md](docs/research/README.md);
baseline verification summaries live in [docs/evidence/README.md](docs/evidence/README.md);
earlier design drafts, superseded ADRs, and retired implementations are in the [archive](archive/README.md).
