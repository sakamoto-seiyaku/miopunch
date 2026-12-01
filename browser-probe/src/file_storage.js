// Browser file capability adapter. Blob slicing and OPFS writes are awaited one
// bounded chunk at a time. Only metadata and handles are retained for restart.
export function file_metadata(file) {
    if (!(file instanceof Blob) || !Number.isSafeInteger(file.size) || file.size < 0
        || typeof file.name !== 'string') throw new Error('invalid file source');
    return JSON.stringify({name: file.name, size: file.size});
}

export async function file_slice(file, offset, length) {
    if (!Number.isSafeInteger(offset) || !Number.isInteger(length) || length < 0 || length > 65536)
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
    return root.getDirectoryHandle('miopunch-' + kind + '-' + namespace, {create: true});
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
                    if (access.write(args[1], {at: args[0]}) !== args[1].byteLength) throw new Error('incomplete file write');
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

async function openWriter(sink, keepExistingData) {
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
            worker.postMessage({id, operation, args});
            pending.set(id, {resolve, reject});
        });
    }
    try {
        if (await call('open', sink.file)) {
            const finish = async operation => {
                try { await call(operation); }
                finally { worker.terminate(); }
            };
            return {
                write: ({position, data}) => call('write', position, data),
                checkpoint: offset => call('checkpoint', offset),
                close: () => finish('close'),
                abort: () => finish('abort'),
            };
        }
    } catch (error) {
        worker.terminate();
        throw error;
    }
    worker.terminate();
    // Older engines with OPFS but no access handles still retain the same
    // durable checkpoint using the writable stream's atomic close.
    return sink.file.createWritable({keepExistingData});
}

export async function sink_open(namespace, id) {
    const dir = await directory(namespace);
    const partialDir = await directory(namespace, 'file-partials');
    const temporary = '.partial-' + id;
    if (await occupied(partialDir, temporary)) throw new Error('partial exists');
    const file = await partialDir.getFileHandle(temporary, {create: true});
    try {
        const sink = {namespace, dir, partialDir, file, temporary, destinationOwned: false,
            writer: null, saved: false, cancelled: false, saving: null};
        sink.writer = await openWriter(sink, false);
        return sink;
    } catch (error) {
        await partialDir.removeEntry(temporary);
        throw error;
    }
}

export async function sink_reopen(namespace, id, handle) {
    const dir = await directory(namespace);
    const partialDir = await directory(namespace, 'file-partials');
    const temporary = '.partial-' + id;
    if (!handle || handle.name !== temporary) return null;
    let file;
    try { file = await partialDir.getFileHandle(temporary); }
    catch (error) {
        if (error?.name === 'NotFoundError') return null;
        throw error;
    }
    if (!(await handle.isSameEntry(file))) return null;
    return {namespace, dir, partialDir, file, temporary, destinationOwned: false,
        writer: null, saved: false, cancelled: false, saving: null};
}

export function sink_handle(sink) { return sink.file; }

export async function sink_write(sink, offset, bytes) {
    if (!(bytes instanceof Uint8Array) || bytes.byteLength > 65536)
        throw new Error('invalid file chunk');
    await sink.writer.write({type: 'write', position: offset, data: bytes});
}

export async function sink_checkpoint(sink, offset) {
    await sink_release(sink);
    if ((await sink.file.getFile()).size !== offset) throw new Error('incomplete file checkpoint');
}

export async function sink_persist(sink, offset) {
    const writer = sink.writer;
    if (writer?.checkpoint) {
        await writer.checkpoint(offset);
    } else if (writer) {
        await writer.truncate(offset);
        await sink_release(sink);
        if ((await sink.file.getFile()).size !== offset) throw new Error('incomplete file checkpoint');
        sink.writer = await openWriter(sink, true);
    } else if ((await sink.file.getFile()).size !== offset) {
        throw new Error('incomplete file checkpoint');
    }
}

export async function sink_snapshot(sink) {
    let file;
    try { file = await sink.partialDir.getFileHandle(sink.temporary); }
    catch (error) {
        if (error?.name === 'NotFoundError') return null;
        throw error;
    }
    if (!(await file.isSameEntry(sink.file))) return null;
    return file.getFile();
}

export async function sink_resume(sink, offset) {
    sink.writer = await openWriter(sink, true);
    await sink_persist(sink, offset);
}

export async function sink_release(sink) {
    const writer = sink.writer;
    sink.writer = null;
    if (writer) await writer.close();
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
        sink.savedName = name;
        sink.destinationOwned = true;
        if (typeof sink.file.move === 'function') {
            await sink.file.move(sink.dir, name);
        } else {
            // The fallback is also bounded and closes the actual destination.
            const source = await sink.file.getFile();
            const destination = await sink.dir.getFileHandle(name, {create: true});
            sink.writer = await destination.createWritable();
            for (let offset = 0; offset < source.size; offset += 65536) {
                if (sink.cancelled) throw cancellation(sink);
                await sink.writer.write(await source.slice(offset, offset + 65536).arrayBuffer());
            }
            await sink.writer.close();
            sink.writer = null;
            await sink.partialDir.removeEntry(sink.temporary);
        }
        if (sink.cancelled) throw cancellation(sink);
        sink.saved = true;
        return true;
    } finally {
        if (!sink.destinationOwned) release(sink);
    }
}

export function sink_save(sink, basename) {
    sink.saving = commit(sink, basename);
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
    if (sink.writer) {
        try { await sink.writer.abort(); }
        catch (error) { failures.push(error); }
    }
    sink.writer = null;
    if (sink.destinationOwned) {
        try {
            await sink.dir.removeEntry(sink.savedName);
            sink.destinationOwned = false;
            sink.saved = false;
        } catch (error) {
            if (error?.name === 'NotFoundError') {
                sink.destinationOwned = false;
                sink.saved = false;
            } else failures.push(error);
        }
    }
    try {
        const temporary = await sink.partialDir.getFileHandle(sink.temporary);
        if (await temporary.isSameEntry(sink.file)) await sink.partialDir.removeEntry(sink.temporary);
    } catch (error) {
        if (error?.name !== 'NotFoundError') failures.push(error);
    }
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
        if (error?.name === 'NotFoundError' || error?.name === 'TypeMismatchError') return null;
        throw error;
    }
}
export function file_capable() {
  return typeof File === 'function' && typeof Blob.prototype.slice === 'function'
    && typeof navigator.storage?.getDirectory === 'function';
}
