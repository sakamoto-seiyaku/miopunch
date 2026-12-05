#!/usr/bin/env python3
"""Reuse one Cargo cache, bound its disk use, and report actual cache hits."""
import argparse
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
GIB = 1024 ** 3
MIN_FREE = 10 * GIB
MAX_CACHE = 80 * GIB


class CacheError(RuntimeError):
    pass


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
    return result


def disk_state(target):
    target = target.resolve()
    existing = target
    while not existing.exists():
        existing = existing.parent
    free = shutil.disk_usage(existing).free
    size = 0
    if target.exists():
        size = int(subprocess.check_output(["rtk", "proxy", "du", "-s", "-B1", str(target)], text=True).split()[0])
    return {"freeBytes": free, "cacheBytes": size}


@contextmanager
def cache_lease(target, min_free=MIN_FREE, max_cache=None):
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
        state = disk_state(target)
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


def prune_stale_outputs(target, root=ROOT, keep_versions=3):
    """Bound compiled binaries and old hashed crate versions while preserving active fingerprints."""
    if keep_versions < 1:
        raise CacheError("keep_versions must be at least 1")
    target.mkdir(parents=True, exist_ok=True)
    with (target / ".miopunch-build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if active_compilers(root):
            raise CacheError("wait for this repository's Cargo/rustc processes to end before pruning caches")
        now = time.time()
        before = disk_state(target)
        profiles = [target / p for p in ("debug", "release")]
        for entry in sorted(target.iterdir()):
            if entry.is_dir() and not entry.is_symlink() and not entry.name.startswith("."):
                if entry.name not in ("debug", "release"):
                    profiles.extend([entry / "debug", entry / "release"])
        removed_files = 0
        for prof in profiles:
            deps = prof / "deps"
            if not deps.is_dir() or prof.is_symlink():
                continue
            protected_hashes = set()
            fp_dir = prof / ".fingerprint"
            if fp_dir.is_dir():
                for fp in fp_dir.iterdir():
                    if fp.is_dir():
                        ts = fp / "invoked.timestamp"
                        mtime = ts.stat().st_mtime if ts.exists() else fp.stat().st_mtime
                        if (now - mtime) <= 48 * 3600 and "-" in fp.name:
                            protected_hashes.add(fp.name.rsplit("-", 1)[1])
            top_execs = []
            for p in prof.iterdir():
                if p.is_file() and not p.is_symlink():
                    st = p.lstat()
                    if p.suffix in (".exe", ".wasm") or (p.suffix == "" and (st.st_mode & 0o111) and not p.name.startswith(".")):
                        top_execs.append((st.st_mtime, p))
            top_execs.sort(reverse=True)
            for _, p in top_execs[keep_versions:]:
                p.unlink(missing_ok=True)
                (prof / f"{p.name}.d").unlink(missing_ok=True)
                (prof / f"{p.stem}.d").unlink(missing_ok=True)
                (prof / f"{p.stem}.pdb").unlink(missing_ok=True)
                removed_files += 1
            exec_items = []
            lib_families = {}
            for p in deps.iterdir():
                if not p.is_file() or p.is_symlink() or p.suffix in (".d", ".pdb", ".o", ".rcgu.o"):
                    continue
                st = p.lstat()
                is_exec = (p.suffix == ".exe") or (p.suffix == "" and bool(st.st_mode & 0o111))
                if is_exec:
                    exec_items.append((st.st_mtime, p))
                else:
                    prefix = p.stem.rsplit("-", 1)[0] if "-" in p.stem else p.stem
                    lib_families.setdefault((prefix, p.suffix), []).append((st.st_mtime, p))
            exec_items.sort(reverse=True)
            for _, p in exec_items[keep_versions:]:
                stem = p.stem
                p.unlink(missing_ok=True)
                (deps / f"{stem}.d").unlink(missing_ok=True)
                (deps / f"{stem}.pdb").unlink(missing_ok=True)
                removed_files += 1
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
        after = disk_state(target)
        return {"removedFiles": removed_files, "diskBefore": before, "diskAfter": after}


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
    # Before the split these flags also configured the auxiliary binaries.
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
    if not arguments or arguments[0] not in ("build", "check", "test", "rustc"):
        raise CacheError("run accepts cargo build, check, test or rustc")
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
    arguments[cargo_end:cargo_end] = ["--message-format=json"]
    return ["rtk", "proxy", "cargo", *arguments]


def run_cargo(arguments, target, output, min_free=MIN_FREE, max_cache=None, isolation_reason=None):
    command = cargo_command(arguments, target)
    environment = build_environment(target)
    output.mkdir(parents=True, exist_ok=False)
    report = {"command": command, "targetDirectory": str(target), "isolationReason": isolation_reason,
              "incremental": True, "exit": None}
    try:
        with cache_lease(target, min_free, max_cache) as before:
            report["diskBefore"] = before
            started = time.monotonic()
            with (output / "cargo.jsonl").open("w") as stdout, (output / "cargo.stderr.log").open("w") as stderr:
                result = subprocess.run(command, cwd=ROOT, env=environment, stdout=stdout, stderr=stderr)
            report.update(exit=result.returncode, cargoSeconds=time.monotonic() - started)
            artifacts = []
            for line in (output / "cargo.jsonl").read_text().splitlines():
                try:
                    entry = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if entry.get("reason") == "compiler-artifact":
                    artifacts.append(entry)
            report.update(freshArtifacts=sum(entry["fresh"] is True for entry in artifacts),
                          rebuiltArtifacts=sum(entry["fresh"] is False for entry in artifacts),
                          rebuiltTargets=[{"package": entry["package_id"], "target": entry["target"]["name"]}
                                          for entry in artifacts if entry["fresh"] is False],
                          diskAfter=disk_state(target))
    except (CacheError, OSError) as error:
        report["failure"] = str(error)
    (output / "receipt.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({key: report[key] for key in
                      ("exit", "cargoSeconds", "freshArtifacts", "rebuiltArtifacts", "diskAfter", "failure")
                      if key in report} | {"receipt": str(output / "receipt.json")}))
    return report["exit"] if report["exit"] is not None else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--isolation-reason")
    sub = parser.add_subparsers(dest="action", required=True)
    run = sub.add_parser("run")
    run.add_argument("--output", type=Path, required=True)
    run.add_argument("--min-free-gib", type=float, default=MIN_FREE / GIB)
    run.add_argument("--max-cache-gib", type=float, help="override MIOPUNCH_MAX_CACHE_GIB (default: 80 GiB)")
    run.add_argument("cargo", nargs=argparse.REMAINDER)
    sub.add_parser("inspect")
    sub.add_parser("cleanup-incremental")
    prune = sub.add_parser("prune")
    prune.add_argument("--keep-versions", type=int, default=3)
    args = parser.parse_args()
    try:
        target = target_directory(requested=args.target_dir, isolation_reason=args.isolation_reason)
        if args.action == "run":
            if args.min_free_gib < 0 or (args.max_cache_gib is not None and args.max_cache_gib <= 0):
                parser.error("disk limits must be nonnegative/free and positive/cache")
            arguments = args.cargo[1:] if args.cargo[:1] == ["--"] else args.cargo
            max_cache = None if args.max_cache_gib is None else int(args.max_cache_gib * GIB)
            return run_cargo(arguments, target, args.output.resolve(), int(args.min_free_gib * GIB),
                             max_cache, args.isolation_reason)
        if args.action == "prune":
            report = prune_stale_outputs(target, keep_versions=args.keep_versions)
        else:
            report = disk_state(target) if args.action == "inspect" else cleanup_incremental(target)
        print(json.dumps(report, indent=2))
        return 0
    except (CacheError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
