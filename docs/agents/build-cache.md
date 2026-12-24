# Rust build cache

Use one **200 GiB** budget for the repository's entire `target/`. Ordinary
`run`, `quick` and workspace tests reuse the root cache. Parallel checks use
stable lanes at `target/lanes/{nsh,win,wasm,rtc}` for NSH, Windows, browser
WASM and host `rtc-probe` respectively. Each has its own `.miocube-build.lock`.
Each lane keeps its own Cargo artifacts and incremental IR. Eligible compiler
outputs can be reused across lanes through `target/.sccache/`. Never copy `target/`,
`deps` or incremental files into a lane or receipt directory.

These requirements also cover throwaway drivers, worktrees and delegated work.
The invocation's location does not justify a new cache. Run Rust unit and
integration tests directly through `scripts/cargo_cache.py run -- test ...`
under the shared lease rather than creating per-ticket Python test wrappers;
Cargo owns invalidation between invocations without a second persistent
dependency graph.

Select the package with `-p`, the target with `--lib`, `--bin` or `--test`, and
only the required features. During iterative edit/compile-fix loops, check only
the modified library or package target (e.g. `check --lib`,
`check --target x86_64-pc-windows-gnu --lib`, or `check -p miocube-onboarding --lib`),
never `--workspace --tests` on each fix iteration; run `--workspace --tests`
once at the final acceptance gate after targeted checks pass. When verifying
multiple test targets under the same feature set, pass all `--lib` and
`--test <name>` flags in a single `cargo_cache.py run` invocation rather than
splitting them into separate sequential Cargo commands; for `miocube-onboarding`
unit tests, run `--lib` without duplicating `--bins`.

Never alternate `cargo` invocations from two worktrees whose workspace path or
path-dependency sources (`vendor/*` or root library crates) differ against the
same `target/`. Cargo keys `.fingerprint` metadata on workspace paths and
dependency mtimes/hashes, so alternating worktrees invalidates the dependency
chain on every lock handoff (`rebuilt >= 8` ping-pong). `scripts/cargo_cache.py`
and `scripts/build_nsh_windows.py` enforce this by refusing to run inside a
linked git worktree unless `--allow-worktree-build` is passed explicitly.
Parallelize read-only scouting, no-Cargo code drafting in worktrees, and
read-only reviews freely; run Cargo compilation and tests on the primary
checkout per wave.

The root package contains the SDK and its test CLI. The auxiliary programs
are explicit targets of `miocube-native-tools`, outside the default root test
selection. Build them with `-p miocube-native-tools --bin <name>`; the shared
command helper also selects their package for existing build drivers. Workspace
checks include the tools and forward the existing hook features. Binary unit
tests remain enabled for the programs that contain them.

Keep each tool version under `.artifacts/tools/`; check the installed versions
and receipts before reporting a missing tool. Do not depend on temporary or
ticket-specific installations.

The standalone wasm-bindgen 0.2.129 tool lives at
`.artifacts/tools/wasm-bindgen/0.2.129/wasm-bindgen`, backed by the shared immutable
store. Browser builders and fixtures prefer this path; `receipt.json` beside it
retains the original release and binary identity. It is independent of Cargo's
cache and historical run directories.

CLI integration tests accept `MIOCUBE_TEST_CLI` for a verified pin and otherwise
retain Cargo's normal `CARGO_BIN_EXE_*` behavior. Browser fixtures and kernel
labs receive the selected artifact paths from their runner. `--strip-debug`
transforms an owned deployment copy and removes it after its runtime owner ends.

Build from the repository root with `--locked`; add `--offline` when the
dependencies are available locally. Keep the committed toolchain, profiles and
stable linker paths. Routine checks, tests, Windows NSH builds and pre-commit
gates run through the shared cache entry points. Omit `--output` to use rotating
receipts in `.artifacts/receipts/`. Rotation skips active receipts, so concurrent
runs can temporarily exceed the 3-directory retention limit.

