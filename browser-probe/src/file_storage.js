// Browser file capability adapter. Blob slicing and OPFS writes are awaited one
// bounded chunk at a time. Only metadata and handles are retained for restart.
export function file_metadata(file) {
    if (!(file instanceof Blob) || !Number.isSafeInteger(file.size) || file.size < 0
        || typeof file.name !== 'string') throw new Error('invalid file source');
    return JSON.stringify({name: file.name, size: file.size});
}

export async function file_slice(file, offset, length, limit = 65536) {
    if (!Number.isSafeInteger(offset) || offset < 0 || !Number.isInteger(length)
        || length < 0 || length > limit || offset + length > file.size)
        throw new Error('invalid file read');
    return new Uint8Array(await file.slice(offset, offset + length).arrayBuffer());
}

export function source_handle(selection) {
    return typeof FileSystemFileHandle === 'function' && selection instanceof FileSystemFileHandle
        ? selection : null;
}

export async function source_file(selection) {
    if (selection instanceof Blob) return selection;
    if (source_handle(selection) === null || typeof selection.queryPermission === 'function'
        && await selection.queryPermission({mode: 'read'}) !== 'granted')
        throw new DOMException('Choose the original file again', 'NotAllowedError');
    return selection.getFile();
}

async function directory(namespace, kind = 'files') {
    if (!/^[a-f0-9]{64}$/.test(namespace)) throw new Error('invalid file namespace');
    const root = await navigator.storage.getDirectory();
    return root.getDirectoryHandle('miocube-' + kind + '-' + namespace, {create: true});
}

export async function files_enable(namespace) {
    await directory(namespace);
}

async function occupied(dir, name) {
    try { await dir.getFileHandle(name); }
    catch (error) {
        if (error.name === 'NotFoundError') return false;
        if (error.name !== 'TypeMismatchError') throw error;
    }
    return true;
}

// The node's exclusive storage lease protects this namespace across contexts.
// In this context, hold each candidate across the asynchronous probe and save.
const reservations = new Set();
let directoryRevision = 0;

// A snapshot is only a negative-work hint, scoped to this publication.
// Do not trust a stale prefix across our own provisional-file rollbacks.
export async function sink_occupied(sink) {
    const revision = directoryRevision;
    if (!sink.dir.keys) return [];
    const names = [];
    for await (const name of sink.dir.keys()) {
        if (revision !== directoryRevision) return [];
        names.push(name);
        if (names.length === 4096) break;
    }
    return names;
}

export function sink_revision() { return directoryRevision; }

// Dedicated-worker access handles write in place. Opening this same module by
// URL keeps the worker within the shipped wasm-bindgen snippet and site's CSP.
if (typeof DedicatedWorkerGlobalScope !== 'undefined' && self instanceof DedicatedWorkerGlobalScope) {
    let access;
    self.onmessage = async ({data: {id, operation, args}}) => {
        try {
            let result;
            switch (operation) {
                case 'open':
                    result = typeof args[0].createSyncAccessHandle === 'function';
                    if (result) access = await args[0].createSyncAccessHandle();
                    break;
                case 'write':
                    for (const chunk of args[1]) {
                        if (access.write(chunk, {at: args[0]}) !== chunk.byteLength)
                            throw new Error('incomplete file write');
                        args[0] += chunk.byteLength;
                    }
                    break;
                case 'checkpoint':
                    if (access.getSize() < args[0]) throw new Error('incomplete file checkpoint');
                    if (access.getSize() > args[0]) access.truncate(args[0]);
                    access.flush();
                    break;
                case 'close': access.flush(); access.close(); break;
                case 'abort': access.close(); break;
                default: throw new Error('invalid OPFS worker operation');
            }
            self.postMessage({id, result});
        } catch (error) {
            self.postMessage({id, error: String(error)});
        }
    };
}

// Without sync handles, seal bounded files rather than reopening the
// growing prefix with keepExistingData. The task directory is the journaled
// capability. Only the last segment may extend past the durable checkpoint.
async function segments(dir) {
    const entries = [];
    for await (const [name, handle] of dir.entries()) {
        if (handle.kind !== 'file' || !/^part-(0|[1-9][0-9]*)$/.test(name))
            throw new Error('unexpected partial entry');
        const offset = Number(name.slice(5));
        if (!Number.isSafeInteger(offset)) throw new Error('invalid segment offset');
        entries.push({name, handle, offset});
    }
    return entries.sort((a, b) => a.offset - b.offset);
}

async function segmentSnapshot(dir) {
    let end = 0;
    const files = [];
    for (const {handle, offset} of await segments(dir)) {
        if (offset !== end) throw new Error('partial segment gap');
        const file = await handle.getFile();
        end += file.size;
        files.push(file);
    }
    return new File(files, dir.name);
}

