// MIOCUBE_WEB_APP_DIR=<assembled web-app> MIOCUBE_TEST_RELAY=<relay> node startup-recovery.mjs
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { chromium } from 'playwright-core';

export async function withWorkbench(run) {
  const root = path.resolve(process.env.MIOCUBE_WEB_APP_DIR);
  const { mime } = JSON.parse(await readFile(path.join(root, 'release.json'), 'utf8'));
  const server = createServer(async (req, res) => {
    try {
      const url = new URL(req.url, 'http://localhost');
      const name = url.pathname.slice(1) || 'index.html';
      if (!Object.hasOwn(mime, name) || !path.resolve(root, name).startsWith(root + path.sep))
        return res.writeHead(404).end();
      let bytes = await readFile(path.join(root, name));
      // Leave the actual shell intact; let each test choose when to bind it.
      if (name === 'index.html' && url.search === '?sdk')
        bytes = bytes.toString().replace('<script type="module" src="./miocube_web_host.js"></script>', '');
      res.writeHead(200, { 'Content-Type': mime[name], 'Cache-Control': 'no-store' }).end(bytes);
    } catch {
      res.writeHead(500).end();
    }
  });
  const browser = await chromium.launch({ executablePath: process.env.MIOCUBE_CHROMIUM || undefined });
  try {
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    const origin = 'http://127.0.0.1:' + server.address().port;
    async function profile(context) {
      const owner = context ?? await browser.newContext();
      const page = await owner.newPage();
      await page.goto(origin + '/?sdk');
      await page.evaluate(async () => {
        const sdk = await import('./pkg/miocube_browser.js');
        await sdk.default();
        window.Network = sdk.BrowserNetwork;
        window.store = async (mode, action) => {
          const db = await new Promise((resolve, reject) => {
            const req = indexedDB.open('miocube-browser-network', 1);
            req.onsuccess = () => resolve(req.result);
            req.onerror = () => reject(req.error);
          });
          try {
            return await new Promise((resolve, reject) => {
              const tx = db.transaction('node', mode);
              const req = action(tx.objectStore('node'));
              tx.oncomplete = () => resolve(req.result);
              tx.onabort = () => reject(tx.error);
            });
          } finally {
            db.close();
          }
        };
      });
      return page;
    }
    await run(profile);
  } finally {
    await browser.close();
    server.close();
  }
}

export const call = (page, method, ...args) =>
  page.evaluate(([method, args]) => node[method](...args), [method, args]);
export const status = async page => JSON.parse(await call(page, 'state_snapshot')).status;
export const online = page => page.waitForFunction(() => JSON.parse(node.path_diagnostics()).relayHome.ready);
export const close = page => page.evaluate(async () => {
  await node.close();
  node.free();
  delete window.node;
});

export async function start(page, method = 'start', invitation, options = {}) {
  const relay = process.env.MIOCUBE_TEST_RELAY;
  assert.ok(relay, 'set MIOCUBE_TEST_RELAY to a reachable test relay');
  const config = JSON.stringify({ relays: [relay], rtc_enabled: false, ...options });
  await page.evaluate(async ([method, config, invitation]) => {
    window.node = await Network[method](config, invitation);
  }, [method, config, invitation]);
}

export async function admit(admin, member, reload) {
  await start(member, 'join', await call(admin, 'invitation'));
  const { request_id } = (await status(member)).admission_attempt;
  assert.equal((await status(member)).admission_attempt.progress, 'Created');
  await reload?.('尚未确认申请送达');
  assert.equal(await call(member, 'request_join', false), 'AwaitingApproval');
  assert.deepEqual((await status(member)).admission_attempt, { request_id, progress: 'Delivered' });
  await reload?.('申请已送达，正在等待管理员审批');
  await call(admin, 'approve_admission', await call(member, 'id'), request_id);
  await call(member, 'request_join', true);
  assert.deepEqual((await status(member)).admission_attempt, { request_id, progress: 'Authorized' });
  await reload?.('正在完成加入');
  assert.equal(await call(member, 'request_join', false), 'Complete');
  assert.deepEqual((await status(member)).admission_attempt, { request_id, progress: 'Complete' });
}

