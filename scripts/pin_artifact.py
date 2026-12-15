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


def _open_dir_nofollow(path, *, dir_fd=None):
    return os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=dir_fd)


def _reject_store_symlink(store, collection_name=None):
    raw_store = Path(store)
    if raw_store.is_symlink():
        raise RuntimeError(f"artifact store must not be a symlink: {raw_store}")
    if collection_name is not None:
        raw_collection = raw_store / collection_name
        if raw_collection.is_symlink():
            raise RuntimeError(f"artifact collection must not be a symlink: {raw_collection}")


def _lexical_abs(path):
    return Path(os.path.normpath(os.path.abspath(os.fspath(path))))


def _lexical_collection_rel(path, store):
    """Return (collection_name, rel_parts) lexically without following symlinks, or None."""
    abs_store = _lexical_abs(store)
    abs_path = _lexical_abs(path)
    for name in ("runs", "receipts"):
        collection = abs_store / name
        try:
            rel = abs_path.relative_to(collection)
        except ValueError:
            continue
        if rel.parts:
            return name, rel.parts
    return None


def _ensure_dir_nofollow(parent_fd, name, *, mode=0o777):
    try:
        os.mkdir(name, mode=mode, dir_fd=parent_fd)
    except FileExistsError:
        pass
    try:
        return _open_dir_nofollow(name, dir_fd=parent_fd)
    except OSError as error:
        raise RuntimeError(f"artifact path component must be a real directory, not a symlink: {name}") from error


def _mkdir_chain_nofollow(parent_fd, parts, *, mode=0o777, exist_ok=True):
    """Create/open each path component strictly via dir_fd without following symlinks."""
    current_fd = os.dup(parent_fd)
    try:
        for index, part in enumerate(parts):
            is_last = index == len(parts) - 1
            if is_last and not exist_ok:
                os.mkdir(part, mode=mode, dir_fd=current_fd)
                next_fd = _open_dir_nofollow(part, dir_fd=current_fd)
            else:
                next_fd = _ensure_dir_nofollow(current_fd, part, mode=mode)
            os.close(current_fd)
            current_fd = next_fd
        return current_fd
    except BaseException:
        os.close(current_fd)
        raise


def rmtree_dir_fd(parent_fd, name):
    """Recursively remove a real subdirectory relative to an already-verified dir_fd."""
    child_fd = _open_dir_nofollow(name, dir_fd=parent_fd)
    try:
        with os.scandir(child_fd) as entries:
            items = [(entry.name, entry.is_dir(follow_symlinks=False)) for entry in entries]
        for entry_name, is_dir in items:
            if is_dir:
                rmtree_dir_fd(child_fd, entry_name)
            else:
                os.unlink(entry_name, dir_fd=child_fd)
    finally:
        os.close(child_fd)
    os.rmdir(name, dir_fd=parent_fd)


def _dir_fd_has_regular_file(parent_fd, name):
    try:
        child_fd = _open_dir_nofollow(name, dir_fd=parent_fd)
    except OSError:
        return False
    try:
        with os.scandir(child_fd) as entries:
            for entry in entries:
                if entry.name == ".active":
                    continue
                if entry.is_symlink():
                    continue
                if entry.is_file(follow_symlinks=False):
                    return True
                if entry.is_dir(follow_symlinks=False) and _dir_fd_has_regular_file(child_fd, entry.name):
                    return True
    finally:
        os.close(child_fd)
    return False


def _dir_fd_has_published_web_release(parent_fd, name):
    try:
        entry_fd = _open_dir_nofollow(name, dir_fd=parent_fd)
    except OSError:
        return False
    try:
        web_fd = _open_dir_nofollow("web-app", dir_fd=entry_fd)
        try:
            st = os.stat("release.json", dir_fd=web_fd, follow_symlinks=False)
            return stat.S_ISREG(st.st_mode)
        finally:
            os.close(web_fd)
    except OSError:
        return False
    finally:
        os.close(entry_fd)


