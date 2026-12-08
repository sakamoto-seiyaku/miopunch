# p2panda-net 0.8.2 local patches

The upstream 0.8.2 networking stack and session-management rewrite are the
base. The MioCube fork retains:

- The ordinary/restricted endpoint access variants and `spawn_restricted`:
  the restricted wrapper exposes only the restricted iroh handle, and incoming
  business connections are handed to handlers after restricted admission.
- The reusable iroh builder hook, applied on every bind including actor
  restarts. It composes with the upstream ordered endpoint-hook chain; the
  chain also forwards the fork's per-attempt context to registered hooks.
- Explicit `connect_resolving` variants. Ordinary `connect` still reports
  missing transport information rather than implicitly resolving. Local
  admission rejections do not mark a remote address as unreachable.
- Public bounded discovery backoff configuration and the test-only listener
  port range `20000..30000`.

## Temporary iroh compatibility and forward delta

Upstream 0.8.2 requests `iroh`/`iroh-base` 1.5, `iroh-gossip` 0.103 and
`iroh-mdns-address-lookup` 0.6.1. This worktree retains the forked iroh 1.2,
so the manifest instead uses iroh/iroh-base 1.2, gossip 0.101 and mDNS 0.5.
For a later upgrade to an iroh 1.6 fork, the compatibility delta is:

1. Raise those four dependency versions to the selected 1.6-compatible set
   (iroh/iroh-base 1.6, gossip 0.103, mDNS 0.6.1).
2. Restore the upstream 0.103 gossip type imports in
   `src/gossip/actors/{joiner,receiver,sender,session,manager}.rs`.
3. Restore the upstream 0.103 `MembershipConfig` and `BroadcastConfig` aliases
   in `src/gossip/config.rs`.

The restricted endpoint/builder types and context-aware endpoint hook are
MioCube iroh fork APIs, not upstream iroh APIs. They must first be ported to the
chosen 1.6 fork; dependency and import changes alone cannot replace them.
