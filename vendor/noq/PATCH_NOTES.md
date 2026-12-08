# MioCube patches on Noq 1.6.0

This snapshot is based on the published `noq` 1.6.0 source at
`e7ccaf74afc63b29003f48c817cb6ac4260684a9`. [UPSTREAM.md](UPSTREAM.md)
records the history of the previous 1.3.0 fork.

## Extension boundaries

- [`miocube_ext.rs`](src/miocube_ext.rs) contains MioCube's `Connection`,
  `WeakConnectionHandle`, `SendStream`, and `Endpoint` extensions. The
  `PathFilterStats`, `RetainedNatMapping`, and `StreamControl` types still have
  the same crate-root imports.
- The [connection driver](src/connection.rs) keeps the lock, event, lifecycle,
  path-normalization, and reserved-stream hooks. `PathIo` owns the path
  restrictions and buffered sends under that lock. A blocked binding retains
  its original encoded batch without stalling other bindings. Every retry
  checks current path and application-data permission before calling the sender.
- [Endpoint receive](src/endpoint.rs) keeps 1.6.0's batched allocation and
  message-size error handling while carrying each datagram's actual local
  socket ID through GRO splitting and stateless responses. Path probes,
  receive-path evidence, bounded chunk reads, socket-aware runtime traits, and
  browser I/O budgets remain in their owning modules.

The upstream `noq::StreamAffinity` export and `SendStream::set_affinity` are
used by Iroh 1.6.0's `tests/patchbay/stream-affinity.rs` and
`examples/stream_affinity_direct.rs`. Upstream incremental stream settings,
`SendStream: Clone`, driver-drop waiter notifications, and reordered
`read_to_end` size limits are retained.

## Dependency and verification

This snapshot requires MioCube's matching `noq-proto` 1.6.0 fork for the
socket-aware transmit, path/NAT, stream-control, and packet-witness hooks,
and `noq-udp` 1.6.0 for the shared runtime types. The standalone manifest
patches `noq-proto` to the sibling fork. This directory has no `Cargo.lock`;
dependency resolution for MioCube belongs to the root workspace.

Run the paired build and regressions after both forks, the root pins, and the
root lockfile are aligned. Include Iroh stream affinity, pending-send
permission and payload preservation, ordinary and reserved bidirectional
credit, socket-aware receive, and the browser driver path.
