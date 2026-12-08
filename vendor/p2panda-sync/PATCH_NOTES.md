# p2panda-sync 0.8.2 local patches

The upstream 0.8.2 protocols replace the 0.7.1 manager implementation. Session
orchestration is now in p2panda-net; its 0.8.2 session-management rewrite
includes the upstream #1612 leak and full-channel delivery fixes. Consumers of
the old sync `Manager`/`manager` APIs must migrate to the p2panda-net session
interfaces.

The retained MioCube adaptations are:

- `p2panda-store` defaults remain disabled so shared-core and browser consumers
  can use its traits without SQLite. Native applications opt in via the
  `native-sqlite` feature; `test_utils` enables its SQLite-based fixtures.
- `futures-channel/sink` is explicit, rather than relying on a native SQLite
  dependency to enable it transitively.
- The log-sync sent-byte metric measures the borrowed body length without
  copying its payload; the recorded header and body byte counts are unchanged.