async function trimSegments(dir, end) {
    // The Rust receiver already verified the prefix through end. Trim from
    // the tail so a crash here never produces a hole in the proven prefix.
    for (const {name, handle, offset} of (await segments(dir)).reverse()) {
        if (offset >= end) {
            if (await ownedFile(dir, name, handle)) await dir.removeEntry(name);
        } else {
            const size = (await handle.getFile()).size;
            if (offset + size < end) throw new Error('incomplete partial');
            if (offset + size > end) {
                const writer = await handle.createWritable({keepExistingData: true});
                await writer.truncate(end - offset);
                await writer.close();
            }
            return;
        }
    }
    if (end) throw new Error('missing partial');
}

function segmentWriter(sink, offset) {
    let start = offset, writer, handle, writing;
    async function seal() {
        if (!writer) return;
        await writer.close();
        writer = null;
        if ((await handle.getFile()).size !== offset - start) throw new Error('short segment');
        start = offset;
    }
    async function append({position, data}) {
        if (position !== offset) throw new Error('noncontiguous partial');
        if (!writer) {
            const name = 'part-' + start;
            if (await occupied(sink.file, name)) throw new Error('segment exists');
            handle = await sink.file.getFileHandle(name, {create: true});
            writer = await handle.createWritable();
        }
        await writer.write(data);
        offset += data.byteLength;
        if (offset - start >= 4 * 1024 * 1024) await seal();
    }
    return {
        write: chunk => writing = append(chunk),
        async checkpoint(end) {
            if (end !== offset) throw new Error('incomplete file checkpoint');
            await (writing = seal());
        },
        async close() { await writing; await seal(); },
        async abort() {
            try { await writing; } finally { await writer?.abort(); }
        },
    };
}

// This structured-cloneable capability is committed with the deletion intent.
// Only its exact members may disappear during recovery, never a new sibling.
export async function sink_claim(sink) {
    if (sink.file.kind !== 'directory') return sink.file;
    const parts = await segments(sink.file);
    for (const part of parts) {
        const {size, lastModified} = await part.handle.getFile();
        Object.assign(part, {size, lastModified});
    }
    return {root: sink.file, parts};
}

async function remainingParts(dir, claim) {
    if (!Array.isArray(claim?.parts)) throw new Error('missing deletion inventory');
    const expected = new Map(claim.parts.map(part => [part.name, part]));
    const remaining = await segments(dir);
    for (const part of remaining) {
        const saved = expected.get(part.name);
        if (!saved || !await part.handle.isSameEntry(saved.handle))
            throw new Error('partial segment replaced');
        const {size, lastModified} = await part.handle.getFile();
        if (size !== saved.size || lastModified !== saved.lastModified)
            throw new Error('partial segment changed');
        expected.delete(part.name);
    }
    return remaining;
}

async function removePartial(sink) {
    const file = await ownedFile(sink.partialDir, sink.temporary, sink.file);
    if (!file) return;
    if (file.kind === 'directory') {
        if (sink.deleting) {
            const remaining = await remainingParts(file, sink.claim);
            for (const {name, handle} of remaining.reverse()) {
                if (await ownedFile(file, name, handle)) await file.removeEntry(name);
            }
        } else {
            await trimSegments(file, 0);
        }
    }
    if (await ownedFile(sink.partialDir, sink.temporary, sink.file))
        await sink.partialDir.removeEntry(sink.temporary);
}

let supportsSync;
async function openWriter(sink, keepExistingData) {
    if (supportsSync === false) return keepExistingData ? sink.file.createWritable({keepExistingData}) : null;
    const worker = new Worker(import.meta.url, {type: 'module'});
    const pending = new Map();
    let next = 0;
    let failed;
    worker.onmessage = ({data: {id, result, error}}) => {
        const {resolve, reject} = pending.get(id);
        pending.delete(id);
        if (error) reject(new Error(error)); else resolve(result);
    };
    worker.onerror = () => {
        failed = new Error('OPFS writer stopped');
        for (const {reject} of pending.values()) reject(failed);
        pending.clear();
        worker.terminate();
    };
    function call(operation, ...args) {
        if (failed) return Promise.reject(failed);
        return new Promise((resolve, reject) => {
            const id = next++;
            const transfer = operation === 'write' ? args[1].map(chunk => chunk.buffer) : [];
            worker.postMessage({id, operation, args}, transfer);
            pending.set(id, {resolve, reject});
        });
    }
    try {
        if (await call('open', sink.file)) {
            supportsSync = true;
            // One dedicated buffer per WASM copy. At most one 256 KiB
            // batch in flight. Checkpoints never overtake its acknowledgement.
            const capacity = 256 * 1024;
            let chunks = [], start, size = 0, flight, finished;
            async function flush() {
                if (flight) await flight;
                if (!size) return;
                flight = call('write', start, chunks);
                chunks = [];
                size = 0;
                await flight;
                flight = undefined;
            }
            async function finish(operation) {
                try {
                    try {
                        if (operation === 'close') await flush();
                        else if (flight) await flight;
                    } catch (error) {
                        await call('abort');
                        throw error;
                    }
                    await call(operation);
                } finally {
                    worker.terminate();
                }
            }
            return {
                async write({position, data}) {
                    if (finished) throw new Error('writer closed');
                    if (size && (position !== start + size || size + data.byteLength > capacity))
                        await flush();
                    if (finished) throw new Error('writer closed');
                    if (!size) start = position;
                    chunks.push(data);
                    size += data.byteLength;
                    if (size === capacity || chunks.length >= 64) await flush();
                },
                async checkpoint(offset) {
                    await flush();
                    if (finished) throw new Error('writer closed');
                    await call('checkpoint', offset);
                },
                close: () => finished ??= finish('close'),
                abort: () => finished ??= finish('abort'),
            };
        }
    } catch (error) {
        worker.terminate();
        throw error;
    }
    worker.terminate();
    supportsSync = false;
    // A resumed legacy single-file capability must keep its identity.
    return keepExistingData ? sink.file.createWritable({keepExistingData}) : null;
}

