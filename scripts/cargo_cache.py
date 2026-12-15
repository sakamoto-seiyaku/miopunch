#!/usr/bin/env python3
"""Unified Cargo cache, fast incremental checks, bounded receipts, and artifact pruning."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from contextvars import ContextVar
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
import xml.etree.ElementTree as ET

from pin_artifact import (
    artifact_bytes, create_active_directory, create_artifact_directory, directory_is_active,
    pin_artifact, prune_runs,
)

ROOT = Path(__file__).resolve().parents[1]
ARTIFACTS = ROOT / ".artifacts"
NODE_HARNESS = ROOT / "browser-probe/harness"
GIB = 1024 ** 3
MIN_FREE = 10 * GIB
MAX_CACHE = 200 * GIB
SCCACHE_SIZE = "30G"
SCCACHE_TIMEOUT = 2
LANES = ("nsh", "win", "wasm", "rtc")
BUILD_TARGET = ContextVar("build_target", default=None)
DEFAULT_KEEP_VERSIONS = 3


class CacheError(RuntimeError):
    pass


def is_linked_worktree(root=ROOT):
    """Git linked worktrees store a `.git` file rather than a `.git/` directory."""
    return (Path(root) / ".git").is_file()


def ensure_worktree_allowed(root=ROOT, allow_worktree=False):
    if is_linked_worktree(root) and not allow_worktree and os.environ.get("MIOCUBE_ALLOW_WORKTREE_BUILD") != "1":
        raise CacheError(
            "refusing to run cargo inside a linked git worktree (risks a 35 GiB cold cache or shared target/ "
            "fingerprint ping-pong); draft without cargo and compile in the primary checkout, or pass "
            "--allow-worktree-build explicitly"
        )


def summarize_failure_tail(stderr_path, jsonl_path=None, max_lines=45):
    """Extract concise compiler/test failure lines so callers do not need a second read turn."""
    sections = []
    if jsonl_path is not None and Path(jsonl_path).is_file():
        compiler_errors = []
        plain_stdout = []
        for raw in Path(jsonl_path).read_text(errors="replace").splitlines():
            stripped = raw.strip()
            if not stripped:
                continue
            if stripped.startswith("{"):
                try:
                    entry = json.loads(stripped)
                except json.JSONDecodeError:
                    plain_stdout.append(raw)
                    continue
                if entry.get("reason") == "compiler-message":
                    msg = entry.get("message") or {}
                    if msg.get("level") in ("error", "error: internal compiler error"):
                        rendered = (msg.get("rendered") or msg.get("message") or "").strip()
                        if rendered:
                            compiler_errors.append(rendered)
            else:
                plain_stdout.append(raw)
        if compiler_errors:
            joined = "\n".join(compiler_errors).splitlines()
            sections.append("\n".join(joined[:max_lines]))
        elif plain_stdout:
            sections.append("\n".join(plain_stdout[-max_lines:]))
    if stderr_path is not None and Path(stderr_path).is_file():
        err_lines = [line for line in Path(stderr_path).read_text(errors="replace").splitlines() if line.strip()]
        if err_lines:
            sections.append("\n".join(err_lines[-max_lines:]))
    if not sections:
        return ""
    header = f"--- cargo failure tail (full stderr: {stderr_path}) ---"
    return header + "\n" + "\n---\n".join(sections)


def cache_root(target):
    if target.parent.name == "lanes" and target.name in LANES:
        return target.parent.parent
    return target


def lane_target_directory(target, lane):
    target = cache_root(Path(target))
    if lane in (None, "workspace"):
        return target
    if lane not in LANES:
        raise CacheError(f"unknown build lane: {lane}")
    path = target / "lanes" / lane
    if path.parent.is_symlink() or path.is_symlink():
        raise CacheError(f"build lanes must stay inside the shared cache: {path}")
    return path


def target_directory(root=ROOT, requested=None, isolation_reason=None):
    shared = (root / "target").resolve()
    selected = Path(requested).resolve() if requested is not None else shared
    if cache_root(selected) != shared and not isolation_reason:
        raise CacheError("use the shared target directory; an isolated cache requires an explicit reason")
    return selected


def build_lane_plan(lanes):
    """Limit simultaneous lanes as well as jobs per lane on small hosts."""
    if len(lanes) == 1:
        return 1, {lane: None for lane in lanes}
    cpus = os.cpu_count() or 1
    budget = cpus - 1 if cpus >= 4 else cpus
    workers = min(budget, len(lanes))
    jobs, remainder = divmod(budget, workers)
    # Both matrices insert the workspace first, including its rtc variant.
    return workers, {lane: jobs + (index < remainder) for index, lane in enumerate(lanes)}


# Run nice in the child, not in a pool thread or a thread-unsafe preexec_fn.
NICE_EXEC = """\
import os, sys
try:
    os.nice(5)
except OSError:
    pass
os.execvp(sys.argv[1], sys.argv[1:])
"""


def build_command(command, jobs):
    if jobs is not None and os.name == "posix":
        return [sys.executable, "-I", "-S", "-c", NICE_EXEC, *command]
    return command


def resolve_sccache(environment):
    if environment.get("MIOCUBE_NO_SCCACHE") == "1":
        return None
    found = shutil.which("sccache", path=environment.get("PATH"))
    if found:
        return Path(found).absolute()
    local = Path.home() / ".local/bin/sccache"
    return local if local.is_file() and os.access(local, os.X_OK) else None


@contextmanager
def sccache_lock(directory):
    # One startup at a time across processes and lanes; never lock compilation.
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def sccache_listening(address):
    try:
        mode = address.lstat().st_mode
    except FileNotFoundError:
        return False
    if not stat.S_ISSOCK(mode):
        raise OSError(f"unsafe sccache socket: {address}")
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(0.25)
        try:
            client.connect(str(address))
        except (FileNotFoundError, ConnectionRefusedError):
            return False
    return True


def with_sccache(target, environment):
    """Only hand Cargo a wrapper after a bounded probe of this cache's server."""
    try:
        binary = resolve_sccache(environment)
        if binary is None:
            return environment
        directory = cache_root(Path(target).resolve()) / ".sccache"
        address = directory / "server.sock"
        if len(str(address).encode("utf-8")) > 107:
            return environment

        # Use local disk only, even when the caller normally uses a remote backend.
        # Compile in the calling sandbox, not in a daemon started by another lane.
        managed = {k: v for k, v in environment.items() if not k.startswith("SCCACHE_")}
        managed.update(SCCACHE_CONF=os.devnull, SCCACHE_DIR=str(directory),
                       SCCACHE_CACHE_SIZE=environment.get("SCCACHE_CACHE_SIZE", SCCACHE_SIZE),
                       SCCACHE_SERVER_UDS=str(address), SCCACHE_CLIENT_SIDE="1",
                       SCCACHE_ALLOW_INCREMENTAL="1", SCCACHE_IGNORE_SERVER_IO_ERROR="1")

        def probe(*args):
            return subprocess.run([str(binary), *args], env=managed, check=True, timeout=SCCACHE_TIMEOUT,
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True).stdout

        # Require the incremental opt-in and local fallback on late startup failure.
        version = re.match(r"sccache (\d+)\.(\d+)\.", probe("--version"))
        if not version or tuple(map(int, version.groups())) < (0, 21):
            return environment
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        with sccache_lock(directory):
            if not sccache_listening(address):
                probe("--start-server")
            # --show-stats alone exits successfully with empty stats when offline.
            info = json.loads(probe("--show-stats", "--stats-format=json"))
            location = "Local disk: " + json.dumps(str(directory), ensure_ascii=False)
            if (not isinstance(info, dict) or info.get("effective_cache_mode") is None
                    or info.get("cache_location") != location):
                return environment
        managed["RUSTC_WRAPPER"] = str(binary)
        return managed
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
        return environment


def is_release_cargo_args(arguments):
    cargo_flags = arguments[:arguments.index("--")] if "--" in arguments else arguments
    index = 0
    while index < len(cargo_flags):
        flag = cargo_flags[index]
        if flag == "--release" or flag == "--profile=release":
            return True
        if flag == "--profile" and index + 1 < len(cargo_flags):
            if cargo_flags[index + 1] == "release":
                return True
            index += 2
            continue
        index += 1
    return False


