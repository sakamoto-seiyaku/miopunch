// One owner per WASM node generation. Default unknown commands to &mut self.
// Subscriptions borrow only while creating the SDK promise, not while idle.
const sharedCalls = new Set([
  'state_snapshot', 'observe_state', 'file_status', 'observe_files', 'admission_requests',
  'invitation', 'status', 'approve_file', 'reject_file', 'cancel_file', 'send_file', 'received_file',
  'attach_terminal', 'detach_terminal', 'open_desktop_stream_cancellable',
  'check_file_result', 'continue_file', 'clear_file_partial', 'abandon_file',
  'export_recovery_in_worker', 'record_recovery_delivery', 'forward_exchange', 'terminal_output',
  'send_terminal_line', 'begin_web_response', 'read_web_binary', 'cancel_web_request',
]);

export function createNodeOwner(node) {
  const cancel = node.cancellation_handle();
  const calls = new Set();
  const queue = [];
  let writing = false;
  let closing;

  function admit() {
    while (!closing && !writing && queue.length) {
      // Only a short projection may pass a waiting writer.
      const index = calls.size && queue[0].write ? queue.findIndex(job => job.observe) : 0;
      if (index < 0) return;
      const job = queue.splice(index, 1)[0];
      writing = job.write;
      const call = Promise.resolve().then(() => {
        if (closing) throw new Error('Node is closing.');
        const result = job.action(node);
        if (!job.subscription) return result;
        // The SDK moved the wait into its own subscription. Resolve the
        // caller with that promise, but release this borrow immediately.
        job.resolve(result);
      }).finally(() => {
        calls.delete(call);
        writing = false;
        admit();
      });
      calls.add(call);
      call.then(job.resolve, job.reject);
    }
  }

  function run(method, action) {
    if (closing) return Promise.reject(new Error('Node is closing.'));
    return new Promise((resolve, reject) => {
      const subscription = method === 'observe_state' || method === 'observe_files';
      queue.push({
        action, write: !sharedCalls.has(method), subscription,
        observe: subscription || method === 'state_snapshot' || method === 'file_status' || method === 'cancel_web_request',
        resolve, reject,
      });
      admit();
    });
  }

  function close() {
    if (closing) return closing;
    closing = Promise.allSettled(calls).then(async () => {
      try { await node.close(); }
      finally { cancel.free(); node.free(); }
    });
    for (const job of queue.splice(0)) job.reject(new Error('Node is closing.'));
    cancel.cancel();
    return closing;
  }

  return Object.freeze({ run, close });
}

// One origin owns one node identity. A page holds the Web Lock for its lifetime;
// browser reclamation releases it. Other pages fail promptly rather than opening
// competing endpoints under the same key. No storage or keys go to the server.
// The export destination is fixed by the packaged page, never supplied by
// a command. Terminate on page retirement, failure and successful completion.
export async function encryptRecovery(seed, genesis, passphrase) {
  const url = new URL('./miocube_recovery_worker.js', location.href);
  if (url.origin !== location.origin) throw new Error('invalid worker origin');
  const worker = new Worker(url, {type: 'module'});
  const abort = new AbortController();
  try {
    return await new Promise((resolve, reject) => {
      const fail = () => reject(new Error('recovery export failed'));
      window.addEventListener('pagehide', fail, {once: true, signal: abort.signal});
      worker.onerror = worker.onmessageerror = fail;
      worker.onmessage = ({data}) => typeof data === 'string' && data ? resolve(data) : fail();
      worker.postMessage({seed, genesis, passphrase}, [seed.buffer]);
    });
  } finally {
    abort.abort();
    worker.terminate();
  }
}

const leases = new Map();
let nextLease = 1;

