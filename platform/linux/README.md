# Linux daemon and CLI

The `miocube` binary in `crates/miocube-cli` runs a node without a desktop and
provides local management commands. Build it from the repository root using the
shared cache script (which runs `cargo build -p miocube-cli`):

```sh
python3 scripts/cargo_cache.py run -- build -p miocube-cli
```

Start the daemon in one terminal, then use the CLI in another:

```sh
./target/debug/miocube daemon
```

```sh
./target/debug/miocube status
# Create a network, or join one with an invitation:
./target/debug/miocube init
./target/debug/miocube join "INVITATION"
```

Run `./target/debug/miocube --help` for the available commands. The daemon runs
in the foreground; stop it with Ctrl+C. The CLI connects to its local socket.

For systemd deployments, the [system service](../../packaging/systemd/miocube.service)
expects the binary at `/usr/local/bin/miocube` and uses `/var/lib/miocube` for
state and `/run/miocube/localapi.sock` for the socket. The
[user service](../../packaging/systemd/miocube-user.service) instead expects the
binary at `~/.local/bin/miocube`. See the
[product host lifecycle](../../docs/specs/client/hosts.md) for host behavior.
