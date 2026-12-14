// Use the same assembled release and test relay as startup-recovery.mjs.
// Hold only the remote response boundaries. The workbench, observer,
// membership, file traffic, mutable writes and Web Locks are real.
import assert from 'node:assert/strict';
import { admit, allowFiles, call, close, online, start, status, withWorkbench } from './startup-recovery.mjs';

async function fileNames(sender, provider) {
  for (const [original, expected] of [
    ['.gitignore', '.gitignore'], ['gitignore', 'gitignore'],
    ['a'.repeat(240) + '.txt', 'a'.repeat(240) + '.txt'],
    ['.gitignore', '.gitignore (2)'],
  ]) {
    const id = await sender.evaluate(([provider, name, content]) =>
      node.send_file(provider, new File([content], name)), [provider, original, expected]);
    await sender.waitForFunction(id => JSON.parse(node.file_status()).tasks.some(task =>
      task.id === id && ['complete', 'failed', 'not_sent', 'cancelled'].includes(task.state)), id);
    const row = JSON.parse(await call(sender, 'file_status')).tasks.find(task => task.id === id);
    assert.equal(row.state, 'complete');
    assert.equal(row.name, original);
    assert.equal(row.receipt.saved_name, expected);
  }
}

async function refuseUnsupportedGuest(issuer, applicant) {
  const provider = await call(issuer, 'id');
  await call(issuer, 'set_service_rule', provider, 'clipboard', undefined,
    JSON.stringify({members: false, guests: true, allowed: [], denied: []}));
  const invite = await call(issuer, 'issue_service_guest', JSON.stringify({id: provider, addrs: []}),
    'clipboard', BigInt(Math.floor(Date.now() / 1000) + 600));
  await start(applicant);
  const before = await status(applicant);
  await close(applicant);
  await applicant.evaluate(async () => { window.host = await import('./miocube_web_host.js'); });
  await applicant.waitForFunction(() => window.__miocubeWebHost?.nodeReady);
  await applicant.evaluate(async invite => {
    await host.dispatch(JSON.stringify(['join', invite, 'Guest']));
  }, invite);
  await applicant.getByText('此浏览器无法使用受邀功能，请用支持该功能的设备打开原邀请。', {exact: true}).waitFor();
  await applicant.evaluate(() => host.closeNode());
  await start(applicant);
  assert.equal((await status(applicant)).id, before.id);
  assert.equal((await status(applicant)).network, null);
  const guest = JSON.parse(await call(issuer, 'service_status')).guests.find(row => row.service === 'clipboard');
  assert.equal(guest.phase, 'pending');
  assert.equal(guest.guest, null);
  await close(applicant);
}

