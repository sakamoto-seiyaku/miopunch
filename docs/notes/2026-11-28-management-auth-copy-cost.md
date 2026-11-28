# Management authorization copy cost

The native signed-record path previously cloned `ManagementAuth` to stage a
durable commit, cloned its `GroupCrdtState` again to preserve failed acceptance,
then copied the graph, filter sets and historical membership snapshots before
checking whether causal reconstruction was necessary. This repeated for each
ordered append and each replayed record. The underlying CRDT is the pinned
p2panda `083b48215964e92a564f3c83a1c607b00e94aa64` fork.

`GroupCrdt::process_checked_mut` now borrows the existing state for validation.
An ordered append prepares its membership snapshot before inserting anything;
all returned errors leave the caller's state unchanged. A concurrent operation
still validates against a separately reconstructed causal predecessor. A
resolver rebuild operates on an isolated copy and replaces the live state only
after success, including for custom resolvers that mutate their input and then
fail. The original `process`, `process_checked`, error enums and callback order
remain available. Head lookup now reads GraphMap's outgoing neighbors instead
of copying and converting the entire graph.

`ManagementAuth` uses the new explicit mutable entry point. Its log heads,
retained signed originals and verified header projection advance only after
CRDT acceptance. The store's one staging clone remains: SQL errors, cancellation
and rejected operations must not expose uncommitted authority. COMMIT publication
and recovery code are unchanged by this change.

## Measurement

`tests/management_auth_cost.rs` uses fixed Ed25519 identities and valid signed
management records, a fixed three-member projection, and 128/512 retained
operations. After Create and one Add, it alternates promotion/demotion of an
ordinary target. Each native-store append uses the actual ingest/apply/SQLite
COMMIT path. Reopen reconstructs the committed authorization from disk. The
concurrent cases append a root demotion and a daily-administrator removal from
the same predecessor, in both arrival orders, and assert that StrongRemove
filters the removal and retains the target.

The test's global allocator counts cumulative requested allocation/reallocation
bytes, including SQLite worker threads. These are allocation traffic, not peak
or retained heap size. Fixture construction and branch-clone setup are excluded;
signature verification and persistence are included. Elapsed wall time comes
from the unoptimized project test profile and is sensitive to other work on the
machine. No runtime/profile/allocator flags or dependencies were added.

| Scenario | Records | Before allocation bytes | After allocation bytes | Before elapsed ms | After elapsed ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Auth ordered append | 128 | 60,486,592 | 4,099,642 | 970 | 929 |
| Auth ordered append | 512 | 924,215,760 | 16,398,538 | 4,455 | 4,063 |
| Store single-record append | 128 | 105,128,013 | 45,714,423 | 2,509 | 2,577 |
| Store single-record append | 512 | 1,570,726,745 | 613,994,891 | 11,576 | 11,170 |
| Store reopen | 128 | 60,777,692 | 4,336,632 | 972 | 968 |
| Store reopen | 512 | 924,908,836 | 16,872,992 | 4,506 | 4,164 |
| Demote then concurrent remove | 128 | 14,840,176 | 13,902,720 | 116 | 126 |
| Remove then concurrent demote | 128 | 14,840,112 | 13,902,720 | 107 | 118 |
| Demote then concurrent remove | 512 | 190,035,212 | 186,288,540 | 1,475 | 1,614 |
| Remove then concurrent demote | 512 | 190,035,212 | 186,288,540 | 1,619 | 1,680 |

At 512 records, ordered authorization/reopen allocation traffic fell about
98.2%; durable single-record append fell 60.9%. These measurements establish
the allocation reduction; they do not establish a concurrent-rebuild CPU
improvement. StrongRemove's reconstruction and retained historical membership
snapshots remain, as does the durable staging copy. Head scans still grow with
history, so this does not claim constant-time append or eliminate all quadratic
work. Separate orderer changes are outside this measurement's scope.

## Reproduce and semantic verification

Build the selected targets under the existing shared Cargo lease:

```sh
rtk proxy python3 scripts/cargo_cache.py run --output /tmp/auth-copy-build -- \
  test --locked --offline -p miopunch-native-probe --lib \
  --test management_auth --test management_store --test auth_compatibility \
  --test management_auth_cost --no-run --jobs 2
```

Run the resulting `management_auth_cost` executable with
`--ignored --nocapture --test-threads=1`. The test is ignored in ordinary runs.
Run `management_auth`, `management_store`, `auth_compatibility`, and the library
executable filtered to `management_store::tests::`. These passed respectively
7, 7, 4 and 3 tests. Coverage includes both StrongRemove arrival orders, signed
policy/log rejection, replay, durable quarantine, byte-preserving projection,
all interrupted commit checkpoints, and cancellation while SQLite COMMIT owns
the transaction followed by same-node authority use.

The compatibility tests retain the original consumer's exhaustive error match,
exercise the causal callback through both checked entry points, and verify
unchanged serialized CRDT state after policy, group and destructive-resolver
errors, followed by a valid append. Local build receipts are
`/tmp/auth-cost-before-fixed/receipt.json` and
`/tmp/auth-cost-final-build/receipt.json` (final: 465 Fresh, 8 rebuilt artifacts).
The pinned fork's 50 existing unit tests also passed, including nested groups,
cycles, both StrongRemove filters, mutual removals and serialization; its
selected build receipt is `/tmp/auth-vendor-tests/receipt.json` (85 Fresh,
6 rebuilt artifacts).
