import assert from 'node:assert/strict';
import {chmod, mkdtemp, open, readFile, rename, rm, stat, unlink, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import test from 'node:test';
import {sink_abort, sink_acknowledge, sink_save} from '../src/file_storage.js';

function deferred() {
    let resolve;
    const promise = new Promise(done => { resolve = done; });
    return {promise, resolve};
}

// Ordinary owned filesystem capability adapter for the exported sink seam.
// No browser prototypes, production globals or process methods are replaced.
async function storage(afterMove = async () => {}, destinationMode = 0o600) {
    const directory = await mkdtemp(join(tmpdir(), 'miocube-js-storage-'));
    const temporary = '.partial-file';
    const savedName = 'saved-file';
    let handle = await open(join(directory, temporary), 'wx', 0o600);
    const identity = await handle.stat();
    const writerHandle = handle;
    const fallbackWriters = new Set();
    await handle.writeFile('received contents');
    const close = async () => {
        if (handle) await handle.close();
        handle = null;
    };
    const sink = {
        temporary, namespace: "fixture", saved: false, cancelled: false, saving: null,
        writer: {close, abort: close},
        dir: {
            path: name => join(directory, name),
            async getFileHandle(name, options = {}) {
                const path = join(directory, name);
                let info;
                try { info = await stat(path); }
                catch (error) {
                    if (error.code !== 'ENOENT') throw error;
                    if (!options.create) throw new DOMException('absent', 'NotFoundError');
                    await (await open(path, 'wx', destinationMode)).close();
                    info = await stat(path);
                }
                return {
                    identity: info,
                    async isSameEntry(other) {
                        return other.identity?.dev === info.dev && other.identity?.ino === info.ino;
                    },
                    async createWritable() {
                        const file = await open(path, 'r+');
                        fallbackWriters.add(file);
                        const close = async () => {
                            await file.close();
                            fallbackWriters.delete(file);
                        };
                        return {
                            write: bytes => file.write(new Uint8Array(bytes)),
                            close, abort: close,
                        };
                    },
                };
            },
            async removeEntry(name) {
                try { await unlink(join(directory, name)); }
                catch (error) {
                    if (error.code === 'ENOENT') throw new DOMException('absent', 'NotFoundError');
                    throw error;
                }
            },
        },
        file: {
            identity,
            async getFile() {
                return new File([await readFile(join(directory, temporary))], temporary);
            },
            async move(destination, name) {
                await rename(join(directory, temporary), destination.path(name));
                await afterMove();
            },
        },
    };
    sink.partialDir = sink.dir;
    return {
        sink,
        savedName,
        writerHandle,
        closeWriter: close,
        path: name => join(directory, name),
        denyRemoval: () => chmod(directory, 0o500),
        async cleanup() {
            await chmod(directory, 0o700);
            await close();
            for (const writer of fallbackWriters) await writer.close();
            await rm(directory, {recursive: true});
        },
    };
}

test('cancellation reports failure when a published file cannot be removed', async () => {
    assert.notEqual(process.getuid(), 0, 'ordinary filesystem permission checks require a non-root test process');
    const moved = deferred();
    const release = deferred();
    const owned = await storage(async () => {
        moved.resolve();
        await release.promise;
    });
    let saving, aborting;
    try {
        saving = sink_save(owned.sink, owned.savedName);
        await moved.promise;
        aborting = sink_abort(owned.sink);
        assert.equal(owned.sink.cancelled, true);
        await owned.denyRemoval();
        release.resolve();
        await assert.rejects(aborting, 'cleanup failure must reach the FileSink owner');
        assert.equal(owned.sink.saved, false);
        assert.equal((await stat(owned.path(owned.savedName))).isFile(), true);
    } finally {
        release.resolve();
        await Promise.allSettled([saving, aborting]);
        // This is test-fixture cleanup after the deliberate storage error.
        await owned.cleanup();
    }
});

test('discard retracts a completed JS save still owned by its caller', async () => {
    const owned = await storage();
    try {
        await sink_save(owned.sink, owned.savedName);
        assert.equal((await stat(owned.path(owned.savedName))).isFile(), true);
        // Rust clears its sink only after observing the JS save result. A
        // cancellation can win before that observation, while discard still
        // owns this object and no successful receipt has been published.
        await sink_abort(owned.sink);
        await assert.rejects(stat(owned.path(owned.savedName)), {code: 'ENOENT'},
            'a retained sink must retract its unacknowledged output');
    } finally {
        await owned.cleanup();
    }
});

test('writer abort failure is reported after remaining cleanup is attempted', async () => {
    const owned = await storage();
    try {
        await owned.closeWriter();
        // This owned backend is already closed: its normal filesystem
        // operation rejects with EBADF. No process or browser handle is used.
        owned.sink.writer.abort = () => owned.writerHandle.truncate(0);
        await assert.rejects(sink_abort(owned.sink), {code: 'EBADF'},
            'writer abort failure must not be swallowed');
        await assert.rejects(stat(owned.path(owned.sink.temporary)), {code: 'ENOENT'});
    } finally {
        await owned.cleanup();
    }
});

test('discard never acknowledges or removes a different same-name entry', async () => {
    for (const published of [false, true]) {
        const owned = await storage();
        try {
            if (published) await sink_save(owned.sink, owned.savedName);
            else await owned.closeWriter();
            const file = owned.path(published ? owned.savedName : owned.sink.temporary);
            await rename(file, owned.path('original'));
            await writeFile(file, 'replacement', {flag: 'wx'});
            await assert.rejects(sink_abort(owned.sink), {name: 'InvalidStateError'});
            assert.equal(await readFile(file, 'utf8'), 'replacement');
        } finally {
            await owned.cleanup();
        }
    }
});

test('fallback writer creation failure still cleans its provisional destination', async () => {
    assert.notEqual(process.getuid(), 0, 'ordinary filesystem permission checks require a non-root test process');
    const owned = await storage(undefined, 0o400);
    delete owned.sink.file.move;
    try {
        await assert.rejects(sink_save(owned.sink, owned.savedName), {code: 'EACCES'});
        await assert.rejects(sink_abort(owned.sink), {code: 'EACCES'});
        await assert.rejects(stat(owned.path(owned.savedName)), {code: 'ENOENT'},
            'fallback cleanup must own the destination before opening its writer');
        await assert.rejects(stat(owned.path(owned.sink.temporary)), {code: 'ENOENT'});
    } finally {
        await owned.cleanup();
    }
});

test('fallback saves the actual contents and its retained owner can discard them', async () => {
    const owned = await storage();
    delete owned.sink.file.move;
    try {
        await sink_save(owned.sink, owned.savedName);
        assert.equal(await readFile(owned.path(owned.savedName), 'utf8'), 'received contents');
        await assert.rejects(stat(owned.path(owned.sink.temporary)), {code: 'ENOENT'});
        await sink_abort(owned.sink);
        await assert.rejects(stat(owned.path(owned.savedName)), {code: 'ENOENT'});
    } finally {
        await owned.cleanup();
    }
});

test('failed publication preserves an existing destination', async () => {
    const owned = await storage();
    try {
        await writeFile(owned.path(owned.savedName), 'keep existing', {flag: 'wx'});
        assert.equal(await sink_save(owned.sink, owned.savedName), false);
        await sink_abort(owned.sink);
        assert.equal(await readFile(owned.path(owned.savedName), 'utf8'), 'keep existing');
        await assert.rejects(stat(owned.path(owned.sink.temporary)), {code: 'ENOENT'});
    } finally {
        await owned.cleanup();
    }
});

test('two saves reserve the same candidate through asynchronous publication', async () => {
    const moved = deferred();
    const release = deferred();
    const first = await storage(async () => {
        moved.resolve();
        await release.promise;
    });
    const second = await storage();
    second.sink.dir = first.sink.dir;
    let saving;
    try {
        saving = sink_save(first.sink, '报价单.pdf');
        await moved.promise;
        assert.equal(await sink_save(second.sink, '报价单.pdf'), false);
        assert.equal(await sink_save(second.sink, '报价单 (2).pdf'), true);
        release.resolve();
        assert.equal(await saving, true);
        sink_acknowledge(first.sink);
        sink_acknowledge(second.sink);
        for (const name of ['报价单.pdf', '报价单 (2).pdf']) {
            assert.equal(await readFile(first.path(name), 'utf8'), 'received contents');
        }
    } finally {
        release.resolve();
        await Promise.allSettled([saving]);
        await second.cleanup();
        await first.cleanup();
    }
});

// Exercise the actual WASM journal, lease and OPFS move. The isolated browser
// profiles share no storage. Kill the receiver page, not just its dialog.
async function journalRow(page, id) {
    return page.evaluate(async id => {
        const sets = await store('readonly', table =>
            table.getAll(IDBKeyRange.bound(['file-tasks-v1'], ['file-tasks-v1', []])));
        const rows = sets.flatMap(tasks => tasks[id] ? [tasks[id]] : []);
        if (!rows.length) return null;
        if (rows.length !== 1) throw new Error('duplicate task');
        const [{record, handle, cleared}] = rows;
        return {...JSON.parse(record), handle: handle?.name, cleared};
    }, id);
}

async function interrupt(receiver, sender, name, after) {
    await receiver.evaluate(({name, after}) => {
        const proto = FileSystemFileHandle.prototype;
        const move = proto.move;
        if (!move) throw new Error('test requires OPFS move');
        proto.move = async function (directory, target) {
            if (target !== name) return move.apply(this, arguments);
            if (after) await move.apply(this, arguments);
            window.interrupted = true;
            await new Promise(() => {});
        };
    }, {name, after});
    const peer = await receiver.evaluate(() => node.id());
    const id = await sender.evaluate(([peer, name]) =>
        node.send_file(peer, new File(['published bytes'], name)), [peer, name]);
    await receiver.waitForFunction(() => window.interrupted);
    const intent = await journalRow(receiver, id);
    assert.equal(intent.state, 'publishing');
    assert.equal(intent.handle, '.partial-' + id);
    await receiver.close();
    return id;
}

// Hold the continuation, not the transaction: Publishing has committed,
// but the sink has not yet started its OPFS move.
async function pauseBeforePublish(receiver, sender, provider, name) {
    await receiver.evaluate(() => {
        const put = IDBObjectStore.prototype.put;
        const complete = Object.getOwnPropertyDescriptor(IDBTransaction.prototype, 'oncomplete');
        IDBObjectStore.prototype.put = function (rows, key) {
            if (key?.[0] === 'file-tasks-v1' && JSON.parse(rows[key[2]].record).state === 'publishing') {
                this.transaction.holdPublish = true;
            }
            return put.apply(this, arguments);
        };
        Object.defineProperty(IDBTransaction.prototype, 'oncomplete', {
            ...complete,
            set(callback) {
                complete.set.call(this, event => {
                    if (!this.holdPublish) return callback.call(this, event);
                    IDBObjectStore.prototype.put = put;
                    Object.defineProperty(IDBTransaction.prototype, 'oncomplete', complete);
                    window.finishPublish = () => callback.call(this, event);
                });
            },
        });
    });
    const id = await sender.evaluate(([peer, name]) =>
        node.send_file(peer, new File(['original'], name)), [provider, name]);
    await receiver.waitForFunction(() => !!window.finishPublish);
    assert.equal((await journalRow(receiver, id)).state, 'publishing');
    await receiver.evaluate(async () => {
        // A forced checkpoint on the original OPFS writer proves the
        // receive loop has left publish(). The next IDB write is queued
        // behind our held completion, so waiting for that write would hang.
        const post = Worker.prototype.postMessage;
        const checkpoint = Promise.withResolvers();
        Worker.prototype.postMessage = function (message) {
            if (message.operation === 'checkpoint') checkpoint.resolve();
            return post.apply(this, arguments);
        };
        const timer = setTimeout(() => checkpoint.reject(new Error('missing pause checkpoint')), 10000);
        const stopped = node.close();
        try {
            await checkpoint.promise;
        } finally {
            clearTimeout(timer);
            Worker.prototype.postMessage = post;
            window.finishPublish();
            delete window.finishPublish;
        }
        await stopped;
        node.free();
        delete window.node;
    });
    const partial = await journalRow(receiver, id);
    assert.equal(partial.state, 'receive');
    assert.equal(partial.checkpoint.offset, 'original'.length);
    return id;
}

async function changeSenderRecord(sender, id, corrupt) {
    await sender.evaluate(async ([id, corrupt]) => {
        const keys = await store('readonly', table =>
            table.getAllKeys(IDBKeyRange.bound(['file-tasks-v1'], ['file-tasks-v1', []])));
        const key = keys.find(key => key[2] === id);
        const row = await store('readonly', table => table.get(key));
        if (corrupt) window.originalSend = row[id].record;
        row[id].record = corrupt ? '{broken' : window.originalSend;
        await store('readwrite', table => table.put(row, key));
    }, [id, corrupt]);
}

async function retainedPartials(receiver, sender, provider, {start, close, call, online}) {
    const reopen = async () => {
        await start(receiver);
        await online(receiver);
        await call(receiver, 'enable_files');
        await call(sender, 'sync_services', provider);
    };
    const kept = await pauseBeforePublish(receiver, sender, provider, 'report.pdf');
    await reopen();
    const released = await pauseBeforePublish(receiver, sender, provider, 'released.txt');
    const before = await journalRow(receiver, kept);
    await close(sender);
    await changeSenderRecord(sender, kept, true);
    await start(sender);
    await online(sender);
    await call(sender, 'abandon_file', released);
    await reopen();
    const fresh = await sender.evaluate(peer =>
        node.send_file(peer, new File(['new'], 'report.pdf')), provider);
    await receiver.waitForFunction(id => JSON.parse(node.file_status()).tasks
        .some(t => t.id === id && t.state === 'complete'), fresh);
    await receiver.waitForFunction(id => !JSON.parse(node.file_status()).tasks.some(t => t.id === id),
        released, {timeout: 45000});
    assert.deepEqual(await journalRow(receiver, kept), before);
    const contents = await receiver.evaluate(async ([provider, id]) => {
        const root = await navigator.storage.getDirectory();
        const read = async (directory, name) => {
            const dir = await root.getDirectoryHandle(directory + provider);
            return (await (await dir.getFileHandle(name)).getFile()).text();
        };
        return Promise.all([read('miocube-file-partials-', '.partial-' + id),
            read('miocube-files-', 'report.pdf')]);
    }, [provider, kept]);
    assert.deepEqual(contents, ['original', 'new']);
    await close(sender);
    await changeSenderRecord(sender, kept, false);
    await start(sender);
    await online(sender);
    await call(sender, 'sync_services', provider);
    await sender.evaluate(id => node.continue_file(id, new File(['original'], 'report.pdf')), kept);
    await receiver.waitForFunction(id => JSON.parse(node.file_status()).tasks
        .some(t => t.id === id && t.state === 'complete'), kept);
    assert.equal(await receiver.evaluate(async () => (await node.received_file('report (2).pdf')).text()),
        'original');
}

async function publicationRecovery(profile, scenario, sdk) {
    const {admit, allowFiles, call, close, online, start} = sdk;
    let receiver = await profile();
    const context = receiver.context();
    const sender = await profile();
    await start(receiver, 'create');
    await receiver.evaluate(async () => { await node.export_paper_recovery_card(true); });
    await call(receiver, 'acknowledge_recovery_saved');
    await admit(receiver, sender);
    const provider = await call(receiver, 'id');
    await allowFiles(receiver, [await call(sender, 'id')]);
    await call(receiver, 'enable_files');
    await call(sender, 'sync_services', provider);
    if (scenario === 'retained') return retainedPartials(receiver, sender, provider, sdk);
    const other = await sender.evaluate(peer => node.send_file(peer, new File(['other'], 'other.txt')), provider);
    await receiver.waitForFunction(id => JSON.parse(node.file_status()).tasks
        .some(t => t.id === id && t.state === 'complete'), other);
    const id = await interrupt(receiver, sender, 'interrupted.txt', scenario === 'moved');
    // Keep the sender's durable intent but prevent automatic reconnect during recovery.
    await close(sender);
    receiver = await profile(context);
    if (scenario === 'mismatch') {
        await receiver.evaluate(async ({provider, id}) => {
            const root = await navigator.storage.getDirectory();
            const dir = await root.getDirectoryHandle('miocube-file-partials-' + provider);
            const name = '.partial-' + id;
            await dir.removeEntry(name);
            const file = await dir.getFileHandle(name, {create: true});
            const writer = await file.createWritable();
            await writer.write('unrelated bytes');
            await writer.close();
            window.replacement = file;
        }, {provider, id});
    }
    if (scenario === 'abort') {
        await receiver.evaluate(id => {
            const put = IDBObjectStore.prototype.put;
            IDBObjectStore.prototype.put = function (tasks, key) {
                if (key?.[0] === 'file-tasks-v1' && tasks[id] && JSON.parse(tasks[id].record).state === 'receive') {
                    IDBObjectStore.prototype.put = put;
                    this.transaction.abort();
                    return;
                }
                return put.apply(this, arguments);
            };
        }, id);
    }
    if (scenario === 'moved') {
        await receiver.evaluate(() => {
            const get = FileSystemFileHandle.prototype.getFile;
            FileSystemFileHandle.prototype.getFile = async function () {
                if (this.name === 'interrupted.txt') {
                    window.verifiedSlowly = true;
                    await new Promise(resolve => setTimeout(resolve, 250));
                }
                return get.apply(this, arguments);
            };
        });
    }
    await start(receiver, 'start', undefined, scenario === 'moved' ? {maintenance: {contact_timeout_ms: 100}} : {});
    const tasks = JSON.parse(await call(receiver, 'file_status')).tasks;
    assert.equal(tasks.find(t => t.id === other).state, 'complete');
    const task = tasks.find(t => t.id === id);
    const row = await journalRow(receiver, id);
    if (scenario === 'moved') {
        assert.ok(await receiver.evaluate(() => window.verifiedSlowly));
        assert.equal(row.state, 'saved');
        assert.equal(task.state, 'complete');
        assert.deepEqual(task.receipt, row.receipt);
        assert.equal(await receiver.evaluate(async () => (await node.received_file('interrupted.txt')).text()),
            'published bytes');
        await close(receiver);
        await start(receiver);
        assert.deepEqual(await journalRow(receiver, id), row);
        assert.equal(JSON.parse(await call(receiver, 'file_status')).tasks.filter(t => t.id === id).length, 1);
        return;
    }
    if (scenario === 'mismatch' || scenario === 'abort') {
        assert.equal(task.error, 'save_failed');
        assert.equal(row.state, 'publishing');
        assert.equal(row.cleared, false);
        if (scenario === 'mismatch') {
            await assert.rejects(call(receiver, 'clear_file_partial', id));
            assert.equal(await receiver.evaluate(async () => (await replacement.getFile()).text()), 'unrelated bytes');
            assert.deepEqual(await journalRow(receiver, id), row);
            return;
        }
    } else {
        assert.equal(task.state, 'paused');
        assert.equal(row.state, 'receive');
        assert.equal(row.handle, '.partial-' + id);
        assert.equal(row.checkpoint.offset, 'published bytes'.length);
    }
    if (scenario !== 'abandon') {
        await call(receiver, 'clear_file_partial', id);
        assert.equal((await journalRow(receiver, id)).cleared, true);
        await close(receiver);
        await start(receiver);
        assert.equal((await journalRow(receiver, id)).cleared, true);
    }
    await online(receiver);
    await call(receiver, 'enable_files');
    await start(sender);
    await online(sender);
    await call(sender, 'sync_services', provider);
    if (scenario === 'abandon') {
        await call(sender, 'abandon_file', id);
        await receiver.waitForFunction(id => !JSON.parse(node.file_status()).tasks.some(t => t.id === id),
            id, {timeout: 45000});
    } else {
        await call(sender, 'check_file_result', id);
        await sender.waitForFunction(id => JSON.parse(node.file_status()).tasks
            .some(t => t.id === id && t.error === 'restart_required'), id);
    }
    assert.equal(await receiver.evaluate(async ({provider, id}) => {
        const root = await navigator.storage.getDirectory();
        const dir = await root.getDirectoryHandle('miocube-file-partials-' + provider);
        try { await dir.getFileHandle('.partial-' + id); return true; }
        catch (error) { if (error.name !== 'NotFoundError') throw error; return false; }
    }, {provider, id}), false);
}

test('browser transfers cross the storage boundary and survive an OPFS restart', {
    skip: !process.env.MIOCUBE_WEB_APP_DIR && 'requires assembled web-app and MIOCUBE_TEST_RELAY',
}, async () => {
    const {withWorkbench, start, close, call, admit, allowFiles} = await import('./startup-recovery.mjs');
    await withWorkbench(async profile => {
        const receiver = await profile();
        const sender = await profile();
        await start(receiver, 'create');
        await receiver.evaluate(() => node.export_paper_recovery_card(true));
        await call(receiver, 'acknowledge_recovery_saved');
        await admit(receiver, sender);
        const peer = await call(receiver, 'id');
        await allowFiles(receiver, [await call(sender, 'id')]);
        await call(receiver, 'enable_files');
        await call(sender, 'sync_services', peer);
        const sizes = [65535, 65536, 65537, 262144, 3 * 1024 * 1024 + 19];
        for (const size of sizes) {
            const id = await sender.evaluate(([peer, size]) => {
                const bytes = Uint8Array.from({length: size}, (_, i) => (i * 13 + (i >>> 16)) & 255);
                return node.send_file(peer, new File([bytes], size + '.bin'));
            }, [peer, size]);
            for (const page of [sender, receiver]) {
                await page.waitForFunction(id => JSON.parse(node.file_status()).tasks
                    .some(task => task.id === id && task.state === 'complete'), id);
            }
        }
        await close(receiver);
        await start(receiver);
        await receiver.evaluate(async sizes => {
            const root = await navigator.storage.getDirectory();
            const directory = await root.getDirectoryHandle('miocube-files-' + node.id());
            for (const size of sizes) {
                const file = await (await directory.getFileHandle(size + '.bin')).getFile();
                const data = new Uint8Array(await file.arrayBuffer());
                if (data.length !== size || data.some((byte, i) => byte !== ((i * 13 + (i >>> 16)) & 255)))
                    throw new Error('independent readback failed at ' + size);
            }
        }, sizes);
    });
});

for (const scenario of ['partial', 'moved', 'mismatch', 'abort', 'abandon', 'retained']) {
    test('browser publication recovery: ' + scenario, {
        skip: !process.env.MIOCUBE_WEB_APP_DIR && 'requires assembled web-app and MIOCUBE_TEST_RELAY',
    }, async () => {
        const sdk = await import('./startup-recovery.mjs');
        await sdk.withWorkbench(profile => publicationRecovery(profile, scenario, sdk));
    });
}