export async function allowFiles(provider, allowed, guests = false) {
  const id = await call(provider, 'id');
  const { policies } = JSON.parse(await call(provider, 'service_status'));
  const current = policies.find(row => row.provider === id && row.service === 'files');
  return call(provider, 'set_service_rule', id, 'files', current?.revision,
    JSON.stringify({ members: false, guests, allowed, denied: [] }));
}

async function offlineReopen(page) {
  const before = await status(page);
  await close(page);
  let blocked = true;
  await page.context().routeWebSocket('**/*', socket => blocked ? socket.close() : socket.connectToServer());
  await start(page, 'start', undefined, { maintenance: { contact_timeout_ms: 100 } });
  const after = await status(page);
  for (const key of ['network', 'genesis', 'id', 'stage', 'admission_attempt'])
    assert.deepEqual(after[key], before[key], key);
  assert.equal(JSON.parse(await call(page, 'path_diagnostics')).relayHome.ready, false);
  return () => { blocked = false; };
}

async function renewMigration(profile) {
  const source = await profile();
  const destination = await profile();
  for (const page of [source, destination]) {
    await start(page, 'create');
    await page.evaluate(() => node.export_paper_recovery_card(true));
    await call(page, 'acknowledge_recovery_saved');
  }
  const old = await status(source);
  const target = await status(destination);
  const token = link => JSON.parse(Buffer.from(link.slice('miocube://invite/'.length),
    'base64url').toString()).precode;
  const expires = BigInt(Math.floor(Date.now() / 1000) + 3);
  const first = await call(destination, 'precode_invitation', expires, 2n);
  await close(destination);
  const begun = JSON.parse(await call(source, 'begin_network_migration', first));
  await close(source);
  await start(source);
  await source.waitForFunction(until => Date.now() >= until, Number(expires) * 1000);
  await start(destination);
  await online(destination);
  const progress = async () => JSON.parse(await call(source, 'migration_progress'));
  assert.equal((await progress()).admission.request_id, begun.admission.request_id);
  assert.equal((await status(source)).network, old.network);
  const fresh = await call(destination, 'precode_invitation',
    BigInt(Math.floor(Date.now() / 1000) + 3600), 2n);
  const renewed = JSON.parse(await call(source, 'begin_network_migration', fresh));
  assert.notEqual(renewed.admission.request_id, begun.admission.request_id);
  await source.waitForFunction(() => JSON.parse(node.migration_progress()).switched);
  assert.equal(await call(destination, 'precode_usage', token(first)), 0n);
  assert.equal(await call(destination, 'precode_usage', token(fresh)), 1n);
  await close(source);
  await start(source);
  assert.equal((await progress()).replacement, 'ConfirmSourceExit');
  await assert.rejects(call(source, 'prepare_node_replacement', 'test migration departure'),
    /old network membership remains active/);
  const active = await status(source);
  assert.equal(active.network, target.network);
  assert.equal(active.id, old.id);
  assert.equal(active.stage, 'Complete');
  await close(source);
  await close(destination);
}

