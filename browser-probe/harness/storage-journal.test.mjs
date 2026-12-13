import assert from 'node:assert/strict';
import { readFileSync, existsSync, readdirSync } from 'node:fs';
import { createServer } from 'node:http';
import { homedir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { chromium } from 'playwright-core';

function executable() {
  if (process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE) return process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE;
  if (existsSync(chromium.executablePath())) return chromium.executablePath();
  for (const name of readdirSync(join(homedir(), '.cache/ms-playwright')).filter(name => name.startsWith('chromium-')).sort().reverse()) {
    for (const suffix of ['chrome-linux64/chrome', 'chrome-linux/chrome']) {
      const path = join(homedir(), '.cache/ms-playwright', name, suffix);
      if (existsSync(path)) return path;
    }
  }
  throw new Error('missing installed Chromium');
}

test('strict replica journal preserves CAS, receipts, legacy baselines and lease handoff', async () => {
  const source = readFileSync(new URL('../src/storage.js', import.meta.url));
  const server = createServer((request, response) => {
    response.setHeader('Content-Type', request.url === '/storage.js' ? 'text/javascript' : 'text/html');
    response.end(request.url === '/storage.js' ? source : '<!doctype html><title>storage journal</title>');
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  let browser;
  try {
    browser = await chromium.launch({ executablePath: executable(), headless: true, args: ['--no-sandbox'] });
    const page = await browser.newPage();
    await page.goto(`http://127.0.0.1:${server.address().port}/`);
    const result = await page.evaluate(async () => {
      const storage = await import('/storage.js');
      const check = (value, message) => { if (!value) throw new Error(message); };
      const rejects = async work => { try { await work(); } catch { return; } throw new Error('expected rejection'); };
      const database = () => new Promise((resolve, reject) => {
        const open = indexedDB.open('miocube-browser-network', 1);
        open.onsuccess = () => resolve(open.result);
        open.onerror = reject;
      });
      const read = async key => {
        const db = await database();
        return new Promise((resolve, reject) => {
          const tx = db.transaction('node', 'readonly');
          const get = tx.objectStore('node').get(key);
          tx.oncomplete = () => { db.close(); resolve(get.result); };
          tx.onabort = reject;
        });
      };
      const baseline = '{"generation":9007199254740993,"records":[["base",null]],"pending":[],"migration":{"inactive":{"records":[["other","body"]]}}}';
      let token = await storage.acquireNode();
      check(await storage.readNode(token) === null, 'fresh origin');
      await storage.saveNode(token, null, baseline);
      const first = await storage.saveReplica(token, baseline, '[["first","body"]]', '[]');
      check(first.length < 160 && await storage.checkNode(token, first), 'small current version');
      await rejects(() => storage.saveReplica(token, baseline, '[["stale",null]]', '[]'));
      check(await read('replica-base') === baseline, 'legacy baseline and wide integers preserved byte-for-byte');
      check(JSON.stringify(await read(['replica-record', 0])) === '["first","body"]', 'original appended once');
      const parts = await storage.readNode(token);
      check(parts.base === baseline && parts.records === '[["first","body"]]' && parts.pending === '[]', 'cold hydration parts');
      const hydrated = 'complete serde snapshot';
      storage.cacheNode(token, parts.version, hydrated);
      check(await storage.readNode(token) === hydrated && await storage.checkNode(token, hydrated), 'rechecks accept the hydrated current version');

      const put = IDBObjectStore.prototype.put;
      let aborted = false;
      IDBObjectStore.prototype.put = function(value, key) {
        if (Array.isArray(key) && key[0] === 'replica-record' && value[0] === 'abort') {
          aborted = true;
          this.transaction.abort();
          return undefined;
        }
        return put.apply(this, arguments);
      };
      await rejects(() => storage.saveReplica(token, first, '[["abort","body"]]', '[]'));
      IDBObjectStore.prototype.put = put;
      check(aborted && await storage.checkNode(token, first), 'aborted write leaves the committed version');
      check(await read(['replica-record', 1]) === undefined, 'aborted original absent');

      // Hold notification of a genuinely completed strict transaction. Closing
      // the lease must wait; only the settled successor may acquire identity.
      const completion = Object.getOwnPropertyDescriptor(IDBTransaction.prototype, 'oncomplete');
      const marked = new WeakSet();
      let releaseCommit, physicalCommit;
      const physicallyCommitted = new Promise(resolve => { physicalCommit = resolve; });
      Object.defineProperty(IDBTransaction.prototype, 'oncomplete', { ...completion,
        set(callback) {
          completion.set.call(this, function(event) {
            if (marked.has(this)) { releaseCommit = () => callback.call(this, event); physicalCommit(); }
            else callback.call(this, event);
          });
        },
      });
      IDBObjectStore.prototype.put = function(value, key) {
        if (Array.isArray(key) && key[0] === 'replica-record' && value[0] === 'second') {
          check(this.transaction.durability === 'strict', 'strict IndexedDB transaction');
          marked.add(this.transaction);
        }
        return put.apply(this, arguments);
      };
      const saving = storage.saveReplica(token, first, '[["second",""]]', '[[[7],null]]');
      await physicallyCommitted;
      let released = false;
      const closing = storage.releaseNodeAndWait(token).then(() => { released = true; });
      await rejects(() => storage.acquireNode());
      check(!released, 'close waits for save completion');
      releaseCommit();
      const second = await saving;
      await closing;
      IDBObjectStore.prototype.put = put;
      Object.defineProperty(IDBTransaction.prototype, 'oncomplete', completion);
      token = await storage.acquireNode();
      const reopened = await storage.readNode(token);
      check(reopened.base === baseline && reopened.records === '[["first","body"],["second",""]]' && reopened.pending === '[[[7],null]]', 'settled originals and unresolved records survive lease handoff');

      const receipt = { receipt: [1, 2, 3], contact: { node: 'ab'.repeat(32), relays: [], ips: [], custom: [] } };
      const replacement = JSON.stringify({
        records: [['new', null]], pending: [], migration: { inactive: { records: [['old', 'retained']] } },
        admission: { pending_receipts: [receipt] },
      });
      await storage.saveNode(token, second, replacement);
      const current = await storage.readNode(token);
      check(current === replacement, 'ordinary snapshot replacement preserves nested inactive history');
      check(await read('replica-base') === undefined && await read(['replica-record', 0]) === undefined, 'folded journal reclaimed atomically');
      const snapshot = JSON.parse(current);
      check(JSON.stringify(snapshot.admission.pending_receipts) === JSON.stringify([receipt]), 'material receipt shares the snapshot transaction');
      snapshot.admission.pending_receipts = [];
      const settled = JSON.stringify(snapshot);
      await storage.saveNode(token, current, settled);
      await rejects(() => storage.saveNode(token, current, replacement));
      check(await storage.readNode(token) === settled, 'stale writes cannot restore a settled receipt');
      const rebased = await storage.saveReplica(token, settled, '[["different","body"]]', '[]');
      check(rebased !== first, 'equal counts on different baselines must have distinct revisions');
      check(!await storage.checkNode(token, first), 'old equal-length journal version rejected after a full save');
      await rejects(() => storage.saveReplica(token, first, '[["stale-after-rebase",null]]', '[]'));
      const final = await storage.saveReplica(token, rebased, '[["corrupt",null]]', '[]');
      const db = await database();
      await new Promise((resolve, reject) => {
        const tx = db.transaction('node', 'readwrite');
        tx.objectStore('node').delete(['replica-record', 0]);
        tx.oncomplete = () => { db.close(); resolve(); };
        tx.onabort = reject;
      });
      await storage.releaseNodeAndWait(token);
      token = await storage.acquireNode();
      await rejects(() => storage.readNode(token));
      check(await storage.checkNode(token, final), 'failed hydration never invents a successful snapshot');
      await storage.releaseNodeAndWait(token);
      return { legacy: true, strict: true, staleRejected: true, abortAtomic: true, closeWaited: true,
        pendingReopened: true, nestedHistoryRetained: true, receiptAtomic: true, rebaseStaleRejected: true,
        corruptHydrationRejected: true };
    });
    assert(Object.values(result).every(value => value === true));
  } finally {
    await browser?.close();
    await new Promise(resolve => server.close(resolve));
  }
});
