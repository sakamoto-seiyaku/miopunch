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
1.6.0 example and patchbay test additions are included. Standalone tests use the
sibling dependency patches in `vendor/iroh/Cargo.toml`; their temporary
`vendor/iroh/Cargo.lock` must be removed after the test.
