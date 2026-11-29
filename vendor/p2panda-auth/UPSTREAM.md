# p2panda-auth source and local delta

This crate is p2panda-auth 0.7.1 from p2panda commit
`083b48215964e92a564f3c83a1c607b00e94aa64`. The source copy came from
the verified upstream snapshot at `/tmp/p2panda-0.7.1`; MIT and Apache-2.0
license texts are retained in `LICENSES/`.

The local Rust changes extend CRDT validation and optimize its internal history
representation and concurrency analysis:

- `process_checked` accepts a policy callback at the causal predecessor state
  reconstructed by upstream `validate`, before the operation enters the graph.
  It returns an independent `CheckedGroupCrdtError`, separating the original
  group error from `PolicyRejected`. Existing `process` and the exhaustive
  `GroupCrdtError` retain their original contracts. Both entry points use one
  processing and causal-validation algorithm; ordinary processing supplies a
  successful policy callback without any checked-error conversion or panic.
- `GroupCrdtState` and its inner state derive `Clone` outside test builds so an
  application can attempt processing transactionally and retain its old view
  when a policy or CRDT check fails.
- `process_checked_mut` preserves the caller's state on every returned error.
  Ordered operations borrow their causal predecessor for validation and prepare
  a new membership snapshot before mutating the graph. Resolver rebuilds run on
  an isolated copy and replace the caller's view only after success. Existing
  consuming entry points share this preparation and consume their owned state
  directly when rebuilding. Validation only copies a temporary graph when its
  causal dependencies differ from the current heads, and `heads` queries the
  GraphMap directly instead of cloning and converting it into a Graph.
- Membership snapshots share an immutable hash tree built from standard-library
  `Arc` nodes. Updating one member copies its hash path instead of every retained
  member. The member-state API, generic bounds and serialized `members` map stay
  compatible with the original representation, including collision handling.
- Concurrency components are found with a linear topological scan. A serial cut
  occurs when every processed tip has an edge to every unprocessed root; the
  vertices between cuts form the original connected components of concurrency.
  Resolver lookup indexes those components, builds their induced graphs directly
  and limits filter reachability to the component. State replay still uses the
  original rules, including when validating a pruned predecessor whose stored
  snapshots may have been changed by a concurrent correction.

StrongRemove's conflict rules, state transitions, and existing tests are unchanged.
Additional tests compare every five-vertex DAG against the original concurrency
algorithm, replay the existing resolver fixtures through the original whole-graph
algorithm, and check historical snapshots and both directions of the original
serialized member-map format. The product mapping and verification entry point live in
`src/management_auth.rs`; see the MIOPUNCH-23 validation note.
Allocation and signed-record persistence/reopen measurements for this change
are in `docs/notes/2026-11-28-management-auth-copy-cost.md` at the repository root.

The 2026-11-29 durable-store follow-up adds `prepare_checked` and
`apply_prepared`. Ordered preparation retains a checked operation and membership
snapshot, allowing an external transaction to commit before the graph changes.
Concurrent rebuilds retain their isolated result. The prepared preview merges
unconsumed heads for custom resolvers. Callers apply a preparation only to the
unchanged state from which it was prepared. MioCube's store serializes those
updates and publishes them after SQLite COMMIT, including when its waiter is
cancelled. Existing processing interfaces and error enums remain available.
See `docs/notes/2026-11-28-management-auth-copy-cost.md` in the containing
repository for current allocation comparisons and semantic checks.