async function restoreThenLeave(profile) {
  const [creator, member, restored] = await Promise.all([profile(), profile(), profile()]);
  await start(creator, 'create', undefined, {host_device_name: 'Same name', device_alias: 'Same name'});
  await call(creator, 'export_paper_recovery_card', true);
  await call(creator, 'acknowledge_recovery_saved');
  await admit(creator, member);
  const creatorId = await call(creator, 'id');
  const passphrase = 'browser replacement qualification';
  await close(member);
  const backup = await call(creator, 'prepare_node_replacement', passphrase);
  await close(creator);

  const config = JSON.stringify({relays: [process.env.MIOCUBE_TEST_RELAY], rtc_enabled: false,
    maintenance: {exploration_interval_ms: 500, contact_timeout_ms: 2_000, path_retry_base_ms: 500}});
  await restored.evaluate(async ([config, backup, passphrase]) => {
    window.node = await Network.restore_node_replacement(config, backup, passphrase);
  }, [config, backup, passphrase]);
  assert.equal((await status(restored)).stage, 'RestoringAuthorization');
  await close(restored);
  await start(restored, 'start', undefined, JSON.parse(config));
  assert.equal((await status(restored)).stage, 'RestoringAuthorization');
  await start(member, 'start', undefined, JSON.parse(config));
  await online(member);
  await restored.waitForFunction(() => JSON.parse(node.status()).stage === 'Complete');
  const saved = JSON.parse(await call(restored, 'node_replacement_status'));
  assert.equal(saved.ready, true);
  assert.ok(saved.restoration.receipt);
  await close(restored);
  await start(restored, 'start', undefined, {host_device_name: 'Other machine'});
  const reopened = await status(restored);
  assert.equal(reopened.id, creatorId);
  assert.equal(reopened.display_name, 'Same name');
  assert.equal(reopened.has_alias, true);
  assert.deepEqual(JSON.parse(await call(restored, 'node_replacement_status')).restoration.receipt,
    saved.restoration.receipt);

  await close(restored);
  const session = await call(member, 'begin_management_session');
  const record = await call(member, 'leave', session);
  const departure = async () => JSON.parse(await call(member, 'device_operations')).operations
    .find(operation => operation.record === record);
  assert.equal((await status(member)).stage, 'Removed');
  assert.equal((await departure()).first_delivery.stage, 'pending');
  await close(member);
  await start(member, 'start', undefined, JSON.parse(config));
  assert.equal((await departure()).first_delivery.stage, 'pending');
  await start(restored);
  await online(restored);
  await member.waitForFunction(record => JSON.parse(node.device_operations()).operations
    .some(op => op.record === record && op.first_delivery?.stage === 'confirmed'), record);
  const originals = JSON.parse(await call(restored, 'admission_material_receipt')).records;
  assert.equal(originals.filter(id => id === record).length, 1);
  await close(member);
  await start(member);
  assert.equal((await departure()).first_delivery.recipient, creatorId);
  await close(member);
  await close(restored);
}

async function relayChoiceThroughMigration(profile) {
  const [mover, destination] = await Promise.all([profile(), profile()]);
  for (const page of [mover, destination]) {
    await start(page, 'create', undefined, {maintenance: {
      exploration_interval_ms: 500, contact_timeout_ms: 5_000, path_retry_base_ms: 500,
    }});
    await call(page, 'export_paper_recovery_card', true);
    await call(page, 'acknowledge_recovery_saved');
  }
  const source = (await status(mover)).network;
  const target = (await status(destination)).network;
  const invitation = await call(destination, 'invitation');
  const {admission} = JSON.parse(await call(mover, 'begin_network_migration', invitation));
  await mover.waitForFunction(() => JSON.parse(node.migration_progress()).admission?.progress === 'Delivered');
  assert.equal(await call(mover, 'member_data_relay_enabled'), true);
  await call(mover, 'set_member_data_relay_enabled', false);
  assert.equal((await status(mover)).network, source);
  await call(destination, 'approve_admission', await call(mover, 'id'), admission.request_id);
  await mover.waitForFunction(() => JSON.parse(node.migration_progress()).switched);
  async function check(enabled) {
    assert.equal((await status(mover)).network, target);
    assert.equal(await call(mover, 'member_data_relay_enabled'), enabled);
    assert.equal(JSON.parse(await call(mover, 'resource_configuration')).member_data_relay_disabled, !enabled);
  }
  await check(false);
  await close(mover);
  await start(mover);
  await check(false);
  await call(mover, 'set_member_data_relay_enabled', true);
  await check(true);
  await close(mover);
  await close(destination);
}

