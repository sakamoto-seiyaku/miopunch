import assert from 'node:assert/strict';

// Observe the actual durable writes without changing storage or protocol code.
function installWriteMeter() {
  const put = IDBObjectStore.prototype.put;
  const transactions = new WeakMap();
  const encoder = new TextEncoder();
  const meter = window.historyWriteMeter = {
    puts: 0, logicalBytes: 0, committedPuts: 0, committedLogicalBytes: 0,
    committedTransactions: 0, abortedTransactions: 0, keys: {},
  };
  IDBObjectStore.prototype.put = function(value, key) {
    const request = put.apply(this, arguments);
    if (this.transaction.db.name !== 'miopunch-browser-network') return request;
    const bytes = typeof value === 'string' ? encoder.encode(value).length
      : ArrayBuffer.isView(value) || value instanceof ArrayBuffer ? value.byteLength
      : encoder.encode(JSON.stringify(value)).length;
    meter.puts++;
    meter.logicalBytes += bytes;
    const label = `${this.name}/${key === 'state' ? 'state' : 'other'}`;
    const entry = meter.keys[label] ??= { puts: 0, logicalBytes: 0 };
    entry.puts++;
    entry.logicalBytes += bytes;
    let transaction = transactions.get(this.transaction);
    if (!transaction) {
      transaction = { puts: 0, logicalBytes: 0 };
      transactions.set(this.transaction, transaction);
      this.transaction.addEventListener('complete', () => {
        meter.committedPuts += transaction.puts;
        meter.committedLogicalBytes += transaction.logicalBytes;
        meter.committedTransactions++;
      }, { once: true });
      this.transaction.addEventListener('abort', () => { meter.abortedTransactions++; }, { once: true });
    }
    transaction.puts++;
    transaction.logicalBytes += bytes;
    return request;
  };
}

export async function historyScaling({ page, browserContext, native, ready, url, events, count = 64, bodyBytes = 4096, expectLinear = false }) {
  assert(Number.isSafeInteger(count) && count > 0 && count <= 512);
  assert(Number.isSafeInteger(bodyBytes) && bodyBytes > 0 && bodyBytes <= 65536);
  const otherContext = await browserContext();
  const other = await otherContext.newPage();
  const controlState = tab => tab.evaluate(() => {
    const state = JSON.parse(window.network.control_state());
    state.members.sort((a, b) => a.id.localeCompare(b.id));
    return state;
  });
  try {
    await other.goto(url);
    await other.evaluate(() => window.ready);
    assert.equal(await other.evaluate(inv => window.network.request_admission(inv), ready.invitation), 'AwaitingApproval');
    await native.command('approve', 'approved');
    assert.equal(await other.evaluate(inv => window.network.request_admission(inv), ready.invitation), 'PendingMaterials');
    assert.equal(await other.evaluate(() => window.network.complete_admission()), 'Complete');
    // Both receivers begin with the same admitted membership and small history.
    assert.equal(JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id)).complete, true);
    const initial = await controlState(page);
    assert.equal(initial.members.length, 3);
    assert.deepEqual(await controlState(other), initial);
    const identities = await Promise.all([page, other].map(tab => tab.evaluate(() => window.network.id())));
    await Promise.all([page, other].map(tab => tab.evaluate(() => window.network.close())));
    const originals = [];
    const measurements = [];
    for (const [index, tab] of [page, other].entries()) {
      const authored = await native.command(`history-scaling ${count} ${bodyBytes}`, 'history-scaling');
      assert.equal(authored.records.length, count);
      assert.equal(authored.members, initial.members.length);
      assert.equal(authored.body_bytes, bodyBytes);
      originals.push(...authored.records);
      assert.equal(new Set(originals.map(record => record.header.length)).size, 1, 'signed originals must have equal header lengths');
      await tab.reload();
      assert.equal(await tab.evaluate(() => window.ready), identities[index]);
      const before = await controlState(tab);
      assert.deepEqual(before, initial, 'each cold receiver starts from the same history');
      await tab.evaluate(installWriteMeter);
      const result = await tab.evaluate(async id => {
        const started = performance.now();
        const outcome = JSON.parse(await window.network.sync_replica(id));
        return { outcome, operationMs: performance.now() - started, writes: structuredClone(window.historyWriteMeter) };
      }, ready.id);
      assert.equal(result.outcome.complete, true);
      assert.equal(result.outcome.received, originals.length);
      assert.equal(result.writes.abortedTransactions, 0);
      assert.equal(result.writes.puts, result.writes.committedPuts);
      assert.equal(result.writes.logicalBytes, result.writes.committedLogicalBytes);
      for (const record of originals) assert(result.outcome.scope.includes(record.id));
      // Close and reload before independently reading every original from storage.
      await tab.evaluate(() => window.network.close());
      await tab.reload();
      assert.equal(await tab.evaluate(() => window.ready), identities[index]);
      const restored = await controlState(tab);
      assert.equal(restored.records, initial.records + originals.length);
      assert.deepEqual(restored.members, initial.members);
      await tab.evaluate(({ records, bytes }) => {
        for (const record of records) {
          const saved = JSON.parse(window.network.control_record(record.id));
          if (saved.header !== record.header || saved.body !== '5a'.repeat(bytes)) {
            throw new Error(`independent original readback mismatch: ${record.id}`);
          }
        }
      }, { records: originals, bytes: bodyBytes });
      await tab.evaluate(() => window.network.close());
      const measurement = {
        records: originals.length, bodyBytes, headerBytes: originals[0].header.length / 2,
        members: initial.members.length, operationMs: result.operationMs,
        writes: result.writes, reopenedOriginals: originals.length, complete: true,
      };
      measurements.push(measurement);
      console.log(`HISTORY_SCALING ${JSON.stringify(measurement)}`);
    }
    const byteGrowth = measurements[1].writes.logicalBytes / measurements[0].writes.logicalBytes;
    if (expectLinear) assert(byteGrowth < 2.25, `doubling records must keep durable writes linear: ${byteGrowth}`);
    events.push({ case: 'history-scaling', baselineRecords: initial.records, measurements, byteGrowth,
      timeGrowth: measurements[1].operationMs / measurements[0].operationMs });
  } finally {
    await otherContext.close();
  }
}
