# MioCube

MioCube is an experimental identity-based private network for personal and
small-group use. The `miopunch` repository contains Rust native and browser/WASM
node implementations, dependency forks, runnable probes and validation evidence.
The client covers file transfer, clipboard relay, port forwarding, internal web
access and remote terminals. Desktop input sharing connects clipboard and file
operations across devices: authorized participants fetch the current clipboard
entry on demand, while a directed file share goes only to the selected device.

Start with the [MioCube module specifications](docs/specs/README.md) for current behavior,
the [glossary](GLOSSARY.md) for terms and the [ADR index](docs/adr/README.md) for the decisions behind them.
The [tracker guide](docs/agents/issue-tracker.md) links the end-to-end user stories and acceptance work.

The [Linux/browser demo](demo/README.md) and earlier [desktop](platform/desktop/README.md),
[headless](platform/linux/README.md) and [browser](platform/browser/README.md) hosts
provide scoped validation. See the [NSH onboarding entry](platform/nsh-onboarding/README.md)
and [Windows two-device evidence](docs/evidence/mio207-windows-status-2026-11-30.md)
for later native-client work. Use the actual platform and operation recorded
in each result; a prototype is not a release qualification.

## Current engineering map

- [Network observation demo](demo/network/README.md): continuous member traffic, direct/relay paths and manual network-switch observation, with local start/stop controls. The current diagnostic pair is u22sz Windows → Main WSL.
- [Dependency fork changes and compatibility](docs/notes/2026-10-12-iroh-p2panda-fork-change-audit.md): original upstream baselines, exact change counts, concentrated modifications and interface/behavior risks.
- [Architecture, operation flows and measured performance](docs/notes/2026-10-12-current-architecture-flow-and-performance-map.md): current native/browser responsibilities, admission and connection lifecycles, synchronization, measurements and open validation boundaries.
- [Machine-readable fork inventory](docs/evidence/fork-change-audit-2026-10-12/README.md): per-file changes and counting method.
- [Application Web service integration](docs/notes/2026-10-24-web-service.md): provider-bound HTTP/WebSocket and content-host integration, platform evidence, and current Windows qualification boundaries.
- Compatibility feasibility, assessment only: [iroh and its transport dependencies](docs/notes/2026-10-12-iroh-upstream-interface-compatibility-feasibility.md), and [p2panda with current demo dependencies](docs/notes/2026-10-12-p2panda-and-demo-compatibility-feasibility.md). Proposed changes have not been implemented or regression-tested.

These are snapshots for understanding and maintaining the current code, not
new product decisions or instructions to start a refactor.

The former Go/Android prototype, OpenSpec artifacts, lab, scripts, and local
agent prompts are retained in [the legacy archive](archive/legacy-go-openspec-2026-09-28/README.md).
The archived implementation and test commands are not automatically the new
baseline. Whether to reuse, adapt, or replace the old validation tooling is
still undecided. Existing local build output in `dist/` is retained but not
tracked.

Work items and decision tickets live in the Plane `MIOPUNCH` project. See
[the agent tracker guide](docs/agents/issue-tracker.md).