export async function sink_open(namespace, id) {
    const dir = await directory(namespace);
    const partialDir = await directory(namespace, 'file-partials');
    const temporary = '.partial-' + id;
    if (await occupied(partialDir, temporary)) throw new Error('partial exists');
    let file = await partialDir.getFileHandle(temporary, {create: true});
    try {
        const sink = {namespace, dir, partialDir, file, temporary, destinationOwned: false,
            writer: null, saved: false, cancelled: false, saving: null};
        sink.writer = await openWriter(sink, false);
        if (!sink.writer) {
            if (!await ownedFile(partialDir, temporary, file)) throw new Error('missing partial');
            await partialDir.removeEntry(temporary);
            sink.file = file = await partialDir.getDirectoryHandle(temporary, {create: true});
            sink.writer = segmentWriter(sink, 0);
        }
        return sink;
    } catch (error) {
        if (await ownedFile(partialDir, temporary, file)) await partialDir.removeEntry(temporary);
        throw error;
    }
}

// Only a failed lookup proves absence. Errors while checking ownership
// (including a stale handle) must never be treated as a successful removal.
async function ownedFile(directory, name, handle) {
    let file;
    try {
        file = handle?.kind === 'directory'
            ? await directory.getDirectoryHandle(name) : await directory.getFileHandle(name);
    }
    catch (error) {
        if (error?.name === 'NotFoundError') return null;
        throw error;
    }
    if (!handle || !(await file.isSameEntry(handle)))
        throw new DOMException('file ownership changed', 'InvalidStateError');
    return file;
}

export async function sink_reopen(namespace, id, capability, deleting = false) {
    const handle = deleting ? capability?.root ?? capability : capability;
    const dir = await directory(namespace);
    const partialDir = await directory(namespace, 'file-partials');
    const temporary = '.partial-' + id;
    const file = await ownedFile(partialDir, temporary, handle);
    if (!file) return null;
    if (handle.name !== temporary)
        throw new DOMException('partial name changed', 'InvalidStateError');
    return {namespace, dir, partialDir, file, temporary, destinationOwned: false,
        deleting, claim: deleting ? capability : null, writer: null, saved: false, cancelled: false, saving: null};
}

export function sink_handle(sink) { return sink.file; }

export async function sink_write(sink, offset, bytes, limit = 65536) {
    if (!(bytes instanceof Uint8Array) || !bytes.byteLength || bytes.byteLength > limit
        || !Number.isSafeInteger(offset) || offset < 0 || sink.cancelled)
        throw new Error('invalid file chunk');
    const data = bytes.byteOffset || bytes.byteLength !== bytes.buffer.byteLength ? bytes.slice() : bytes;
    await sink.writer.write({type: 'write', position: offset, data});
}

export async function sink_checkpoint(sink, offset) {
    await sink_release(sink);
    if ((await sink_snapshot(sink)).size !== offset) throw new Error('incomplete file checkpoint');
}

export async function sink_persist(sink, offset) {
    const writer = sink.writer;
    if (writer?.checkpoint) {
        await writer.checkpoint(offset);
    } else if (writer) {
        await writer.truncate(offset);
        await sink_release(sink);
        if ((await sink_snapshot(sink)).size !== offset) throw new Error('incomplete file checkpoint');
        sink.writer = await openWriter(sink, true);
    } else if ((await sink_snapshot(sink)).size !== offset) {
        throw new Error('incomplete file checkpoint');
    }
}

