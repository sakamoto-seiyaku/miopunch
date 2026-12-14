# MioCube on Linux

The `miocube` executable is both the CLI and the foreground daemon. For a
private node, run `miocube daemon` in one terminal and `miocube status` in
another. Choose **one** of `miocube init` or `miocube join "INVITATION"` on
a new node. A creator must export, securely save and acknowledge the recovery
card. Use `miocube recovery-card --help` for the available methods. Ctrl+C
drains the foreground daemon.

## Build from the repository root

```sh
rtk proxy python3 scripts/build_nsh_linux.py --check
rtk proxy python3 scripts/build_nsh_linux.py --debug --format tar
rtk proxy python3 scripts/build_nsh_linux.py --release --arch x86_64 --format all
rtk proxy python3 scripts/build_nsh_linux.py --debug --with-gui --format deb
```

The default is a native debug build of the CLI/daemon and both packages.
`--check` does not package anything. Builds use the shared Cargo lease,
locked offline inputs and the repository artifact rotation. See the printed
`receipt` directory for `build.json`, frozen inputs and per-binary logs.
The `packages` field identifies the immutable files in `.artifacts/runs/`:

- `miocube-linux-x86_64.tar.gz` or `miocube-linux-aarch64.tar.gz`
- `miocube_<version>_amd64.deb` or `miocube_<version>_arm64.deb`

Use Python 3.11+, binutils and, for Debian packages, dpkg-dev. Build for
the matching GNU/Linux target with the target linker, sysroot and Debian
libraries available. The tar layout is portable; the executables still need
their target ABI and shared libraries. Set `SOURCE_DATE_EPOCH` to fix archive
timestamps (default 0). To repackage existing matching executables without
Cargo, use `--package-from DIR` instead of a build mode. These archives live
under the receipt's `packages/` directory.

`--with-gui` also builds `MioCube-Onboarding` from the independent NSH
workspace with `linux-gui`. It needs the Linux NSH lock graph, GTK 4.14+
development files, a linked desktop entry point and ImageMagick with SVG
support. A headless package has no desktop launcher. The companion module
in `platform/nsh-onboarding/src/node/linux_companion.rs` needs the wave 2
worker mount; packaging a desktop binary alone does not attach it to a daemon.

## Install one host

**Debian:** install the local package with `sudo apt install ./miocube_<version>_amd64.deb`
(substitute your version and architecture). The service runs as
`miocube:miocube` with `/usr/bin/miocube`. Check the selected instance with
`miocube --socket /run/miocube/localapi.sock status`. Before upgrades, retain
the old package and a consistent backup of state and delegation. An active
unit restarts subject to system policy; an inactive unit stays inactive on
upgrade. Removal stops the service. Purge clears package registration only;
decommission the identity and service account separately after backup.

**Tar:** extract the bundle, enter its top directory and run
`./install.sh --user` (default, under `~/.local`) or
`sudo ./install.sh --system` (under `/usr/local`). The installer refuses a
Debian installation and occupied paths. It does not enable a service.
Add the chosen `bin` directory to PATH, including the desktop session's PATH.
The user unit `miocube-user.service` opens the same
`~/.local/share/miocube` profile as a bare foreground `miocube daemon`,
keeps its socket in private `%t/miocube` and does not grant NET_ADMIN.
When handing off a configured node, record its node ID with `miocube status`
and stop the foreground daemon. Start the unit with
`systemctl --user enable --now miocube-user.service`. Verify that
`miocube --socket "$XDG_RUNTIME_DIR/miocube/localapi.sock" status` reports
the same node ID.

If your node already lives in a different profile (for example one from an
older unit using `%S/miocube`), keep using that profile explicitly. Run
`systemctl --user edit miocube-user.service` and add a service override, with
`/absolute/path/to/profile` replaced by the intended existing directory:

```ini
[Service]
ExecStart=
ExecStart=%h/.local/bin/miocube daemon --data-dir "/absolute/path/to/profile" --socket %t/miocube/localapi.sock
```

Select one profile before starting the service; it does not merge or move
identities between directories.

For the system tar unit, provision a dedicated non-login system user and
group named `miocube` first. The service needs a regular sibling lock
`/var/lib/miocube.host-lock` owned by that account, mode 0600. Create it
only if absent; **never replace a live lock**. The unit creates
`/var/lib/miocube` (0700) and `/run/miocube` (0755). Check that the service
GID falls in `net.ipv4.ping_group_range` for ICMP echo. Start with
`sudo systemctl enable --now miocube.service`. The system unit grants
CAP_NET_ADMIN and access to `/dev/net/tun`; do not grant capabilities to
the CLI executable.

