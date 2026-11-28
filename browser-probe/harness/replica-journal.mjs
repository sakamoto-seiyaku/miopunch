import assert from 'node:assert/strict';

// Delay only the notification after the target original has genuinely
// committed. Rust's owned writer remains live while its network waiter expires.
function holdOriginal(header) {
  const put = IDBObjectStore.prototype.put;
  const completion = Object.getOwnPropertyDescriptor(IDBTransaction.prototype, 'oncomplete');
  const marked = new WeakSet();
  const state = window.replicaCommitHold = { durable: false, resumed: false };
  Object.defineProperty(IDBTransaction.prototype, 'oncomplete', { ...completion,
    set(callback) {
      completion.set.call(this, typeof callback === 'function' ? function(event) {
        if (marked.has(this) && !state.durable) {
          state.durable = true;
          state.resume = () => { state.resumed = true; callback.call(this, event); };
        } else callback.call(this, event);
      } : callback);
    },
  });
  IDBObjectStore.prototype.put = function(value, key) {
    if (this.name === 'node' && Array.isArray(key) && key[0] === 'replica-record' && value[0] === header) {
      if (this.transaction.durability !== 'strict') throw new Error('replica original requires strict durability');
      marked.add(this.transaction);
    }
    return put.apply(this, arguments);
  };
  state.restore = () => {
    IDBObjectStore.prototype.put = put;
    Object.defineProperty(IDBTransaction.prototype, 'oncomplete', completion);
  };
}

export async function replicaJournal({ page, native, ready, first, events }) {
  const before = JSON.parse(await page.evaluate(() => window.network.control_state()));
  const authored = await native.command('history-scaling 4 8192', 'history-scaling');
  const original = authored.records[0];
  await page.evaluate(holdOriginal, Buffer.from(original.header, 'hex').toString('base64'));
  const waiting = page.evaluate(async id => {
    try { return { complete: JSON.parse(await window.network.sync_replica(id)).complete }; }
    catch (cause) { return { failure: String(cause) }; }
  }, ready.id);
  await page.waitForFunction(() => window.replicaCommitHold.durable, null, { timeout: 10000 });
  const expired = await waiting;
  assert(expired.failure, 'the original caller deadline must still expire');
  assert.equal(JSON.parse(await page.evaluate(() => window.network.replica_diagnostics())).completeReturned, false);
  assert.equal(JSON.parse(await page.evaluate(() => window.network.control_state())).records, before.records,
    'physical storage completion must not publish authority before notification');
  await assert.rejects(() => page.evaluate(id => window.network.control_record(id), original.id));
  const head = await page.evaluate(async () => new Promise((resolve, reject) => {
    const open = indexedDB.open('miopunch-browser-network', 1);
    open.onsuccess = () => {
      const db = open.result;
      const tx = db.transaction('node', 'readonly');
      const read = tx.objectStore('node').get('state');
      tx.oncomplete = () => { db.close(); resolve(JSON.parse(read.result)); };
      tx.onabort = reject;
    };
    open.onerror = reject;
  }));
  assert.equal(head.miopunch_replica_history, 1);
  assert.equal(head.count, 1);
  await page.evaluate(() => { window.replicaCommitHold.resume(); window.replicaCommitHold.restore(); });
  await page.waitForFunction(count => JSON.parse(window.network.control_state()).records === count,
    before.records + 1, { timeout: 10000 });
  assert.deepEqual(JSON.parse(await page.evaluate(id => window.network.control_record(id), original.id)), {
    header: original.header, body: '5a'.repeat(authored.body_bytes),
  });
  await page.waitForTimeout(1100);
  assert.equal(JSON.parse(await page.evaluate(() => window.network.admission_material_receipt())).stage, 'Complete',
    'a periodic authorization refresh must retain the committed journal version');
  // The failed network exchange did not claim completion. Its committed original
  // is immediately usable in the same page and survives an ordinary close.
  await page.evaluate(() => window.network.close());
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  const reused = JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id));
  assert.equal(reused.complete, true);
  assert(reused.reused >= before.records + 1);
  for (const record of authored.records) {
    assert.deepEqual(JSON.parse(await page.evaluate(id => window.network.control_record(id), record.id)), {
      header: record.header, body: '5a'.repeat(authored.body_bytes),
    });
  }

  // Reclaim the entire page after a real durable put but before Rust can observe
  // its completion. A fresh owner must reconstruct that original from storage.
  const closing = await native.command('history-scaling 1 8192', 'history-scaling');
  await page.evaluate(holdOriginal, Buffer.from(closing.records[0].header, 'hex').toString('base64'));
  const abandoned = page.evaluate(id => window.network.sync_replica(id), ready.id).catch(cause => String(cause));
  await page.waitForFunction(() => window.replicaCommitHold.durable, null, { timeout: 10000 });
  const reopened = new URL(page.url());
  const configuration = JSON.parse(reopened.searchParams.get('config'));
  configuration.maintenance.contact_timeout_ms = 60000;
  reopened.searchParams.set('config', JSON.stringify(configuration));
  await page.goto(reopened.toString());
  await abandoned;
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.deepEqual(JSON.parse(await page.evaluate(id => window.network.control_record(id), closing.records[0].id)), {
    header: closing.records[0].header, body: '5a'.repeat(closing.body_bytes),
  });
  // Attempt ordinary synchronization immediately after reopening. The Native
  // fixture may still hold its node mutex while the old provider disconnects;
  // this new owner keeps the ordinary caller budget for that handoff.
  const resumedStarted = Date.now();
  const resumed = await page.evaluate(async id => {
    try { return { outcome: JSON.parse(await window.network.sync_replica(id)) }; }
    catch (cause) { return { failure: String(cause), diagnostics: JSON.parse(window.network.replica_diagnostics()) }; }
  }, ready.id);
  assert.equal(resumed.outcome?.complete, true, JSON.stringify(resumed));
  events.push({ case: 'replica-journal-interruption', callerDeadlineRetained: true,
    physicalCommitBeforePublication: true, samePagePublication: true, noFalseCompletion: true,
    committedOriginalReused: true, explicitCloseReopened: true, pageReclamationReopened: true, resumeMs: Date.now() - resumedStarted });
}
