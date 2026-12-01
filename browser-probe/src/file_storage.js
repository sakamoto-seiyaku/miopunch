// Browser file capability adapter. Blob slicing and OPFS writes are awaited one
// bounded chunk at a time; no file-sized array or persistent task queue exists.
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

export async function sink_open(namespace, id) {
    const dir = await directory(namespace);
    const partialDir = await directory(namespace, 'file-partials');
    const temporary = '.partial-' + id;
    if (await occupied(partialDir, temporary)) throw new Error('partial exists');
    const file = await partialDir.getFileHandle(temporary, {create: true});
    try {
        return {namespace, dir, partialDir, file, temporary, destinationOwned: false,
            writer: await file.createWritable({keepExistingData: false}), saved: false, cancelled: false, saving: null};
    } catch (error) {
        await partialDir.removeEntry(temporary);
        throw error;
    }
}

export async function sink_write(sink, offset, bytes) {
    if (!(bytes instanceof Uint8Array) || bytes.byteLength > 65536)
        throw new Error('invalid file chunk');
    await sink.writer.write({type: 'write', position: offset, data: bytes});
}

export async function sink_checkpoint(sink, offset) {
    await sink.writer.close();
    sink.writer = null;
    if ((await sink.file.getFile()).size !== offset) throw new Error('incomplete file checkpoint');
}

export async function sink_resume(sink, offset) {
    let file;
    try { file = await sink.partialDir.getFileHandle(sink.temporary); }
    catch (error) {
        if (error?.name === 'NotFoundError') return null;
        throw error;
    }
    const saved = await file.getFile();
    if (!(await file.isSameEntry(sink.file)) || saved.size !== offset) return null;
    sink.writer = await file.createWritable({keepExistingData: true});
    return saved;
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

async function commit(sink, name) {
    const key = sink.namespace + '/' + name;
    if (reservations.has(key)) return false;
    reservations.add(key);
    sink.reservation = key;
    try {
        if (await occupied(sink.dir, name)) return false;
        await sink.writer.close();
        sink.writer = null;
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
export function file_capable() {
  return typeof File === 'function' && typeof Blob.prototype.slice === 'function'
    && typeof navigator.storage?.getDirectory === 'function';
}
