// node admission-retention.mjs <wasm-package> <chromium> <relay-url>
// Separate Chromium profiles, normal WASM entry points. Only expand the
// pressure fixtures and requeue the applicant's original wire while offline.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { chromium } from 'playwright-core';
import { checkWasmPackage } from './wasm-package.mjs';

const [pkg, executablePath, relay] = process.argv.slice(2);
if (!relay) throw new Error('expected WASM package, Chromium executable and relay URL');
const root = path.resolve(pkg);
const entry = checkWasmPackage(root);
const config = JSON.stringify({ relays: [relay], rtc_enabled: false });
const capacity = 1024;
const server = http.createServer(async (req, res) => {
  if (req.url === '/') return res.end('<!doctype html><title>MioCube admission</title>');
  try {
    const file = path.resolve(root, '.' + new URL(req.url, 'http://localhost').pathname);
    if (!file.startsWith(root + path.sep)) throw new Error('outside package');
    const data = await readFile(file);
    res.setHeader('content-type', file.endsWith('.wasm') ? 'application/wasm' : 'text/javascript');
    res.end(data);
  } catch {
    res.writeHead(404).end();
  }
});

const browser = await chromium.launch({ executablePath, headless: true });
async function profile() {
  const page = await browser.newPage();
  await page.goto('http://127.0.0.1:' + server.address().port);
  await page.evaluate(async entry => {
    const api = await import('/' + entry);
    await api.default();
    window.Network = api.BrowserNetwork;
    window.editStore = async change => {
      const db = await new Promise((resolve, reject) => {
        const open = indexedDB.open('miocube-browser-network', 1);
        open.onsuccess = () => resolve(open.result);
        open.onerror = () => reject(open.error);
      });
      try {
        await new Promise((resolve, reject) => {
          const tx = db.transaction('node', 'readwrite');
          tx.oncomplete = resolve;
          tx.onabort = () => reject(tx.error ?? new Error('fixture aborted'));
          change(tx.objectStore('node'));
        });
      } finally {
        db.close();
      }
    };
  }, entry);
  return page;
}

async function start(page, method, ...args) {
  await page.evaluate(async ([method, config, args]) => {
    window.node = await Network[method](config, ...args);
  }, [method, config, args]);
  await page.waitForFunction(() => JSON.parse(node.path_diagnostics()).relayHome.connectedCount > 0);
}
const call = (page, method, ...args) =>
  page.evaluate(([method, args]) => node[method](...args), [method, args]);
const requests = async page => JSON.parse(await call(page, 'admission_requests'));
const expire = () => BigInt(Math.floor(Date.now() / 1000) + 3600);

async function fill(page, active) {
  await call(page, 'close');
  await page.evaluate(({ active, capacity }) => editStore(store => {
    const read = store.get('state');
    read.onsuccess = () => {
      const head = JSON.parse(read.result);
      const key = head.metadata ? 'replica-metadata' : 'state';
      const snapshot = store.get(key);
      snapshot.onsuccess = () => {
        const node = JSON.parse(snapshot.result);
        const state = node.admission;
        const rejected = state.approvals.find(row => row.rejected);
        const revoked = state.codes.find(code => code.revoked);
        if (!rejected || !revoked) throw new Error('missing real terminal templates');
        const id = (n, length) => [n & 255, n >> 8, ...Array(length - 2).fill(0)];
        const completed = state.approvals.filter(row => row.complete);
        if (completed.length !== (active ? 0 : 1)) throw new Error('unexpected delivery history');
        state.approvals = completed.concat(Array.from({ length: capacity - completed.length },
          (_, i) => ({ ...rejected, request: id(i, 16), rejected: !active })));
        state.codes = Array.from({ length: capacity }, (_, i) =>
          ({ ...revoked, token: id(i, 32), revoked: !active, stopped: false }));
        store.put(JSON.stringify(node), key);
      };
    };
  }), { active, capacity });
  await start(page, 'start');
}

