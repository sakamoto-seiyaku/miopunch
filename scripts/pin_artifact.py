#!/usr/bin/env python3
"""Pin immutable build outputs once by SHA-256, independently of Cargo's cache."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import stat
import tempfile

ROOT = Path(__file__).resolve().parents[1]
STORE = ROOT / ".artifacts"
GIB = 1024 ** 3
DEFAULT_KEEP_RUNS = 3


def prune_runs_unlocked(store=STORE, keep_runs=DEFAULT_KEEP_RUNS, preserve=None):
    """Keep at most keep_runs newest non-empty run dirs under store/runs and GC unlinked sha256 blobs."""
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
        non_empty = []
        empty = []
        for entry in runs_dir.iterdir():
            if not entry.is_dir():
                continue
            if preserve_run is not None and entry == preserve_run:
                continue
            has_files = any(p.is_file() for p in entry.rglob("*"))
            if has_files:
                non_empty.append((entry.stat().st_mtime, entry))
            else:
                empty.append(entry)
        non_empty.sort(reverse=True)
        keep_limit = max(0, keep_runs - (1 if preserve_run and preserve_run.exists() else 0))
        for entry in empty + [entry for _, entry in non_empty[keep_limit:]]:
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
            stored = sum(p.stat().st_blocks * 512 for p in (store / "sha256").rglob("*") if p.is_file())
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