```sh
# Inner-loop incremental checks:
rtk proxy python3 scripts/cargo_cache.py quick
rtk proxy python3 scripts/cargo_cache.py quick --nsh
rtk proxy python3 scripts/cargo_cache.py quick --win
rtk proxy python3 scripts/cargo_cache.py quick --wasm

# Offline parallel tests, with optional platform checks:
rtk proxy python3 scripts/cargo_cache.py fast-test
rtk proxy python3 scripts/cargo_cache.py fast-test --with-cross
rtk proxy python3 scripts/cargo_cache.py cross-check

# Rerun matching cases without changing packages. At least one Rust test must run:
rtk proxy python3 scripts/cargo_cache.py fast-test -- -E 'test(offline_replica)'

# Batched tests or explicit Cargo commands:
rtk proxy python3 scripts/cargo_cache.py run -- \
  test --locked --offline -p miocube-native --lib --test admission_it --jobs 2

# Fetch and lock dependencies for selected targets before offline checks:
rtk proxy python3 scripts/cargo_cache.py run -- \
  fetch --target x86_64-unknown-linux-gnu --target wasm32-unknown-unknown

# Windows MioCube-Onboarding.exe via host mingw-w64 + lld (no Docker required):
# Use --debug for daily functional debugging/verification; --fast-release for
# incremental opt-level=2 performance/FPS experiments; --release for final sign-off.
rtk proxy python3 scripts/build_nsh_windows.py --debug
rtk proxy python3 scripts/build_nsh_windows.py --fast-release
rtk proxy python3 scripts/build_nsh_windows.py --release

# Pre-commit full check matrix (default workspace tests + dynamically discovered
# rtc-probe tests/tools + NSH host and pure UI + browser WASM + optional Windows targets):
rtk proxy python3 scripts/cargo_cache.py gate --with-windows
```

Use `--features` with any quick scope. Use `-p` for workspace checks only;
`--nsh`, `--win` and `--wasm` already select a manifest and lane. Host
`quick` and `fast-test` with `--features rtc-probe` use the RTC lane.
`gate` runs lanes concurrently and keeps steps in order within each lane.

`fast-test` defaults to all MioCube host packages in the main workspace.
Use `--include-vendor` for the full workspace (including `vendor/*`); explicit
`-p` selections take precedence. Workspace (`--lib --tests`) and NSH (`--lib`)
build concurrently while Python and Node tests run. Each Rust suite releases
its own build lease and starts testing as soon as its binaries are ready.
Nextest prioritizes long history, rotation and file transfer cases, skips
ignored tests and never retries. Use `-j N` to limit test threads per suite.
Without nextest the runner uses `cargo test --no-fail-fast`.

`cross-check` runs pure NSH UI, Windows NSH binaries/library/tests, browser
WASM and Android Kotlin/D8 checks. `fast-test --with-cross` overlaps these
with local tests, queuing pure UI after the NSH suite. Both commands accept
`--no-android`; a missing Android builder, SDK or kotlinc reports a skip.

Use `--rust-only` to skip Python and Node, `--no-nsh` to skip NSH tests, and `--no-it`
for Rust libraries only. `-p`, `--features` and repeated `--test` select workspace
targets. To reuse a warm build, keep those options unchanged and pass nextest
filters after `--`. Only the run command receives the filters.

`fast-test` counts Rust tests that passed or failed across all requested Rust
suites (`rustExecuted` in `summary.json`). A workspace match is enough even if
NSH matches nothing. Skipped or ignored tests, builds and Python or Node tests
don't count. If the total is zero, `fast-test` exits 1 and reports
`empty Rust test selection` in the terminal, `summary.json` and `failures.txt`.
This rule applies to nextest and the libtest fallback, not to the build-only
`cross-check`.

`fast-test` and `cross-check` finish independent work after failures and
return 1 if any group failed. Their receipts under `.artifacts/receipts/`
include `failures.txt` and `summary.json`. Use `totalSeconds` for wall time:
`compileSeconds` and `executionSeconds` overlap, so don't add them together.

`.cargo/config.toml` uses `[profile.dev.package."*"]` for non-workspace
dependencies and explicit `[profile.dev.package.<name>]` overrides for all
ten vendored workspace crates, `miocube-core` and `miocube-types`. These use
`opt-level = 2` in dev/test to speed up transport and DAG replay. External
dependencies and the ten vendored overrides use `debug = 0` to reduce DWARF
generation and linker I/O. MioCube code, including the two optimized libraries,
keeps `debug = "line-tables-only"` for backtrace locations. Hosts, CLI, browser
and native integration tests retain level 0 and incremental builds.

### Optional local compiler cache

`build_environment` looks for an executable `sccache` on `PATH`, then in
`~/.local/bin`. With a compatible version (0.21.0 or newer), the runner
serializes startup on `target/.sccache/server.sock` and probes the local disk
backend before setting `RUSTC_WRAPPER`. Each probe command has a two-second
timeout. A missing tool, a socket path over 107 bytes or a failed probe leaves
Cargo unwrapped. Set `MIOCUBE_NO_SCCACHE=1` to skip discovery and startup.

