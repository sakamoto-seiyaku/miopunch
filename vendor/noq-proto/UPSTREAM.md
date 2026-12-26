# noq-proto packet-source accessor

The original fork was based on the published crates.io `noq-proto` 1.3.0 package, registry SHA-256
`7c1e5b6fe668491eca022f745a0a9402585626c73a7b839b3424ace15d6a9c8f`.
The package's `.cargo_vcs_info.json` names upstream commit
`c1f411562e6078852749b8bcf1190523096a107f`, path `noq-proto`.
The current vendor base is 1.6.0; see [PATCH_NOTES.md](PATCH_NOTES.md).

MIOPUNCH-21 changes `src/shared.rs` and removes one trailing space in
`src/config/transport.rs`. `ConnectionEvent::datagram_remote_addr`
exposes the transport address already held by an incoming event, allowing
`noq` to enforce a connection's path policy before QUIC processes that event.
It does not change packet encoding or protocol state. The dependency is
selected by the root `[patch.crates-io]` entry.

MIOPUNCH-61 adds `ConnectionEvent::datagram_network_path` for the complete
source and local tuple, and a read-only iterator over all protocol-retained
network paths. The network-change hint can retain the real IP of a live binding
after the caller validates its interface. MIOPUNCH-90 carries socket identity
separately and removes the application binding token. These
accessors support the physical-socket ownership gate and final descriptor
release; they do not change QUIC packet encoding.

MIOPUNCH-47 adds fresh data-path acknowledgment probes. The protocol helper
atomically captures the next data-space packet number and queues an ordinary
PING, then reads the existing largest authenticated per-path ACK watermark.
Closed connections and abandoned paths are rejected. The async wrapper owns
the original Path and opaque watermark, preventing callers from accidentally
checking another connection or path. No QUIC frame encoding, ACK processing,
congestion control or lifetime algorithm changes.

## MIOPUNCH-89: configurable active CID pool

`TransportConfig::active_connection_id_limit` advertises two through five
active peer IDs per path, retaining the upstream default of five. The existing
CID receive window uses the advertised limit when accepting new IDs and
bounding retirement ranges; excess IDs still trigger the original connection
ID limit error. Queue capacity, path limits, CID replenishment, frame encoding,
loss detection and congestion control remain upstream behavior. Tests cover a
two-ID window, reserved/retired IDs, repeated rotation, and eight concurrent
paths. The IRC SDK tuning and measured qualification are recorded separately.

## MIOPUNCH-90: local socket identity on protocol paths

An opaque endpoint-local `LocalSocketId` augments private `FourTuple` state;
existing constructors leave it unspecified. Equality, path reuse and validation
distinguish sockets even when real addresses match. New `SocketTransmit` and
`poll_transmit_with_socket` preserve the selected socket for ordinary,
previous-path and off-path packets while the original `Transmit` fields remain
unchanged. Explicit-bound drivers must use the new poll rather than discard
metadata. A retained path keeps its local socket; receiving on a different socket cannot
move it or inherit its proof. Another socket requires an explicit new path on
the same connection. Peer-address migration retains its existing rules, and
bound probes reject previous generations. None of this metadata becomes a QUIC wire field.

## MIOPUNCH-102 (superseded by MIOPUNCH-266 / ADR 0026): Backup ACK routing

MIOPUNCH-102 originally retained cross-path Backup ACK routing unless
`start_path_probe` opted a binding in. Under ADR 0026 and MIOPUNCH-266, all
validated, non-abandoned, non-draining, sendable data paths (both `Available`
and `Backup`) return their own `PATH_ACK` frames on the receiving path by
default while keeping `Backup` `validation_only = true` so ordinary
`STREAM`/`DATAGRAM` frames never leak.

Cross-path fallback piggybacking is allowed only when the acknowledged path is
missing, abandoned, draining, unvalidated, lacks remote CIDs, has reached
`pto_count >= 2`, or its local pending `PATH_ACK` has stalled past
`pto(Data).max(2 * max_ack_delay)` (armed via `PathTimer::AckFallback`).
When a cross-path fallback `PATH_ACK` (`ingress_path != acked_path`) arrives,
in-flight accounting, stream confirmation, loss detection, and `Bbr3::packets`
reclamation (`on_ack_without_sample`) still run normally, while RTT estimation,
spurious-loss undo, and congestion-controller rate/RTT/window sampling are
strictly skipped so foreign path latency/jitter cannot pollute the acknowledged
path. `start_path_probe` and scoped probe handles remain supported for explicit
probe watermarks and same-path confirmation checks.

## MIOPUNCH-103: recheck buffered application transmits