async function recovery(profile) {
  const creator = await profile();
  await start(creator, 'create');
  const original = await status(creator);
  assert.equal(original.stage, 'AwaitingRecoverySave');
  // Encryption completed, but the page disappeared before requesting download.
  await creator.evaluate(async () => {
    window.undelivered = await node.export_recovery_in_worker('delivery boundary test');
  });
  assert.equal((await status(creator)).recovery_exported, false);
  await close(creator);
  await start(creator);
  await assert.rejects(creator.evaluate(() => node.record_recovery_delivery(undelivered)));
  await assert.rejects(call(creator, 'acknowledge_recovery_saved'), /export the recovery card first/);
  assert.equal((await status(creator)).recovery_exported, false);
  await creator.evaluate(async () => { window.card = await node.export_paper_recovery_card(true); });
  const reconnect = await offlineReopen(creator);
  const next = await profile(creator.context());
  await assert.rejects(start(next), /already active/);
  assert.ok(await creator.evaluate(async () => {
    const checked = JSON.parse(Network.inspect_recovery_card(card, undefined, true));
    const { network, genesis } = JSON.parse(node.status());
    return checked.network === network && checked.genesis === genesis
      && card === await node.export_paper_recovery_card(true);
  }));
  await call(creator, 'acknowledge_recovery_saved');
  await call(creator, 'set_device_display_name', 'Offline alias');
  await close(creator);
  await start(next, 'start', undefined, { maintenance: { contact_timeout_ms: 10000 } });
  assert.equal((await status(next)).id, original.id);
  assert.equal((await status(next)).display_name, 'Offline alias');
  assert.equal((await status(next)).stage, 'Complete');
  reconnect();
  await online(next);
  const member = await profile();
  async function reload(page, heading) {
    const attempt = (await status(page)).admission_attempt;
    await close(page);
    const shell = await page.context().newPage();
    await shell.goto(new URL('/', page.url()).href);
    await shell.getByText(heading, { exact: true }).waitFor();
    await shell.evaluate(async () => (await import('./miocube_web_host.js')).closeNode());
    await shell.close();
    await start(page);
    await online(page);
    assert.deepEqual((await status(page)).admission_attempt, attempt);
  }
  await admit(next, member, heading => reload(member, heading));
  await reload(member, '文件传输');
  await offlineReopen(member);

  const rejected = await profile();
  await start(rejected, 'join', await call(next, 'invitation'));
  await call(rejected, 'request_join', false);
  const old = (await status(rejected)).admission_attempt;
  const unblock = await offlineReopen(rejected);
  await assert.rejects(call(rejected, 'request_join', false));
  assert.deepEqual((await status(rejected)).admission_attempt, old);
  unblock();
  await close(rejected);
  await start(rejected, 'start', undefined, { maintenance: { contact_timeout_ms: 10000 } });
  await call(next, 'reject_admission', await call(rejected, 'id'), old.request_id);
  assert.equal(await call(rejected, 'request_join', false), 'Rejected');
  await reload(rejected, '管理员已拒绝本次申请');
  await call(rejected, 'new_manual_attempt');
  assert.notEqual((await status(rejected)).admission_attempt.request_id, old.request_id);
  await allowFiles(next, [await call(member, 'id')], true);
  const guest = await profile();
  const endedLink = await call(next, 'issue_guest', JSON.stringify({ id: original.id, addrs: [] }),
    BigInt(Math.floor(Date.now() / 1000) + 3600));
  const inventory = async () => JSON.parse(await call(next, 'service_status')).guests;
  const [ended] = await inventory();
  assert.ok(endedLink && ended.can_revoke);
  await call(next, 'revoke_guest', ended.invitation);
  const link = await call(next, 'issue_guest', JSON.stringify({ id: original.id, addrs: [] }),
    BigInt(Math.floor(Date.now() / 1000) + 5));
  const cursor = JSON.parse(await call(next, 'state_snapshot')).cursor;
  await start(guest, 'join_guest', link);
  await guest.waitForFunction(() => JSON.parse(node.status()).stage === 'GuestExpired');
  await offlineReopen(guest);
  const rows = await inventory();
  assert.equal(rows.find(row => row.invitation === ended.invitation).phase, 'ended');
  assert.ok(rows.some(row => row.phase === 'expired' && !row.can_revoke));
  assert.notEqual(JSON.parse(await call(next, 'state_snapshot')).cursor, cursor);

  const fresh = await profile();
  await assert.rejects(start(fresh, 'create', undefined, { relays: [] }), /no allowed browser relay/);
  await fresh.evaluate(() => store('readwrite', table => table.put('{broken', 'state')));
  await assert.rejects(start(fresh), /materials corrupt/);
  await close(next);
  await start(next, 'start', undefined, { relays: [] });
  const home = JSON.parse(await call(next, 'path_diagnostics')).relayHome;
  assert.equal(home.ready, false);
  assert.equal(home.publishedCount, 0);
  await renewMigration(profile);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href)
  await withWorkbench(recovery);