export async function acquireNode() {
  if (!navigator.locks || !globalThis.indexedDB) throw new Error('durable browser storage and Web Locks required');
  return new Promise((resolve, reject) => {
    let released;
    const closed = new Promise(done => { released = done; });
    navigator.locks.request('miocube-browser-network-v1', { ifAvailable: true }, async lock => {
      if (!lock) { reject(new Error('identity already active in another page')); return; }
      const token = nextLease++;
      await new Promise(release => {
        leases.set(token, { release, closed, saves: new Set(), releasing: false });
        resolve(token);
      });
      leases.delete(token);
    }).then(released, reject);
  });
}

function releaseLease(token) {
  const lease = leases.get(token);
  if (!lease) return;
  if (!lease.releasing) {
    lease.releasing = true;
    // A dropped Rust future cannot cancel an IndexedDB transaction. The next
    // owner must open only after any save already started by this lease settles.
    Promise.allSettled(lease.saves).then(async () => {
      try { (await lease.db)?.close(); } catch { /* open failed */ }
      finally { lease.release(); }
    });
  }
  return lease.closed;
}

export function releaseNode(token) { void releaseLease(token); }

// Explicit close/rebind waits for the Web Locks request promise, which resolves
// after the browser has released the lock, rather than merely resolving the
// callback's release promise. Drop still has the non-blocking release above.
export async function releaseNodeAndWait(token) {
  await releaseLease(token);
}

function database(lease) {
  return lease.db ??= new Promise((resolve, reject) => {
    const request = indexedDB.open('miocube-browser-network', 1);
    request.onupgradeneeded = () => request.result.createObjectStore('node');
    request.onerror = () => reject(new Error('browser storage unavailable'));
    request.onsuccess = () => {
      const db = request.result;
      db.onversionchange = () => db.close();
      resolve(db);
    };
    request.onblocked = () => reject(new Error('browser storage blocked by another page'));
  });
}

const replicaBase = 'replica-base';
const replicaMetadata = 'replica-metadata';
const replicaRecord = 'replica-record';
const replicaPrefix = '{"miocube_replica_history":1,';
const allReplicaRecords = () => IDBKeyRange.bound([replicaRecord, 0], [replicaRecord, Number.MAX_SAFE_INTEGER]);

function replicaHead(raw) {
  if (typeof raw !== 'string' || !raw.startsWith(replicaPrefix)) return null;
  const head = JSON.parse(raw);
  if (!Number.isSafeInteger(head.count) || head.count < 0 || typeof head.pending !== 'string') {
    throw new Error('browser replica history corrupt');
  }
  return head;
}

function expectedVersion(lease, expected) {
  return lease.snapshot?.raw === expected ? lease.snapshot.version : expected;
}

export async function readNode(token, key = 'state') {
  const lease = leases.get(token);
  if (!lease) throw new Error('identity lease ended');
  const db = await database(lease);
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readonly');
    const store = transaction.objectStore('node');
    const request = store.get(key);
    let head, base, records, metadata;
    request.onsuccess = () => {
      if (key !== 'state' || request.result === lease.snapshot?.version && lease.snapshot?.raw !== undefined) return;
      try { head = replicaHead(request.result); }
      catch { transaction.abort(); return; }
      if (head) {
        base = store.get(replicaBase);
        if (head.metadata) metadata = store.get(replicaMetadata);
        if (head.count) records = store.getAll(IDBKeyRange.bound([replicaRecord, 0], [replicaRecord, head.count], false, true));
      }
    };
    transaction.oncomplete = () => {
      try {
        const version = request.result ?? null;
        if (key !== 'state') { resolve(version); return; }
        if (version === lease.snapshot?.version && lease.snapshot?.raw !== undefined) { resolve(lease.snapshot.raw); return; }
        let raw = version;
        if (head) {
          const appended = records?.result ?? [];
          if (typeof base.result !== 'string' || appended.length !== head.count) throw new Error('browser replica history corrupt');
          // Rust's existing serde decoder reconstructs the complete node once
          // when reopening, preserving its exact integer and record formats.
          if (metadata && typeof metadata.result !== 'string') throw new Error('browser metadata missing');
          raw = { version, base: base.result, metadata: metadata?.result, records: JSON.stringify(appended), pending: head.pending };
          lease.snapshot = { version, raw: undefined };
          resolve(raw);
          return;
        }
        lease.snapshot = { version, raw };
        resolve(raw);
      } catch (error) { reject(error); }
    };
    transaction.onabort = transaction.onerror = () => { reject(new Error('browser storage read failed')); };
  });
}