Each actual encoded Data-space frame records whether it requires application
permission, preserving the existing receive-side validation/control exceptions.
The private bit is combined across coalesced packets and GSO datagrams, then
retained on SocketTransmit. Connection::application_data_transmit_permitted lets
the async driver recheck the current predicate immediately before each sender
attempt, including a retry after Pending. The bit resets for each new transmit;
PING, ACK, path validation, observation and close packets remain eligible while
ordinary data is forbidden. A mixed batch requires permission for the whole
batch. The original Transmit fields and poll_transmit return contract, socket
metadata, wire encoding, loss recovery and congestion algorithms are unchanged.
Unconfigured predicates remain permissive. See the M103 compatibility note for
the pre-fix real plaintext leak, fixed original consumers and regression scope.

## MIOPUNCH-104: explicit diagnostic runtime contract

The existing doc-hidden packet_witness module is compiled in ordinary Native and
WASM graphs; doc-hidden is not test-only or feature isolation. Installation is
explicit, process-wide and once-only. finish disables observation after the
caller has quiesced producers; it is not a join barrier and does not permit
reinstallation. Synchronous callbacks must not do I/O, wait for SDK progress or
re-enter a connection lock. The Native fixture's bounded metadata mutex can
contend and extend driver lock hold; its critical section has no SDK calls, I/O
or await. It is not a wholly nonblocking callback.
Recursive emit, observer unwind panic and bounded field/record/byte failures
mark loss and disable capture, without granting packet or application permission.

Default paths retain atomic enabled checks and some ring STREAM scalar snapshots;
enabled paths add hashing, copies, allocation and callback work. Some encoder
hash observations retain their ring cfg. Budgets count fields, not total heap or
physical sends. No new diagnostic feature or production logic change is made by
this audit. See archive/notes-2026/2026-10-19-packet-witness-opt-in.md for actual off/on,
driver callback failure, bounds, Native/WASM provenance and proof limits.
## MIOPUNCH-105: standalone benchmark and fixed lock

The declared send_buffer benchmark is restored byte-for-byte from the pinned
published Noq-proto 1.3.0 package. Its standalone Cargo.lock is the exact published
lock, with no re-resolution. Repackaging excludes the repository snapshot's
Cargo.toml.orig (Cargo generates that reserved member); the original file and
licenses remain in the repository. Default features and runtime algorithms are
unchanged. Source-package verification and the companion Noq fork's explicit
patch requirements are documented in archive/notes-2026/2026-10-19-vendor-distribution.md.

## Stream scheduling, NAT traversal and path retirement

The following changes also apply relative to the pinned 1.3.0 release.

- **Member stream credit.** With the control reserve enabled, a positive
  bidirectional limit grants one additional stream for connection maintenance,
  up to the QUIC stream limit. The receiver promptly returns released credit
  through MAX_STREAMS. An explicit zero limit grants no additional credit.
  [Stream limits](src/connection/streams/state.rs)
- **Business path occupancy.** A business lease updates its path count when it
  is assigned or released. Opening a stream compares the candidate path counts.
  Pending STREAM frames keep their own path assignment until they drain.
  [Stream state](src/connection/streams/state.rs)

- **STREAM scheduling.** Pending senders are indexed by their assigned path.
  When unassigned work is eligible, the packet builder compares its queue head
  with the selected path's queue head, using priority and the existing fairness
  setting. Single-path senders use the unassigned queue. When the caller
  supplies multiple business paths, new business streams prefer the least
  occupied eligible path. Releasing a business stream ends its occupancy count.
  Its send half can still drain on that path through FIN. Retiring the path
  returns its senders to the unassigned queue. The stream tests cover priority,
  both fairness settings, release and FIN. [Queue implementation](src/connection/streams/mod.rs) · [Assignment and regressions](src/connection/streams/state.rs)
- **QUIC NAT traversal.** The fork tracks remaining probe attempts per address
  and can pause or defer probing by address family. A matching response retires
  the outstanding challenge. By default the server rejects excess REACH_OUT
  addresses at its negotiated limit. With independent families enabled, it
  can replace an entry of the other family within that same limit so a paused
  family cannot consume all slots. The regression cases exercise a full paused
  family, late candidates, retry counts and backoff. [Traversal state and regressions](src/n0_nat_traversal.rs)
- **PATH_ABANDON.** The receiver checks multipath negotiation and the advertised
  path ID limit. The first remote close marks an existing path as draining
  and starts a three-PTO timer. An unused ID also gets a timer, using the
  configured initial RTT. Each ID replenishes path credit once. The multipath
  tests cover duplicate abandonment of an unopened path, the advertised limit
  and continued data on a surviving path. [Frame processing](src/connection/mod.rs) · [Multipath regressions](src/tests/multipath.rs)
