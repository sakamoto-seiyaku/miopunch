# MioCube patches on netwatch 0.20.3

The base is the published upstream netwatch 0.20.3 crate. MioCube's address scope policy and tests live in `src/address_scope.rs`. Linux snapshot collection and per-datagram traversal sending also have their own modules. The hooks below connect those modules to upstream's interface, monitor, and socket types.

## Address scope and interface snapshots

Address candidates are ordered `PrivateLan` → `Public` → `Overlay`. Scope alone does not determine the winner: the policy also accounts for interface role, default routes, and the peer's subnet. The same policy supplies the address lists and connectivity flags in native interface snapshots.

| File | MioCube hook | API available to iroh and MioCube |
| --- | --- | --- |
| `src/lib.rs` | Registers the private policy module and keeps the crate-root re-export. | `netwatch::AddressScope` |
| `src/address_scope.rs` | Owns scope classification, advertisability, interface-role heuristics, snapshot construction, and local/peer address ordering. Contains all three policy tests from the 0.19.3 fork: scope and forbidden-address filtering, candidate priority, and tunnel/bridge name heuristics. | Via `netwatch::interfaces`: `AddressScope` (`as_str`, `rank`, `option_rank`), `InterfaceKind`, `InterfaceSpec`, `LocalCandidate`, `classify_ip_scope`, `is_advertisable_ip`, `socket_addr_scope_rank`, `sort_socket_addrs_by_scope`. On `State`: `from_interfaces`, `is_default_route_interface`, `classify_local_ip_scope`, `classify_remote_ip_scope`, `ordered_local_candidates`, `ordered_local_candidates_for_peer`, `socket_addr_priority`, `sort_socket_addrs`, `ordered_local_ips`, `ordered_local_ips_for_peer`. |
| `src/interfaces.rs` | Keeps the public re-exports, stores OS identity/role metadata, and delegates role normalization from `Interface::from_spec`. Interface equality includes the metadata; state equality also compares interface prefixes. `State::fake` builds addresses through the policy and keeps both families enabled. | The scope API above, plus `interfaces::{Ipv4Net, Ipv6Net}` and `Interface::{from_spec, index, is_running, friendly_name, description, kind, is_tunnel, is_virtual_bridge, is_default_route}`. |
| `src/interfaces/netdev_impl.rs` | Maps native interface type, flags, and metadata into the shared interface type. On Linux, requests a route-netlink snapshot first, falling back to blocking netdev enumeration; elsewhere on netdev targets, uses blocking netdev enumeration directly. Delegates to `State::from_interfaces` and `build_local_addresses`; retains the local-address and IPv6 advertisability tests. | `ip::LocalAddresses::new` returns the scope-ordered address view on netdev targets. |
| `src/interfaces/linux.rs`, `src/interfaces/linux/sane/snapshot.rs` | Registers the Linux-only snapshot adapter under the existing route-netlink module. The adapter dumps links and addresses once each, preserving link flags, prefix lengths, IPv6 scope IDs and address flags. | — |
| `src/interfaces/wasm_browser.rs` | Supplies the new metadata fields on the browser's placeholder interface; it remains a regular default-route placeholder without OS adapter metadata. | — |
| `src/ip.rs` | Removes the superseded private-address helpers so the native address-list path uses the shared scope policy. | — |

## Network activity and traversal sends