// The Rust hydration wrapper publishes only the JSON reconstructed from the
// just-read baseline and originals. Normal live checks never call this path.
export function cacheNode(token, version, raw) {
  const lease = leases.get(token);
  if (!lease || lease.releasing) throw new Error('identity lease ended');
  if (lease.snapshot?.version !== version) throw new Error('browser storage changed during history read');
  lease.snapshot.raw = raw;
}

// Ordinary live rechecks return a boolean, not the growing node JSON. A legacy
// full snapshot is accepted only while it matches the last hydrated version.
export async function checkNode(token, expected) {
  const lease = leases.get(token);
  if (!lease || lease.releasing) throw new Error('identity lease ended');
  const db = await database(lease);
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readonly');
    const request = transaction.objectStore('node').get('state');
    transaction.oncomplete = () => { resolve((request.result ?? null) === expectedVersion(lease, expected)); };
    transaction.onabort = transaction.onerror = () => { reject(new Error('browser storage read failed')); };
  });
}

// The comparison and replacement are in one real IndexedDB transaction. Resolve
// only after oncomplete, never after the put request alone. Stale pages, cleared
// stores and failed commits cannot acknowledge saved admission material.
async function trackSave(token, write) {
  const lease = leases.get(token);
  if (!lease || lease.releasing) throw new Error('identity lease ended');
  const save = write();
  lease.saves.add(save);
  try { await save; }
  finally { lease.saves.delete(save); }
}

// Keep the legacy prefix and singleton dictionary shape for diagnostics.
// A scope's old dictionary is split atomically on its first open.
const fileKey = (scope, id) => ['file-tasks-v1', scope, id];
const indexKey = scope => ['file-visible', scope];
const fileIndex = row => ({ saved: row?.saved === true, updated: row?.updated ?? 0 });

export async function readFileTasks(token, scope) {
  const lease = leases.get(token);
  let tasks, keys;
  await trackSave(token, () => writeNode(lease, store => {
    const key = ['file-tasks-v1', scope];
    const legacy = store.get(key);
    legacy.onsuccess = () => {
      if (legacy.result) {
        const visible = {};
        for (const [id, row] of Object.entries(legacy.result)) {
          store.add({ [id]: row }, fileKey(scope, id));
          if (!row?.cleared) visible[id] = fileIndex(row);
        }
        store.put(visible, indexKey(scope));
        store.delete(key);
      }
      const range = IDBKeyRange.bound(key, fileKey(scope, []), true);
      keys = store.getAllKeys(range);
      tasks = store.getAll(range);
    };
  }));
  // Use the actual storage key even when the singleton or its body is corrupt.
  return tasks.result.map((set, index) => {
    const id = keys.result[index][2];
    return { ...set?.[id], storageId: id };
  })
    .sort((a, b) => Number(!!b?.saved) - Number(!!a?.saved) || (a?.updated ?? 0) - (b?.updated ?? 0));
}

export async function readFileTask(token, scope, id) {
  const entry = await readNode(token, fileKey(scope, id));
  if (entry === null) return null;
  if (!entry || !Object.hasOwn(entry, id) || !entry[id])
    throw new Error('file task key mismatch');
  return { ...entry[id], storageId: id };
}

// IDB orders overlapping readwrite transactions. A per-row tail additionally
// fences a dropped Rust waiter against a subsequent cancel or replacement.
function editFileTask(token, scope, id, edit) {
  const lease = leases.get(token);
  return trackSave(token, () => {
    const tails = lease.fileWrites ??= new Map();
    const key = JSON.stringify([scope, id]);
    const previous = tails.get(key) ?? Promise.resolve();
    const next = previous.catch(() => {}).then(() => writeNode(lease, store => {
      const request = store.get(indexKey(scope));
      request.onsuccess = () => {
        const visible = request.result ?? {};
        try {
          edit(store, visible);
          store.put(visible, indexKey(scope));
        } catch { store.transaction.abort(); }
      };
    })).finally(() => { if (tails.get(key) === next) tails.delete(key); });
    tails.set(key, next);
    return next;
  });
}

