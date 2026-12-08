# p2panda-auth 0.8.2 local patches

This crate uses the upstream 0.8.2 implementation and retains the MioCube
extensions from the 0.7.1 fork:

- Membership snapshots use an immutable, `Arc`-shared hash tree. Updating a
  member copies its hash path rather than every member in every historical
  snapshot. Hash collisions and the serialized member-map representation are
  retained. The optimized concurrency-component and StrongRemove resolver paths
  are also preserved.
- `process_checked`, `process_checked_mut` and `prepare_checked` validate an
  application policy against the operation's causal predecessor, before
  publication. Mutable processing leaves the caller's state unchanged on an
  error. A preparation can be committed with `apply_prepared` only to the same
  unchanged source state; its preview includes other global heads.
- All processing APIs reject duplicate operation IDs as in the MioCube 0.7.1
  fork, rather than treating ordinary `process` as idempotent as upstream does.
- Nested-group cycle detection uses the operation's causal predecessor. This
  rejects causally visible cycles without rejecting concurrent operations in a
  delivery-order-dependent way.
- The 0.8.2 group-scoped heads and missing-dependency checks are retained.
  Their traversal avoids deep-copying the graph or all individual members.
  Missing dependencies produce `GroupCrdtInnerError::StatesNotFound`; a
  non-create action on an unknown group produces an `UnrecognisedActor` state
  error rather than reaching the membership-state panic.

## Consumer contracts

`GroupCrdtError` and `CheckedGroupCrdtError` retain the 0.7.1 fork's generic
parameters, variants and typed resolver error. `heads()` and `heads_filtered()`
retain their original global-tip semantics. Use `heads_for_groups()` for the
0.8.2 group-scoped graph tips.