async function mount(page) {
  await page.evaluate(async () => {
    const proto = Network.prototype;
    const { cancellation_handle, close, free, edit_service_rule } = proto;
    window.events = [];
    window.writes = [];
    let release;
    const response = new Promise(resolve => { release = resolve; });
    window.releaseResponse = release;
    let active = false;
    proto.cancellation_handle = function () {
      events.push('bind');
      const handle = cancellation_handle.call(this);
      const cancel = handle.cancel.bind(handle);
      handle.cancel = () => {
        events.push('cancel');
        cancel();
        release();
      };
      return handle;
    };
    proto.close = function () {
      events.push(active ? 'borrow conflict' : 'close');
      return close.call(this);
    };
    proto.free = function () {
      events.push('free');
      free.call(this);
    };
    const delayed = Promise.withResolvers();
    window.completeOld = () => delayed.resolve(new TextEncoder().encode('old target'));
    proto.forward_exchange = async function (_peer, protocol, target, _body, size) {
      const port = Number(target.split(':').at(-1));
      if (protocol === 'udp') {
        if (size !== undefined) throw new Error('unexpected UDP response size');
        if (port === 8103) throw new Error('response too large');
        if (port === 8104) throw new Error('timeout');
        return new Uint8Array([0, 1, 4097][port - 8100]).fill(97);
      }
      if (port === 8001) return new TextEncoder().encode('A');
      if (port === 8002) throw new Error('connection failed');
      if (port === 8003) {
        events.push('old target');
        return delayed.promise;
      }
      if (port === 8004) return new TextEncoder().encode('B');
      events.push('forward');
      active = true;
      await response;
      active = false;
      events.push('response');
      return new TextEncoder().encode('late response');
    };
    proto.begin_web_response = async () => JSON.stringify({id: '41', pending: true});
    proto.read_web_binary = async id => {
      if (id !== '41') throw new Error('unexpected Web request slot');
      events.push('poll');
      return undefined;
    };
    proto.edit_service_rule = async function (...args) {
      if (active) events.push('borrow conflict');
      const revision = await edit_service_rule.apply(this, args);
      writes.push({previous: args[2], revision});
      return revision;
    };
    proto.request_join = async () => {
      active = true;
      events.push('admission');
      await response;
      events.push('response');
      active = false;
    };
    window.host = await import('./miocube_web_host.js');
    window.command = (...args) => host.dispatch(JSON.stringify(args));
  });
  await page.waitForFunction(() => window.__miocubeWebHost?.nodeReady);
}

async function exchangePanels(page, peer) {
  await page.getByText('打开设备', {exact: true}).first().click();
  const submit = (protocol, port) => page.evaluate(([peer, protocol, port]) =>
    command('forward', { peer, protocol, target: '127.0.0.1:' + port, input: 'q',
      ...(protocol === 'tcp' ? { size: 1 } : {}) }), [peer, protocol, port]);
  const result = text => page.getByText(text).first().waitFor();
  await submit('tcp', 8001);
  await result(/8001 · 收到 1 字节\s*A/);
  await submit('tcp', 8002);
  await result(/8002 · (?!正在等待|收到)/);
  assert.equal(await page.getByText(/8001 · 收到/).count(), 0);
  await submit('tcp', 8003);
  await page.waitForFunction(() => events.includes('old target'));
  await submit('tcp', 8004);
  await result(/8004 · 收到 1 字节\s*B/);
  await page.evaluate(() => completeOld());
  for (const [i, bytes] of [0, 1, 4097].entries()) {
    await submit('udp', 8100 + i);
    await result('127.0.0.1:' + (8100 + i) + ' · 收到 ' + bytes + ' 字节');
  }
  await result('仅预览前 4096 字节');
  await submit('udp', 8103);
  await result('8103 · 回复超过单次交换上限');
  await submit('udp', 8104);
  await result(/8104 · (?!正在等待|收到)/);
  await result(/8004 · 收到 1 字节\s*B/);
  assert.equal(await page.getByText('old target').count(), 0);
  await page.getByText('返回设备', {exact: true}).click();
}

async function stop(page) {
  const events = await page.evaluate(async () => {
    const first = host.closeNode();
    await Promise.all([first, host.closeNode(), command('invite')]);
    await new Promise(resolve => setTimeout(resolve, 120));
    if (document.querySelector('dialog[open]')) throw new Error('retired dialog opened');
    return window.events;
  });
  assert.equal(events.filter(x => x === 'close').length, events.filter(x => x === 'bind').length);
  assert.equal(events.filter(x => x === 'free').length, events.filter(x => x === 'bind').length);
  assert.deepEqual(events.slice(-4), ['cancel', 'response', 'close', 'free']);
  assert.ok(!events.includes('borrow conflict'));
  assert.equal(await page.evaluate(() => __miocubeWebHost.nodeReady), false);
}