export function saveFileTask(token, scope, id, record, handle, saved, cleared, limit) {
  return editFileTask(token, scope, id, (store, visible) => {
    const keys = Object.keys(visible);
    if (!Object.hasOwn(visible, id) && !cleared && keys.length >= limit) {
      const oldest = keys.filter(key => visible[key].saved)
        .reduce((a, b) => !a || visible[b].updated < visible[a].updated ? b : a, null);
      if (!oldest) throw new Error('file task history full');
      delete visible[oldest];
      store.delete(fileKey(scope, oldest));
    }
    const row = { record, handle, saved, cleared, updated: Date.now() };
    if (cleared) delete visible[id];
    else visible[id] = fileIndex(row);
    store.put({ [id]: row }, fileKey(scope, id));
  });
}

export function removeFileTask(token, scope, id, onlyCleared) {
  return editFileTask(token, scope, id, (store, visible) => {
    const key = fileKey(scope, id);
    if (onlyCleared) {
      const request = store.get(key);
      request.onsuccess = () => { if (request.result?.[id]?.cleared) store.delete(key); };
    } else {
      delete visible[id];
      store.delete(key);
    }
  });
}

export function saveNode(token, previous, next) {
  const lease = leases.get(token);
  return trackSave(token, () => writeNode(leases.get(token), store => {
    const request = store.get('state');
    request.onsuccess = () => {
      if ((request.result ?? null) !== expectedVersion(lease, previous)) { store.transaction.abort(); return; }
      store.put(next, 'state');
      if (replicaHead(request.result)) {
        store.delete(replicaBase);
        store.delete(replicaMetadata);
        store.delete(allReplicaRecords());
      }
    };
  }, () => { lease.snapshot = { version: next, raw: next }; }));
}

// The baseline snapshot remains immutable while Replica writes only newly
// applied originals and its bounded unresolved set. The head is the CAS token;
// its count references ordered record keys without a growing list of IDs.
export function saveReplica(token, previous, added, pending, metadata) {
  const lease = leases.get(token);
  let next;
  return trackSave(token, () => writeNode(lease, store => {
    const request = store.get('state');
    request.onsuccess = () => {
      if ((request.result ?? null) !== expectedVersion(lease, previous)) { store.transaction.abort(); return; }
      const head = replicaHead(request.result);
      if (metadata !== undefined && !head?.metadata) {
        // Retain only the encoded original tuples, never superseded credentials.
        const split = raw => {
          const { records } = JSON.parse(raw);
          if (!Array.isArray(records)) throw new Error('missing originals');
          store.put(JSON.stringify(records), replicaBase);
        };
        if (head) {
          const base = store.get(replicaBase);
          base.onsuccess = () => split(base.result);
        } else split(request.result);
      } else if (!head) store.put(request.result, replicaBase);
      const additions = JSON.parse(added);
      let count = head?.count ?? 0;
      for (const record of additions) store.put(record, [replicaRecord, count++]);
      if (metadata !== undefined) store.put(metadata, replicaMetadata);
      next = JSON.stringify({ miocube_replica_history: 1, count, pending,
        metadata: metadata !== undefined || !!head?.metadata, revision: crypto.randomUUID() });
      store.put(next, 'state');
    };
  }, () => { lease.snapshot = null; })).then(() => next);
}

async function writeNode(lease, write, complete = () => {}) {
  const db = await database(lease);
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readwrite', { durability: 'strict' });
    write(transaction.objectStore('node'));
    transaction.oncomplete = () => { complete(); resolve(); };
    transaction.onabort = transaction.onerror = () => { reject(new Error('browser material commit failed or storage changed')); };
  });
}