def directory_is_active(path, *, dir_fd=None):
    try:
        entry_fd = _open_dir_nofollow(path, dir_fd=dir_fd)
    except OSError:
        return False
    try:
        marker_fd = os.open(".active", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=entry_fd)
    except OSError:
        return False
    finally:
        os.close(entry_fd)
    try:
        st = os.fstat(marker_fd)
        if not stat.S_ISREG(st.st_mode):
            return False
        try:
            fcntl.flock(marker_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False
    finally:
        os.close(marker_fd)


def _hold_slot_fd(collection_fd, slot_name, stack):
    try:
        slot_fd = _open_dir_nofollow(slot_name, dir_fd=collection_fd)
    except OSError as error:
        raise RuntimeError(f"artifact slot must be a real directory, not a symlink: {slot_name}") from error
    try:
        marker_fd = os.open(
            ".active",
            os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK,
            0o666,
            dir_fd=slot_fd,
        )
    except OSError as error:
        raise RuntimeError(f"artifact .active marker must be a regular file, not a symlink: {slot_name}") from error
    finally:
        os.close(slot_fd)
    adopted = False
    try:
        st = os.fstat(marker_fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"artifact .active marker must be a regular file: {slot_name}")
        marker = os.fdopen(marker_fd, "a")
        adopted = True
        stack.enter_context(marker)
    except BaseException:
        if not adopted:
            try:
                os.close(marker_fd)
            except OSError:
                pass
        raise
    fcntl.flock(marker, fcntl.LOCK_SH)


def _open_lock_nofollow(store_dir, lock_name):
    store_fd = _open_dir_nofollow(store_dir)
    try:
        fd = os.open(
            lock_name,
            os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK,
            0o666,
            dir_fd=store_fd,
        )
    except OSError as error:
        raise RuntimeError(f"artifact lock must be a regular file, not a symlink: {Path(store_dir) / lock_name}") from error
    finally:
        os.close(store_fd)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"artifact lock must be a regular file: {Path(store_dir) / lock_name}")
        return os.fdopen(fd, "a")
    except BaseException:
        try:
            os.close(fd)
        except OSError:
            pass
        raise


def hold_run(path, stack, *, store=STORE, publish=False):
    """Keep an input or a pin destination alive through the caller's last read."""
    raw_store = Path(store)
    _reject_store_symlink(raw_store, "runs")
    match = _lexical_collection_rel(path, raw_store)
    if match is None or match[0] != "runs":
        return
    _, rel_parts = match
    if publish:
        raw_store.mkdir(parents=True, exist_ok=True)
    with _open_lock_nofollow(raw_store, ".pin.lock") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        store_fd = _open_dir_nofollow(raw_store)
        try:
            if publish:
                runs_fd = _ensure_dir_nofollow(store_fd, "runs")
                try:
                    leaf_fd = _mkdir_chain_nofollow(runs_fd, rel_parts, exist_ok=True)
                    os.close(leaf_fd)
                    _hold_slot_fd(runs_fd, rel_parts[0], stack)
                finally:
                    os.close(runs_fd)
            else:
                runs_fd = _open_dir_nofollow("runs", dir_fd=store_fd)
                try:
                    _hold_slot_fd(runs_fd, rel_parts[0], stack)
                finally:
                    os.close(runs_fd)
        finally:
            os.close(store_fd)


def create_active_directory(path, collection, stack, *, mode=0o777):
    """Create an output and hold its top-level rotation slot; caller holds the collection lock."""
    raw_collection = Path(collection)
    if raw_collection.is_symlink():
        raise RuntimeError(f"artifact collection must not be a symlink: {raw_collection}")
    rel = _lexical_abs(path).relative_to(_lexical_abs(raw_collection))
    col_fd = _open_dir_nofollow(raw_collection)
    try:
        leaf_fd = _mkdir_chain_nofollow(col_fd, rel.parts, mode=mode, exist_ok=False)
        os.close(leaf_fd)
        _hold_slot_fd(col_fd, rel.parts[0], stack)
    finally:
        os.close(col_fd)


