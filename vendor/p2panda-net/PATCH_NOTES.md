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

## Transport compatibility

The fork uses iroh/iroh-base 1.6.0 and retains gossip 0.101 compatibility.
The `iroh_mdns` API is implemented by `src/mdns/` and shares MioCube's
`miocube-mdns` lookup with the native application. The mDNS service name is
scoped by the p2panda network ID. The endpoint and context-aware hook APIs
remain MioCube iroh fork extensions.