try {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const admin = await profile();
  await admin.evaluate(async config => {
    window.node = await Network.create(JSON.stringify({
      ...JSON.parse(config), business_channel: { recovery_ms: 1500 }, congestion_control: 'cubic',
    }));
  }, config);
  await admin.waitForFunction(() => JSON.parse(node.path_diagnostics()).relayHome.connectedCount > 0);
  await admin.evaluate(async () => { await node.export_paper_recovery_card(true); });
  await call(admin, 'acknowledge_recovery_saved');
  const invitation = await call(admin, 'invitation');
  const member = await profile();
  await start(member, 'join', invitation);
  assert.equal(await call(member, 'request_join', false), 'AwaitingApproval');
  const [original] = await requests(admin);
  await call(admin, 'approve_admission', original.applicant, original.request);

  // Observe the applicant's actual pre-SAVE outbox entry, without changing
  // its transaction or constructing a receipt from the provider's state.
  await member.evaluate(async () => {
    const put = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function (value, key) {
      if (key === 'state' || key === 'replica-metadata') {
        const pending = JSON.parse(value).admission?.pending_receipts;
        if (pending?.length) window.retry = pending;
      }
      return put.apply(this, arguments);
    };
    try {
      if (await node.request_join(false) !== 'Complete' || !window.retry)
        throw new Error('missing durable admission');
    } finally {
      IDBObjectStore.prototype.put = put;
    }
  });

  const pressure = await profile();
  await start(pressure, 'join', invitation);
  assert.equal(await call(pressure, 'request_join', false), 'AwaitingApproval');
  const pending = (await requests(admin)).at(-1);
  await call(admin, 'reject_admission', pending.applicant, pending.request);
  assert.equal(await call(pressure, 'request_join', false), 'Rejected');
  await call(pressure, 'new_manual_attempt');
  const code = await call(admin, 'issue_precode', expire(), 1n);
  await call(admin, 'revoke_precode', code);
  await fill(admin, false);

  const fresh = await call(admin, 'issue_precode', expire(), 1n);
  assert.equal(await call(admin, 'precode_usage', fresh), 0n);
  const seeded = i => code.slice(0, 192) + i.toString(16).padStart(2, '0') + '00'.repeat(31);
  await assert.rejects(call(admin, 'precode_usage', seeded(0)));
  assert.equal(await call(admin, 'precode_usage', seeded(1)), 0n);
  assert.equal(await call(pressure, 'request_join', false), 'AwaitingApproval');
  const after = await requests(admin);
  assert.equal(after.length, capacity);
  assert(!after.some(row => row.request === original.request));
  assert.equal(after[0].request, '00'.repeat(16));
  const next = after.at(-1);
  await call(admin, 'reject_admission', next.applicant, next.request);
  assert.equal(await call(pressure, 'request_join', false), 'Rejected');
  await call(pressure, 'new_manual_attempt');

  const passphrase = randomUUID();
  const backup = await call(admin, 'prepare_node_replacement', passphrase);
  const restored = await profile();
  await start(restored, 'restore_node_replacement', backup, passphrase);
  assert.equal(JSON.parse(await call(restored, 'forwarding_status')).channel_buffers.policy.recovery_ms, 1500);
  assert.equal(JSON.parse(await call(restored, 'resource_configuration')).congestion_control, 'cubic');
  const qualified = await call(restored, 'complete_node_replacement', await call(member, 'id'));
  assert.equal(JSON.parse(qualified).ready, true);
  const before = await requests(restored);
  assert.equal(before.length, capacity);
  assert(before.every(row => row.rejected && !row.approved));
  await call(member, 'close');
  await member.evaluate(() => editStore(store => {
    const read = store.get('state');
    read.onsuccess = () => {
      const key = JSON.parse(read.result).metadata ? 'replica-metadata' : 'state';
      const snapshot = store.get(key);
      snapshot.onsuccess = () => {
        const current = JSON.parse(snapshot.result);
        current.admission.pending_receipts = window.retry;
        store.put(JSON.stringify(current), key);
      };
    };
  }));
  await call(restored, 'close');
  // The pending receipt must travel with the applicant, not this profile.
  await member.evaluate(async config => {
    window.node = await Network.start(config);
  }, config);
  const secondBackup = await call(member, 'prepare_node_replacement', passphrase);
  await start(restored, 'start');
  const applicant = await profile();
  await start(applicant, 'restore_node_replacement', secondBackup, passphrase);
  assert.equal(JSON.parse(await call(applicant, 'complete_node_replacement',
    await call(restored, 'id'))).ready, true);
  await applicant.waitForFunction(request => {
    const reply = JSON.parse(node.path_diagnostics()).admissionReceipt;
    return reply?.request_id === request && reply.status === 'confirmed';
  }, original.request);
  assert.deepEqual(await requests(restored), before);

  // All 1,024 deliveries now represent rejections, including the last
  // real request. The oldest one should make room on the restored node.
  assert.equal(await call(pressure, 'request_join', false), 'AwaitingApproval');
  const renewed = await requests(restored);
  assert.equal(renewed.length, capacity);
  assert.equal(renewed[0].request, before[1].request);
  const latest = renewed.at(-1);
  await call(restored, 'reject_admission', latest.applicant, latest.request);
  assert.equal(await call(pressure, 'request_join', false), 'Rejected');
  await call(pressure, 'new_manual_attempt');

  await fill(restored, true);
  const active = await requests(restored);
  assert.equal(active.length, capacity);
  assert(active.every(row => !row.rejected && !row.approved));
  await assert.rejects(call(restored, 'precode_invitation', expire(), 1n), /no admission slot/);
  // Observe the provider's reason as well as the applicant-side failure:
  // a connectivity failure must not pass the full-budget assertion.
  await restored.evaluate(() => {
    window.result = node.serve_admission(false).then(() => 'accepted', String);
  });
  await assert.rejects(call(pressure, 'request_join', false));
  assert.match(await restored.evaluate(() => window.result), /no admission slot/);
  await call(restored, 'close');
  await start(restored, 'start');
  assert.deepEqual(await requests(restored), active);
  assert.equal(await call(restored, 'precode_usage', seeded(0)), 0n);
  await call(restored, 'revoke_precode', seeded(0));
  const link = await call(restored, 'precode_invitation', expire(), 2n);
  const prefix = 'miocube://invite/';
  assert(link.startsWith(prefix));
  const { precode } = JSON.parse(Buffer.from(link.slice(prefix.length), 'base64url').toString());
  await assert.rejects(call(restored, 'precode_usage', seeded(0)));
  assert.equal(await call(restored, 'precode_usage', precode), 0n);

  const recipient = await profile();
  await start(recipient, 'join', link);
  await restored.evaluate(() => {
    window.result = node.serve_admission(true).then(() => 'accepted', String);
  });
  await assert.rejects(call(recipient, 'request_join', false));
  assert.match(await restored.evaluate(() => window.result), /no admission slot/);
  await call(restored, 'close');
  await start(restored, 'start');
  assert.equal(await call(restored, 'precode_usage', precode), 0n);
  assert.deepEqual(await requests(restored), active);
  assert.equal(JSON.parse(await call(restored, 'forwarding_status')).channel_buffers.policy.recovery_ms, 1500);
  // Delivery slots are independent of code slots.
  await call(restored, 'reject_admission', active[0].applicant, active[0].request);
  assert.equal(await call(pressure, 'request_join', false), 'AwaitingApproval');
  const deliveries = await requests(restored);
  assert.equal(deliveries[0].request, active[1].request);
  const last = deliveries.at(-1);
  await call(restored, 'reject_admission', last.applicant, last.request);
  assert.equal(await call(recipient, 'request_join', true), 'PendingMaterials');
  assert.equal(await call(recipient, 'request_join', false), 'Complete');
  assert.equal(await call(restored, 'precode_usage', precode), 1n);
  for (const page of [restored, applicant, pressure, recipient]) await call(page, 'close');
  console.log('MioCube: terminal eviction, restored DONE and active capacity verified');
} finally {
  await browser.close();
  server.close();
}
