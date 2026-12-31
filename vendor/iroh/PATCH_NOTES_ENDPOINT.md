# MioCube endpoint patch on iroh 1.6.0

The vendored endpoint tracks iroh 1.6.0. MioCube-specific endpoint builder,
resource-policy, route, observation, and connection methods live in
`src/endpoint_miocube.rs` and `src/connection_miocube.rs`. The upstream-shaped
files retain the fields and call sites needed to connect those extensions to
the socket, TLS, and connection lifecycle. Member fusion, restricted admission,
NAT helpers, and their native/browser implementations remain in `src/endpoint/`.
Against upstream 1.6.0, `endpoint.rs` still has about 113 added/22 removed
lines and `endpoint/connection.rs` about 96 added/40 removed lines. These are
above the requested approximate 75/65-line targets; the remaining changes
include admission, metadata propagation, TLS, and socket integration hooks.

The endpoint extension preserves attempt-scoped bootstrap routes and relay
sender contexts. Restricted endpoints continue to disable TLS early data and
expose business connections only after admission. The connection extension
retains the original attempt metadata, cancellation/deadline bounds, and the
close-on-drop admission guard. Ordinary endpoint hooks and transport APIs keep
their existing entry points.

The iroh manifests use 1.6.0 iroh/iroh-base/iroh-relay/noq requirements and
upstream 1.6.0 dependency versions, with the MioCube test-hook feature retained.
The root, browser probe, native tools, onboarding platform, and p2panda manifests
use the aligned 1.6.0 iroh and noq dependencies. Both workspace lockfiles include
the patched noq 1.6.0, netwatch 0.20.3, and portmapper 0.20.3 forks. The upstream
1.6.0 example and patchbay test additions are included. The iroh library tests
run as a root workspace member using the root patches and lockfile.
The dynamic-relay online test allows five seconds for its real network report,
matching the neighboring relay test on hosts with many interfaces.
Relay sends retain the initial QUIC datagram while a route is resolved or a
bounded relay queue is full. Noq buffers at most one transmit per blocked path;
route-specific reservations are released on cancellation without blocking other
paths or retaining capacity on an abandoned bootstrap route.

Restricted admission reports a missing or retired qualification path as the existing `noq::ClosedPath` error. A caller can retry another permitted live path while still requiring a fresh acknowledgment.

An owned tentative path survives ordinary secondary-path pruning until its
validator releases or commits it; explicit permission revocation still closes
it. A deferred TCP traversal retries promptly without consuming the cooldown
for an actual observation, including when a peer changes network generation.
A suspect data path no longer cancels ordinary TCP traversal while original
control can still progress. Separate-contact TCP repair preempts ordinary
traversal and waits for its physical work to release before taking over.
A confirmed relay connection failure releases its candidate slot promptly,
while retries stay inside the original validation window with bounded backoff.
Other permitted candidates can advance without losing transient relay recovery.

Signaling-only `iroh-relay` URLs (`!allows(DataRelay) && allows(Signaling)`)
are routed into the `restricted` bootstrap bucket in `member_fusion/dial.rs`
and treated as `restricted_bootstrap` on initial `PathId::ZERO` control setup,
never qualifying as business data paths; `RestrictedEndpoint::remove_relay`
supports live hot-removal alongside `insert_relay`.

Main UDP socket HTTP/3 observation is exposed via
`Endpoint::exchange_main_socket_h3` / `RestrictedEndpoint::exchange_main_socket_h3`
(running on the endpoint's real primary UDP socket via `ip_binding_for` and
`QadSubmission::on_socket` with a minimal single-path `TransportConfig` and
`H3ExchangeGuard`) and published into `net_report` / `udp_observation` via
`Endpoint::publish_main_socket_observation` /
`RestrictedEndpoint::publish_main_socket_observation` (merging filtered per-family
external addresses and `mapping_varies_by_dest` while preserving the other family
and QAD/STUN fallback). `replace_observation_servers` supports live updates when
explicit observation servers are configured. In `member_fusion/direct.rs`,
`schedule_verified_direct_redials` suppresses `business_reopened` Direct TCP
ping-pong whenever an equal-or-better direct path is already live.

In `member_fusion/{session.rs,dial.rs}` and `member_fusion.rs`,
`MemberFusionEndpoint::supplement_in_flight_dial` feeds fresh caller route hints
into an already-running `Dial` over a bounded 16-slot channel (capped to 16
supplemental routes per attempt) so a foreground dial never stalls behind a
background stale-cache attempt. `MemberDialOptions` also supports unified
`with_relay_route_rank` (ordering `ExternalRelay` and `MID1` `MemberRelay`
routes together by 0-based `policy.data_relays` rank),
`with_signaling_route_rank`, `with_restricted_immediate`, and
`with_contact_lookup_immediate` so initiator signaling and data-relay scheduling
strictly obey user policy table order.

`Endpoint::prime_main_socket_coherent_stun` /
`RestrictedEndpoint::prime_main_socket_coherent_stun` and
`has_wan_ipv6_observation_interface` allow synchronous multi-provider main-socket
UDP STUN priming before mixed `HttpsObserve`/`IrohQad` waves and skip doomed WAN
IPv6 observation on ULA-only hosts; `publish_main_socket_observation` protects
same-generation multi-sample Cone-coherent `global_v4`/`global_v6` mappings from
being overwritten by single-target foreign split-tunnel proxy addresses.
`SnapshotWire::from_samples` (`endpoint/nat_plan.rs`) ranks `>= 2`-sample IP
clusters by minimum wire RTT and upgrades 1-sample peers against Symmetric
(`NatType::Hard`) remotes to FRP (`nat_selector.rs`). `Connecting` and `Accepting`
(`endpoint.rs`, `endpoint/connection.rs`) hold a reference-counted
`CustomHandshakeGuard` across QUIC handshakes so delayed `Draining` retirement
of an earlier connection never abandons an active custom carrier mid-handshake.