def build_environment(target, environment=None, *, jobs=None, incremental=True):
    result = dict(os.environ if environment is None else environment)
    overrides = [
        key for key in result
        if key.startswith(("CARGO_PROFILE_DEV_", "CARGO_PROFILE_TEST_", "CARGO_PROFILE_RELEASE_"))
    ]
    if overrides:
        raise CacheError("profile overrides split the cache: " + ", ".join(sorted(overrides)))
    if incremental and result.get("CARGO_INCREMENTAL") not in (None, "1"):
        raise CacheError("incremental compilation must stay enabled consistently for this shared cache")
    flags = [key for key, value in result.items() if value and
             (key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
                      "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
                      "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")
              or key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS"))]
    if flags:
        raise CacheError("compiler flag/wrapper overrides split the cache: " + ", ".join(sorted(flags)))
    # quick, gate and cross checks reuse the same lanes. Switching incremental
    # per command would invalidate their fingerprints. SCCACHE_ALLOW_INCREMENTAL=1
    # leaves incremental crates to Cargo and shares only cacheable non-incremental work.
    # Release builds pass incremental=False so [profile.release] ThinLTO runs cleanly.
    result.update(CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="1" if incremental else "0")
    if jobs is not None:
        result.setdefault("CARGO_BUILD_JOBS", str(jobs))
    result.setdefault("CC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-gcc")
    result.setdefault("AR_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-ar")
    result.setdefault("RC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-windres")
    result.setdefault("RUST_TEST_STACK", "16777216")
    result.setdefault("RUST_MIN_STACK", result["RUST_TEST_STACK"])
    return with_sccache(target, result)


def directory_bytes(path):
    path = Path(path)
    if not path.exists():
        return 0
    # A concurrent lane can rename or unlink transient compiler outputs during du.
    result = subprocess.run(["rtk", "proxy", "du", "-s", "-B1", str(path.resolve())],
                            env=dict(os.environ, LC_ALL="C"), capture_output=True, text=True)
    if result.returncode and not (result.stdout and result.stderr and all(
            line.endswith(": No such file or directory") for line in result.stderr.splitlines())):
        raise CacheError(f"cannot measure {path}: {result.stderr.strip()}")
    return int(result.stdout.split()[0])


CACHE_SIZE_TTL_SECONDS = 300.0


@contextmanager
def _size_stamp(root):
    # The lock file is the stamp. Never replace its inode: all lanes serialize
    # publication and invalidation, not compilation, on this one descriptor.
    with (root / ".miocube-size.lock").open("a+") as stamp:
        fcntl.flock(stamp, fcntl.LOCK_EX)
        stamp.seek(0)
        yield stamp


def _invalidate_cache_size_stamp(target):
    with _size_stamp(cache_root(target.resolve())) as stamp:
        stamp.truncate(0)


def _live_free_bytes(target):
    existing = Path(target).resolve()
    while not existing.exists():
        existing = existing.parent
    return shutil.disk_usage(existing).free


def disk_state(target, artifacts=None):
    target = cache_root(target.resolve())
    free = _live_free_bytes(target)
    size = directory_bytes(target) if target.exists() else 0
    state = {"freeBytes": free, "cacheBytes": size}
    if artifacts is not None:
        art = Path(artifacts)
        art_bytes = artifact_bytes(art)
        tools_bytes = artifact_bytes(art / "tools")
        state.update(artifactsBytes=art_bytes, toolsBytes=tools_bytes, totalManagedBytes=size + art_bytes)
    return state


def cache_inventory(target, artifacts=None):
    # du on the root already counts this space. Pay for a separate breakdown
    # only in inspect/prune, not on the hot build-lease path.
    state = disk_state(target, artifacts)
    directory = cache_root(target.resolve()) / ".sccache"
    state["sccacheBytes"] = directory_bytes(directory) if not directory.is_symlink() else 0
    return state


def fast_disk_state(target, *, ttl_seconds=CACHE_SIZE_TTL_SECONDS):
    """Return live freeBytes (<1ms) and cached target size when recent, avoiding repeated 3s du walks."""
    root = cache_root(target.resolve())
    if not root.is_dir():
        return disk_state(root)
    with _size_stamp(root) as stamp:
        try:
            payload = json.load(stamp)
            age = time.time() - float(payload["ts"])
            cached = int(payload["cacheBytes"])
            if cached >= 0 and 0 <= age <= ttl_seconds:
                return {"freeBytes": _live_free_bytes(root), "cacheBytes": cached, "cached": True}
        except (ValueError, KeyError, TypeError):
            pass
        # Only admission scans publish. A diagnostic du finishing after a
        # writer can never resurrect its stale measurement.
        state = disk_state(root)
        stamp.truncate(0)
        json.dump({"ts": time.time(), "cacheBytes": state["cacheBytes"]}, stamp)
        return state


def _prune_receipts_unlocked(receipts_root, keep):
    existing = sorted(
        (p for p in receipts_root.iterdir() if p.is_dir() and not directory_is_active(p)),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    stale = existing[max(0, keep):]
    for path in stale:
        shutil.rmtree(path)
    return len(stale)


def allocate_receipt_directory(label="run", artifacts=ARTIFACTS, keep=DEFAULT_KEEP_VERSIONS, *, active=None):
    """Select a rotating slot, creating and leasing it if an ExitStack is supplied."""
    artifacts = Path(artifacts).resolve()
    receipts_root = artifacts / "receipts"
    receipts_root.mkdir(parents=True, exist_ok=True)
    with (artifacts / ".receipts.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        stamp = f"{int(time.time() * 1000)}-{os.getpid()}-{label}"
        chosen = receipts_root / stamp
        suffix = 0
        while chosen.exists():
            suffix += 1
            chosen = receipts_root / f"{stamp}-{suffix}"
        _prune_receipts_unlocked(receipts_root, keep - 1)
        if active is not None:
            create_active_directory(chosen, receipts_root, active)
        return chosen


def prune_receipts(artifacts=ARTIFACTS, keep=DEFAULT_KEEP_VERSIONS):
    artifacts = Path(artifacts)
    receipts_root = artifacts / "receipts"
    if not receipts_root.is_dir():
        return 0
    with (artifacts / ".receipts.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return _prune_receipts_unlocked(receipts_root, keep)


def run_with_deadline(command, *, timeout, **kwargs):
    """On timeout terminate the owned process group, including child test workers."""
    with subprocess.Popen(command, start_new_session=True, **kwargs) as process:
        try:
            return process.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt):
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise


def cache_limit():
    try:
        limit = int(float(os.environ.get("MIOCUBE_MAX_CACHE_GIB", MAX_CACHE / GIB)) * GIB)
    except (ValueError, OverflowError):
        limit = 0
    if limit <= 0:
        raise CacheError("MIOCUBE_MAX_CACHE_GIB must be a positive number of GiB")
    return limit


@contextmanager
def cache_lease(target, min_free=MIN_FREE, max_cache=None, *, allow_cached_size=True, read_only=False):
    if max_cache is None:
        max_cache = cache_limit()
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".miocube-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        root = cache_root(target)
        state = fast_disk_state(root) if allow_cached_size else disk_state(root)
        if state["freeBytes"] < min_free:
            raise CacheError(f"only {state['freeBytes'] / GIB:.2f} GiB free; need {min_free / GIB:.2f} GiB before compiling")
        if state["cacheBytes"] > max_cache:
            raise CacheError(f"cache is {state['cacheBytes'] / GIB:.2f} GiB; limit is {max_cache / GIB:.2f} GiB; inspect before cleanup")
        token = BUILD_TARGET.set(target)
        try:
            yield state
        finally:
            BUILD_TARGET.reset(token)
            if not read_only:
                _invalidate_cache_size_stamp(root)


def cache_targets(target):
    yield target
    lanes = target / "lanes"
    if lanes.is_dir() and not lanes.is_symlink():
        for path in sorted(lanes.iterdir()):
            if path.is_dir() and not path.is_symlink():
                yield path


def lock_for_cleanup(stack, target, *, owned=False):
    # Rust suites release the build lock but still need their executables.
    if not owned:
        build = stack.enter_context((target / ".miocube-build.lock").open("a"))
        fcntl.flock(build, fcntl.LOCK_EX | fcntl.LOCK_NB)
    tests = stack.enter_context((target / ".miocube-tests.lock").open("a"))
    fcntl.flock(tests, fcntl.LOCK_EX | fcntl.LOCK_NB)


@contextmanager
def maintenance_targets(target):
    target.mkdir(parents=True, exist_ok=True)
    with ExitStack() as stack:
        targets = list(cache_targets(target))
        for path in targets:
            try:
                lock_for_cleanup(stack, path)
            except BlockingIOError:
                raise CacheError(f"cache is in use: {path}") from None
        stack.callback(_invalidate_cache_size_stamp, target)
        yield targets


def incremental_directories(target):
    candidates = [target / profile / "incremental" for profile in ("debug", "release")]
    for triple in target.iterdir() if target.exists() else ():
        if triple.name not in ("lanes", ".sccache") and triple.is_dir() and not triple.is_symlink():
            candidates += [triple / profile / "incremental" for profile in ("debug", "release")]
    owned = []
    for path in candidates:
        relative = path.relative_to(target)
        ancestors = [target.joinpath(*relative.parts[:index]) for index in range(1, len(relative.parts) + 1)]
        if path.is_dir() and not any(ancestor.is_symlink() for ancestor in ancestors):
            owned.append(path)
    return owned


def active_compilers(root):
    found = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            name = (entry / "comm").read_text().strip()
            if name not in ("cargo", "rustc"):
                continue
            cwd = (entry / "cwd").resolve()
            if cwd.is_relative_to(root):
                found.append({"pid": int(entry.name), "name": name})
        except (OSError, RuntimeError):
            continue
    return found


def profile_directories(target):
    profiles = [target / p for p in ("debug", "release")]
    for entry in sorted(target.iterdir()) if target.exists() else ():
        if entry.is_dir() and not entry.is_symlink() and not entry.name.startswith("."):
            if entry.name not in ("debug", "release", "lanes"):
                profiles.extend([entry / "debug", entry / "release"])
    return [prof for prof in profiles if (prof / "deps").is_dir() and not prof.is_symlink()
            and not (prof / "deps").is_symlink()]


def bound_profile_executables(target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=()):
    """Bound only the caller's lane during builds; otherwise visit all idle lanes."""
    removed = 0
    owned = BUILD_TARGET.get() == target
    for path in (target,) if owned else cache_targets(target):
        if not path.is_dir():
            continue
        with ExitStack() as stack:
            try:
                lock_for_cleanup(stack, path, owned=owned)
            except BlockingIOError:
                continue
            removed += _bound_executables(profile_directories(path), keep_versions, protected_paths)
    return removed


def _bound_executables(profiles, keep_versions, protected_paths=()):
    protected = {Path(p).resolve() for p in protected_paths if p}
    removed = 0
    for prof in profiles:
        deps = prof / "deps"
        top_families = {}
        for p in prof.iterdir():
            if p.is_file() and not p.is_symlink():
                st = p.lstat()
                if p.suffix in (".exe", ".wasm") or (p.suffix == "" and (st.st_mode & 0o111) and not p.name.startswith(".")):
                    top_families.setdefault(p.stem, []).append((st.st_mtime, p))
        for items in top_families.values():
            items.sort(reverse=True)
            for _, p in items[keep_versions:]:
                if p.resolve() in protected:
                    continue
                p.unlink(missing_ok=True)
                (prof / f"{p.name}.d").unlink(missing_ok=True)
                (prof / f"{p.stem}.d").unlink(missing_ok=True)
                (prof / f"{p.stem}.pdb").unlink(missing_ok=True)
                removed += 1
        exec_families = {}
        for p in deps.iterdir():
            if not p.is_file() or p.is_symlink() or p.suffix in (".d", ".pdb", ".o", ".rcgu.o"):
                continue
            st = p.lstat()
            if (p.suffix == ".exe") or (p.suffix == "" and bool(st.st_mode & 0o111)):
                prefix = p.stem.rsplit("-", 1)[0] if "-" in p.stem else p.stem
                exec_families.setdefault((prefix, p.suffix), []).append((st.st_mtime, p))
        for items in exec_families.values():
            items.sort(reverse=True)
            for _, p in items[keep_versions:]:
                if p.resolve() in protected:
                    continue
                stem = p.stem
                p.unlink(missing_ok=True)
                (deps / f"{stem}.d").unlink(missing_ok=True)
                (deps / f"{stem}.pdb").unlink(missing_ok=True)
                removed += 1
    return removed


def cleanup_incremental(target, root=ROOT):
    with maintenance_targets(target) as targets:
        if active_compilers(root):
            raise CacheError("wait for this repository's Cargo/rustc processes to end before removing incremental caches")
        removed = []
        for lane in targets:
            for path in incremental_directories(lane):
                size = directory_bytes(path)
                shutil.rmtree(path)
                removed.append({"path": str(path), "bytes": size})
        return {"removedIncrementalCaches": removed, "diskAfter": disk_state(target)}


def sccache_entries(directory):
    # sccache disk keys are stored as a/b/ab<62 more hex digits>. Ignore
    # metadata, temporary files, sockets, links and unknown future formats.
    for first in directory.iterdir():
        if not re.fullmatch("[0-9a-f]", first.name) or first.is_symlink() or not first.is_dir():
            continue
        for second in first.iterdir():
            if not re.fullmatch("[0-9a-f]", second.name) or second.is_symlink() or not second.is_dir():
                continue
            key = re.compile(first.name + second.name + "[0-9a-f]{62}")
            for entry in second.iterdir():
                if key.fullmatch(entry.name):
                    st = entry.lstat()
                    if stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_blocks:
                        yield st.st_mtime_ns, entry, st.st_blocks * 512


def prune_sccache(target, state, limit):
    # The daemon normally enforces its own LRU. Trim only a remaining quota
    # excess, never while a server may still have the disk index in memory.
    size = os.environ.get("SCCACHE_CACHE_SIZE", SCCACHE_SIZE).upper()
    match = re.fullmatch(r"([0-9]{1,20})([KMGT]?)", size)
    excess = state["cacheBytes"] - limit
    if match:
        units = {"": 1, "K": 1024, "M": 1024 ** 2, "G": GIB, "T": 1024 * GIB}
        quota = int(match[1]) * units[match[2]]
        excess = max(excess, state["sccacheBytes"] - quota)
    directory = target / ".sccache"
    if excess <= 0 or not state["sccacheBytes"] or directory.is_symlink() or target != cache_root(target):
        return []
    removed = []
    with sccache_lock(directory):
        try:
            if sccache_listening(directory / "server.sock"):
                return None
        except OSError:
            return None
        for _, path, blocks in sorted(sccache_entries(directory)):
            path.unlink()
            removed.append(str(path))
            excess -= blocks
            if excess <= 0:
                break
    return removed


def prune_stale_outputs(target, root=ROOT, keep_versions=DEFAULT_KEEP_VERSIONS, artifacts=None):
    """Bound compiled binaries, old hashed crate versions, receipts, and artifact runs."""
    if keep_versions < 1:
        raise CacheError("keep_versions must be at least 1")
    limit = cache_limit()
    with maintenance_targets(target) as targets:
        if active_compilers(root):
            raise CacheError("wait for this repository's Cargo/rustc processes to end before pruning caches")
        now = time.time()
        before = cache_inventory(target, artifacts)
        profiles = [prof for lane in targets for prof in profile_directories(lane)]
        removed_files = _bound_executables(profiles, keep_versions)
        for prof in profiles:
            deps = prof / "deps"
            protected_hashes = set()
            fp_dir = prof / ".fingerprint"
            if fp_dir.is_dir():
                for fp in fp_dir.iterdir():
                    if fp.is_dir():
                        ts = fp / "invoked.timestamp"
                        mtime = ts.stat().st_mtime if ts.exists() else fp.stat().st_mtime
                        if (now - mtime) <= 48 * 3600 and "-" in fp.name:
                            protected_hashes.add(fp.name.rsplit("-", 1)[1])
            lib_families = {}
            for p in deps.iterdir():
                if not p.is_file() or p.is_symlink() or p.suffix in (".d", ".pdb", ".o", ".rcgu.o"):
                    continue
                st = p.lstat()
                is_exec = (p.suffix == ".exe") or (p.suffix == "" and bool(st.st_mode & 0o111))
                if not is_exec:
                    prefix = p.stem.rsplit("-", 1)[0] if "-" in p.stem else p.stem
                    lib_families.setdefault((prefix, p.suffix), []).append((st.st_mtime, p))
            for items in lib_families.values():
                items.sort(reverse=True)
                for idx, (_, p) in enumerate(items):
                    h = p.stem.rsplit("-", 1)[1] if "-" in p.stem else ""
                    if idx >= keep_versions and h not in protected_hashes:
                        p.unlink(missing_ok=True)
                        (deps / f"{p.stem}.d").unlink(missing_ok=True)
                        removed_files += 1
            inc = prof / "incremental"
            if inc.is_dir() and not inc.is_symlink():
                inc_fams = {}
                for d in inc.iterdir():
                    if d.is_dir():
                        prefix = d.name.rsplit("-", 1)[0] if "-" in d.name else d.name
                        inc_fams.setdefault(prefix, []).append((d.stat().st_mtime, d))
                for items in inc_fams.values():
                    items.sort(reverse=True)
                    for _, d in items[keep_versions:]:
                        shutil.rmtree(d, ignore_errors=True)
        artifact_gc = None
        if artifacts is not None:
            removed_receipts = prune_receipts(artifacts, keep=keep_versions)
            artifact_gc = prune_runs(store=artifacts, keep_runs=keep_versions)
            artifact_gc["removedReceipts"] = removed_receipts
        after = cache_inventory(target, artifacts)
        removed = prune_sccache(target, after, limit)
        if removed:
            removed_files += len(removed)
            after = cache_inventory(target, artifacts)
        report = {"removedFiles": removed_files, "diskBefore": before, "diskAfter": after}
        if removed is None:
            report["sccacheDeferred"] = "server active or socket unavailable; prune after it is idle"
        elif removed:
            report["removedSccacheEntries"] = removed
        if artifact_gc is not None:
            report["artifactsPruned"] = artifact_gc
        return report


def select_packages(arguments):
    """Select moved native programs explicitly while keeping SDK/library builds at root."""
    arguments = list(arguments)
    end = arguments.index("--") if "--" in arguments else len(arguments)
    options = arguments[:end]
    manifest = ROOT / "tools/native/Cargo.toml"
    if manifest.is_file() and not any(a in ("-p", "--package", "--manifest-path", "--workspace") or
                                      a.startswith(("--package=", "--manifest-path=")) for a in options):
        tools = {b["name"] for b in tomllib.loads(manifest.read_text()).get("bin", [])}
        bins = [options[i + 1] for i, a in enumerate(options[:-1]) if a == "--bin"]
        bins += [a.split("=", 1)[1] for a in options if a.startswith("--bin=")]
        packages = set()
        for binary in bins:
            if binary in tools:
                packages.add("miocube-native-tools")
            elif binary == "miocube-native":
                packages.add("miocube-native")
        for package in sorted(packages):
            arguments[1:1] = ["--package", package]
    selected_packages = {arguments[i + 1] for i, a in enumerate(arguments[:-1]) if a in ("--package", "-p")}
    selected_packages.update(a.split("=", 1)[1] for a in arguments if a.startswith("--package="))
    if ("--workspace" in options or {"miocube-native", "miocube-native-tools"} <= selected_packages) and manifest.is_file():
        features = set(tomllib.loads(manifest.read_text()).get("features", {}))
        end = arguments.index("--") if "--" in arguments else len(arguments)
        for i in range(end):
            value = arguments[i]
            if value == "--features" and i + 1 < end:
                value = arguments[i + 1]
                index, prefix = i + 1, ""
            elif value.startswith("--features="):
                value = value.split("=", 1)[1]
                index, prefix = i, "--features="
            else:
                continue
            selected = []
            for feature in value.replace(",", " ").split():
                selected.extend([f"miocube-native/{feature}", f"miocube-native-tools/{feature}"]
                                if feature in features else [feature])
            arguments[index] = prefix + ",".join(selected)
    return arguments


def cargo_command(arguments, target):
    arguments = list(arguments)
    if arguments and arguments[0] == "cargo":
        arguments.pop(0)
    arguments = select_packages(arguments)
    if not arguments or arguments[0] not in ("build", "check", "test", "rustc", "fetch"):
        raise CacheError("run accepts cargo build, check, test, rustc or fetch")
    cargo_end = arguments.index("--") if "--" in arguments else len(arguments)
    for index, argument in enumerate(arguments[:cargo_end]):
        if argument == "--target-dir":
            if index + 1 >= cargo_end or Path(arguments[index + 1]).resolve() != target:
                raise CacheError("Cargo target override differs from the selected shared cache")
        elif argument.startswith("--target-dir=") and Path(argument.split("=", 1)[1]).resolve() != target:
            raise CacheError("Cargo target override differs from the selected shared cache")
        elif argument.startswith("--config"):
            raise CacheError("use the repository Cargo configuration; --config overrides require a separate documented build workflow")
        elif argument.startswith("--message-format"):
            raise CacheError("cache runner records Cargo JSON itself; omit --message-format")
    if arguments[0] != "fetch":
        arguments[cargo_end:cargo_end] = ["--message-format=json"]
    return ["rtk", "proxy", "cargo", *arguments]


def cargo_artifacts(log):
    with log.open(encoding="utf-8") as source:
        for line in source:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(entry, dict) and entry.get("reason") == "compiler-artifact":
                yield entry


@contextmanager
def temporary_pins(output):
    """Keep runtime links in the active receipt only while their consumers run."""
    try:
        with tempfile.TemporaryDirectory(dir=output, prefix="pins-") as directory:
            yield Path(directory)
    finally:
        # Collect unlinked objects without rotating unrelated deployment runs.
        prune_runs(store=ARTIFACTS, keep_runs=-1)


def pin_executables(artifacts, destinations):
    """Select only requested (target kind, name) pairs from this Cargo invocation."""
    sources = {}
    for entry in artifacts:
        if not entry.get("executable"):
            continue
        target = entry["target"]
        for kind in target["kind"]:
            key = (kind, target["name"])
            if key in destinations:
                sources[key] = Path(entry["executable"])
    for key, destination in destinations.items():
        source = sources.get(key)
        if not source or not source.is_file() or not os.access(source, os.X_OK):
            raise CacheError(f"Cargo did not emit an executable for {key[0]} {key[1]}")
        pin_artifact(source, destination, store=ARTIFACTS)


def pin_cdylib(artifacts, name, destination):
    sources = {Path(path) for entry in artifacts if entry["target"]["name"] == name
               for path in entry["filenames"] if path.endswith(".so")}
    if len(sources) != 1:
        raise CacheError(f"expected exactly one cdylib for {name}, got {len(sources)}")
    return pin_artifact(sources.pop(), destination, store=ARTIFACTS)


def run_cargo(
    arguments,
    target,
    output=None,
    min_free=MIN_FREE,
    max_cache=None,
    isolation_reason=None,
    label="run",
    measure_after=True,
    timeout=None,
    build_jobs=None,
    executable_pins=None,
    cdylib_pin=None,
):
    command = cargo_command(arguments, target)
    is_release = is_release_cargo_args(arguments)
    environment = build_environment(target, jobs=build_jobs, incremental=not is_release)
    if command[3] == "test" and build_jobs is not None:
        environment.setdefault("TOKIO_WORKER_THREADS", "2")
    with ExitStack() as active:
        if output is None:
            output = allocate_receipt_directory(label=label, active=active)
        else:
            output = Path(output).resolve()
            create_artifact_directory(output, active, store=ARTIFACTS)
        report = {"command": command, "targetDirectory": str(target), "isolationReason": isolation_reason,
                  "incremental": not is_release, "exit": None}
        try:
            with cache_lease(target, min_free, max_cache) as before:
                report["diskBefore"] = before
                started = time.monotonic()
                with (output / "cargo.jsonl").open("w") as stdout, (output / "cargo.stderr.log").open("w") as stderr:
                    options = dict(cwd=ROOT, env=environment, stdout=stdout, stderr=stderr)
                    try:
                        launch = build_command(command, build_jobs)
                        code = (subprocess.run(launch, **options).returncode if timeout is None
                                else run_with_deadline(launch, timeout=timeout, **options))
                    except subprocess.TimeoutExpired:
                        code = 124
                        report["failure"] = f"subprocess timed out after {timeout}s"
                        print(report["failure"], file=stderr)
                    report.update(exit=code, cargoExit=code, cargoSeconds=time.monotonic() - started)
                artifacts = list(cargo_artifacts(output / "cargo.jsonl"))
                emitted_executables = [entry["executable"] for entry in artifacts if entry.get("executable")]
                if command[3] in ("build", "test", "rustc"):
                    bound_profile_executables(target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=emitted_executables)
                rebuilt_count = sum(entry["fresh"] is False for entry in artifacts)
                if not measure_after or (code == 0 and artifacts and rebuilt_count == 0):
                    after_state = {"freeBytes": _live_free_bytes(target), "cacheBytes": before["cacheBytes"], "cached": True}
                else:
                    after_state = disk_state(target)
                report.update(freshArtifacts=sum(entry["fresh"] is True for entry in artifacts),
                              rebuiltArtifacts=rebuilt_count,
                              rebuiltTargets=[{"package": entry["package_id"], "target": entry["target"]["name"]}
                                              for entry in artifacts if entry["fresh"] is False],
                              diskAfter=after_state)
                if code == 0 and executable_pins:
                    pin_executables(artifacts, executable_pins)
                if code == 0 and cdylib_pin:
                    report["cdylibPin"] = str(pin_cdylib(artifacts, *cdylib_pin))
        except (OSError, RuntimeError, subprocess.SubprocessError, KeyError, TypeError, ValueError) as error:
            report["failure"] = str(error)
            report["exit"] = report["exit"] or 1
        (output / "receipt.json").write_text(json.dumps(report, indent=2) + "\n")
        if report["exit"] not in (None, 0):
            tail = summarize_failure_tail(output / "cargo.stderr.log", output / "cargo.jsonl")
            if tail:
                print(tail, file=sys.stderr)
        print(json.dumps({key: report[key] for key in
                          ("exit", "cargoSeconds", "freshArtifacts", "rebuiltArtifacts", "diskAfter", "failure")
                          if key in report} | {"receipt": str(output / "receipt.json")}))
        return report["exit"] if report["exit"] is not None else 1


NSH_MANIFEST = "platform/nsh-onboarding/Cargo.toml"
LINUX_CLI = "miocube"
LINUX_GUI = "MioCube-Onboarding"
GTK_MINIMUM = "4.14"


def linux_gui_unavailable():
    if not sys.platform.startswith("linux"):
        return "Linux host required"
    if not shutil.which("pkg-config") or subprocess.run(
            ["pkg-config", f"--atleast-version={GTK_MINIMUM}", "gtk4"], check=False).returncode:
        return f"requires pkg-config and GTK >= {GTK_MINIMUM} development files (libgtk-4-dev)"
    return None


def linux_delivery_targets(mode, with_gui, target=None):
    """Both the daemon/admin CLI and the optional GTK entry use their shipping roots."""
    flags = ["--locked", "--offline"]
    if mode == "release":
        flags.append("--release")
    if target:
        flags.extend(["--target", target])
    command = "check" if mode == "check" else "build"
    graphs = {LINUX_CLI: [command, *flags, "-p", "miocube-cli", "--bin", LINUX_CLI]}
    if with_gui:
        # The named manifest binary is Windows-only. Check lib.rs and link
        # that same crate root as a binary for delivery.
        entry = ["check"] if mode == "check" else ["rustc", "--crate-type", "bin"]
        graphs[LINUX_GUI] = [*entry, *flags, "--manifest-path", NSH_MANIFEST,
                             "--features", "linux-gui", "--lib"]
    return graphs


PLATFORM_CHECKS = {
    "nsh": (["--manifest-path", NSH_MANIFEST], ["--lib"]),
    "win": (["--manifest-path", NSH_MANIFEST, "--target", "x86_64-pc-windows-gnu"],
            ["--bins", "--lib", "--tests"]),
    "wasm": (["--manifest-path", "browser-probe/Cargo.toml", "--target", "wasm32-unknown-unknown"], []),
}


def workspace_lane(features):
    for value in features:
        if any(f.split("/")[-1] == "rtc-probe" for f in value.replace(",", " ").split()):
            return "rtc"
    return "workspace"


def quick_lane(args):
    for lane in PLATFORM_CHECKS:
        if getattr(args, lane):
            return lane
    return workspace_lane([args.features or ""])


def platform_check(lane, extra=(), *, features=None, packages=None):
    scope, targets = PLATFORM_CHECKS.get(lane, ([], ["--lib"]))
    args = ["check", "--locked", "--offline", *scope]
    for package in packages or ():
        args.extend(["-p", package])
    if features:
        args.extend(["--features", features])
    return args + list(extra or targets)


def quick_arguments(args):
    extra = args.extra[1:] if args.extra[:1] == ["--"] else list(args.extra)
    if any(flag == "--workspace" for flag in extra):
        raise CacheError("quick is for narrow inner-loop checks; use `gate` for full workspace verification")
    if args.nsh or args.win or args.wasm:
        if args.package or any(flag.startswith(("-p", "--package")) for flag in extra):
            raise CacheError("-p/--package cannot be combined with --nsh, --win or --wasm")
    return platform_check(quick_lane(args), extra, features=args.features, packages=args.package)


def host_test_packages(root, *, libraries_only, manifest=None):
    """Select product packages from the root workspace, excluding Windows-only media."""
    if manifest is None:
        manifest = tomllib.loads((root / "Cargo.toml").read_text())
    packages = []
    for member in (".", *manifest["workspace"]["members"]):
        if member.startswith("vendor/") or member == "platform/windows-media":
            continue
        directory = root / member
        crate = manifest if directory == root else tomllib.loads((directory / "Cargo.toml").read_text())
        package = crate["package"]
        # Cargo discovers src/lib.rs even without a [lib] table. Binary-only
        # packages still participate in the default fast-test --tests selection.
        has_lib = "lib" in crate or (package.get("autolib", True) and (directory / "src/lib.rs").is_file())
        if has_lib or not libraries_only:
            packages.append(package["name"])
    return packages


def fast_test_commands(args, nextest):
    """Keep the build graph identical across the locked and unlocked phases."""
    workspace = []
    if args.include_vendor and not args.package:
        workspace.append("--workspace")
    else:
        for package in args.package or host_test_packages(ROOT, libraries_only=args.no_it):
            workspace.extend(["-p", package])
    for features in args.features:
        workspace.extend(["--features", features])
    if args.test:
        for test in args.test:
            workspace.extend(["--test", test])
    else:
        workspace.append("--lib")
        if not args.no_it:
            workspace.append("--tests")
    scopes = {"workspace": workspace}
    if not args.no_nsh:
        scopes["nsh-onboarding"] = ["--manifest-path", NSH_MANIFEST, "--lib"]

    extra = args.extra[1:] if args.extra[:1] == ["--"] else args.extra
    # Runner filters belong after compilation. Don't let them select a different
    # Cargo graph outside the lease, override the report format or stop early.
    runner_args = []
    for index, value in enumerate(extra):
        flag = value.partition("=")[0]
        if flag in ("--", "--skip", "--exact", "--ignored", "--include-ignored", "--nocapture"):
            if flag != "--":
                runner_args.append("--")
            runner_args.extend(extra[index:])
            break
        if flag in ("--fail-fast", "--ff", "--max-fail", "--no-run", "--retries", "--message-format",
                    "--config", "--config-file", "--cargo-message-format", "--target", "--target-dir",
                    "--manifest-path", "--cargo-profile",
                    "--features", "--all-features", "--no-default-features", "--release", "--workspace",
                    "--package", "--exclude", "--all", "--all-targets", "--lib", "--test", "--tests",
                    "--bin", "--bins", "--bench", "--benches", "--example", "--examples",
                    "--archive-file", "--cargo-metadata", "--binaries-metadata") or flag.startswith(("-p", "-F", "-r")):
            raise CacheError(f"{flag} conflicts with fast-test build or execution options")
        runner_args.append(value)
    cargo = ["rtk", "proxy", "cargo"]
    threads = args.jobs
    if threads is None:
        cpus = os.cpu_count() or 1
        # Builds have finished and many tests spend most of their time waiting on timers.
        threads = min(max(cpus + 4, 8), 20)
    commands = {}
    for name, scope in scopes.items():
        selection = select_packages(["--locked", "--offline", *scope])
        if nextest:
            base = [*cargo, "nextest", "run", *selection, "--config-file", ".config/nextest.toml"]
            build = [*base, "--no-run", "--cargo-message-format=json-render-diagnostics"]
            # nextest 0.9.152 has no --no-build. Reuse the exact --no-run selection.
            run = [*base, "--no-fail-fast", "--no-tests=warn", "--retries=0",
                   f"--test-threads={threads}", "--message-format=libtest-json",
                   "--color=never", *runner_args]
        else:
            base = [*cargo, "test", *selection]
            build = [*base, "--no-run", "--message-format=json-render-diagnostics"]
            run = [*base, "--no-fail-fast", "--"]
            if args.jobs:
                run.append(f"--test-threads={args.jobs}")
            run.extend(extra)
        commands[name] = (build, run)
    return commands


def failure_detail(name, output):
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    return {"name": name, "tail": "\n".join(lines[-6:])[-1500:]}


def nextest_results(stdout, stderr):
    passed = skipped = 0
    failures = []
    for line in stdout.splitlines():
        event = json.loads(line)
        if event["type"] != "test":
            continue
        if event["event"] == "ok":
            passed += 1
        elif event["event"] == "ignored":
            skipped += 1
        elif event["event"] == "failed":
            failures.append(failure_detail(event["name"], event.get("stdout", "")))
    # The terminal summary also counts filters and fully skipped binaries.
    summary = re.search(r"Summary .*?(\d+) skipped", stderr)
    return passed, int(summary[1]) if summary else skipped, failures


def libtest_results(stdout, stderr):
    passed = skipped = 0
    failures = []
    for suite in re.split(r"^running \d+ tests?$", stdout, flags=re.M)[1:]:
        counts = re.search(r"test result: .*?(\d+) passed; \d+ failed; (\d+) ignored", suite)
        if counts:
            passed += int(counts[1])
            skipped += int(counts[2])
        for name in re.findall(r"^test (.+) \.\.\. FAILED$", suite, re.M):
            output = suite.partition(f"---- {name} stdout ----")[2]
            detail = re.split(r"^---- .* stdout ----|^failures:$|^test result:", output, maxsplit=1, flags=re.M)[0]
            failures.append(failure_detail(name, detail))
    return passed, skipped, failures


def unittest_results(stdout, stderr):
    total = re.search(r"^Ran (\d+) tests? in ", stderr, re.M)
    if not total:
        raise ValueError("missing unittest summary")
    skipped = sum(map(int, re.findall(r"(?:skipped|expected failures)=(\d+)", stderr[total.end():])))
    failures = []
    for block in stderr.split("=" * 70 + "\n"):
        match = re.match(r"(FAIL|ERROR|UNEXPECTED SUCCESS): (.+)\n", block)
        if match:
            detail = block[match.end():].split("-" * 70 + "\nRan ")[0]
            failures.append(failure_detail(match[2], detail or match[1]))
    return max(0, int(total[1]) - skipped - len(failures)), skipped, failures


def node_test_command(harness):
    tests = sorted(path for path in harness.glob("*.mjs")
                   if path.is_file() and (path.match("*.test.mjs") or path.match("test-*.mjs")))
    if not tests:
        raise ValueError(f"No Node unit tests found in {harness} (*.test.mjs or test-*.mjs)")
    # The Android pair page exercises vm.SourceTextModule and vm.SyntheticModule.
    command = ["node", "--experimental-vm-modules", "--test", "--test-reporter=junit", *map(str, tests)]
    return tests, command


def node_results(stdout, files):
    passed = skipped = 0
    failures = []
    for case in ET.fromstring(stdout).iter("testcase"):
        name = Path(case.attrib["file"]).name
        error = case.find("failure")
        if error is None:
            error = case.find("error")
        if error is not None:
            files[name] = "failed"
            detail = failure_detail(f"{name}: {case.attrib['name']}", error.text or "")
            if error.get("message") and error.get("message") not in detail["tail"]:
                detail["tail"] = error.get("message") + "\n" + detail["tail"]
            failures.append(detail)
        elif case.find("skipped") is not None:
            skipped += 1
            if files[name] == "unreported":
                files[name] = "skipped"
        else:
            passed += 1
            if files[name] != "failed":
                files[name] = "passed"
    for name, status in files.items():
        if status == "unreported":
            failures.append(failure_detail(name, "No Node test result for selected file"))
    return passed, skipped, failures


def run_node_tests(harness, output):
    try:
        tests, command = node_test_command(harness)
    except (OSError, ValueError) as error:
        return {"exit": 1, "passed": 0, "failed": 0, "skipped": 0, "files": {},
                "failures": [], "error": str(error)}
    files = {path.name: "unreported" for path in tests}
    result = fast_test_step(output, "node", command, None, lambda stdout, stderr: node_results(stdout, files))
    result["files"] = files
    if result["failed"] and not result["exit"]:
        result["exit"] = 1
    return result


def fast_test_step(output, name, command, env, parse=None, *, build_jobs=None):
    phase = "test" if parse else "build"
    print(f"{phase}: {name}", flush=True)
    log = output / f"{name}.{phase}.stdout"
    err = output / f"{name}.{phase}.stderr"
    result = {"command": command, "phase": phase, "start": time.monotonic()}
    if parse:
        result.update(passed=0, failed=0, skipped=0, failures=[])
    try:
        with log.open("w") as out, err.open("w") as stderr:
            launch = build_command(command, build_jobs)
            code = subprocess.run(launch, cwd=ROOT, env=env, stdout=out, stderr=stderr).returncode
        result["exit"] = code
        if parse:
            passed, skipped, failures = parse(log.read_text(errors="replace"), err.read_text(errors="replace"))
            result.update(passed=passed, failed=len(failures), skipped=skipped, failures=failures)
        if code and not result.get("failures"):
            result["error"] = (failure_detail(name, err.read_text(errors="replace"))["tail"] if parse
                               else summarize_failure_tail(err, log))
    except (OSError, ValueError, KeyError, ET.ParseError) as error:
        diagnostic = err.read_text(errors="replace") if err.is_file() else ""
        result.update(exit=result.get("exit") or 1, error=f"{error}\n{failure_detail(name, diagnostic)['tail']}")
    result["finish"] = time.monotonic()
    return result


def cross_check_commands():
    return {
        "nsh-ui-pure": platform_check("nsh", ["--lib", "--no-default-features"]),
        "win": platform_check("win"),
        "wasm": platform_check("wasm"),
    }


def android_skip_reason():
    if not (ROOT / "scripts/build_nsh_android.py").is_file():
        return "scripts/build_nsh_android.py not found"
    import build_nsh_android as android

    if not android.executable(android.android_package.KOTLIN / "bin/kotlinc"):
        return "kotlinc not installed"
    try:
        android.find_sdk_jar("android.jar")
        android.find_sdk_jar("d8.jar", tools=True)
    except ValueError as error:
        return str(error)
    return None


def build_suite(output, name, build, env, target, jobs):
    result = fast_test_step(output, name, build, env, build_jobs=jobs)
    result["targetDirectory"] = str(target)
    log = output / f"{name}.build.stdout"
    if log.is_file():
        artifacts = list(cargo_artifacts(log))
        result["freshArtifacts"] = sum(item["fresh"] for item in artifacts)
        result["rebuiltArtifacts"] = len(artifacts) - result["freshArtifacts"]
        protected = [item["executable"] for item in artifacts if item.get("executable")]
        if protected:
            bound_profile_executables(target, protected_paths=protected)
    return result


def build_test_lane(output, target, commands, nextest, jobs, test_locks):
    results = {}
    for name, (build, run) in commands.items():
        try:
            env = build_environment(target, jobs=jobs)
            if run and nextest:
                env["NEXTEST_EXPERIMENTAL_LIBTEST_JSON"] = "1"
            with cache_lease(target):
                result = build_suite(output, name, build, env, target, jobs)
                test = (run, env) if run and not result["exit"] else None
                if test:
                    # Protect waiting binaries before relinquishing the build lease.
                    marker = test_locks.enter_context((target / ".miocube-tests.lock").open("a"))
                    fcntl.flock(marker, fcntl.LOCK_SH)
        except (CacheError, OSError) as error:
            result = {"exit": 1, "command": build, "error": str(error)}
            test = None
        results[name] = result, test
    return results


def build_group(result):
    failed = bool(result["exit"])
    return {**result, "passed": int(not failed), "failed": int(failed),
            "skipped": 0, "failures": []}


def phase_seconds(steps):
    """Wall time covered by at least one command in this phase."""
    total = end = 0
    for start, finish in sorted((s["start"], s["finish"]) for s in steps if "start" in s):
        total += max(0, finish - max(end, start))
        end = max(end, finish)
    return round(total, 3)


def run_fast_test(args, target):
    started = time.monotonic()
    fast = args.action == "fast-test"
    cross = not fast or args.with_cross
    nextest = fast and shutil.which("cargo-nextest") is not None
    rust_commands = fast_test_commands(args, nextest) if fast else {}
    lanes = {}
    if fast and not nextest:
        print("cargo-nextest not found; falling back to cargo test --no-fail-fast", file=sys.stderr)
    for name, commands in rust_commands.items():
        lane = workspace_lane(args.features) if name == "workspace" else "nsh"
        lanes[lane] = {name: commands}
    if cross:
        for name, arguments in cross_check_commands().items():
            lane = "nsh" if name == "nsh-ui-pure" else name
            command = cargo_command(arguments, lane_target_directory(target, lane))
            lanes.setdefault(lane, {})[name] = (command, None)

    builds, groups = {}, {}
    with ExitStack() as active:
        output = allocate_receipt_directory(args.action, active=active)
        workers, jobs = build_lane_plan(lanes)
        tests = {}
        with ThreadPoolExecutor(max_workers=3) as pool, ThreadPoolExecutor(max_workers=workers) as rust:
            pending = {}
            if fast and not args.rust_only:
                python = [sys.executable, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py"]
                pending["python"] = pool.submit(fast_test_step, output, "python", python, None, unittest_results)
                pending["node"] = pool.submit(run_node_tests, NODE_HARNESS, output)
            builds_pending = [
                rust.submit(build_test_lane, output, lane_target_directory(target, lane), commands,
                            nextest, jobs[lane], active.enter_context(ExitStack()))
                for lane, commands in lanes.items()
            ]
            if cross and not args.no_android:
                reason = android_skip_reason()
                if reason:
                    groups["android-kotlin"] = {"exit": 0, "passed": 0, "failed": 0, "skipped": 1,
                                                "failures": [], "skipReason": reason}
                else:
                    command = [sys.executable, "scripts/build_nsh_android.py", "--kotlin-only"]
                    pending["android-kotlin"] = pool.submit(fast_test_step, output, "android-kotlin", command, None)
            for worker in builds_pending:
                for name, (build, test) in worker.result().items():
                    builds[name] = build
                    if test:
                        tests[name] = test
                    else:
                        groups[name] = build_group(build)
            for name, future in pending.items():
                result = future.result()
                if name == "android-kotlin":
                    builds[name] = result
                    result = build_group(result)
                groups[name] = result

        # All build leases are released. Only one Rust scheduler runs at a time.
        parse = nextest_results if nextest else libtest_results
        for name, (run, env) in tests.items():
            env.setdefault("TOKIO_WORKER_THREADS", "2")
            groups[name] = fast_test_step(output, name, run, env, parse)
        return report_suites(args.action, output, started, builds, groups, rust_commands.keys())


def report_suites(action, output, started, builds, groups, rust_groups):
    code = int(any(group["exit"] or group["failed"] for group in groups.values()))
    tests = {name: group for name, group in groups.items() if group.get("phase") == "test"}
    summary = {"exit": code, "compileSeconds": phase_seconds(builds.values()),
               "executionSeconds": phase_seconds(tests.values()), "totalSeconds": round(time.monotonic() - started, 3),
               "builds": builds, "groups": groups}
    details = []
    if rust_groups:
        # A failed build also has a failed count, but no tests ran for it.
        executed = sum(group["passed"] + group["failed"] for name, group in tests.items() if name in rust_groups)
        summary["rustExecuted"] = executed
        if not executed:
            summary["exit"] = 1
            summary["error"] = "empty Rust test selection: no Rust tests ran"
            details.append(f"[{action}] {summary['error']}\n")

    # Report offsets from the start of this run, not the host's monotonic clock.
    for step in (*builds.values(), *groups.values()):
        if "start" in step:
            step["start"] = round(step["start"] - started, 3)
            step["finish"] = round(step["finish"] - started, 3)
    for name, group in groups.items():
        status = f"{group['passed']} passed, {group['failed']} failed, {group['skipped']} skipped"
        if "skipReason" in group:
            status += f" ({group['skipReason']})"
        print(f"{name}: {status}")
        for filename, outcome in group.get("files", {}).items():
            print(f"  {filename}: {outcome}")
        for failure in group["failures"]:
            details.append(f"[{name}] {failure['name']}\n{failure['tail']}\n")
        if "error" in group:
            phase = "build" if builds.get(name, {}).get("exit") else "test"
            details.append(f"[{name}] {phase} exit {group['exit']}\n{group['error']}\n")
    (output / "summary.json").write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n")
    (output / "failures.txt").write_text("".join(details))
    print("".join(details), end="")
    print(f"{action}: {summary['totalSeconds']}s (compile {summary['compileSeconds']}s, "
          f"execute {summary['executionSeconds']}s); {output / 'summary.json'}")
    return summary["exit"]


def discover_rtc_probe_tests(root=ROOT):
    tests_dir = Path(root) / "tests"
    if not tests_dir.is_dir():
        return []
    matched = []
    for path in sorted(tests_dir.glob("*.rs")):
        sources = [path, *path.with_suffix("").rglob("*.rs")]
        for source in sources:
            content = source.read_text(encoding="utf-8")
            if "rtc-probe" in content or "rtc_probe" in content:
                matched.append(path.stem)
                break
    return matched


def gate_steps(with_windows=False, root=ROOT):
    cross = cross_check_commands()
    rtc_tests = discover_rtc_probe_tests(root=root)
    rtc_probe_args = [
        "check", "--locked", "--offline", "--profile", "test",
        "-p", "miocube-native", "--features", "rtc-probe", "--lib",
    ]
    for name in rtc_tests:
        rtc_probe_args.extend(["--test", name])
    steps = [
        ("workspace", ["check", "--locked", "--offline", "--workspace", "--tests"]),
        ("miocube-cli", ["test", "--locked", "--offline", "-p", "miocube-cli", "--lib"]),
        ("rtc-probe", rtc_probe_args),
        ("rtc-probe-tools", ["check", "--locked", "--offline", "-p", "miocube-native-tools",
                             "--features", "rtc-probe", "--bins", "--tests"]),
        ("nsh-host", platform_check("nsh", ["--lib", "--bins"])),
        ("nsh-ui-pure", cross["nsh-ui-pure"]),
        ("nsh-linux-gui", linux_delivery_targets("check", True)[LINUX_GUI]),
        ("browser-wasm", cross["wasm"]),
        ("browser-wasm-rtc-probe", [*cross["wasm"], "--lib", "--features", "rtc-probe"]),
    ]
    if with_windows:
        steps.extend([
            ("windows-nsh", cross["win"]),
            ("windows-lib-tests", ["check", "--locked", "--offline", "--profile", "test",
                                   "-p", "miocube-native", "-p", "miocube-windows-media",
                                   "--target", "x86_64-pc-windows-gnu", "--lib"]),
            ("windows-share-shell", ["check", "--locked", "--offline", "--manifest-path",
                                     "platform/windows-share-shell/Cargo.toml", "--target", "x86_64-pc-windows-gnu"]),
        ])
    return steps


def gate_lanes(steps):
    lanes = {}
    for name, arguments in steps:
        lane = {"rtc": "rtc", "nsh": "nsh", "browser": "wasm", "windows": "win"}.get(
            name.partition("-")[0], "workspace")
        lanes.setdefault(lane, []).append((name, arguments))
    return lanes


def run_gate_lane(target, steps, jobs):
    passed = 0
    for name, arguments in steps:
        try:
            code = run_cargo(arguments, target, label=f"gate-{name}", measure_after=False, build_jobs=jobs)
        except (CacheError, OSError) as error:
            print(f"gate-{name}: {error}", file=sys.stderr)
            code = 1
        if code:
            return passed, code
        passed += 1
    return passed, 0


def run_gate(target, with_windows=False):
    import verify

    started = time.monotonic()
    manifest_ok, _ = verify.check_manifests()
    if not manifest_ok:
        print(json.dumps({"check": "gate", "exit": 1, "passedSteps": 0,
                          "totalSteps": 0, "seconds": round(time.monotonic() - started, 3)}))
        return 1
    steps = gate_steps(with_windows=with_windows, root=ROOT)
    missing = linux_gui_unavailable()
    uncovered = {}
    if missing:
        uncovered["nsh-linux-gui"] = missing
        print(f"gate-nsh-linux-gui: not covered: {missing}", file=sys.stderr)
    lanes = gate_lanes([(name, args) for name, args in steps if name not in uncovered])
    concurrency, jobs = build_lane_plan(lanes)
    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        workers = [pool.submit(run_gate_lane, lane_target_directory(target, lane), batch, jobs[lane])
                   for lane, batch in lanes.items()]
        results = [worker.result() for worker in workers]
    passed = sum(count for count, _ in results)
    code = next((error for _, error in results if error), 0)
    print(json.dumps({"check": "gate", "exit": code, "passedSteps": passed,
                      "totalSteps": len(steps), "uncovered": uncovered, "seconds": round(time.monotonic() - started, 3)}))
    return code


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--isolation-reason")
    parser.add_argument("--allow-worktree-build", action="store_true",
                        help="explicitly allow running cargo from a linked git worktree")
    sub = parser.add_subparsers(dest="action", required=True)

    run = sub.add_parser("run", help="run cargo build/check/test/rustc/fetch under the shared cache lease")
    run.add_argument("--output", type=Path, help="optional receipt directory (defaults to rotating .artifacts/receipts/)")
    run.add_argument("--min-free-gib", type=float, default=MIN_FREE / GIB)
    run.add_argument("--max-cache-gib", type=float, help=f"override MIOCUBE_MAX_CACHE_GIB (default: {MAX_CACHE // GIB} GiB)")
    run.add_argument("--pin-cdylib", nargs=2, metavar=("TARGET_NAME", "DESTINATION"),
                     help="pin the sole .so for a Cargo target before releasing the build lease")
    run.add_argument("cargo", nargs=argparse.REMAINDER)

    quick = sub.add_parser("quick", help="fast inner-loop incremental cargo check on a single target")
    scope = quick.add_mutually_exclusive_group()
    scope.add_argument("--nsh", action="store_true", help="check platform/nsh-onboarding (--lib by default)")
    scope.add_argument("--win", action="store_true", help="check Windows x64 NSH host (--bins --lib --tests)")
    scope.add_argument("--wasm", action="store_true", help="check browser-probe for wasm32-unknown-unknown")
    quick.add_argument("-p", "--package", action="append", help="check specific workspace package(s)")
    quick.add_argument("--features", help="comma/space-separated feature list")
    quick.add_argument("--output", type=Path, help="optional receipt directory")
    quick.add_argument("extra", nargs=argparse.REMAINDER)

    cross = sub.add_parser("cross-check", help="check NSH pure UI, Windows, WASM and Android Kotlin in parallel")
    fast = sub.add_parser("fast-test", help="build offline in parallel, then run Rust suites one at a time")
    fast.add_argument("--with-cross", action="store_true", help="also run cross-check")
    for action in (fast, cross):
        action.add_argument("--no-android", action="store_true", help="omit the optional Android Kotlin check")
    fast.add_argument("--rust-only", action="store_true", help="skip Python and Node")
    fast.add_argument("--no-nsh", action="store_true", help="skip the standalone NSH library")
    targets = fast.add_mutually_exclusive_group()
    targets.add_argument("--no-it", action="store_true", help="only run Rust library targets")
    targets.add_argument("--test", action="append", default=[], help="select a workspace integration test target")
    fast.add_argument("-p", "--package", action="append", default=[], help="select a workspace package")
    fast.add_argument("--include-vendor", action="store_true",
                      help="test the full workspace instead of MioCube packages unless -p is given")
    fast.add_argument("--features", action="append", default=[], help="workspace feature list")
    fast.add_argument("-j", "--jobs", type=int,
                      help="parallel Rust test cases (nextest default: CPUs minus two, bounded by 4 and CPU count)")
    fast.add_argument("extra", nargs=argparse.REMAINDER, help="-- nextest filters or extra arguments")

    gate = sub.add_parser("gate", help="run the full pre-commit verification check matrix")
    gate.add_argument("--with-windows", action="store_true", help="also check Windows x64 NSH target")

    sub.add_parser("inspect", help="report free disk, target/ including sccache, and .artifacts/ size")
    sub.add_parser("cleanup-incremental", help="remove incremental IR directories when idle")
    prune = sub.add_parser("prune", help="bound executables, stale crates, idle sccache, receipts, and runs")
    prune.add_argument("--keep-versions", type=int, default=DEFAULT_KEEP_VERSIONS)

    args = parser.parse_args()
    try:
        target = target_directory(requested=args.target_dir, isolation_reason=args.isolation_reason)
        if args.action in ("run", "quick", "fast-test", "cross-check", "gate"):
            ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
        if args.action == "run":
            if args.min_free_gib < 0 or (args.max_cache_gib is not None and args.max_cache_gib <= 0):
                parser.error("disk limits must be nonnegative/free and positive/cache")
            arguments = args.cargo[1:] if args.cargo[:1] == ["--"] else args.cargo
            max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
            out = args.output.resolve() if args.output is not None else None
            return run_cargo(arguments, target, out, int(args.min_free_gib * GIB), max_cache, args.isolation_reason,
                             cdylib_pin=args.pin_cdylib)
        if args.action == "quick":
            out = args.output.resolve() if args.output is not None else None
            return run_cargo(quick_arguments(args), lane_target_directory(target, quick_lane(args)), out, label="quick")
        if args.action in ("fast-test", "cross-check"):
            if args.action == "fast-test" and args.jobs is not None and args.jobs < 1:
                parser.error("--jobs must be positive")
            return run_fast_test(args, target)
        if args.action == "gate":
            return run_gate(target, with_windows=args.with_windows)
        if args.action == "prune":
            report = prune_stale_outputs(target, keep_versions=args.keep_versions, artifacts=ARTIFACTS)
        elif args.action == "inspect":
            report = cache_inventory(target, artifacts=ARTIFACTS)
        else:
            report = cleanup_incremental(target)
        print(json.dumps(report, indent=2))
        return 0
    except (CacheError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
