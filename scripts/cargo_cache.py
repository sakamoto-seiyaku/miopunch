#!/usr/bin/env python3
"""Unified Cargo cache, fast incremental checks, bounded receipts, and artifact pruning."""
import argparse
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib

from pin_artifact import artifact_bytes, create_active_directory, create_artifact_directory, directory_is_active

ROOT = Path(__file__).resolve().parents[1]
ARTIFACTS = ROOT / ".artifacts"
GIB = 1024 ** 3
MIN_FREE = 10 * GIB
MAX_CACHE = 80 * GIB
DEFAULT_KEEP_VERSIONS = 3


class CacheError(RuntimeError):
    pass


def is_linked_worktree(root=ROOT):
    """Git linked worktrees store a `.git` file rather than a `.git/` directory."""
    return (Path(root) / ".git").is_file()


def ensure_worktree_allowed(root=ROOT, allow_worktree=False):
    if is_linked_worktree(root) and not allow_worktree and os.environ.get("MIOPUNCH_ALLOW_WORKTREE_BUILD") != "1":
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


def target_directory(root=ROOT, requested=None, isolation_reason=None):
    shared = (root / "target").resolve()
    selected = Path(requested).resolve() if requested is not None else shared
    if selected != shared and not isolation_reason:
        raise CacheError("use the shared target directory; an isolated cache requires an explicit reason")
    return selected