def create_artifact_directory(path, stack, *, store=STORE, mode=0o777, keep_runs=DEFAULT_KEEP_RUNS):
    raw_store = Path(store)
    _reject_store_symlink(raw_store)
    match = _lexical_collection_rel(path, raw_store)
    if match is not None:
        name, rel_parts = match
        lock_name = ".pin.lock" if name == "runs" else ".receipts.lock"
        _reject_store_symlink(raw_store, name)
        raw_store.mkdir(parents=True, exist_ok=True)
        with _open_lock_nofollow(raw_store, lock_name) as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            _reject_store_symlink(raw_store, name)
            store_fd = _open_dir_nofollow(raw_store)
            try:
                col_fd = _ensure_dir_nofollow(store_fd, name, mode=mode)
                try:
                    leaf_fd = _mkdir_chain_nofollow(col_fd, rel_parts, mode=mode, exist_ok=False)
                    os.close(leaf_fd)
                    _hold_slot_fd(col_fd, rel_parts[0], stack)
                finally:
                    os.close(col_fd)
            finally:
                os.close(store_fd)
            if name == "runs" and keep_runs is not None:
                prune_runs_unlocked(raw_store, keep_runs=keep_runs, preserve=raw_store / name / rel_parts[0])
        return (raw_store / name).joinpath(*rel_parts).resolve()
    Path(path).mkdir(parents=True, mode=mode, exist_ok=False)
    return Path(path).resolve()