The runner uses client-side compilation and a local disk cache only. It
ignores external sccache configuration except for `SCCACHE_CACHE_SIZE`
(default `30G`, part of the 200 GiB budget). The running server uses the
size set at startup. Late server startup failures allow local compilation.
Keep `CARGO_INCREMENTAL=1` across routine dev/test/check commands and lanes:
`SCCACHE_ALLOW_INCREMENTAL=1` leaves incremental compilations uncached while
allowing matching non-incremental dependencies to hit the shared cache. Explicit
`--release` builds pass `CARGO_INCREMENTAL=0` so `[profile.release]` ThinLTO
(`lto = "thin"`, `codegen-units = 16`, `strip = "symbols"`) runs cleanly without
disabling ThinLTO. `--fast-release` uses `[profile.release-fast]` (`opt-level = 2`,
`lto = false`, `codegen-units = 16`, `incremental = true`) for fast optimized
performance iteration.

> Known size debt (`--fast-release` without ThinLTO): `miocube-cli` currently depends
> directly on the monolithic `miocube-native` crate, causing unpruned `.text` growth
> (`miocube.exe` 4.9 MB → 70 MB, `MioCube-Onboarding.exe` 48 MB → 124 MB) when LTO is
> disabled. Follow-up refactor: split `miocube-native` into thinner domain/IPC crates
> so CLI and desktop host do not pull unused modules without LTO.
invalidating debug/check incremental caches.
Different targets, features or compiler inputs can still require compilation.
Cargo's Fresh count and sccache hits measure different things.

### Build leases and cache limits

The entry point serializes compilation within each lane, checks free space and cache size,
automatically bounds linked executables per profile to the 3 newest outputs
(while preserving all executables emitted in the current invocation and active
`.rlib`/`.rmeta` dependencies), and records Cargo's actual `fresh`/rebuilt
artifact counts and raw logs. Its defaults require 10 GiB free and bound the
shared cache to 200 GiB before starting another build.
If either threshold is hit, inspect usage first. Only with explicit
approval, set `MIOCUBE_MAX_CACHE_GIB` in the command or
shell environment to override the cache limit for all shared-lease builders.
For `cargo_cache.py run`, an explicit `--max-cache-gib` takes precedence. The
cache path, lease and free-space requirement still apply.

Host Linux ELF linking uses `scripts/linux-mold-linker.sh` (`mold` when installed,
otherwise `cc`). For Windows PE/COFF, `scripts/windows-lld-linker.sh` uses host
Clang with MinGW libraries, preferring the active Rust toolchain's `rust-lld`
then system `ld.lld`. This avoids Debian MinGW GCC's hard-coded `--with-ld`,
which can silently select GNU `ld` despite `-fuse-ld=lld`. If Clang, the MinGW
library path or both LLD options are unavailable, the script falls back to
MinGW GCC. Neither wrapper changes `RUSTFLAGS` or splits crate fingerprints.

The entry point refuses a per-case target unless `--isolation-reason` explicitly names
the reason for isolation. For this project, use a separate target only for a
genuine toolchain or ABI difference. Isolation does not permit copying
the existing target tree. Preserve the reason and remove the regenerable isolated
cache when its required artifact has been pinned and its owner has no live jobs.

Keep `.cargo/config.toml` dev/test/release profiles unchanged between routine commands.
Dev/test profiles keep incremental IR reusable for local edits, while `[profile.release]`
optimizes final artifacts for size with ThinLTO, single codegen unit, symbol stripping,
and `panic = "unwind"` (required by Win32/Android `catch_unwind` FFI boundaries). Do not vary
`CARGO_PROFILE_*`, `CARGO_INCREMENTAL`, or Rust flags to speed up one isolated
check. Distinct platforms, intentional features and source changes can require
compilation; repeated identical inputs should report zero rebuilt artifacts.
The entry point rejects caller-supplied Rust flags and compiler wrappers as well as
dev/test profile overrides. A required alternative compiler setup needs its own
documented workflow, rather than changing routine cache inputs.
Prefer declared Cargo package/target selections over temporary manifests.
Specialized frozen-SDK consumers retain their verified dependency and lock
records. Validate source, lock, tool and artifact preconditions before Cargo;
abort on failure rather than resolving another graph or continuing.

The native library emits only `rlib` in ordinary builds. Cargo then stores each
dependency graph in a distinct hashed library file. Do not restore the mixed
`rlib`/`cdylib` default: it emitted an unversioned dependency library that one
feature/test graph could overwrite while another graph remained marked Fresh.

