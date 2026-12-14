#!/usr/bin/env python3
"""Pin immutable build outputs once by SHA-256, independently of Cargo's cache."""
import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
STORE = ROOT / ".artifacts"
GIB = 1024 ** 3
DEFAULT_KEEP_RUNS = 3
_WEB_RUN_NAME = re.compile(r"web-app-(\d+)-\d+")


def directory_is_active(path):
    try:
        marker = (path / ".active").open("rb")
    except FileNotFoundError:
        return False
    with marker:
        try:
            fcntl.flock(marker, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def _hold_slot(path, collection, stack):
    slot = collection / path.relative_to(collection).parts[0]
    marker = stack.enter_context((slot / ".active").open("a"))
    fcntl.flock(marker, fcntl.LOCK_SH)


def hold_run(path, stack, *, store=STORE, publish=False):
    """Keep an input or a pin destination alive through the caller's last read."""
    path, store = Path(path).resolve(), Path(store).resolve()
    runs = store / "runs"
    if runs not in path.parents:
        return
    if publish:
        store.mkdir(parents=True, exist_ok=True)
    with (store / ".pin.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if publish:
            path.mkdir(parents=True, exist_ok=True)
        _hold_slot(path, runs, stack)


def create_active_directory(path, collection, stack, *, mode=0o777):
    """Create an output and hold its top-level rotation slot; caller holds the collection lock."""
    path.mkdir(parents=True, mode=mode, exist_ok=False)
    _hold_slot(path, collection, stack)


def create_artifact_directory(path, stack, *, store=STORE, mode=0o777, keep_runs=DEFAULT_KEEP_RUNS):
    path, store = Path(path).resolve(), Path(store).resolve()
    for name, lock_name in (("runs", ".pin.lock"), ("receipts", ".receipts.lock")):
        collection = store / name
        if collection in path.parents:
            store.mkdir(parents=True, exist_ok=True)
            with (store / lock_name).open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                create_active_directory(path, collection, stack, mode=mode)
                if name == "runs" and keep_runs is not None:
                    prune_runs_unlocked(store, keep_runs=keep_runs, preserve=path)
            return
    path.mkdir(parents=True, mode=mode, exist_ok=False)


@contextmanager
def web_app_publication(stack, *, store=STORE):
    """Stage verified release files before exit; keep the run leased until stack closes.

    The caller pins into staging with keep_runs=None. A successful body publishes
    the directory atomically and rotates Web App runs only.
    """
    store = Path(store).resolve()
    run = store / "runs" / f"web-app-{time.time_ns()}-{os.getpid()}"
    create_artifact_directory(run, stack, store=store, keep_runs=None)
    staged, published = run / ".staged", run / "web-app"
    try:
        yield staged, published
        if not (staged / "release.json").is_file():
            raise RuntimeError("staged Web App is missing release.json")
        # Rotate only when the caller has finished pinning and verifying the release.
        with (store / ".pin.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            staged.rename(published)
            prune_runs_unlocked(store, preserve=run)
    except BaseException:
        with (store / ".pin.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            if not published.is_dir():
                shutil.rmtree(run)
        raise


def artifact_bytes(store):
    """Count allocated blocks once per inode across the whole artifact tree."""
    used, seen = 0, set()
    pending = [Path(store)]
    while pending:
        path = pending.pop()
        try:
            info = path.lstat()
        except FileNotFoundError:
            # A concurrent receipt rotation may have removed it.
            continue
        key = info.st_dev, info.st_ino
        if key in seen:
            continue
        used += info.st_blocks * 512
        seen.add(key)
        if stat.S_ISDIR(info.st_mode):
            try:
                pending.extend(path.iterdir())
            except FileNotFoundError:
                continue
    return used


def prune_runs_unlocked(store=STORE, keep_runs=DEFAULT_KEEP_RUNS, preserve=None):
    """Rotate each run cohort, or just the preserved run's cohort, then GC unlinked blobs."""
    store = Path(store)
    runs_dir = store / "runs"
    removed_runs = 0
    if runs_dir.is_dir() and keep_runs >= 0:
        preserve_run = None
        if preserve is not None:
            try:
                rel = Path(preserve).resolve().relative_to(runs_dir.resolve())
                if rel.parts:
                    preserve_run = runs_dir / rel.parts[0]
            except ValueError:
                pass
        preserve_cohort = None
        if preserve_run is not None:
            preserve_cohort = "web" if _WEB_RUN_NAME.fullmatch(preserve_run.name) else "shared"
        cohorts = {"shared": [], "web": []}
        discarded = []
        for entry in runs_dir.iterdir():
            if entry.is_symlink() or not entry.is_dir():
                continue
            web = _WEB_RUN_NAME.fullmatch(entry.name)
            cohort = "web" if web else "shared"
            if preserve_cohort is not None and cohort != preserve_cohort:
                continue
            if entry == preserve_run or directory_is_active(entry):
                continue
            if web:
                # An interrupted web build leaves only staging, not a release.
                if (entry / "web-app/release.json").is_file():
                    cohorts[cohort].append((int(web[1]), entry))
                else:
                    discarded.append(entry)
            elif any(p.name != ".active" and p.is_file() for p in entry.rglob("*")):
                cohorts[cohort].append((entry.stat().st_mtime_ns, entry))
            else:
                discarded.append(entry)
        keep_limit = max(0, keep_runs - (1 if preserve_run is not None else 0))
        for entries in cohorts.values():
            entries.sort(reverse=True)
            discarded.extend(entry for _, entry in entries[keep_limit:])
        for entry in discarded:
            shutil.rmtree(entry, ignore_errors=True)
            removed_runs += 1
    gc_blobs = 0
    sha_dir = store / "sha256"
    if sha_dir.is_dir():
        for path in list(sha_dir.rglob("*")):
            if not path.is_file() or path.name.startswith(".pin-"):
                continue
            try:
                st = path.lstat()
            except OSError:
                continue
            if stat.S_ISREG(st.st_mode) and st.st_nlink == 1:
                os.chmod(path, 0o644)
                path.unlink(missing_ok=True)
                gc_blobs += 1
        for sub in list(sha_dir.iterdir()):
            if sub.is_dir() and not any(sub.iterdir()):
                sub.rmdir()
    return {"removedRuns": removed_runs, "gcBlobs": gc_blobs}


def prune_runs(store=STORE, keep_runs=DEFAULT_KEEP_RUNS):
    store = Path(store)
    store.mkdir(parents=True, exist_ok=True)
    with (store / ".pin.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return prune_runs_unlocked(store, keep_runs=keep_runs)


def sha256(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def regular_file(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise RuntimeError(f"artifact must be a regular file, not a symlink: {path}")
    return info


def identity(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def pin_artifact(source, destination, *, store=STORE, min_free=10 * GIB, max_bytes=6 * GIB, keep_runs=DEFAULT_KEEP_RUNS):
    """Copy a mutable output once; hardlink only from the independent read-only store.

    Call under the build lease when source belongs to Cargo. Destinations are
    immutable: transform/strip/chmod a separate deployment copy instead.
    """
    source, destination, store = Path(source), Path(destination), Path(store)
    target = (ROOT / "target").resolve()
    if destination.resolve().is_relative_to(target) or store.resolve().is_relative_to(target):
        raise RuntimeError("immutable pins and their store must be outside the mutable Cargo target")
    before = regular_file(source)
    digest = sha256(source)
    mode = 0o555 if before.st_mode & 0o111 else 0o444
    store.mkdir(parents=True, exist_ok=True)
    with (store / ".pin.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        runs_root = (store / "runs").resolve()
        if keep_runs is not None and destination.resolve().is_relative_to(runs_root):
            prune_runs_unlocked(store, keep_runs=keep_runs, preserve=destination)
        object_path = store / "sha256" / digest[:2] / f"{digest}-{mode:o}"
        if not object_path.exists():
            free = shutil.disk_usage(store).free
            if free - before.st_size < min_free:
                raise RuntimeError("artifact pin would leave less than the minimum free space")
            stored = artifact_bytes(store)
            if stored + before.st_size > max_bytes:
                raise RuntimeError("immutable artifact store budget exceeded; review retained graphs before pinning")
            object_path.parent.mkdir(parents=True, exist_ok=True)
            descriptor, name = tempfile.mkstemp(prefix=".pin-", dir=object_path.parent)
            temporary = Path(name)
            try:
                with os.fdopen(descriptor, "wb") as output, source.open("rb") as incoming:
                    shutil.copyfileobj(incoming, output)
                    os.fchmod(output.fileno(), mode)
                if sha256(temporary) != digest or identity(regular_file(source)) != identity(before):
                    raise RuntimeError("source artifact changed while pinning")
                if stored + temporary.stat().st_blocks * 512 > max_bytes:
                    raise RuntimeError("immutable artifact store budget exceeded; review retained graphs before pinning")
                os.replace(temporary, object_path)
            finally:
                temporary.unlink(missing_ok=True)
        stored_info = regular_file(object_path)
        if (sha256(object_path) != digest or stat.S_IMODE(stored_info.st_mode) != mode
                or identity(regular_file(source)) != identity(before)):
            raise RuntimeError("immutable object is corrupt or source artifact changed")
        destination.parent.mkdir(parents=True, exist_ok=True)
        if destination.exists() or destination.is_symlink():
            if destination.is_symlink() or not destination.samefile(object_path):
                raise FileExistsError(f"refusing to replace an existing artifact: {destination}")
        else:
            # EXDEV deliberately fails: no silent per-run copy on another filesystem.
            os.link(object_path, destination, follow_symlinks=False)
    return destination


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    print(pin_artifact(args.source, args.destination))


if __name__ == "__main__":
    main()
