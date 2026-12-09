// One origin owns one node identity. A page holds the Web Lock for its lifetime;
// browser reclamation releases it. Other pages fail promptly rather than opening
// competing endpoints under the same key. No storage or keys go to the server.
const leases = new Map();
let nextLease = 1;

export async function acquireNode() {
  if (!navigator.locks || !globalThis.indexedDB) throw new Error('durable browser storage and Web Locks required');
  return new Promise((resolve, reject) => {
    let released;
    const closed = new Promise(done => { released = done; });
    navigator.locks.request('miopunch-browser-network-v1', { ifAvailable: true }, async lock => {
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
    Promise.allSettled(lease.saves).then(lease.release);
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

function database() {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open('miopunch-browser-network', 1);
    request.onupgradeneeded = () => request.result.createObjectStore('node');
    request.onerror = () => reject(new Error('browser storage unavailable'));
    request.onsuccess = () => resolve(request.result);
    request.onblocked = () => reject(new Error('browser storage blocked by another page'));
  });
}

const replicaBase = 'replica-base';
const replicaRecord = 'replica-record';
const replicaPrefix = '{"miopunch_replica_history":1,';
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
  const db = await database();
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readonly');
    const store = transaction.objectStore('node');
    const request = store.get(key);
    let head, base, records;
    request.onsuccess = () => {
      if (key !== 'state' || request.result === lease.snapshot?.version && lease.snapshot?.raw !== undefined) return;
      try { head = replicaHead(request.result); }
      catch { transaction.abort(); return; }
      if (head) {
        base = store.get(replicaBase);
        if (head.count) records = store.getAll(IDBKeyRange.bound([replicaRecord, 0], [replicaRecord, head.count], false, true));
      }
    };
    transaction.oncomplete = () => {
      db.close();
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
          raw = { version, base: base.result, records: JSON.stringify(appended), pending: head.pending };
          lease.snapshot = { version, raw: undefined };
          resolve(raw);
          return;
        }
        lease.snapshot = { version, raw };
        resolve(raw);
      } catch (error) { reject(error); }
    };
    transaction.onabort = transaction.onerror = () => { db.close(); reject(new Error('browser storage read failed')); };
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
  const db = await database();
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readonly');
    const request = transaction.objectStore('node').get('state');
    transaction.oncomplete = () => { db.close(); resolve((request.result ?? null) === expectedVersion(lease, expected)); };
    transaction.onabort = transaction.onerror = () => { db.close(); reject(new Error('browser storage read failed')); };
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

const receiptKey = 'admission-receipts';
export async function readAdmissionReceipts(token) {
  return JSON.stringify(await readNode(token, receiptKey) ?? {});
}

export function settleAdmissionReceipt(token, wire) {
  return trackSave(token, () => writeNode(store => {
    updateReceipts(store, receipts => { delete receipts[wire]; });
  }));
}

const fileTasksKey = scope => ['file-tasks-v1', scope];

export async function readFileTasks(token, scope) {
  const tasks = await readNode(token, fileTasksKey(scope));
  return Object.values(tasks ?? {}).sort((a, b) => Number(!!b?.saved) - Number(!!a?.saved)
    || (a?.updated ?? 0) - (b?.updated ?? 0));
}

export async function readFileTask(token, scope, id) {
  const tasks = await readNode(token, fileTasksKey(scope));
  return tasks && Object.hasOwn(tasks, id) ? tasks[id] : null;
}

function updateFileTasks(token, scope, edit) {
  const key = fileTasksKey(scope);
  return trackSave(token, () => {
    const lease = leases.get(token);
    // Rust can cancel a storage future, not the transaction it started.
    // Serialize writes so a later cancel's removal cannot precede that save.
    lease.fileWrites = (lease.fileWrites ?? Promise.resolve()).catch(() => {}).then(() => writeNode(store => {
      const request = store.get(key);
      request.onsuccess = () => {
        const tasks = request.result ?? {};
        try { edit(tasks); }
        catch { store.transaction.abort(); return; }
        store.put(tasks, key);
      };
    }));
    return lease.fileWrites;
  });
}

export function saveFileTask(token, scope, id, record, handle, saved, cleared, limit) {
  return updateFileTasks(token, scope, tasks => {
    const visible = Object.keys(tasks).filter(key => !tasks[key].cleared);
    if (!(id in tasks) && !cleared && visible.length >= limit) {
      const oldest = visible.filter(key => tasks[key].saved)
        .reduce((oldest, key) => !oldest || tasks[key].updated < tasks[oldest].updated ? key : oldest, null);
      if (!oldest) throw new Error('file task history full');
      delete tasks[oldest];
    }
    tasks[id] = { record, handle, saved, cleared, updated: Date.now() };
  });
}

export function removeFileTask(token, scope, id, onlyCleared) {
  return updateFileTasks(token, scope, tasks => {
    if (!onlyCleared || tasks[id]?.cleared) delete tasks[id];
  });
}

function updateReceipts(store, update) {
  const request = store.get(receiptKey);
  request.onsuccess = () => {
    const receipts = request.result ?? {};
    update(receipts);
    store.put(receipts, receiptKey);
  };
}

export function saveNode(token, previous, next, receipt) {
  const lease = leases.get(token);
  return trackSave(token, () => writeNode(store => {
    const request = store.get('state');
    request.onsuccess = () => {
      if ((request.result ?? null) !== expectedVersion(lease, previous)) { store.transaction.abort(); return; }
      store.put(next, 'state');
      if (replicaHead(request.result)) {
        store.delete(replicaBase);
        store.delete(allReplicaRecords());
      }
      if (receipt) {
        const [wire, contact] = JSON.parse(receipt);
        updateReceipts(store, receipts => { receipts[wire] = contact; });
      }
    };
  }, () => { lease.snapshot = { version: next, raw: next }; }));
}

// The baseline snapshot remains immutable while Replica writes only newly
// applied originals and its bounded unresolved set. The head is the CAS token;
// its count references ordered record keys without a growing list of IDs.
export function saveReplica(token, previous, added, pending) {
  const lease = leases.get(token);
  let next;
  return trackSave(token, () => writeNode(store => {
    const request = store.get('state');
    request.onsuccess = () => {
      if ((request.result ?? null) !== expectedVersion(lease, previous)) { store.transaction.abort(); return; }
      const head = replicaHead(request.result);
      if (!head) store.put(request.result, replicaBase);
      const additions = JSON.parse(added);
      let count = head?.count ?? 0;
      for (const record of additions) store.put(record, [replicaRecord, count++]);
      next = JSON.stringify({ miopunch_replica_history: 1, count, pending, revision: crypto.randomUUID() });
      store.put(next, 'state');
    };
  }, () => { lease.snapshot = null; })).then(() => next);
}

async function writeNode(write, complete = () => {}) {
  const db = await database();
  return new Promise((resolve, reject) => {
    const transaction = db.transaction('node', 'readwrite', { durability: 'strict' });
    write(transaction.objectStore('node'));
    transaction.oncomplete = () => { db.close(); complete(); resolve(); };
    transaction.onabort = transaction.onerror = () => { db.close(); reject(new Error('browser material commit failed or storage changed')); };
  });
}