@contextmanager
def web_app_publication(stack, *, store=STORE):
    """Stage verified release files before exit; keep the run leased until stack closes.

    The caller pins into staging with keep_runs=None. A successful body publishes
    the directory atomically and rotates Web App runs only.
    """
    raw_store = Path(store)
    _reject_store_symlink(raw_store, "runs")
    run_name = f"web-app-{time.time_ns()}-{os.getpid()}"
    run = raw_store / "runs" / run_name
    create_artifact_directory(run, stack, store=raw_store, keep_runs=None)
    staged, published = run / ".staged", run / "web-app"
    try:
        yield staged, published
        # Rotate only when the caller has finished pinning and verifying the release.
        with _open_lock_nofollow(raw_store, ".pin.lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            _reject_store_symlink(raw_store, "runs")
            store_fd = _open_dir_nofollow(raw_store)
            try:
                runs_fd = _open_dir_nofollow("runs", dir_fd=store_fd)
                try:
                    run_fd = _open_dir_nofollow(run_name, dir_fd=runs_fd)
                    try:
                        try:
                            staged_fd = _open_dir_nofollow(".staged", dir_fd=run_fd)
                        except OSError as error:
                            raise RuntimeError("staged Web App is missing release.json") from error
                        try:
                            st = os.stat("release.json", dir_fd=staged_fd, follow_symlinks=False)
                            if not stat.S_ISREG(st.st_mode):
                                raise RuntimeError("staged Web App is missing release.json")
                        except OSError as error:
                            raise RuntimeError("staged Web App is missing release.json") from error
                        finally:
                            os.close(staged_fd)
                        os.rename(".staged", "web-app", src_dir_fd=run_fd, dst_dir_fd=run_fd)
                    finally:
                        os.close(run_fd)
                finally:
                    os.close(runs_fd)
            finally:
                os.close(store_fd)
            prune_runs_unlocked(raw_store, preserve=run)
    except BaseException:
        with _open_lock_nofollow(raw_store, ".pin.lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                store_fd = _open_dir_nofollow(raw_store)
            except OSError:
                store_fd = None
            if store_fd is not None:
                try:
                    runs_fd = _open_dir_nofollow("runs", dir_fd=store_fd)
                    try:
                        if not _dir_fd_has_published_web_release(runs_fd, run_name):
                            rmtree_dir_fd(runs_fd, run_name)
                    except OSError:
                        pass
                    finally:
                        os.close(runs_fd)
                except OSError:
                    pass
                finally:
                    os.close(store_fd)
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


def _gc_sha_tree_fd(dir_fd):
    gc_blobs = 0
    with os.scandir(dir_fd) as entries:
        items = list(entries)
    for entry in items:
        if entry.is_symlink() or entry.name.startswith(".pin-"):
            continue
        if entry.is_dir(follow_symlinks=False):
            try:
                sub_fd = _open_dir_nofollow(entry.name, dir_fd=dir_fd)
            except OSError:
                continue
            try:
                gc_blobs += _gc_sha_tree_fd(sub_fd)
                with os.scandir(sub_fd) as sub_entries:
                    empty = not any(sub_entries)
            finally:
                os.close(sub_fd)
            if empty:
                try:
                    os.rmdir(entry.name, dir_fd=dir_fd)
                except OSError:
                    pass
            continue
        try:
            st = os.stat(entry.name, dir_fd=dir_fd, follow_symlinks=False)
        except OSError:
            continue
        if stat.S_ISREG(st.st_mode) and st.st_nlink == 1:
            try:
                blob_fd = os.open(entry.name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=dir_fd)
                try:
                    os.fchmod(blob_fd, 0o644)
                finally:
                    os.close(blob_fd)
            except OSError:
                pass
            try:
                os.unlink(entry.name, dir_fd=dir_fd)
                gc_blobs += 1
            except OSError:
                pass
    return gc_blobs


def prune_runs_unlocked(store=STORE, keep_runs=DEFAULT_KEEP_RUNS, preserve=None):
    """Rotate each run cohort, or just the preserved run's cohort, then GC unlinked blobs."""
    store = Path(store)
    removed_runs = 0
    gc_blobs = 0
    try:
        store_fd = _open_dir_nofollow(store)
    except OSError:
        return {"removedRuns": 0, "gcBlobs": 0}
    try:
        if keep_runs >= 0:
            try:
                runs_fd = _open_dir_nofollow("runs", dir_fd=store_fd)
            except OSError:
                runs_fd = None
            if runs_fd is not None:
                try:
                    preserve_name = None
                    if preserve is not None:
                        match = _lexical_collection_rel(preserve, store)
                        if match is not None and match[0] == "runs":
                            preserve_name = match[1][0]
                    preserve_cohort = None
                    if preserve_name is not None:
                        preserve_cohort = "web" if _WEB_RUN_NAME.fullmatch(preserve_name) else "shared"
                    cohorts = {"shared": [], "web": []}
                    discarded = []
                    with os.scandir(runs_fd) as entries:
                        run_entries = list(entries)
                    for entry in run_entries:
                        if entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
                            continue
                        name = entry.name
                        web = _WEB_RUN_NAME.fullmatch(name)
                        cohort = "web" if web else "shared"
                        if preserve_cohort is not None and cohort != preserve_cohort:
                            continue
                        if name == preserve_name or directory_is_active(name, dir_fd=runs_fd):
                            continue
                        if web:
                            # An interrupted web build leaves only staging, not a release.
                            if _dir_fd_has_published_web_release(runs_fd, name):
                                cohorts[cohort].append((int(web[1]), name))
                            else:
                                discarded.append(name)
                        elif _dir_fd_has_regular_file(runs_fd, name):
                            st = os.stat(name, dir_fd=runs_fd, follow_symlinks=False)
                            cohorts[cohort].append((st.st_mtime_ns, name))
                        else:
                            discarded.append(name)
                    keep_limit = max(0, keep_runs - (1 if preserve_name is not None else 0))
                    for entries in cohorts.values():
                        entries.sort(reverse=True)
                        discarded.extend(name for _, name in entries[keep_limit:])
                    for name in discarded:
                        try:
                            rmtree_dir_fd(runs_fd, name)
                            removed_runs += 1
                        except OSError:
                            pass
                finally:
                    os.close(runs_fd)
        try:
            sha_fd = _open_dir_nofollow("sha256", dir_fd=store_fd)
        except OSError:
            sha_fd = None
        if sha_fd is not None:
            try:
                gc_blobs = _gc_sha_tree_fd(sha_fd)
            finally:
                os.close(sha_fd)
    finally:
        os.close(store_fd)
    return {"removedRuns": removed_runs, "gcBlobs": gc_blobs}


def prune_runs(store=STORE, keep_runs=DEFAULT_KEEP_RUNS):
    store = Path(store)
    if store.is_symlink():
        return {"removedRuns": 0, "gcBlobs": 0}
    store.mkdir(parents=True, exist_ok=True)
    with _open_lock_nofollow(store, ".pin.lock") as lock:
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


def _sha256_fd(fd):
    os.lseek(fd, 0, os.SEEK_SET)
    hasher = hashlib.sha256()
    while chunk := os.read(fd, 1024 * 1024):
        hasher.update(chunk)
    return hasher.hexdigest()


def _open_regular_nofollow(name, *, dir_fd):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise RuntimeError(f"artifact must be a regular file, not a symlink: {name}")
        return fd, info
    except BaseException:
        os.close(fd)
        raise


def pin_artifact(source, destination, *, store=STORE, min_free=10 * GIB, max_bytes=6 * GIB, keep_runs=DEFAULT_KEEP_RUNS):
    """Copy a mutable output once; hardlink only from the independent read-only store.

    Call under the build lease when source belongs to Cargo. Destinations are
    immutable: transform/strip/chmod a separate deployment copy instead.
    """
    raw_store = Path(store)
    _reject_store_symlink(raw_store)
    _reject_store_symlink(raw_store, "sha256")
    match = _lexical_collection_rel(destination, raw_store)
    if match is not None:
        _reject_store_symlink(raw_store, match[0])
    source, destination = Path(source), Path(destination)
    target = (ROOT / "target").resolve()
    if destination.resolve().is_relative_to(target) or raw_store.resolve().is_relative_to(target):
        raise RuntimeError("immutable pins and their store must be outside the mutable Cargo target")
    before = regular_file(source)
    digest = sha256(source)
    mode = 0o555 if before.st_mode & 0o111 else 0o444
    raw_store.mkdir(parents=True, exist_ok=True)
    with _open_lock_nofollow(raw_store, ".pin.lock") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        _reject_store_symlink(raw_store)
        _reject_store_symlink(raw_store, "sha256")
        if match is not None:
            _reject_store_symlink(raw_store, match[0])
        store_fd = _open_dir_nofollow(raw_store)
        try:
            # Verify destination directory chain and reject symlinked sha256/bucket BEFORE any
            # rotation, without creating an empty bucket that _gc_sha_tree_fd would rmdir.
            try:
                sha_st = os.stat("sha256", dir_fd=store_fd, follow_symlinks=False)
            except FileNotFoundError:
                sha_st = None
            if sha_st is not None:
                if not stat.S_ISDIR(sha_st.st_mode):
                    raise RuntimeError(f"artifact collection must not be a symlink: {raw_store / 'sha256'}")
                pre_sha_fd = _open_dir_nofollow("sha256", dir_fd=store_fd)
                try:
                    try:
                        b_st = os.stat(digest[:2], dir_fd=pre_sha_fd, follow_symlinks=False)
                    except FileNotFoundError:
                        b_st = None
                    if b_st is not None and not stat.S_ISDIR(b_st.st_mode):
                        raise RuntimeError(f"artifact path component must be a real directory, not a symlink: {digest[:2]}")
                finally:
                    os.close(pre_sha_fd)
            if match is not None:
                col_fd = _ensure_dir_nofollow(store_fd, match[0])
                try:
                    parent_parts = match[1][:-1]
                    dst_name = match[1][-1]
                    dst_parent_fd = (
                        _mkdir_chain_nofollow(col_fd, parent_parts, exist_ok=True)
                        if parent_parts else os.dup(col_fd)
                    )
                finally:
                    os.close(col_fd)
            else:
                destination.parent.mkdir(parents=True, exist_ok=True)
                dst_name = destination.name
                dst_parent_fd = _open_dir_nofollow(destination.parent)
            try:
                if match is not None and match[0] == "runs" and keep_runs is not None:
                    prune_runs_unlocked(raw_store, keep_runs=keep_runs, preserve=raw_store / "runs" / match[1][0])
                sha_fd = _ensure_dir_nofollow(store_fd, "sha256")
                try:
                    bucket_fd = _ensure_dir_nofollow(sha_fd, digest[:2])
                    try:
                        obj_name = f"{digest}-{mode:o}"
                        try:
                            os.stat(obj_name, dir_fd=bucket_fd, follow_symlinks=False)
                            obj_exists = True
                        except FileNotFoundError:
                            obj_exists = False
                        if not obj_exists:
                            free = shutil.disk_usage(raw_store).free
                            if free - before.st_size < min_free:
                                raise RuntimeError("artifact pin would leave less than the minimum free space")
                            stored = artifact_bytes(raw_store)
                            if stored + before.st_size > max_bytes:
                                raise RuntimeError("immutable artifact store budget exceeded; review retained graphs before pinning")
                            tmp_name = f".pin-{os.getpid()}-{time.time_ns()}"
                            descriptor = os.open(
                                tmp_name, os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=bucket_fd
                            )
                            try:
                                with os.fdopen(descriptor, "w+b") as output, source.open("rb") as incoming:
                                    shutil.copyfileobj(incoming, output)
                                    output.flush()
                                    os.fchmod(output.fileno(), mode)
                                    tmp_digest = _sha256_fd(output.fileno())
                                    tmp_blocks = os.fstat(output.fileno()).st_blocks
                                if tmp_digest != digest or identity(regular_file(source)) != identity(before):
                                    raise RuntimeError("source artifact changed while pinning")
                                if stored + tmp_blocks * 512 > max_bytes:
                                    raise RuntimeError("immutable artifact store budget exceeded; review retained graphs before pinning")
                                os.replace(tmp_name, obj_name, src_dir_fd=bucket_fd, dst_dir_fd=bucket_fd)
                            except BaseException:
                                try:
                                    os.unlink(tmp_name, dir_fd=bucket_fd)
                                except OSError:
                                    pass
                                raise
                        obj_fd, stored_info = _open_regular_nofollow(obj_name, dir_fd=bucket_fd)
                        try:
                            stored_digest = _sha256_fd(obj_fd)
                        finally:
                            os.close(obj_fd)
                        if (stored_digest != digest or stat.S_IMODE(stored_info.st_mode) != mode
                                or identity(regular_file(source)) != identity(before)):
                            raise RuntimeError("immutable object is corrupt or source artifact changed")
                        try:
                            dst_st = os.stat(dst_name, dir_fd=dst_parent_fd, follow_symlinks=False)
                        except FileNotFoundError:
                            dst_st = None
                        if dst_st is not None:
                            if not stat.S_ISREG(dst_st.st_mode) or (dst_st.st_dev, dst_st.st_ino) != (stored_info.st_dev, stored_info.st_ino):
                                raise FileExistsError(f"refusing to replace an existing artifact: {destination}")
                        else:
                            # EXDEV deliberately fails: no silent per-run copy on another filesystem.
                            os.link(obj_name, dst_name, src_dir_fd=bucket_fd, dst_dir_fd=dst_parent_fd, follow_symlinks=False)
                    finally:
                        os.close(bucket_fd)
                finally:
                    os.close(sha_fd)
            finally:
                os.close(dst_parent_fd)
        finally:
            os.close(store_fd)
    return destination


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    print(pin_artifact(args.source, args.destination))


if __name__ == "__main__":
    main()
