import assert from 'node:assert/strict';

function writeMeter() {
  const put = IDBObjectStore.prototype.put;
  const meter = window.authorizationWrites = { puts: 0, logicalBytes: 0 };
  const encoder = new TextEncoder();
  IDBObjectStore.prototype.put = function(value) {
    if (this.transaction.db.name === 'miopunch-browser-network') {
      meter.puts++;
      meter.logicalBytes += encoder.encode(typeof value === 'string' ? value : JSON.stringify(value)).length;
    }
    return put.apply(this, arguments);
  };
  meter.restore = () => { IDBObjectStore.prototype.put = put; };
}

export async function pendingRejections({ page, native, ready, first, events }) {
  const state = () => page.evaluate(() => JSON.parse(window.network.control_state()));
  const initial = await state();
  const fixture = await native.command('pending-rejections', 'pending-rejections');
  for (const record of fixture.rejected) {
    assert.equal(await page.evaluate(h => window.network.ingest_management_record(h, undefined), record.header), record.id);
  }
  assert.equal((await state()).pending, fixture.rejected.length);
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal((await state()).pending, fixture.rejected.length);
  const pendingQueries = await page.evaluate(async peer => {
    const before = JSON.parse(window.network.control_state());
    const member = await window.network.open_member_connection(peer);
    if (await member.exchange('pending-originals-do-not-grant-authority') !== 'pending-originals-do-not-grant-authority') {
      throw new Error('member stream changed while unrelated originals are pending');
    }
    const started = performance.now();
    for (let index = 0; index < 128; index++) {
      await window.network.service_status();
      window.network.file_status();
    }
    const elapsedMs = performance.now() - started;
    const after = JSON.parse(window.network.control_state());
    member.close();
    before.members.sort((left, right) => left.id.localeCompare(right.id));
    after.members.sort((left, right) => left.id.localeCompare(right.id));
    if (JSON.stringify(before) !== JSON.stringify(after)) throw new Error('permission reads changed signed originals');
    return { pending: before.pending, queries: 128, elapsedMs };
  }, ready.id);
  // Warm the committed permission projection before an actual transaction abort.
  const before = JSON.parse(await page.evaluate(() => window.network.service_status()));
  await page.evaluate(header => {
    const put = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function(value, key) {
      if (this.name === 'node' && Array.isArray(key) && key[0] === 'replica-record' && value[0] === header) {
        this.transaction.abort();
      }
      return put.apply(this, arguments);
    };
    window.restoreAuthorizationPut = () => { IDBObjectStore.prototype.put = put; };
  }, Buffer.from(fixture.predecessor.header, 'hex').toString('base64'));
  await assert.rejects(() => page.evaluate(h => window.network.ingest_management_record(h, undefined), fixture.predecessor.header),
    /commit failed|storage changed|transaction.*not active|transaction.*finished|inactive/i);
  await page.evaluate(() => window.restoreAuthorizationPut());
  assert.equal((await state()).records, initial.records);
  assert.equal((await state()).pending, fixture.rejected.length);
  assert.deepEqual(JSON.parse(await page.evaluate(() => window.network.service_status())), before);
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal((await state()).pending, fixture.rejected.length);
  assert.equal(await page.evaluate(h => window.network.ingest_management_record(h, undefined), fixture.predecessor.header), fixture.predecessor.id);
  const settled = await state();
  assert.equal(settled.records, initial.records + 1);
  assert.equal(settled.pending, 0);
  assert(settled.members.some(member => member.id === fixture.member));
  assert(!settled.members.some(member => member.id === fixture.candidate));
  for (const record of fixture.rejected) {
    await assert.rejects(() => page.evaluate(id => window.network.control_record(id), record.id));
    await assert.rejects(() => page.evaluate(h => window.network.ingest_management_record(h, undefined), record.header),
      /rejected by causal authorization/);
  }
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal((await state()).pending, 0);
  const later = await native.command('history-scaling 1 16', 'history-scaling');
  const outcome = JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id));
  assert.equal(outcome.complete, true);
  assert(outcome.applied.includes(later.records[0].id));
  for (const record of fixture.rejected) {
    assert(!outcome.saved.includes(record.id));
    assert(!outcome.applied.includes(record.id));
  }
  assert.equal((await state()).records, initial.records + 2);
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal((await state()).pending, 0);
  assert.deepEqual(JSON.parse(await page.evaluate(id => window.network.control_record(id), fixture.predecessor.id)),
    { header: fixture.predecessor.header, body: null });
  const wire = await native.command('pending-rejections-wire', 'pending-rejections');
  const beforeWire = (await state()).records;
  await assert.rejects(() => page.evaluate(id => window.network.sync_replica(id), ready.id));
  const diagnostics = JSON.parse(await page.evaluate(() => window.network.replica_diagnostics()));
  assert.equal(diagnostics.completeReturned, false);
  assert.equal(diagnostics.transfer.completedPages, 2);
  assert.equal((await state()).records, beforeWire + 1);
  assert.equal((await state()).pending, 0);
  for (const record of wire.rejected) {
    await assert.rejects(() => page.evaluate(id => window.network.control_record(id), record.id));
  }
  await native.command('fixture-normal', 'fixture');
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal((await state()).records, beforeWire + 1);
  assert.equal((await state()).pending, 0);
  assert.equal(JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id)).complete, true);
  events.push({ case: 'pending-rejections', signedPolicyGroupAndLogWaiters: fixture.rejected.length,
    strictAbortPreservedOldView: true, validPredecessorCommitted: true, rejectedOriginalsNotAdvertised: true,
    reopenAndRetransmitDoNotPoisonQueue: true, independentReplicaComplete: true,
    pendingPageAcknowledgedBeforeRejection: true, finalCompletionWithheldAfterRetirement: true, pendingQueries });
}

