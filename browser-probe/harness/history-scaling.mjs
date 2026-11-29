import assert from 'node:assert/strict';

// Observe the actual durable writes without changing storage or protocol code.
function installWriteMeter(interruptBefore = 0) {
  const put = IDBObjectStore.prototype.put;
  const transactions = new WeakMap();
  const encoder = new TextEncoder();
  const meter = window.historyWriteMeter = {
    puts: 0, logicalBytes: 0, committedPuts: 0, committedLogicalBytes: 0,
    committedTransactions: 0, abortedTransactions: 0, keys: {}, committedKeys: {}, snapshots: [],
  };
  IDBObjectStore.prototype.put = function(value, key) {
    const request = put.apply(this, arguments);
    if (key === 'state' && typeof value === 'string' && !value.startsWith('{"miopunch_replica_history":1,')) {
      const next = JSON.parse(value);
      const prior = this.get('replica-base');
      prior.addEventListener('success', () => {
        if (typeof prior.result !== 'string') return;
        const base = JSON.parse(prior.result);
        const changed = Object.keys(next).filter(key => !['records', 'pending'].includes(key)
          && JSON.stringify(next[key]) !== JSON.stringify(base[key]));
        meter.snapshots.push({ records: next.records.length, changed });
      }, { once: true });
    }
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
      transaction = { puts: 0, logicalBytes: 0, keys: {} };
      transactions.set(this.transaction, transaction);
      this.transaction.addEventListener('complete', () => {
        meter.committedPuts += transaction.puts;
        meter.committedLogicalBytes += transaction.logicalBytes;
        meter.committedTransactions++;
        for (const [key, value] of Object.entries(transaction.keys)) {
          const total = meter.committedKeys[key] ??= { puts: 0, logicalBytes: 0 };
          total.puts += value.puts;
          total.logicalBytes += value.logicalBytes;
        }
        if (transaction.historyCount > 0 && transaction.historyCount < interruptBefore) {
          sessionStorage.setItem('interruptedMemberWrites', JSON.stringify(meter));
          location.reload();
        }
      }, { once: true });
      this.transaction.addEventListener('abort', () => { meter.abortedTransactions++; }, { once: true });
    }
    if (key === 'state' && typeof value === 'string' && value.startsWith('{"miopunch_replica_history":1,')) {
      transaction.historyCount = JSON.parse(value).count;
    }
    const transactionKey = transaction.keys[label] ??= { puts: 0, logicalBytes: 0 };
    transactionKey.puts++;
    transactionKey.logicalBytes += bytes;
    transaction.puts++;
    transaction.logicalBytes += bytes;
    return request;
  };
}

