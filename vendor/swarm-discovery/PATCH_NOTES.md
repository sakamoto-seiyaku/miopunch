# MioCube patch to swarm-discovery 0.6.6

The original scratch baseline was absent, so the comparison used the
unmodified crates.io 0.6.3 source in the local registry and the supplied
0.6.6 source. This vendor tree keeps the library and unit tests; the
upstream examples and simulation suite are not vendored.

## Upstream fixes adopted

- **DNS-SD browsing.** Live PTR, SRV, TXT, A and AAAA records use a 120-second
  TTL. The service-type PTR points to the existing instance name. Emit it
  only when the instance has addresses, so an addressless or TXT-only peer
  does not add an unresolvable browse entry. The receiver still accepts
  live responses with no PTR (`TTL > 0`) and retains advertised unspecified
  addresses.
- **IPv4 without a default route.** Failure to join via `Ipv4Addr::UNSPECIFIED`
  no longer prevents creating the wildcard socket. Explicit interface
  joins still work. Also adopted the upstream platform guards for
  `SO_REUSEPORT` and per-interface IPv4 send-error deduplication. Retiring a
  socket clears its error state; a send already in flight cannot restore it.

## MioCube behavior retained

- **Interface changes without a restart.** `DropGuard::set_ipv4_interfaces`,
  `add_interface_v4` and `remove_interface_v4` keep wildcard memberships,
  per-interface sockets and their receivers in sync. Planned receiver
  retirement leaves discovery running. Socket reconciliation runs separately
  from publication so multicast joins cannot stall advertisements or query
  timers.
- **Response suppression across interfaces.** Count distinct peers, rather
  than packets, against the response cutoff. Every observation still reaches
  the peer updater.
- **Scoped IPv6.** `DropGuard::set_ipv6_interfaces` reconciles memberships
  and sends with explicit interface indexes. Hosts may start without an IPv6
  default membership. The reconciliation in `src/socket/ipv6_interfaces.rs`
  retains snapshot order, retries failed joins/leaves, and can evict a
  lower-priority membership on `ENOBUFS`. `Peer::receive_scope` carries the
  local receive scope so the address lookup can use link-local peer addresses.
- **Peer GC.** Upstream 0.6.6 stops its detached GC retry task when the
  receiver is gone. MioCube already fixes the leak with an actor-owned
  deadline; retaining it also lets expiration run while the mailbox is full.
  Expiry callbacks still carry empty addresses and clear TXT data and scope.
- **RFC 6762 §10.1 Goodbye (`TTL = 0`) & atomic address replacement (`MIO-75`).**
  - `receiver::handle_msg` recognizes `TTL = 0` `SRV` / `TXT` answers for the
    service as Goodbye records and emits an expiry `Peer` (`is_expiry() == true`)
    whenever the same packet carries no live (`TTL > 0`) address announcement
    for that peer; `TTL = 0` additional records are ignored.
  - `updater` immediately removes an expired `(peer_id, receive_scope)` link,
    invokes the callback, and updates swarm-size subscribers when the peer's
    last link disappears, while suppressing duplicate Goodbyes for absent links.
    Cadence-based GC remains as a fallback for ungraceful departures.
  - `AdvertisementUpdate::ReplaceAddrs` / `DropGuard::replace_addrs` atomically
    replaces local port/address pairs without emitting a Goodbye packet,
    preventing peer flicker on address or interface changes.
  - `AdvertisementUpdate::RemoveAllAck` / `DropGuard::shutdown` broadcasts a
    `TTL = 0` Goodbye on all multicast sockets and awaits delivery (up to
    250 ms) before aborting the actor task; `DropGuard::drop` safely guards
    `Option::take()`.
  - `sender` shares `handle_advertisement_update` across both `select!` loops
    and excludes expiry-only responses from live responder suppression.

## Verification

The upstream `examples/` (`local.rs`, `multi_interface.rs`) and integration
test file (`tests/discovery.rs`) are intentionally omitted from this vendored
crate (`autotests = false`, `autoexamples = false` in `Cargo.toml`); do not
reference `vendor/swarm-discovery/tests/discovery.rs` as a runnable test target.

Active verification entrypoints:

- `rtk proxy python3 scripts/verify.py l1`: runs `swarm-discovery --lib` unit
  tests across `src/guardian.rs`, `src/lib.rs`, `src/receiver.rs`,
  `src/sender.rs`, `src/socket.rs`, `src/socket/ipv6_interfaces.rs`, and
  `src/updater.rs`, along with `miocube-mdns --lib` and `p2panda-net --lib`
  mDNS tests.
