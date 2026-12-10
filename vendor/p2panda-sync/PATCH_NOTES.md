# p2panda-sync 0.8.2 local patches

The upstream 0.8.2 protocols replace the 0.7.1 manager implementation. Session
orchestration is now in p2panda-net; its 0.8.2 session-management rewrite
includes the upstream #1612 leak and full-channel delivery fixes. Consumers of
the old sync `Manager`/`manager` APIs must migrate to the p2panda-net session
interfaces.

The retained MioCube adaptations (`055ab0b6..b5aac07a`) are:

- **WASM / SQLite feature isolation (`Cargo.toml`, `+9 / -1`)**:
  - `p2panda-store` defaults remain disabled (`default-features = false`) so
    shared-core and browser consumers can use its traits without SQLite. Native
    applications opt in via the `native-sqlite` feature; `test_utils` enables
    its SQLite-based fixtures and macros.
  - `futures-channel/sink` is explicit, rather than relying on a native SQLite
    dependency to enable it transitively.
  - Self dev-dependency enables `test_utils` and `ingest` for unit tests.
- **Protocol driver patches (`src/protocols/{mod.rs,log_sync.rs,topic_log_sync.rs}`, `+399 / -232` total; no wire-format changes)**:
  - `src/protocols/mod.rs` (`+60 / -0`): adds `PendingSend<M, C>` /
    `PendingFlush` so an outbound frame and its completion metadata survive
    cancelled `tokio::select!` polls across `poll_ready` → `start_send` →
    `poll_flush` without dropping or duplicating writes.
  - `src/protocols/log_sync.rs` (`+173 / -168`):
    - Merges sequential `SendHave`/`ReceiveHave` and
      `SendPreSync`/`ReceivePreSyncOrDone` states into concurrent bidirectional
      `ExchangeHave` and `ExchangePreSync` phases (`tokio::try_join!` over
      `send_message` / `receive_message`) so rendezvous or backpressured
      transports cannot deadlock.
    - Drives outbound operation and `Done` frames in `Sync` through
      `PendingSend` with explicit `done_sent` / `done_received` tracking,
      saturating `u32` byte accounting in `pre_sync_message` / `payload_size`,
      and borrowed-body sent-byte counting without copying payloads.
    - Adds `pre_sync_keeps_operations_when_bytes_are_zero_or_exceed_the_wire_range`
      and rendezvous-channel bidirectional sync tests.
  - `src/protocols/topic_log_sync.rs` (`+166 / -64`):
    - On initial `LogSync` failure, closes the sink with `now_or_never()` so
      error propagation does not stall behind a blocked flush.
    - Drives live-mode outbound frames via `PendingSend`, advancing
      `sent_live_bytes` / `sent_live_operations` only after flush completion,
      gating new `live_mode_rx` reads while closing or flushing, and processing
      remote `Close` without waiting for a pending live write.
    - Adds `live_remote_close_does_not_wait_for_pending_write` and timeout
      guards on post-`PreSync` stream EOF.

Future upgrades must verify whether upstream `p2panda-sync` has adopted
cancellation-safe send/flush, concurrent bidirectional `Have`/`PreSync`
exchange, and non-blocking live-mode close handling before dropping these
protocol driver patches.