| File | MioCube hook | API available to iroh and MioCube |
| --- | --- | --- |
| `src/netmon.rs` | Exposes a separate activity watcher and waits for the actor to process explicit network-change notifications before returning. | `netmon::Monitor::{network_activity, network_change}` |
| `src/netmon/actor.rs` | Publishes activity when a refresh leaves the interface snapshot unchanged, so known destinations can recheck source selection. Explicit notifications refresh immediately and acknowledge completion; OS events keep the upstream debounce. | Backs the two `Monitor` methods above. |
| `src/netmon/linux.rs` | Subscribes to link events and forwards link and address notifications, including changes to flags or prefixes that an IP-only cache could suppress. | — |
| `src/udp.rs` | Registers the traversal module and initializes the optional TTL fixture in upstream's `UdpSocket::bind_with`. The sender's shared readiness/rebind loop uses `try_send` for confirmed submission and keeps the best-effort Noq path for ordinary `poll_send`. | `UdpSender::poll_send_confirmed` |
| `src/udp/traversal.rs` | Sends on the existing socket. Linux/Android can attach per-packet TTL or hop limit and source-address metadata; the default/degraded path uses Noq's source-aware send. The socket-wide default TTL is unchanged. | `UdpSocket::{poll_send_datagram, poll_send_datagram_from}` and, with the fixture enabled, `UdpSocket::test_force_ttl_unavailable`. |
| `Cargo.toml` | Keeps the opt-in TTL fixture feature forwarded by iroh into the NAT lab. | `miocube-test-hooks` |

## Multi-VPN routing, Windows default route, and egress checks

| File | MioCube hook | API available to iroh and MioCube |
| --- | --- | --- |
| `src/interfaces.rs` | Stores `IFF_RUNNING` and `MIOCUBE_IFF_LAN_GATEWAY` on `Interface` so LAN gateway eligibility and link state survive snapshot normalization. | `Interface::{is_running, has_lan_gateway, with_lan_gateway}` |
| `src/address_scope.rs` | Purifies `State::from_interfaces` `have_v4`/`have_v6` flags; requires carrier-active `is_running()` interfaces for candidate enumeration and physical bypass selection (dropping `NO-CARRIER` `state DOWN` bridges); classifies Tailscale ULA (`fd7a:115c:a1e0::/48`) and host-scoped `/32`+`/128` mirrored Wintun adapters as `Overlay`; preserves `AddressScope::Public` for physical-NIC `local_ip` / physical-bypass-capable hosts under Windows Weak-Host `0.0.0.0/0` VPNs; includes default-route or LAN-gateway `VirtualBridge` interfaces in physical LAN and multicast eligibility; adds routed path scope and tunnel-hijacked direct (`PrivateLan` and `Public` IPv4 / Global IPv6) physical bypass selection. | `State::{physical_regular_ips, lan_multicast_interface_eligible, classify_routed_path_scope, physical_bypass_for_tunnel_routed_private, physical_bypass_for_tunnel_routed_direct, source_routed_physical_bypass_works_for_direct}` |
| `src/interfaces/windows.rs`, `src/interfaces/netdev_impl.rs` | Replaces WMI default-route lookup with `GetIpForwardTable2` (`WindowsDefaultRouteCandidate`) joined by `interface_index` in `select_windows_default_route_interface` (active → non-tunnel → IPv4/global-IPv6 source → lowest effective metric → IPv4 preference, returning GUID names and skipping source-less VPN `::/0` blackholes); `select_home_router_from_interfaces` falls back to physical or LAN-gateway bridges when the default interface is a tunnel or lacks an IPv4 gateway. | `interfaces::default_route`, `interfaces::home_router` |
| `src/udp/egress.rs`, `src/udp.rs` | Adds interface-pinned UDP binding (`BindOptions::bind_interface`, `pinned_interface_index`), live OS route/exclusion verification, per-interface UDP payload MTU caps, and an 8-slot 2 s `RouteVerdictCache` invalidated on `virtual_network_exclusion_epoch()` changes. | `BindOptions::bind_interface`, `UdpEgressRoute`, `UdpEgressVerdict`, `resolve_udp_egress`, `resolve_udp_egress_verdict`, `egress_udp_payload_cap_for_interface` |

## Upgrade boundary

Keep upstream platform and socket changes, including `BindOptions`/`bind_with`, while retaining the fork's native address policy. Upstream's simplified `is_usable_v4` still belongs to the superseded netdev address path and is not carried as a second policy. The workspace lockfile owns dependency resolution; do not retain a lockfile in this vendored crate. [Historical TTL patch notes](MIOPUNCH-PATCHES.md) describe the original 0.19.3 change and packet evidence.