Stop and disable the tar unit before uninstalling or switching packages.
Use `~/.local/lib/miocube-tar/uninstall.sh --user` or
`sudo /usr/local/lib/miocube-tar/uninstall.sh --system`. The manifest checks
file identity and content before removal. Changed files, node data and
operator settings survive.

**Switching between a system tar install and Debian:** Record the current
node ID before stopping the old host and use the old package's uninstaller.
Disabling a unit does not remove its file. If the tar uninstaller preserves
a modified unit or executable, inspect and move it aside explicitly before
installing Debian; keep your changes for reference. Once installed, verify
the unit and the actual running binary before accepting LocalAPI status:

```sh
systemctl show miocube.service -p FragmentPath -p ExecStart -p MainPID
pid=$(systemctl show miocube.service -p MainPID --value)
sudo readlink "/proc/$pid/exe"
miocube --socket /run/miocube/localapi.sock status
```

Debian should report `/usr/lib/systemd/system/miocube.service` (or its
`/lib` alias) and `/usr/bin/miocube`; system tar should report
`/usr/local/lib/systemd/system/miocube.service` and `/usr/local/bin/miocube`.
Both `ExecStart` and the process must match the new package. If the service
is stopped, start it after confirming the fragment and command. On a
configured node, status must report the recorded node ID.

If syncing removal of the package files fails, fix the filesystem error
and repeat the same uninstall command with the same scope. The installed
script and its manifest stay in place until those removals are synced.
You do not need to extract the archive again.

## Desktop, socket and permissions

The CLI and companion prefer the user runtime socket, then
`/run/miocube/localapi.sock`, then `~/.local/share/miocube/localapi.sock`.
An explicit socket is the only target. The companion checks the peer UID,
socket directory and host mode. Loss of an attached service invalidates
the view; refresh reconnects only to that path and never replays a write.
Closing the window releases local desktop resources. Exiting the companion
also drops its control connection. Neither sends `down`; networking,
forwarding and SSH remain with the daemon.

The public system socket uses 0666 with **per-request kernel UID checks**.
Root and the service UID are Admin. To delegate daily operation, an
administrator can run `sudo miocube --socket /run/miocube/localapi.sock set --operator 1000`
with the intended UID. Other users have ReadOnly diagnostics, not file or
forwarding task lists. A group-only socket would break this contract.

Run `linux_desktop_session::probe()` on a desktop worker. It reports session
variables, loadable libraries, clipboard tools, reachable Portal interfaces
and the actual text backend. X11 needs Xlib, XFixes, X11-XCB and XCB. Wayland
needs an accessible ext or wlr data-control manager and seat. Merely having
`wl-copy` and `wl-paste` installed is insufficient. A headless daemon reports
`linux_no_display`; a Wayland compositor without data-control reports
`wayland_data_control_missing`. Neither requires GTK. Selection updates carry
formats, not text. Text is fetched on demand; secret and relay-origin offers
are excluded.

## Verification

Run the following sequentially from the repository root. Packaging tests use
native stand-in executables, real archive tools and `desktop-file-validate`.
Use a disposable display for the ignored clipboard test.

```sh
rtk proxy python3 scripts/test_build_nsh_linux.py
rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p miocube-native --lib linux_
rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p miocube-native --lib unix_local_api
rtk proxy xvfb-run -a python3 scripts/cargo_cache.py run -- test --locked --offline -p miocube-native --lib xvfb_delayed_selection_round_trip -- --ignored
rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p miocube-native --test services_it --no-run
```

For the real network test, use an isolated Linux VM or a privileged Linux
container with its own network namespace, root, UID/GID mappings for 61001
and 61002, a usable TUN device, netns/mount privileges, IPv6, iproute2,
iputils-ping, setpriv, `/usr/bin/socat` and executable `/tmp`. A single-UID
user namespace is insufficient. On Y700 DroidSpaces use native aarch64 Linux
binaries, not Android binaries. Use the exact test executable from the
`services_it` build receipt and a matching debug CLI:

```sh
sudo python3 scripts/linux_vn_real_e2e.py --binary target/debug/miocube \
  --services-it "$SERVICES_IT" --output linux-vn-report.json
```

The report path must be new; JSON is also written to stdout. Add
`--adb-keep-awake SERIAL` for a plugged-in Android GUI host with an authorized
ADB connection. The driver restores the prior power setting on exit.

The driver creates four temporary namespaces: consumer A, provider B,
B's LAN endpoint C and A's overlapping local endpoint D. It runs the original
ignored UID case, starts two real daemons, checks access tiers and denials,
exercises 1280-byte dual-stack L1 echo, verifies bare IPv4 and 4via6 with
independent UDP source observations, and times closure of an existing TCP
flow on ACL revocation. It compares policy rules, private routes, interfaces
and sockets before deleting namespaces. A failed prerequisite or unselected
test fails the run. The report excludes invitations and recovery material.