export async function permissionScaling({ page, native, events, count = 128 }) {
  const measurements = [];
  const initial = JSON.parse(await page.evaluate(() => window.network.control_state()));
  for (let index = 0; index < 2; index++) {
    const authored = await native.command(`history-scaling ${count} 16`, 'history-scaling');
    await page.evaluate(async records => {
      for (const record of records) await window.network.ingest_management_record(record.header, '5a'.repeat(16));
    }, authored.records);
    const measured = await page.evaluate(async () => {
      await window.network.service_status();
      const before = JSON.parse(window.network.control_state());
      const started = performance.now();
      let status;
      for (let index = 0; index < 128; index++) status = JSON.parse(await window.network.service_status());
      return { records: before.records, members: before.members.length, queries: 128,
        elapsedMs: performance.now() - started, declarations: status.declarations.length, policies: status.policies.length };
    });
    assert.equal(measured.records, initial.records + count * (index + 1));
    assert.equal(measured.members, initial.members.length);
    if (measurements.length) {
      assert.equal(measured.declarations, measurements[0].declarations);
      assert.equal(measured.policies, measurements[0].policies);
    }
    measurements.push(measured);
  }
  console.log(`PERMISSION_SCALING ${JSON.stringify(measurements)}`);
  events.push({ case: 'permission-scaling', measurements });
}

export async function historyReuse({ page, native, ready, first, events, count = 128 }) {
  const measurements = [];
  const initial = JSON.parse(await page.evaluate(() => window.network.control_state()));
  const originals = [];
  for (let index = 0; index < 2; index++) {
    const authored = await native.command(`history-scaling ${count} 256`, 'history-scaling');
    originals.push(...authored.records);
    await page.evaluate(async records => {
      for (const record of records) await window.network.ingest_management_record(record.header, '5a'.repeat(256));
    }, authored.records);
    await page.evaluate(writeMeter);
    const measured = await page.evaluate(async id => {
      const started = performance.now();
      const outcome = JSON.parse(await window.network.sync_replica(id));
      const result = { outcome, elapsedMs: performance.now() - started,
        puts: window.authorizationWrites.puts, logicalBytes: window.authorizationWrites.logicalBytes };
      window.authorizationWrites.restore();
      return result;
    }, ready.id);
    assert.equal(measured.outcome.complete, true);
    assert.equal(measured.outcome.received, 0);
    assert.equal(measured.outcome.reused, initial.records + originals.length);
    assert.equal(measured.outcome.lookup.indexedRecords, initial.records + originals.length);
    assert(measured.outcome.lookup.chunkVisits <= initial.records + originals.length + 1);
    assert.equal(measured.puts, 0);
    assert.equal(measured.logicalBytes, 0);
    measurements.push(measured);
  }
  assert(measurements[1].outcome.lookup.chunkVisits / measurements[0].outcome.lookup.chunkVisits < 2.1);
  await page.reload();
  assert.equal(await page.evaluate(() => window.ready), first);
  assert.equal(JSON.parse(await page.evaluate(() => window.network.control_state())).records, initial.records + originals.length);
  for (const record of originals) {
    assert.deepEqual(JSON.parse(await page.evaluate(id => window.network.control_record(id), record.id)),
      { header: record.header, body: '5a'.repeat(256) });
  }
  console.log(`HISTORY_REUSE ${JSON.stringify(measurements)}`);
  events.push({ case: 'history-reuse', measurements, independentlyReopenedOriginals: originals.length });
}