await withWorkbench(async profile => {
  const admin = await profile();
  const member = await profile();
  await start(admin, 'create');
  await admin.evaluate(async () => { await node.export_paper_recovery_card(true); });
  await call(admin, 'acknowledge_recovery_saved');
  await admit(admin, member);
  const provider = await call(admin, 'id');
  const peer = await call(member, 'id');
  const revision = await allowFiles(admin, [peer]);
  for (const service of ['tcp_forward', 'udp_forward']) {
    await call(member, 'set_service_rule', peer, service, undefined,
      JSON.stringify({ members: false, guests: false, allowed: [provider], denied: [] }));
  }
  await call(member, 'sync_services', provider);
  await refuseUnsupportedGuest(admin, await profile());
  const invitation = await call(admin, 'invitation');
  await close(admin);
  await mount(admin);
  await admin.evaluate(() => command('receive', true));
  await admin.getByText('停止接收', {exact: true}).waitFor();
  await call(member, 'sync_services', provider);
  await exchangePanels(admin, peer);
  await admin.evaluate(async peer => {
    await command('forward', {peer, protocol: 'tcp', input: 'hello', size: 32, target: '127.0.0.1:8080'});
    await command('web', {peer, url: 'http://localhost/'});
  }, peer);
  await admin.waitForFunction(() => events.includes('forward') && events.includes('poll'));
  // No Full sync after the edit: ordinary background contact carries the name.
  await call(member, 'set_device_display_name', 'Renamed during request');
  await admin.getByText('Renamed during request', {exact: true}).waitFor();
  await member.evaluate(peer => node.send_file(peer, new File(['hello'], 'progress.txt')), provider);
  await admin.getByText('progress.txt · 已存入本站', {exact: true}).waitFor();
  await fileNames(member, provider);
  await admin.evaluate(async rule => {
    await command('rule', rule);
    await command('rule', rule);
  }, {provider, service: 'files', revision, allow: true});
  await stop(admin);
  assert.deepEqual(await admin.evaluate(() => writes), []);

  const reopened = await profile(admin.context());
  await start(reopened);
  assert.equal((await status(reopened)).id, provider);
  for (const name of ['.gitignore', 'gitignore', 'a'.repeat(240) + '.txt', '.gitignore (2)']) {
    const contents = await reopened.evaluate(async name => {
      const file = await node.received_file(name);
      return [file.name, await file.text()];
    }, name);
    assert.deepEqual(contents, [name, name]);
  }
  await close(reopened);
  await mount(reopened);
  await reopened.evaluate(async rule => {
    await command('rule', rule);
    await command('rule', rule);
    await command('invite');
  }, {provider, service: 'files', revision, allow: true});
  await reopened.waitForFunction(() => document.getElementById('share').open);
  assert.deepEqual(await reopened.evaluate(() => writes.map(w => w.previous)), [revision]);
  assert.ok(!await reopened.evaluate(() => document.getElementById('preview').open));
  await reopened.evaluate(() => host.closeNode());

  const applicant = await profile();
  await start(applicant);
  await close(applicant);
  await mount(applicant);
  await applicant.evaluate(link => command('join', link, 'Applicant'), invitation);
  await applicant.waitForFunction(() => events.includes('admission'));
  await stop(applicant);
  const next = await profile(applicant.context());
  await start(next);
  assert.equal((await status(next)).admission_attempt.progress, 'Created');
  assert.equal((await status(next)).display_name, 'Applicant');
  assert.equal((await status(next)).has_alias, true);
  await close(next);
  await next.goto(new URL('/', next.url()).href);
  await next.getByText('尚未确认申请送达', {exact: true}).waitFor();
  await restoreThenLeave(profile);
  await relayChoiceThroughMigration(profile);
});