For a batch of runtime cases, build each required SDK graph once and reuse its
verified, pinned artifacts. Rebuild only for a selected source, toolchain,
feature, profile or platform change. Changing a JavaScript-only capability
snippet requires its WASM/bindgen refresh, not an unrelated Native rebuild.
Check reusable artifacts and the batch's storage budget before starting; a brief
declaration is sufficient, not another planning or receipt framework. A new issue
number or output directory does not change a graph. The root package's CLI
supports its integration tests; auxiliary binaries belong to the tools package.
Select required targets and account for dev-dependency features. Once a test
executable is pinned, runtime retries verify and reuse that pin.
Investigate unexpected dependency rebuilds before starting another case. Do not
prune a graph's executable after each case and then rebuild it for the next case;
pin once and use the verified pin. Compilation failures with zero artifact
messages are not cache-hit evidence.
Keep command exits, selected inputs (including applicable `.d` records) and logs
needed to reproduce the result. Reuse an existing passing result when its inputs
are unchanged. Where a frozen consumer verifies source or artifact identity,
keep the required hashes with the original receipt; do not rehash inputs or add
a new receipt layer for routine checks.

## Frozen client builds

For `--inputs`, capture the repository-relative paths returned by the selected
driver's `input_paths()` and their SHA-256 digests before the batch. Both
`scripts/build_native_client.py` and `scripts/build_browser_client.py` use the
shared inventory in `scripts/frozen_build.py`. It includes that module,
`.cargo/config.toml`, `scripts/linux-mold-linker.sh` and
`scripts/windows-lld-linker.sh`. Missing or changed inputs stop the build
before Cargo. The incremental browser stamp tracks the shared module and
Linux host linker, not the Windows cross-linker. Refresh a stale stamp with
`scripts/build_browser_client.py --if-needed` using the intended profile and features.

Use the frozen `build.json` only when `exit` is 0. `cargoExit` records Cargo
alone (null if no result was obtained). The final status also requires
post-build input and dependency checks, successful pinning, independent
readback and a clean Cargo lease exit. Native checks the executable or
deployment archive and, with `--pin-library`, the SDK library. Browser checks
`compiledPin` against `compiledSHA256` and verifies the entire pinned
wasm-bindgen package against its manifest. A failed receipt can list partial
outputs; inspect its `reason` and retained logs before retrying.

## Native toolchain ABI boundary

Containerized Linux builders (such as the now-retired Ubuntu 24.04/WebKitGTK
Tauri desktop builder) can produce host build scripts and proc macros requiring
GLIBC 2.39 while the ordinary host runs Debian with GLIBC 2.36. An explicit
Rust `--target` does **not** isolate Cargo's host artifacts under `debug/`;
sharing those host outputs across mismatched libc systems can make a later
Windows/WASM/native build execute an incompatible cached ELF.

Any future different-libc containerized Linux builder must therefore keep one
stable image-identified cache leaf under `target/.miocube-toolchains/` inside
the same outer repository cache lease and total disk budget—never a per-run
cache, and never by copying `target/`. The normal Debian/native, Windows cross,
WASM and Android graphs retain their existing shared locations and profiles.

If an incompatible host build script or proc-macro artifact is ever introduced,
repair is limited to the inventoried incompatible host fingerprint metadata,
archived before invalidation and checked against host-visible processes.
Dependency libraries, executables and immutable pins are preserved; Cargo
regenerates the invalid entries with the baseline toolchain when needed. Never
repair this by repeatedly cleaning whichever package fails next, changing Rust
flags, or deleting `deps/`.

## Immutable artifact storage

Keep one byte copy of an identical SDK output across receipt directories:

```sh
rtk proxy python3 scripts/pin_artifact.py target/debug/my-sdk /tmp/my-run/pinned/my-sdk
```

