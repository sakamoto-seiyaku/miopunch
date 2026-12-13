// Use the same assembled release and test relay as startup-recovery.mjs.
// Hold only the remote response boundaries. The workbench, observer,
// membership, file traffic, mutable writes and Web Locks are real.
import assert from 'node:assert/strict';
import { admit, allowFiles, call, close, start, status, withWorkbench } from './startup-recovery.mjs';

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
  await admin.evaluate(async rule => {
    await command('rule', rule);
    await command('rule', rule);
  }, {provider, service: 'files', revision, allow: true});
  await stop(admin);
  assert.deepEqual(await admin.evaluate(() => writes), []);

  const reopened = await profile(admin.context());
  await start(reopened);
  assert.equal((await status(reopened)).id, provider);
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
  await close(next);
  await next.goto(new URL('/', next.url()).href);
  await next.getByText('尚未确认申请送达', {exact: true}).waitFor();
});