export async function historyScaling({ page, browserContext, native, ready, url, events, count = 64, bodyBytes = 4096, expectLinear = false, member = false }) {
  assert(Number.isSafeInteger(count) && count > 0 && count <= 512);
  assert(Number.isSafeInteger(bodyBytes) && bodyBytes > 0 && bodyBytes <= 65536);
  const otherContext = await browserContext();
  const other = await otherContext.newPage();
  const providerContext = member ? await browserContext() : null;
  const provider = providerContext ? await providerContext.newPage() : null;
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
    if (provider) {
      await provider.goto(url);
      await provider.evaluate(() => window.ready);
      assert.equal(await provider.evaluate(inv => window.network.request_admission(inv), ready.invitation), 'AwaitingApproval');
      await native.command('approve', 'approved');
      assert.equal(await provider.evaluate(inv => window.network.request_admission(inv), ready.invitation), 'PendingMaterials');
      assert.equal(await provider.evaluate(() => window.network.complete_admission()), 'Complete');
      assert.equal(JSON.parse(await other.evaluate(id => window.network.sync_replica(id), ready.id)).complete, true);
    }
    // Both receivers begin with the same admitted membership and small history.
    assert.equal(JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id)).complete, true);
    if (provider) {
      const id = await provider.evaluate(() => window.network.id());
      // Replica prepares equal management history. Ordinary exchanges also
      // carry service declarations, so converge those before either sample.
      for (const tab of [page, other, page, other]) {
        assert.equal(JSON.parse(await tab.evaluate(id => window.network.sync_services(id), id)).saved_locally, true);
      }
    }
    const initial = await controlState(page);
    assert.equal(initial.members.length, member ? 4 : 3);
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
      if (provider) {
        await provider.evaluate(async ({ records, bytes }) => {
          for (const record of records) await window.network.ingest_management_record(record.header, '5a'.repeat(bytes));
        }, { records: authored.records, bytes: bodyBytes });
      }
      assert.equal(new Set(originals.map(record => record.header.length)).size, 1, 'signed originals must have equal header lengths');
      await tab.reload();
      assert.equal(await tab.evaluate(() => window.ready), identities[index]);
      const before = await controlState(tab);
      assert.deepEqual(before, initial, 'each cold receiver starts from the same history');
      await tab.evaluate(installWriteMeter, member ? originals.length : 0);
      const peer = provider ? await provider.evaluate(() => window.network.id()) : ready.id;
      const sync = () => tab.evaluate(async ({ id, member }) => {
        const started = performance.now();
        const outcome = JSON.parse(await (member ? window.network.sync_services(id) : window.network.sync_replica(id)));
        // Storage's oncomplete resolves first. Let later observers of that
        // same complete event update the meter before capturing its counters.
        await new Promise(resolve => setTimeout(resolve, 0));
        return { outcome, operationMs: performance.now() - started, writes: structuredClone(window.historyWriteMeter) };
      }, { id: peer, member });
      let interruptedWrites = null;
      let interruptedPrefixRecords = null;
      if (member) {
        const reload = tab.waitForEvent('domcontentloaded');
        const interrupted = sync().catch(() => {});
        await reload;
        await interrupted;
        assert.equal(await tab.evaluate(() => window.ready), identities[index]);
        const partial = await controlState(tab);
        assert(partial.records > initial.records && partial.records < initial.records + originals.length);
        interruptedPrefixRecords = partial.records;
        interruptedWrites = await tab.evaluate(() => JSON.parse(sessionStorage.getItem('interruptedMemberWrites')));
        assert(interruptedWrites.committedTransactions > 0);
        await tab.evaluate(installWriteMeter);
      }
      const result = await sync();
      if (interruptedWrites) {
        // Reload can reclaim another transaction that was already queued. Its
        // attempted puts are reported separately from the durable prefix.
        result.interruptedAttempts = {
          puts: interruptedWrites.puts - interruptedWrites.committedPuts,
          logicalBytes: interruptedWrites.logicalBytes - interruptedWrites.committedLogicalBytes,
        };
        interruptedWrites.puts = interruptedWrites.committedPuts;
        interruptedWrites.logicalBytes = interruptedWrites.committedLogicalBytes;
        interruptedWrites.keys = interruptedWrites.committedKeys;
        result.writes.snapshots.unshift(...interruptedWrites.snapshots);
        for (const key of ['puts', 'logicalBytes', 'committedPuts', 'committedLogicalBytes', 'committedTransactions', 'abortedTransactions']) {
          result.writes[key] += interruptedWrites[key];
        }
        for (const group of ['keys', 'committedKeys']) {
          for (const [key, value] of Object.entries(interruptedWrites[group])) {
            const total = result.writes[group][key] ??= { puts: 0, logicalBytes: 0 };
            total.puts += value.puts;
            total.logicalBytes += value.logicalBytes;
          }
        }
      }
      if (member) assert.equal(result.outcome.saved_locally, true);
      else {
        assert.equal(result.outcome.complete, true);
        assert.equal(result.outcome.received, originals.length);
        for (const record of originals) assert(result.outcome.scope.includes(record.id));
      }
      assert.equal(result.writes.abortedTransactions, 0);
      assert.equal(result.writes.puts, result.writes.committedPuts);
      assert.equal(result.writes.logicalBytes, result.writes.committedLogicalBytes);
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
        writes: result.writes, ...(result.interruptedAttempts ? { interruptedAttempts: result.interruptedAttempts } : {}), ...(interruptedPrefixRecords === null ? {} : { interruptedPrefixRecords }), reopenedOriginals: originals.length, complete: true,
      };
      measurements.push(measurement);
      console.log(`HISTORY_SCALING ${JSON.stringify(measurement)}`);
    }
    const byteGrowth = measurements[1].writes.logicalBytes / measurements[0].writes.logicalBytes;
    if (expectLinear) assert(byteGrowth < 2.25, `doubling records must keep durable writes linear: ${byteGrowth}`);
    events.push({ case: member ? 'member-history-scaling' : 'history-scaling', baselineRecords: initial.records, measurements, byteGrowth,
      timeGrowth: measurements[1].operationMs / measurements[0].operationMs });
  } finally {
    await providerContext?.close();
    await otherContext.close();
  }
}