Build drivers import `pin_artifact` and call it while they hold the Cargo lease.
The helper hashes and copies the mutable source into `.artifacts/sha256/` once,
verifies it, makes it read-only, and hardlinks per-run paths from that independent
object. Subsequent identical outputs reuse that object. It never hardlinks to
the mutable Cargo inode, overwrites an existing pin, or silently falls back to a
full copy on another filesystem. It rejects a changed source, corrupt object,
insufficient free space (10 GiB reserve), or growth past the default 6 GiB budget
for the whole `.artifacts/` tree. Hardlinked data counts once. Under
`.artifacts/runs/`, shared runs and complete Web App releases
(`web-app-<time_ns>-<pid>/web-app/`) each keep their own latest three.
A shared run reserves a slot when created or pinned; a Web App reserves a
slot only after its verified files are published together. Publishing in
one group does not rotate the other. Explicit `cargo_cache.py prune` applies
`--keep-versions` to each group separately. Both paths skip active runs and
leave `.artifacts/tools/` untouched. They garbage-collect unreferenced
`.artifacts/sha256/` blobs (`st_nlink == 1`). Review retention before changing the
budget; do not create per-ticket stores to bypass it.
Include this helper in the build driver's frozen inputs.

Pins are immutable even if their original mode allowed writes. Never overwrite,
chmod or strip a pin or store object: every link shares its inode. Make a separate
owned deployment copy for transformations, and remove that copy when its runtime
owner has finished. When reusing a frozen build, reference its original receipt
and identity rather than computing them again. Do not pin
every Cargo `Fresh` executable when the case only needs one selected program, or
copy sources and binaries per scenario.

The store is an evidence store, not compiler cache, and is excluded from Git.
Garbage collection requires a reference/retention review; `cargo clean` cannot
manage it. A store object whose receipt links remain needs no additional copy.

## Cleanup

Inspect capacity before choosing cleanup:

```sh
rtk proxy python3 scripts/cargo_cache.py inspect
rtk proxy python3 scripts/cargo_cache.py prune --keep-versions 3
rtk proxy python3 scripts/cargo_cache.py cleanup-incremental
```

Both cleanup commands cover the root and lane caches, including target triples,
and refuse cleanup while a build or Rust test lease is active.
`inspect` and the before/after snapshots from `prune` report `sccacheBytes`
as a **subset** of `cacheBytes`. After ordinary cleanup, root `prune` trims
the oldest recognized sccache entries only if the total cache or the sccache
allocation is still over budget. It lists removed keys in
`removedSccacheEntries`. If the server is listening or its status cannot be
checked, `sccacheDeferred` means to wait for server shutdown and rerun
`prune`. Neither command removes the socket or the cache directory.

`prune` keeps at most the 3 newest linked executables (including `deps/*.wasm`),
receipts and artifact runs per family (`--keep-versions 3`), removes dead
`release/incremental` directories inside managed or previously built Cargo target
layouts (release builds disable incremental compilation), bounds `debug/incremental`
to 1 session per crate family (`--keep-incremental 1`, or `0` to remove all), and
prunes superseded crate compilation units (`.rlib`/`.rmeta`/`.dll`/`.dll.a` paired
by unit hash) beyond `--keep-libs 2` outside the active 48-hour window
(`--protect-hours 48`). Every managed Cargo build entry point (`cargo_cache.py`,
`build_nsh_windows.py`, `build_browser_client.py`, `frozen_build.py`) records both
fresh and rebuilt `deps/` unit hashes and target names in
`<lane>/.miocube-active-units.json`, so recently reused `fresh: true` dependency
closures remain protected even when their `.fingerprint` was compiled earlier.
Incremental cleanup removes only top-level compiler IR caches and refuses while
this repository has live Cargo/rustc processes. It retains executable artifacts,
libraries, dependency information, toolchains and proof files. Do not run blanket
`cargo clean`, delete all `deps`, strip accepted originals, or delete another
agent's active target. Remove idle executables only from an explicit reviewed
list, retaining useful
dependency libraries so cleanup does not trigger a complete rebuild. Retain
programs, tools and pins for current consumers, actual publication or required
reproduction. A newest-per-family rule, a historical log/receipt mention or a
different fingerprint is not a retention reason. Keep original logs and provenance
without retaining every regenerable executable. Consolidate immutable copies
while preserving paths still required by consumers; never hardlink a pin to
mutable Cargo output. Check host-visible processes/open files first: sandbox
`/proc` can hide other agents. Record the exact deletion list, exclusions and
actual freed blocks; reuse valid checks.

The 2026-10-21 cleanup removed 220 reviewed obsolete shared-cache executables
(28.24 GiB) and consolidated 59 duplicate immutable SDK copies (3.60 GiB). It
retained dependency libraries, depfiles and all SDK paths. A repeated controlled
library build reported 527 Fresh artifacts and zero rebuilt artifacts. See the
audit receipts under
`/tmp/wsl-disk-audit-20261021/` for the exact exclusions and hashes. The persistent
policy is to budget and reuse graphs/pins; temporary audit paths are not a new
build dependency.
