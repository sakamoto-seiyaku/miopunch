# MioCube

MioCube is an experimental private network for personal devices and small groups.
Members can transfer files, relay clipboard entries, forward ports, browse a service
through another device, or attach to a remote terminal. The `miopunch` repository
contains the Rust native and browser/WASM nodes and their dependency forks.

Read the [module specifications](docs/specs/README.md) for product behavior and
the [application and dependency contract](docs/specs/architecture/dependencies.md)
for how the pieces fit together. The [glossary](GLOSSARY.md) defines shared terms;
the [ADR index](docs/adr/README.md) explains the choices behind the design, including
the [switch to NSH](docs/adr/0022-native-shell-ux.md). Use the
[Plane guide](docs/agents/issue-tracker.md) for user stories and acceptance work.

## Run or inspect a node

- [NSH onboarding](platform/nsh-onboarding/README.md): create or join a network and manage devices in the Windows and Android experiment.
- [Linux daemon and CLI](platform/linux/README.md) or [self-hosted browser entry](platform/browser/README.md): operate a node without the desktop interface.
- [Linux/browser service demo](demo/README.md): exercise file, clipboard, forwarding, Web and terminal operations through the demo hosts.
- [Network observation demo](demo/network/README.md): inspect member traffic, selected paths and recovery after an access-network change.

For evidence, use the platform and operation named in the corresponding module.
Earlier design research and retired implementations are in the [archive](archive/README.md).
