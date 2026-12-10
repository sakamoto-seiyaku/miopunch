# MioCube patch to js-sys (`0.3.106`, frozen)

This is the crates.io `js-sys` `0.3.106` source from `wasm-bindgen` revision
`165586f854c852bcbc4d14d8a75a0a0e0d0abc12` (`crates/js-sys`), frozen in place to
match the workspace's pinned `wasm-bindgen 0.2.129` ABI. Its original licenses
and default executor are retained.

## Local patches (`055ab0b6..b5aac07a`)

- **Browser cooperative executor (`src/futures/mod.rs` `+11 / -2`,
  `src/futures/browser_queue.rs` `+152 / -0`)**: `miopunch-browser-probe`
  selects `miocube-browser-executor` for its browser WASM graph.
  `wasm-bindgen-futures` re-exports this crate's executor, so direct spawns and
  Rust futures exported as JavaScript promises share the same ready queue.
  Sparse work stays on the microtask path; once accumulated ready work reaches
  the `10 ms` cooperative budget (`READY_WORK_BUDGET_MS = 10.0`), the queue
  posts one `MessageChannel` task to continue in a later host turn. The budget
  is checked between polls and neither interrupts a single poll nor chooses
  which host callback runs next. The scheduler continues queued work even when a
  poll throws, and the original exception is still reported. No transport or
  service-specific timing is involved.
- **Promise & TypedArray safety fixes (`src/lib.rs` `+64 / -23`)**:
  - `PromiseState<T>` (`From<PromiseState<T>> for Result<T, JsValue>`): uses
    direct `fulfilled_value` / `rejection_reason` getters so JavaScript `null`
    and `undefined` settlement values or rejection reasons are returned as
    values instead of panicking on `Option::unwrap()`.
  - TypedArray copies (`raw_copy_to_ptr`, `raw_copy_to_ptr_with_len`,
    `copy_to`, `copy_to_uninit`, `to_vec`, `initialize_copy_destination`, plus
    `typed_array_copy_tests`): zero-initializes the exact destination extent
    before forming a mutable Rust slice and bounds the JS copy via
    `self.subarray(0, len)` so resizing/shrinking or overlapping copies cannot
    expose uninitialized memory or overrun the destination.
- **Manifest (`Cargo.toml` `+1 / -1`)**: adds the `miocube-browser-executor`
  feature and removes `test = false` under `[lib]` so library unit tests
  (including `typed_array_copy_tests`) are enabled.

## Upgrade verification

When upgrading `wasm-bindgen`, check whether upstream `js-sys` already bounds
sustained microtask work and includes the `PromiseState` `null`/`undefined` and
TypedArray copy/initialization fixes before carrying these patches forward.
Validate with the current repository entrypoints (the legacy
`scripts/check_browser_executor.mjs` script has been removed):

- Library unit tests (including `typed_array_copy_tests`):
  `rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p js-sys --lib`
- Browser WASM check & gate (`browser-wasm` / `browser-wasm-rtc-probe`):
  `rtk proxy python3 scripts/cargo_cache.py quick --wasm` and
  `rtk proxy python3 scripts/cargo_cache.py gate`
- Dedicated queue-scheduling WASM probe source:
  `browser-probe/examples/browser_executor.rs` (build/check with
  `--manifest-path browser-probe/Cargo.toml --target wasm32-unknown-unknown --example browser_executor`)
- Headless Chromium browser integration suite (validates end-to-end browser WASM
  integration; does not assert the `10 ms` scheduling slice budget directly):
  `rtk proxy python3 scripts/verify.py l3 --only browser`