def build_environment(target, environment=None):
    result = dict(os.environ if environment is None else environment)
    overrides = [key for key in result if key.startswith(("CARGO_PROFILE_DEV_", "CARGO_PROFILE_TEST_"))]
    if overrides:
        raise CacheError("profile overrides split the cache: " + ", ".join(sorted(overrides)))
    if result.get("CARGO_INCREMENTAL") not in (None, "1"):
        raise CacheError("incremental compilation must stay enabled consistently for this shared cache")
    flags = [key for key, value in result.items() if value and
             (key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")
              or key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS"))]
    if flags:
        raise CacheError("compiler flag/wrapper overrides split the cache: " + ", ".join(sorted(flags)))
    result.update(CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="1")
    result.setdefault("CC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-gcc")
    result.setdefault("AR_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-ar")
    result.setdefault("RC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-windres")
    result.setdefault("RUST_TEST_STACK", "16777216")
    result.setdefault("RUST_MIN_STACK", result["RUST_TEST_STACK"])
    return result


def directory_bytes(path):
    path = Path(path)
    if not path.exists():
        return 0
    return int(subprocess.check_output(["rtk", "proxy", "du", "-s", "-B1", str(path.resolve())], text=True).split()[0])


CACHE_SIZE_TTL_SECONDS = 300.0


def _cache_size_stamp_path(target):
    key = hashlib.sha256(str(Path(target).resolve()).encode("utf-8")).hexdigest()[:16]
    return Path(tempfile.gettempdir()) / f"miopunch-cache-size-{key}.json"


def _write_cache_size_stamp(target, cache_bytes):
    if not Path(target).resolve().is_dir():
        return
    try:
        _cache_size_stamp_path(target).write_text(
            json.dumps({"ts": time.time(), "cacheBytes": int(cache_bytes)}) + "\n"
        )
    except OSError:
        pass


def _invalidate_cache_size_stamp(target):
    try:
        _cache_size_stamp_path(target).unlink(missing_ok=True)
    except OSError:
        pass


def _live_free_bytes(target):
    existing = Path(target).resolve()
    while not existing.exists():
        existing = existing.parent
    return shutil.disk_usage(existing).free


def disk_state(target, artifacts=None):
    target = target.resolve()
    free = _live_free_bytes(target)
    size = directory_bytes(target) if target.exists() else 0
    _write_cache_size_stamp(target, size)
    state = {"freeBytes": free, "cacheBytes": size}
    if artifacts is not None:
        art = Path(artifacts)
        art_bytes = artifact_bytes(art)
        tools_bytes = artifact_bytes(art / "tools")
        state.update(artifactsBytes=art_bytes, toolsBytes=tools_bytes, totalManagedBytes=size + art_bytes)
    return state


def fast_disk_state(target, *, ttl_seconds=CACHE_SIZE_TTL_SECONDS):
    """Return live freeBytes (<1ms) and cached target size when recent, avoiding repeated 3s du walks."""
    stamp = _cache_size_stamp_path(target)
    if stamp.is_file():
        try:
            payload = json.loads(stamp.read_text())
            ts = float(payload["ts"])
            cached = int(payload["cacheBytes"])
            if cached >= 0 and (time.time() - ts) <= ttl_seconds:
                return {"freeBytes": _live_free_bytes(target), "cacheBytes": cached, "cached": True}
        except (OSError, ValueError, KeyError, TypeError):
            pass
    return disk_state(target)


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


@contextmanager
def cache_lease(target, min_free=MIN_FREE, max_cache=None, *, allow_cached_size=True):
    if max_cache is None:
        try:
            max_cache = int(float(os.environ.get("MIOPUNCH_MAX_CACHE_GIB", MAX_CACHE / GIB)) * GIB)
        except (ValueError, OverflowError):
            max_cache = 0
        if max_cache <= 0:
            raise CacheError("MIOPUNCH_MAX_CACHE_GIB must be a positive number of GiB")
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".miopunch-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = fast_disk_state(target) if allow_cached_size else disk_state(target)
        if state["freeBytes"] < min_free:
            raise CacheError(f"only {state['freeBytes'] / GIB:.2f} GiB free; need {min_free / GIB:.2f} GiB before compiling")
        if state["cacheBytes"] > max_cache:
            raise CacheError(f"cache is {state['cacheBytes'] / GIB:.2f} GiB; limit is {max_cache / GIB:.2f} GiB; inspect before cleanup")
        yield state


def incremental_directories(target):
    candidates = [target / profile / "incremental" for profile in ("debug", "release")]
    for triple in target.iterdir() if target.exists() else ():
        if triple.is_dir() and not triple.is_symlink():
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
            if entry.name not in ("debug", "release"):
                profiles.extend([entry / "debug", entry / "release"])
    return [prof for prof in profiles if (prof / "deps").is_dir() and not prof.is_symlink()]


def bound_profile_executables(target, keep_versions=DEFAULT_KEEP_VERSIONS, protected_paths=()):
    """Keep at most `keep_versions` linked executables per profile while preserving current outputs."""
    protected = {Path(p).resolve() for p in protected_paths if p}
    removed = 0
    for prof in profile_directories(target):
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
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".miopunch-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if active_compilers(root):
            raise CacheError("wait for this repository's Cargo/rustc processes to end before removing incremental caches")
        removed = []
        for path in incremental_directories(target):
            size = disk_state(path)["cacheBytes"]
            shutil.rmtree(path)
            removed.append({"path": str(path), "bytes": size})
        return {"removedIncrementalCaches": removed, "diskAfter": disk_state(target)}


def prune_stale_outputs(target, root=ROOT, keep_versions=DEFAULT_KEEP_VERSIONS, artifacts=None):
    """Bound compiled binaries, old hashed crate versions, receipts, and artifact runs."""
    if keep_versions < 1:
        raise CacheError("keep_versions must be at least 1")
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".miopunch-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if active_compilers(root):
            raise CacheError("wait for this repository's Cargo/rustc processes to end before pruning caches")
        now = time.time()
        before = disk_state(target, artifacts=artifacts)
        removed_files = bound_profile_executables(target, keep_versions=keep_versions)
        for prof in profile_directories(target):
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
            from pin_artifact import prune_runs
            removed_receipts = prune_receipts(artifacts, keep=keep_versions)
            artifact_gc = prune_runs(store=artifacts, keep_runs=keep_versions)
            artifact_gc["removedReceipts"] = removed_receipts
        after = disk_state(target, artifacts=artifacts)
        report = {"removedFiles": removed_files, "diskBefore": before, "diskAfter": after}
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
                packages.add("miopunch-native-tools")
            elif binary == "miopunch-native-probe":
                packages.add("miopunch-native-probe")
        for package in sorted(packages):
            arguments[1:1] = ["--package", package]
    selected_packages = {arguments[i + 1] for i, a in enumerate(arguments[:-1]) if a in ("--package", "-p")}
    selected_packages.update(a.split("=", 1)[1] for a in arguments if a.startswith("--package="))
    if ("--workspace" in options or {"miopunch-native-probe", "miopunch-native-tools"} <= selected_packages) and manifest.is_file():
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
                selected.extend([f"miopunch-native-probe/{feature}", f"miopunch-native-tools/{feature}"]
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
):
    command = cargo_command(arguments, target)
    environment = build_environment(target)
    with ExitStack() as active:
        if output is None:
            output = allocate_receipt_directory(label=label, active=active)
        else:
            output = Path(output).resolve()
            create_artifact_directory(output, active, store=ARTIFACTS)
        report = {"command": command, "targetDirectory": str(target), "isolationReason": isolation_reason,
                  "incremental": True, "exit": None}
        try:
            with cache_lease(target, min_free, max_cache) as before:
                report["diskBefore"] = before
                started = time.monotonic()
                with (output / "cargo.jsonl").open("w") as stdout, (output / "cargo.stderr.log").open("w") as stderr:
                    options = dict(cwd=ROOT, env=environment, stdout=stdout, stderr=stderr)
                    try:
                        code = (subprocess.run(command, **options).returncode if timeout is None
                                else run_with_deadline(command, timeout=timeout, **options))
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
                if rebuilt_count == 0:
                    after_state = {"freeBytes": _live_free_bytes(target), "cacheBytes": before["cacheBytes"], "cached": True}
                elif measure_after:
                    after_state = disk_state(target)
                else:
                    _invalidate_cache_size_stamp(target)
                    after_state = {"freeBytes": _live_free_bytes(target), "cacheBytes": before["cacheBytes"], "cached": True}
                report.update(freshArtifacts=sum(entry["fresh"] is True for entry in artifacts),
                              rebuiltArtifacts=rebuilt_count,
                              rebuiltTargets=[{"package": entry["package_id"], "target": entry["target"]["name"]}
                                              for entry in artifacts if entry["fresh"] is False],
                              diskAfter=after_state)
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


def quick_arguments(args):
    extra = args.extra[1:] if args.extra[:1] == ["--"] else list(args.extra)
    if any(flag == "--workspace" for flag in extra):
        raise CacheError("quick is for narrow inner-loop checks; use `gate` for full workspace verification")
    if args.nsh or args.win or args.wasm:
        if args.package or any(flag.startswith(("-p", "--package")) for flag in extra):
            raise CacheError("-p/--package cannot be combined with --nsh, --win or --wasm")
    base = ["check", "--locked", "--offline"]
    targets = ["--lib"]
    if args.nsh or args.win:
        base.extend(["--manifest-path", "platform/nsh-onboarding/Cargo.toml"])
    if args.win:
        base.extend(["--target", "x86_64-pc-windows-gnu"])
        targets = ["--bins", "--lib"]
    if args.wasm:
        base.extend(["--manifest-path", "browser-probe/Cargo.toml", "--target", "wasm32-unknown-unknown"])
        targets = []
    for pkg in args.package or ():
        base.extend(["-p", pkg])
    if args.features:
        base.extend(["--features", args.features])
    return base + (extra or targets)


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
    rtc_tests = discover_rtc_probe_tests(root=root)
    rtc_probe_args = [
        "check", "--locked", "--offline", "--profile", "test",
        "-p", "miopunch-native-probe", "--features", "rtc-probe", "--lib",
    ]
    for name in rtc_tests:
        rtc_probe_args.extend(["--test", name])
    steps = [
        ("workspace", ["check", "--locked", "--offline", "--workspace", "--tests"]),
        ("miocube-cli", ["test", "--locked", "--offline", "-p", "miocube-cli", "--lib"]),
        ("rtc-probe", rtc_probe_args),
        ("rtc-probe-tools", ["check", "--locked", "--offline", "-p", "miopunch-native-tools",
                             "--features", "rtc-probe", "--bins", "--tests"]),
        ("nsh-host", ["check", "--locked", "--offline", "--manifest-path", "platform/nsh-onboarding/Cargo.toml",
                      "--lib", "--bins"]),
        ("nsh-ui-pure", ["check", "--locked", "--offline", "--manifest-path", "platform/nsh-onboarding/Cargo.toml",
                         "--lib", "--no-default-features"]),
        ("browser-wasm", ["check", "--locked", "--offline", "--manifest-path", "browser-probe/Cargo.toml",
                          "--target", "wasm32-unknown-unknown"]),
        ("browser-wasm-rtc-probe", ["check", "--locked", "--offline", "--manifest-path", "browser-probe/Cargo.toml",
                                    "--target", "wasm32-unknown-unknown", "--lib", "--features", "rtc-probe"]),
    ]
    if with_windows:
        steps.extend([
            ("windows-nsh", ["check", "--locked", "--offline", "--manifest-path",
                             "platform/nsh-onboarding/Cargo.toml", "--target", "x86_64-pc-windows-gnu",
                             "--bins", "--lib", "--tests"]),
            ("windows-lib-tests", ["check", "--locked", "--offline", "--profile", "test",
                                   "-p", "miopunch-native-probe", "-p", "miocube-windows-media",
                                   "--target", "x86_64-pc-windows-gnu", "--lib"]),
            ("windows-share-shell", ["check", "--locked", "--offline", "--manifest-path",
                                     "platform/windows-share-shell/Cargo.toml", "--target", "x86_64-pc-windows-gnu"]),
        ])
    return steps


def run_gate(target, with_windows=False):
    import verify

    started = time.monotonic()
    manifest_ok, _ = verify.check_manifests()
    if not manifest_ok:
        print(json.dumps({"check": "gate", "exit": 1, "passedSteps": 0,
                          "totalSteps": 0, "seconds": round(time.monotonic() - started, 3)}))
        return 1
    steps = gate_steps(with_windows=with_windows, root=ROOT)
    passed = 0
    code = 0
    for idx, (name, cargo_args) in enumerate(steps):
        code = run_cargo(
            cargo_args,
            target,
            output=None,
            label=f"gate-{name}",
            measure_after=(idx == len(steps) - 1),
        )
        if code != 0:
            break
        passed += 1
    print(json.dumps({"check": "gate", "exit": code, "passedSteps": passed,
                      "totalSteps": len(steps), "seconds": round(time.monotonic() - started, 3)}))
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
    run.add_argument("--max-cache-gib", type=float, help="override MIOPUNCH_MAX_CACHE_GIB (default: 80 GiB)")
    run.add_argument("cargo", nargs=argparse.REMAINDER)

    quick = sub.add_parser("quick", help="fast inner-loop incremental cargo check on a single target")
    scope = quick.add_mutually_exclusive_group()
    scope.add_argument("--nsh", action="store_true", help="check platform/nsh-onboarding (--lib by default)")
    scope.add_argument("--win", action="store_true", help="check Windows x64 NSH host (--bins --lib)")
    scope.add_argument("--wasm", action="store_true", help="check browser-probe for wasm32-unknown-unknown")
    quick.add_argument("-p", "--package", action="append", help="check specific workspace package(s)")
    quick.add_argument("--features", help="comma/space-separated feature list")
    quick.add_argument("--output", type=Path, help="optional receipt directory")
    quick.add_argument("extra", nargs=argparse.REMAINDER)

    gate = sub.add_parser("gate", help="run the full pre-commit verification check matrix")
    gate.add_argument("--with-windows", action="store_true", help="also check Windows x64 NSH target")

    sub.add_parser("inspect", help="report free disk, Cargo target/ size, and .artifacts/ size")
    sub.add_parser("cleanup-incremental", help="remove incremental IR directories when idle")
    prune = sub.add_parser("prune", help="bound executables, stale crate hashes, receipts, and artifact runs")
    prune.add_argument("--keep-versions", type=int, default=DEFAULT_KEEP_VERSIONS)

    args = parser.parse_args()
    try:
        target = target_directory(requested=args.target_dir, isolation_reason=args.isolation_reason)
        if args.action in ("run", "quick", "gate"):
            ensure_worktree_allowed(allow_worktree=args.allow_worktree_build)
        if args.action == "run":
            if args.min_free_gib < 0 or (args.max_cache_gib is not None and args.max_cache_gib <= 0):
                parser.error("disk limits must be nonnegative/free and positive/cache")
            arguments = args.cargo[1:] if args.cargo[:1] == ["--"] else args.cargo
            max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
            out = args.output.resolve() if args.output is not None else None
            return run_cargo(arguments, target, out, int(args.min_free_gib * GIB), max_cache, args.isolation_reason)
        if args.action == "quick":
            out = args.output.resolve() if args.output is not None else None
            return run_cargo(quick_arguments(args), target, out, label="quick")
        if args.action == "gate":
            return run_gate(target, with_windows=args.with_windows)
        if args.action == "prune":
            report = prune_stale_outputs(target, keep_versions=args.keep_versions, artifacts=ARTIFACTS)
        elif args.action == "inspect":
            report = disk_state(target, artifacts=ARTIFACTS)
        else:
            report = cleanup_incremental(target)
        print(json.dumps(report, indent=2))
        return 0
    except (CacheError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