export async function permissionGuestExpiry({ page, browserContext, relayUrl, url, config, events }) {
  const invitation = await page.evaluate(async relay => {
    await window.network.enable_files();
    return window.network.issue_guest(JSON.stringify({ id: window.network.id(), addrs: [{ Relay: relay }] }),
      BigInt(Math.floor(Date.now() / 1000) + 10));
  }, relayUrl);
  const context = await browserContext();
  try {
    const guest = await context.newPage();
    await guest.goto(url);
    await guest.evaluate(async ({ invitation, config }) => {
      await window.ready;
      await window.network.close();
      const { BrowserNetwork } = await import('/pkg/miopunch_browser_probe.js');
      window.network = await BrowserNetwork.join_guest(JSON.stringify(config), invitation);
    }, { invitation, config });
    const active = JSON.parse(await guest.evaluate(() => window.network.redeem_guest()));
    assert.equal(active.stage, 'GuestActive');
    const records = JSON.parse(await guest.evaluate(() => window.network.control_state())).records;
    assert.equal(JSON.parse(await guest.evaluate(() => window.network.guest_status())).stage, 'GuestActive');
    await guest.waitForTimeout(Math.max(0, active.scope.expires * 1000 - Date.now() + 100));
    assert.equal(JSON.parse(await guest.evaluate(() => window.network.guest_status())).stage, 'GuestExpired');
    assert.equal(JSON.parse(await guest.evaluate(() => window.network.control_state())).records, records);
    events.push({ case: 'permission-cache-guest-expiry', unchangedOriginals: records, activeThenExpired: true });
  } finally {
    await context.close();
  }
}

export async function permissionCorrection({ page, browserContext, native, ready, first, url, config, rootCard, events }) {
  const context = await browserContext();
  try {
    const signer = await context.newPage();
    await signer.goto(url);
    await signer.evaluate(() => window.ready);
    assert.equal(await signer.evaluate(invitation => window.network.request_admission(invitation), ready.invitation), 'AwaitingApproval');
    await native.command('approve', 'approved');
    assert.equal(await signer.evaluate(invitation => window.network.request_admission(invitation), ready.invitation), 'PendingMaterials');
    assert.equal(await signer.evaluate(() => window.network.complete_admission()), 'Complete');
    assert.equal(JSON.parse(await page.evaluate(id => window.network.sync_replica(id), ready.id)).complete, true);
    // Both signed operations refer to the same real history. The daily
    // administrator's removal arrives first; a concurrent root demotion then
    // causes StrongRemove to correct it without a new membership grant.
    const removal = await native.command(`remove-record ${first}`, 'removal-record');
    const correction = await signer.evaluate(async ({ target, rootCard }) => {
      const proposal = JSON.parse(await window.network.propose_device_operation('demote-administrator', target));
      const result = JSON.parse(await window.network.confirm_device_operation_offline(proposal.operation.id, rootCard));
      return JSON.parse(window.network.control_record(result.record));
    }, { target: ready.id, rootCard });
    await page.evaluate(async id => {
      window.authorizationMember = await window.network.open_member_connection(id);
      await window.authorizationMember.exchange('before-authorization-correction');
    }, ready.id);
    await page.evaluate(header => window.network.ingest_management_record(header, undefined), removal.header);
    assert.equal(JSON.parse(await page.evaluate(() => window.network.status())).stage, 'Removed');
    assert.equal(await page.evaluate(() => window.authorizationMember.is_closed()), true);
    await assert.rejects(() => page.evaluate(id => window.network.open_member_connection(id), ready.id));
    await page.evaluate(header => window.network.ingest_management_record(header, undefined), correction.header);
    assert.equal(JSON.parse(await page.evaluate(() => window.network.status())).stage, 'Complete');
    await page.evaluate(async id => {
      const member = await window.network.open_member_connection(id);
      if (await member.exchange('after-authorization-correction') !== 'after-authorization-correction') {
        throw new Error('a corrected member cannot use its restored permission');
      }
      member.close();
    }, ready.id);
    await page.reload();
    assert.equal(await page.evaluate(() => window.ready), first);
    assert.equal(JSON.parse(await page.evaluate(() => window.network.status())).stage, 'Complete');
    const state = JSON.parse(await page.evaluate(() => window.network.control_state()));
    assert.equal(state.members.find(member => member.id === ready.id).administrator, false);
    events.push({ case: 'permission-cache-authorization-correction', committedRemovalClosedMember: true,
      newMemberDeniedWhileRemoved: true, strongRemoveRestoredOriginalMembership: true, newStreamAfterCorrection: true,
      independentlyReopened: true });
  } finally {
    await context.close();
  }
}
