# MioCube patch to js-sys

This is the crates.io `js-sys` 0.3.106 source from wasm-bindgen revision
`165586f854c852bcbc4d14d8a75a0a0e0d0abc12` (`crates/js-sys`). Its original
licenses and default executor are retained.

`miopunch-browser-probe` selects `miocube-browser-executor` for its browser
WASM graph. `wasm-bindgen-futures` re-exports this crate's executor, so direct
spawns and Rust futures exported as JavaScript promises share the same ready
queue. Sparse work stays on the microtask path; a sustained queue uses one
posted `MessageChannel` task to continue after a bounded work slice. The budget
is checked between polls and neither interrupts a single poll nor chooses which
host callback runs next. The scheduler continues queued work even when a poll
throws, and the original exception is still reported. No transport or
service-specific timing is involved.

When upgrading wasm-bindgen, check whether js-sys already bounds sustained
microtask work and run `scripts/check_browser_executor.mjs` against its example
package before carrying the local queue forward.