export async function sink_snapshot(sink) {
    const file = await ownedFile(sink.partialDir, sink.temporary, sink.file);
    if (!file) return null;
    return file.kind === 'directory' ? segmentSnapshot(file) : file.getFile();
}

export async function sink_resume(sink, offset) {
    if (sink.file.kind === 'directory') {
        await trimSegments(sink.file, offset);
        sink.writer = segmentWriter(sink, offset);
        return;
    }
    sink.writer = await openWriter(sink, true);
    await sink_persist(sink, offset);
}

export async function sink_release(sink) {
    const writer = sink.writer;
    sink.writer = null;
    if (writer) sink.closing = writer.close();
    if (sink.closing) await sink.closing;
}

function cancellation(sink) {
    return sink.cancellationError ??= new DOMException('file cancelled', 'AbortError');
}

function release(sink) {
    if (sink.reservation) {
        reservations.delete(sink.reservation);
        sink.reservation = null;
    }
}

export async function sink_reserve(sink, name) {
    const key = sink.namespace + '/' + name;
    if (reservations.has(key)) return false;
    reservations.add(key);
    sink.reservation = key;
    try {
        if (!(await occupied(sink.dir, name))) return true;
    } catch (error) {
        release(sink);
        throw error;
    }
    release(sink);
    return false;
}

async function commit(sink, name) {
    const key = sink.namespace + '/' + name;
    if (sink.reservation !== key && !(await sink_reserve(sink, name))) return false;
    try {
        await sink_release(sink);
        if (sink.cancelled) throw cancellation(sink);
        if (await occupied(sink.dir, name)) return false;
        if (sink.cancelled) throw cancellation(sink);
        sink.savedName = name;
        sink.destinationOwned = true;
        if (sink.file.kind !== 'directory' && typeof sink.file.move === 'function') {
            sink.destinationHandle = sink.file;
            await sink.file.move(sink.dir, name);
        } else {
            // The fallback is also bounded and closes the actual destination.
            const source = sink.file.kind === 'directory'
                ? await segmentSnapshot(sink.file) : await sink.file.getFile();
            const destination = await sink.dir.getFileHandle(name, {create: true});
            sink.destinationHandle = destination;
            sink.writer = await destination.createWritable();
            for (let offset = 0; offset < source.size; offset += 65536) {
                if (sink.cancelled) throw cancellation(sink);
                await sink.writer.write(await source.slice(offset, offset + 65536).arrayBuffer());
            }
            await sink.writer.close();
            sink.writer = null;
            await removePartial(sink);
        }
        if (sink.cancelled) throw cancellation(sink);
        sink.saved = true;
        return true;
    } finally {
        if (!sink.destinationOwned) release(sink);
    }
}

export function sink_release_unpublished_name(sink) {
    if (!sink.saving && !sink.destinationOwned && !sink.saved) release(sink);
}

export function sink_save(sink, basename) {
    sink.saving = commit(sink, basename).then(saved => {
        if (!saved) sink.saving = null;
        return saved;
    });
    return sink.saving;
}

export async function sink_saved_during_close(sink) {
    return sink.saving && await sink.saving ? sink.savedName : null;
}

export function sink_acknowledge(sink) {
    sink.destinationOwned = false;
    release(sink);
}

export async function sink_abort(sink) {
    // Rust relinquishes the object after observing save success. If it still
    // calls discard, even a resolved JS save remains unacknowledged and owned.
    sink.cancelled = true;
    const failures = [];
    if (sink.saving) {
        try { await sink.saving; }
        catch (error) {
            if (!sink.cancellationError || error !== sink.cancellationError) failures.push(error);
        }
    }
    if (sink.closing) {
        try { await sink.closing; }
        catch (error) { failures.push(error); }
    }
    if (sink.writer) {
        try { await sink.writer.abort(); }
        catch (error) { failures.push(error); }
    }
    sink.writer = null;
    if (sink.destinationOwned) {
        try {
            if (await ownedFile(sink.dir, sink.savedName, sink.destinationHandle))
                await sink.dir.removeEntry(sink.savedName);
            directoryRevision++;
            sink.destinationOwned = false;
            sink.saved = false;
        } catch (error) { failures.push(error); }
    }
    try {
        await removePartial(sink);
    } catch (error) { failures.push(error); }
    release(sink);
    if (failures.length) throw failures[0];
}

export async function received_file(namespace, name) {
    const dir = await directory(namespace);
    return (await dir.getFileHandle(name)).getFile();
}
export async function published_file(namespace, name) {
    try { return await received_file(namespace, name); }
    catch (error) {
        if (error?.name === 'NotFoundError') return null;
        throw error;
    }
}
export function file_capable() {
  return typeof File === 'function' && typeof Blob.prototype.slice === 'function'
    && typeof navigator.storage?.getDirectory === 'function';
}
