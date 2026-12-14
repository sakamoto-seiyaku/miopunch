// Technical host only: independent real Chromium profiles and WASM nodes.
// Stdout is a private controller pipe; the controller redacts secret returns.
import { chromium } from 'playwright-core';
import http from 'node:http';
import readline from 'node:readline';
import { readFile, readdir, mkdir } from 'node:fs/promises';
import path from 'node:path';
import { createHash, generateKeyPairSync } from 'node:crypto';
import { checkWasmPackage } from './wasm-package.mjs';

const [packagePath, executablePath, privateDirectory] = process.argv.slice(2);
const packageRoot = path.resolve(packagePath);
const entry = checkWasmPackage(packageRoot) ?? (await readdir(packageRoot)).find(name => name.endsWith('.js'));
if (!entry) throw new Error('missing package entry');
const browserHost = new URL('../../platform/browser/', import.meta.url);
const actors = new Map();
const output = value => process.stdout.write(JSON.stringify(value, (_, item) => typeof item === 'bigint' ? Number(item) : item) + '\n');
const server = http.createServer(async (request, response) => {
  try {
    if (request.url === '/preview/docs') {
      return response.writeHead(302, {Location: '/preview/docs/'}).end();
    }
    if (request.url === '/preview/docs/') {
      return response.writeHead(200, {'Content-Type': 'text/html'}).end('<h1>Preview</h1>');
    }
    if (request.url === '/preview/bad-location') {
      return response.writeHead(302).end();
    }
    if (request.url === '/') {
      response.writeHead(200, { 'Content-Type': 'text/html' });
      response.end('<!doctype html><title>MioCube technical onboarding host</title>');
      return;
    }
    let resource = new URL(request.url, 'http://localhost').pathname;
    const hostResource = {'/file-host/': ['index.html', 'text/html'], '/file-host/entry.js': ['entry.js', 'text/javascript'],
      '/file-host/manifest.webmanifest': ['manifest.webmanifest', 'application/manifest+json']}[resource];
    if (hostResource) {
      const [document, mime] = hostResource;
      response.writeHead(200, { 'Content-Type': mime });
      response.end(await readFile(new URL(document, browserHost)));
      return;
    }
    if (resource.startsWith('/file-host/pkg/')) {
      resource = resource.slice('/file-host/pkg'.length);
      if (resource === '/compiled.js') resource = '/' + entry;
    }
    const file = path.resolve(packageRoot, '.' + resource);
    if (!file.startsWith(packageRoot + path.sep)) throw new Error('outside owned package');
    const content = await readFile(file);
    response.writeHead(200, { 'Content-Type': file.endsWith('.wasm') ? 'application/wasm' : 'text/javascript' });
    response.end(content);
  } catch {
    response.writeHead(404); response.end();
  }
});
// A loopback target for an admitted Native Web provider. Send the close in
// the same flight as the upgrade, before any consumer close can be enqueued.
server.on('upgrade', (request, socket) => {
  const key = request.headers['sec-websocket-key'];
  if (request.url !== '/socket-close' || !key) return socket.destroy();
  const accept = createHash('sha1').update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.on('error', () => socket.destroy());
  socket.setTimeout(7000, () => socket.destroy());
  socket.resume();
  socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n' +
    `Sec-WebSocket-Accept: ${accept}\r\n\r\n`);
  socket.end(Buffer.from([0x88, 2, 0x03, 0xe8]));
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const address = `http://127.0.0.1:${server.address().port}/`;
await mkdir(privateDirectory, { recursive: true, mode: 0o700 });

async function load(actor) {
  if (process.env.MIOCUBE_BROWSER_TEST_PAGE_ERRORS === '1') {
    actor.page.on('pageerror', error => process.stderr.write(`${error.stack ?? error}\n`));
    actor.page.on('console', message => {
      if (message.type() === 'error') process.stderr.write(`${message.text()}\n`);
    });
  }
  await actor.page.goto(address, { waitUntil: 'domcontentloaded' });
  await actor.page.evaluate(async entry => {
    window.api = await import('/' + entry);
    await window.api.default();
  }, entry);
}

async function openProfile(name) {
  const context = await chromium.launchPersistentContext(path.join(privateDirectory, name), {
    executablePath, headless: true, args: ['--no-sandbox'], ignoreHTTPSErrors: false,
  });
  return { context, page: context.pages()[0] ?? await context.newPage() };
}

async function loadFileHost(page) {
  await page.goto(address + 'file-host/');
  await page.evaluate(() => window.miocube.ready);
}

async function closeOwner(page) {
  return page.evaluate(async () => {
    if (window.miocube) return window.miocube.close();
    await window.node?.close();
    return null;
  });
}

async function trySecondTab(page) {
  return page.evaluate(async () => {
    try {
      const state = await miocube.open();
      await miocube.close();
      return state.id;
    } catch (error) {
      if (String(error).includes('identity already active in another page')) return null;
      throw error;
    }
  });
}

// Independent stores keep the unredeemed, redeemed and ended invitations
// live across the same deadline. Only the installed WASM service tick runs.
async function guestLifecycle(browser, configuration) {
  const contexts = [];
  async function openNodePage() {
    const context = await browser.newContext();
    contexts.push(context);
    const page = await context.newPage();
    await load({ page });
    return page;
  }
  try {
    const issuer = await openNodePage();
    const cases = ['pending', 'active', 'ended'];
    const guests = await Promise.all(cases.map(openNodePage));
    const config = JSON.stringify(configuration);
    const invitations = await issuer.evaluate(async ([config, count]) => {
      const node = window.node = await window.api.BrowserNetwork.create(config);
      await node.export_paper_recovery_card(true);
      await node.acknowledge_recovery_saved();
      const rule = { members: false, guests: true, allowed: [], denied: [] };
      await node.set_service_rule(node.id(), 'tcp_forward', undefined, JSON.stringify(rule));
      const provider = JSON.stringify({ id: node.id(), addrs: [] });
      const expires = BigInt(Math.floor(Date.now() / 1000) + 15);
      const tickets = [];
      for (let i = 0; i < count; i++)
        tickets.push(await node.issue_service_guest(provider, 'tcp_forward', expires));
      return tickets;
    }, [config, cases.length]);
    await Promise.all(guests.map((page, i) => page.evaluate(async ([config, ticket, scenario]) => {
      const { BrowserNetwork } = window.api;
      const preflight = JSON.parse(BrowserNetwork.preflight_guest(ticket));
      if (preflight.service !== 'tcp_forward' || preflight.guest !== null)
        throw new Error('TCP invitation did not preflight as an unbound browser operation');
      const node = await BrowserNetwork.join_guest(config, ticket);
      const pending = scenario === 'pending';
      const end = scenario === 'ended';
      if (!pending) await node.redeem_guest();
      const { scope } = JSON.parse(node.guest_status());
      const deadline = scope.expires * 1000;
      const before = JSON.parse(node.state_snapshot());
      if (document.hidden || scope.service !== 'tcp_forward' ||
          before.status.stage !== (pending ? 'GuestPending' : 'GuestActive'))
        throw new Error(scenario + ': invalid foreground guest projection');

      const next = node.observe_state(before.cursor);
      const remaining = deadline - Date.now();
      if (remaining <= 0) throw new Error(scenario + ': expired before subscription');
      const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
      const twoTicks = 2000;
      const transition = end ? Promise.all([next, node.end_guest()]).then(([wire]) => wire) : next;
      const wire = await Promise.race([
        transition,
        delay(remaining + (end ? 0 : twoTicks)),
      ]);
      const terminal = end ? 'GuestEnded' : 'GuestExpired';
      const observedAt = Date.now();
      const timely = end ? observedAt < deadline : observedAt >= deadline && observedAt <= deadline + twoTicks;
      if (!wire || document.hidden || !timely)
        throw new Error(scenario + ': missed guest observation deadline');
      const after = JSON.parse(wire);
      if (after.status.stage !== terminal || BigInt(after.cursor) !== BigInt.asUintN(64, BigInt(before.cursor) + 1n))
        throw new Error(scenario + ': expected one terminal cursor change');

      const quiet = node.observe_state(after.cursor).then(() => 'changed', String);
      const until = Math.max(Date.now(), deadline) + twoTicks;
      if (await Promise.race([quiet, delay(until - Date.now())]) !== undefined)
        throw new Error(scenario + ': unchanged tick woke the observer');
      await node.close();
      if (await Promise.race([quiet, delay(twoTicks)]) !== 'browser node disconnected')
        throw new Error(scenario + ': close did not cancel the pending observer');
      node.free();
      const reopened = await BrowserNetwork.start(config);
      const fresh = JSON.parse(reopened.state_snapshot());
      if (fresh.status.id !== before.status.id || fresh.status.stage !== terminal || fresh.cursor === after.cursor)
        throw new Error(scenario + ': reopened guest lost its terminal phase or reused its cursor');
      await reopened.close();
      reopened.free();
    }, [config, invitations[i], cases[i]])));
    await closeOwner(issuer);
  } finally {
    await Promise.all(contexts.map(context => context.close()));
  }
}

async function pageLifecycle({context, page}, configuration) {
  await guestLifecycle(context.browser(), configuration);
  const other = await context.newPage();
  try {
    await loadFileHost(other);
    const id = await page.evaluate(async configuration => {
      if ('node' in miocube) throw new Error('page exposes the SDK owner');
      const { BrowserNetwork } = await import('./pkg/compiled.js');
      const prototype = BrowserNetwork.prototype;
      const { observe_state, enable_files, close, free } = prototype;
      const leased = async () => (await navigator.locks.query()).held
        .some(lock => lock.name === 'miocube-browser-network-v1');
      const status = document.querySelector('#status');
      const rendered = () => JSON.parse(status.textContent);

      // Delay delivery of a real pre-acknowledgement projection until the
      // new generation is visible. Never retain or export the SDK instance.
      const observed = Promise.withResolvers();
      const deliver = Promise.withResolvers();
      prototype.observe_state = function (cursor) {
        prototype.observe_state = observe_state;
        const next = observe_state.call(this, cursor);
        observed.resolve(next);
        return next.then(async value => { await deliver.promise; return value; });
      };
      const initial = await miocube.create(configuration);
      await miocube.exportPaperRecoveryCard(true);
      const delayed = JSON.parse(await observed.promise);
      if (delayed.status.recovery_saved) throw new Error('missing old recovery projection');
      await miocube.acknowledgeRecoverySaved();

      // A shared read in progress must finish before an exclusive edit.
      const readStarted = Promise.withResolvers();
      const finishRead = Promise.withResolvers();
      const originalRequests = prototype.admission_requests;
      prototype.admission_requests = async function () {
        prototype.admission_requests = originalRequests;
        readStarted.resolve();
        await finishRead.promise;
        return originalRequests.call(this);
      };
      const entered = Promise.withResolvers();
      const resume = Promise.withResolvers();
      const events = [];
      prototype.enable_files = async function () {
        prototype.enable_files = enable_files;
        const action = enable_files.call(this);
        entered.resolve();
        await Promise.all([action, resume.promise]);
        events.push('file');
      };
      prototype.close = async function () {
        events.push('close');
        if (!miocube.status().active || !rendered().active || !await leased())
          throw new Error('page retired before SDK close');
        await close.call(this);
        if (await leased() || !miocube.status().active || !rendered().active)
          throw new Error('incorrect lease release boundary');
        events.push('released');
      };
      prototype.free = function () {
        if (!miocube.status().active || !rendered().active) throw new Error('inactive before free');
        free.call(this);
        events.push('free');
      };
      const fresh = Promise.withResolvers();
      const observer = new MutationObserver(records => {
        for (const record of records) {
          for (const node of record.addedNodes) {
            const state = JSON.parse(node.textContent);
            if (!state.active) events.push('inactive');
            else if (state.id !== initial.id || !state.status.recovery_saved) events.push('stale');
            else if (state.status.display_name === 'Reopened') fresh.resolve();
            else events.push('active');
          }
        }
      });
      observer.observe(status, {childList: true});
      const read = miocube.admissionRequests();
      await readStarted.promise;
      const file = miocube.enableFiles();
      await new Promise(resolve => setTimeout(resolve, 0));
      if (prototype.enable_files === enable_files) throw new Error('writer bypassed shared read');
      finishRead.resolve();
      await read;
      await entered.promise;
      const first = miocube.close();
      const second = miocube.close();
      const [write, restart] = await Promise.allSettled([miocube.beginManagementSession(), miocube.open()]);
      if (write.status !== 'rejected' || restart.status !== 'rejected' || !miocube.status().active)
        throw new Error('closing page still accepts operations or published inactive early');

      window.finishPageClose = async () => {
        if (events.length || !await leased()) throw new Error('close overtook the file action');
        resume.resolve();
        const [, a, b] = await Promise.all([file, first, second]);
        const again = await miocube.close();
        if ([a, b, again, miocube.status(), rendered()].some(state => state.active !== false) ||
            events.join() !== 'file,close,released,free,inactive' || !document.querySelector('#file-tasks').hidden)
          throw new Error('page did not publish inactive once after SDK release and free');
        events.length = 0;
        prototype.close = close;
        prototype.free = free;
      };
      window.reopenSamePage = async () => {
        const reopened = await miocube.open();
        deliver.resolve();
        // A fresh update must still reach the page after the delayed one.
        await miocube.setDeviceDisplayName('Reopened');
        await fresh.promise;
        observer.disconnect();
        if (![reopened, miocube.status(), rendered()].every(state =>
          state.active && state.id === initial.id && state.status.recovery_saved) ||
            events.join() !== 'active' || miocube.status().status.display_name !== 'Reopened' ||
            !await leased() || document.querySelector('#file-tasks').hidden)
          throw new Error('same-page reopen lost the identity or rendered a stale projection');
        return reopened.id;
      };
      return initial.id;
    }, configuration);
    if (await trySecondTab(other) !== null) throw new Error('second tab opened during drain');
    await page.evaluate(() => window.finishPageClose());
    const acquired = await trySecondTab(other);
    const reopened = await page.evaluate(() => window.reopenSamePage());
    if (await trySecondTab(other) !== null) throw new Error('second tab opened during renewed lease');
    return { id, acquired, reopened };
  } finally { await other.close(); }
}

// Exercise the real standby worker, the Product Ping entry and the shared
// endpoint hook. No remote needs to complete a handshake to occupy a seat.
async function memberBuildBudget(browser, configuration) {
  const peers = Array.from({length: 9}, () => {
    const jwk = generateKeyPairSync('ed25519').publicKey.export({format: 'jwk'});
    return Buffer.from(jwk.x, 'base64url').toString('hex');
  });
  const context = await browser.newContext();
  try {
    const page = await context.newPage();
    await load({page});
    await page.evaluate(async ([configuration, peers]) => {
      const { BrowserNetwork } = window.api;
      const node = window.node = await BrowserNetwork.create(JSON.stringify({
        ...configuration, member_data_relay_disabled: true,
        maintenance: { exploration_interval_ms: 250, contact_timeout_ms: 12_000 },
      }));
      if (!node.hold_member_dials) throw new Error('requires miocube-test-hooks WASM');
      node.hold_member_dials(JSON.stringify(peers));
      await node.export_paper_recovery_card(true);
      await node.acknowledge_recovery_saved();
      const session = window.management = node.begin_management_session();
      for (const peer of peers.slice(0, 8)) await node.manage(session, 'add-member', peer);
    }, [configuration, peers]);
    await page.waitForFunction(() => Object.values(JSON.parse(node.member_dial_entries()))
      .filter(Boolean).length === 8, undefined, {timeout: 6_000});
    await page.evaluate(async ([first, ninth]) => {
      await node.manage(management, 'add-member', ninth);
      window.pings = [
        node.ping(first).then(() => 'replied', () => 'refused'),
        node.ping(ninth).then(() => 'replied', () => 'refused'),
      ];
    }, [peers[0], peers[8]]);
    // Let Ping cross the storage check while all eight endpoint hooks remain held.
    await page.evaluate(async ([first, ninth]) => {
      const settled = await Promise.race([
        ...pings,
        new Promise(resolve => setTimeout(resolve, 200)),
      ]);
      const entries = JSON.parse(node.member_dial_entries());
      if (settled || entries[first] !== 1 || entries[ninth] !== 0 ||
          Object.values(entries).filter(Boolean).length !== 8)
        throw new Error('foreground Ping bypassed the eight occupied seats or duplicated a dial');
      node.reject_held_member_dial(first);
    }, [peers[0], peers[8]]);
    await page.waitForFunction(ninth => JSON.parse(node.member_dial_entries())[ninth] === 1,
      peers[8], {timeout: 3_000});
    await page.evaluate(async ninth => {
      node.reject_held_member_dial(ninth);
      if ((await Promise.all(pings)).some(result => result !== 'refused'))
        throw new Error('the refused dial unexpectedly delivered a reply');
      await node.close();
      node.free();
    }, peers[8]);
    return {standbySeats: 8, foregroundQueued: true};
  } finally {
    await context.close();
  }
}

async function dispatch(command) {
  const { actor: name, op, args = [] } = command;
  if (op === 'close' && name === 'runner') {
    const cleanup = [];
    for (const [name, actor] of actors) {
      try {
        try {
          if (!actor.page.isClosed()) await closeOwner(actor.page);
        } finally {
          await actor.context.close();
        }
        cleanup.push({ actor: name, closed: true });
      } catch { cleanup.push({ actor: name, closed: false }); }
    }
    actors.clear();
    await new Promise(resolve => server.close(resolve));
    return { cleanup };
  }
  if (op === 'open' || op === 'open_file_host') {
    if (actors.has(name)) throw new Error('actor already exists');
    const actor = await openProfile(name);
    actors.set(name, actor);
    if (op === 'open_file_host') await loadFileHost(actor.page);
    else await load(actor);
    return { browserVersion: actor.context.browser().version(), normalPublicTrust: true };
  }
  const actor = actors.get(name);
  if (!actor) throw new Error('unknown actor');
  if (op === 'close') return closeOwner(actor.page);
  if (op === 'page_lifecycle') return pageLifecycle(actor, args[0]);
  if (op === 'member_build_budget') return memberBuildBudget(actor.context.browser(), args[0]);
  // Allow this origin on the local provider, then pass its peer ID to each case.
  if (op === 'web_socket_close_target') return address;
  if (op === 'web_preview_target') return address;
  if (op === 'web_preview_response') {
    return actor.page.evaluate(async ([peer, base]) => {
      async function complete(path) {
        const url = base + path;
        const {id} = JSON.parse(await node.begin_web_response(peer, JSON.stringify({url})));
        const decoder = new TextDecoder();
        const until = performance.now() + 10_000;
        let head, body = '';
        try {
          while (performance.now() < until) {
            const event = await node.read_web_binary(id);
            if (event === null) return {head, body: body + decoder.decode()};
            if (typeof event === 'string') head = JSON.parse(event);
            else if (event !== undefined) body += decoder.decode(event, {stream: true});
            else await new Promise(resolve => setTimeout(resolve, 20));
          }
          throw new Error('preview did not finish');
        } finally {
          await node.cancel_web_request(id).catch(() => {});
        }
      }
      const redirect = await complete('preview/docs');
      if (redirect.head.status !== 302 || redirect.head.preview.kind !== 'redirect' ||
          redirect.head.preview.location !== '/preview/docs/' || redirect.body !== '')
        throw new Error('preview did not return a completed, unresolved redirect');
      const page = await complete('preview/docs/');
      if (page.head.status !== 200 || page.head.preview.kind !== 'body' || page.body !== '<h1>Preview</h1>')
        throw new Error('the same provider did not return the redirect target body');
      const invalid = await complete('preview/bad-location');
      if (invalid.head.preview.kind !== 'invalid_redirect')
        throw new Error('redirect without Location was accepted for preview');
      return {redirect: redirect.head.status, target: page.head.status, invalidRejected: true};
    }, [args[0], address]);
  }
  // args: a second admitted member to stall, then the local Web provider.
  if (op === 'web_peer_isolation') {
    return actor.page.evaluate(async ([slow, healthy, url]) => {
      const node = window.node;
      if (!node.hold_next_web_dial) throw new Error('requires miocube-test-hooks WASM');
      if (!slow || !healthy || slow === healthy) throw new Error('requires two distinct members');
      const status = () => JSON.parse(node.web_status());
      const before = status();
      const request = JSON.stringify({ url });
      const http = async () => {
        const response = JSON.parse(await node.request_web(healthy, request));
        if (response.status !== 200 || !atob(response.body).includes('MioCube technical onboarding host'))
          throw new Error('healthy peer did not serve the HTTP target');
      };
      const socket = async () => {
        const target = url.replace('http:', 'ws:') + 'socket-close';
        const { id } = JSON.parse(await node.open_web_socket(healthy, target, '[]'));
        let closed;
        try {
          const frame = JSON.parse(await node.read_web_socket(id, 5000));
          if (!frame.closed || frame.message?.type !== 'close' || frame.message.code !== 1000)
            throw new Error('healthy peer did not serve the WebSocket target');
        } finally {
          closed = JSON.parse(await node.close_web_socket(id));
        }
        if (!closed.closed || closed.failed) throw new Error('WebSocket close failed');
      };
      let held, flows;
      node.hold_next_web_dial(slow);
      try {
        held = JSON.parse(await node.begin_web_request(slow, request)).id;
        const until = performance.now() + 5000;
        while (!node.web_dial_held(held)) {
          if (performance.now() >= until) throw new Error('slow peer never entered dial setup');
          await new Promise(resolve => setTimeout(resolve, 10));
        }
        const results = await Promise.allSettled([http(), http(), socket()]);
        for (const result of results) if (result.status === 'rejected') throw result.reason;
        // A timeout also releases a global lock. That must not pass this case.
        if (!node.web_dial_held(held)) throw new Error('slow dial already ended');
      } finally {
        flows = JSON.parse(node.finish_web_dial_probe());
        if (held) {
          const result = JSON.parse(await node.cancel_web_request(held));
          if (!result.cancelled || !result.joined) throw new Error('slow dial did not join');
        }
      }
      if (flows.length !== 3 || flows.some(f => f.peer !== healthy || f.stream == null || f.connection == null) ||
          new Set(flows.map(f => f.stream)).size !== 3 || new Set(flows.map(f => f.connection)).size !== 1)
        throw new Error('expected three independent streams on one healthy member session');
      const after = status();
      for (const key of ['active_operations', 'request_handles', 'socket_handles']) {
        if (after[key] !== before[key]) throw new Error('retained Web owner: ' + key);
      }
      return { http: 2, socket: true, streams: flows.length, connection: flows[0].connection };
    }, [args[0], args[1], address]);
  }
  if (op === 'web_socket_remote_close' || op === 'web_socket_blocked_ack') {
    return actor.page.evaluate(async ([peer, url, blocked]) => {
      const node = window.node;
      const status = () => JSON.parse(node.web_status());
      const before = status();
      if (blocked) {
        if (!node.hold_next_web_socket_receipt) throw new Error('requires miocube-test-hooks WASM');
        node.hold_next_web_socket_receipt();
      }
      const { id } = JSON.parse(await node.open_web_socket(peer, url, '[]'));
      const read = async ms => JSON.parse(await node.read_web_socket(id, ms));
      let closed, elapsed;
      try {
        const frame = await read(5000);
        if (!frame.closed || frame.message?.type !== 'close' || frame.message.code !== 1000)
          throw new Error('missing target close frame');
        // Observe autonomous completion before calling close: the explicit
        // close deadline must not be what unblocks a stuck receipt.
        const start = performance.now();
        let terminal = await read(5000);
        if (terminal.pending) terminal = await read(1000);
        elapsed = performance.now() - start;
        if (!terminal.closed || terminal.failed !== blocked || elapsed > 6250 || (blocked && elapsed < 4500))
          throw new Error(`unexpected terminal read after ${elapsed}ms: ${JSON.stringify(terminal)}`);
      } finally {
        closed = JSON.parse(await node.close_web_socket(id));
      }
      const after = status();
      if (!closed.closed || closed.failed !== blocked || after.active_operations !== before.active_operations ||
          after.socket_handles !== before.socket_handles) throw new Error('inconsistent close or retained Web owner');
      if (blocked) {
        const prefix = await node.held_web_socket_receipt();
        if (prefix.length !== 1 || prefix[0] !== 0) throw new Error('member receipt did not block mid-write');
      }
      return { closed, elapsed, active: after.active_operations, handles: after.socket_handles };
    }, [args[0], address.replace('http:', 'ws:') + 'socket-close', op === 'web_socket_blocked_ack']);
  }
  if (op === 'duplicate_start') {
    const page = await actor.context.newPage();
    try {
      await loadFileHost(page);
      return { rejected: await trySecondTab(page) === null };
    } finally { await page.close(); }
  }
  if (op === 'reload') {
    await closeOwner(actor.page);
    await load(actor);
    return true;
  }
  if (op === 'close_page') {
    actor.idlePage = await actor.context.newPage();
    await actor.page.close();
    return true;
  }
  if (op === 'reopen_page') {
    actor.page = actor.idlePage;
    delete actor.idlePage;
    await load(actor);
    return true;
  }
  if (op === 'reopen_file_task_view') {
    if (args[1]) {
      await actor.context.close();
      Object.assign(actor, await openProfile(name));
    } else {
      const reopened = await actor.context.newPage();
      await actor.page.close();
      actor.page = reopened;
    }
    await loadFileHost(actor.page);
    await actor.page.getByRole('button', {name: 'Start / reopen node'}).click();
    await actor.page.locator('#file-tasks').waitFor();
    if (args[0]) await actor.page.locator(`[data-task="${args[0]}"]`).waitFor();
    return actor.page.evaluate(() => window.miocube.status().id);
  }
  if (op === 'file_task_view_text') return actor.page.locator(`[data-task="${args[0]}"]`).innerText();
  if (op === 'file_task_view_wait_text') {
    await actor.page.locator(`[data-task="${args[0]}"]`).filter({hasText: args[1]}).waitFor();
    return true;
  }
  if (op === 'file_task_view_screenshot') {
    await actor.page.screenshot({path: args[0]});
    return true;
  }
  if (op === 'file_task_view_gone') {
    await actor.page.locator(`[data-task="${args[0]}"]`).waitFor({state: 'detached'});
    return true;
  }
  if (op === 'file_task_view_continue') {
    await actor.page.locator(`[data-task="${args[0]}"]`).getByRole('button', {name: args[1] ?? 'Continue', exact: true}).click();
    return true;
  }
  if (op === 'file_task_view_choose') {
    const chooser = actor.page.waitForEvent('filechooser');
    await actor.page.locator(`[data-task="${args[0]}"]`).getByRole('button', {name: 'Choose original file…'}).click();
    await (await chooser).setFiles(args[1]);
    return true;
  }
  if (op === 'file_task_view_enable_receive') {
    await actor.page.getByRole('button', {name: 'Enable file receiving'}).click();
    await actor.page.getByRole('button', {name: 'Enable file receiving'}).waitFor({state: 'hidden'});
    return true;
  }
  if (op === 'begin_observation') {
    return actor.page.evaluate(cursor => {
      window.pendingObservation = window.node.observe_state(cursor);
      return true;
    }, args[0]);
  }
  if (op === 'finish_observation') {
    return actor.page.evaluate(async () => JSON.parse(await window.pendingObservation));
  }
  if (op === 'block_relay') {
    if (actor.relayBlocked === undefined) {
      await actor.context.routeWebSocket('**/*', socket => {
        if (actor.relayBlocked) return socket.close();
        socket.connectToServer();
      });
    }
    actor.relayBlocked = args[0];
    return true;
  }
  if (op === 'api') {
    return actor.page.evaluate(() => ({
      create: typeof window.api.BrowserNetwork.create === 'function',
      join: typeof window.api.BrowserNetwork.join === 'function',
      pair: typeof window.api.BrowserNetwork.pair === 'function',
    }));
  }
  if (op === 'start') {
    return actor.page.evaluate(async ([action, configuration, invitation]) => {
      window.node = await window.api.BrowserNetwork[action](configuration, invitation);
      return JSON.parse(window.node.status());
    }, args);
  }
  if (op === 'inspect_recovery_card') {
    return actor.page.evaluate(values => JSON.parse(window.api.BrowserNetwork.inspect_recovery_card(...values)), args);
  }
  if (op === 'fail_next_save') {
    return actor.page.evaluate(() => {
      const original = IDBObjectStore.prototype.put;
      IDBObjectStore.prototype.put = function (...args) {
        IDBObjectStore.prototype.put = original;
        this.transaction.abort();
        throw new DOMException('owned save-failure injection', 'QuotaExceededError');
      };
      return true;
    });
  }
  if (op === 'block_migration_commit') {
    return actor.page.evaluate(([checkpoint, files]) => {
      if (!window.migrationCommitHook) {
        window.migrationCommitHook = true;
        const put = IDBObjectStore.prototype.put;
        const complete = Object.getOwnPropertyDescriptor(IDBTransaction.prototype, 'oncomplete');
        Object.defineProperty(IDBTransaction.prototype, 'oncomplete', {
          ...complete,
          set(callback) {
            complete.set.call(this, event => {
              if (this.holdFileCompletion) {
                // Delay only the continuation: the transaction has committed
                // and must not keep the node's switch transaction locked out.
                window.releaseSettlement = () => callback.call(this, event);
              } else if (this.holdMigrationCompletion) window.migrationCommitBlocked = true;
              else callback.call(this, event);
            });
          },
        });
        IDBObjectStore.prototype.put = function (...args) {
          if (window.delayedFile && args[1]?.[0] === 'file-tasks-v1') {
            const sent = Object.values(args[0]).some(row => {
              const record = JSON.parse(row.record);
              return row.handle && record.state === 'sent' && record.identity.offer.name === window.delayedFile;
            });
            if (sent) {
              this.transaction.holdFileCompletion = true;
              window.delayedFile = null;
            }
          }
          if (window.migrationCheckpoint && args[1] === 'state') {
            const migration = JSON.parse(args[0]).migration;
            const phase = migration?.verified ? 'switch' : migration?.inactive?.secret ? 'materials' : null;
            if (phase === 'materials' && window.migrationCheckpoint === 'receipt') {
              this.transaction.holdMigrationCompletion = true;
            }
            if (phase === window.migrationCheckpoint) {
              if (window.pausedFile) {
                // One abort. Exercise A before the worker retries, without
                // depending on a controller round trip beating its retry timer.
                window.migrationCheckpoint = null;
                this.transaction.addEventListener('abort', () => {
                  window.afterAbort = {
                    progress: JSON.parse(window.node.migration_progress()),
                    files: JSON.parse(window.node.file_status()),
                  };
                  // The first abandon reserves A's task and queues its removal
                  // behind the delayed write. A second action must see it busy.
                  window.removal = window.node.abandon_file(window.pausedFile);
                  window.reservation = window.node.abandon_file(window.pausedFile)
                    .then(() => 'unexpected success', error => String(error));
                }, {once: true});
              }
              window.migrationCommitBlocked = true;
              this.transaction.abort();
              throw new DOMException('owned migration commit failure', 'QuotaExceededError');
            }
          }
          return put.apply(this, args);
        };
      }
      window.migrationCheckpoint = checkpoint;
      window.migrationCommitBlocked = false;
      window.delayedFile = files?.delayed;
      window.pausedFile = files?.paused;
      return true;
    }, args);
  }
  if (op === 'wait_file_settlement') {
    await actor.page.waitForFunction(() => !!window.releaseSettlement, undefined, {timeout: 20000});
    return true;
  }
  if (op === 'migration_file_status') {
    const snapshot = await actor.page.waitForFunction(() => {
      const progress = JSON.parse(window.node.migration_progress());
      if (progress?.phase === 'Switched') {
        return {progress, files: JSON.parse(window.node.file_status()), status: JSON.parse(window.node.status())};
      }
    }, undefined, {polling: 10, timeout: 30000});
    return snapshot.jsonValue();
  }
  if (op === 'migration_abort_status') {
    await actor.page.waitForFunction(() => !!window.afterAbort, undefined, {timeout: 30000});
    return actor.page.evaluate(async () => ({...window.afterAbort, reservation: await window.reservation}));
  }
  if (op === 'release_file_settlement') {
    return actor.page.evaluate(async () => {
      window.releaseSettlement();
      await window.removal;
      return true;
    });
  }
  if (op === 'wait_migration_commit_blocked') {
    await actor.page.waitForFunction(() => window.migrationCommitBlocked, undefined, { timeout: 20000 });
    return true;
  }
  if (op === 'hold_admission_commit') {
    return actor.page.evaluate(checkpoint => {
      const prototype = IDBObjectStore.prototype;
      const put = prototype.put;
      prototype.put = function (...args) {
        if (checkpoint === 'rotation-material') {
          if (args[1] !== 'state') return put.apply(this, args);
          const rotation = JSON.parse(args[0]).rotation;
          if (!rotation?.staged || rotation.completion) return put.apply(this, args);
        }
        prototype.put = put;
        const write = put.apply(this, args);
        window.admissionCommitHeld = true;
        const hold = () => {
          if (window.admissionCommitHeld) this.get(args[1]).onsuccess = hold;
        };
        hold();
        return write;
      };
      return true;
    }, args[0]);
  }
  if (op === 'wait_admission_commit') {
    await actor.page.waitForFunction(() => window.admissionCommitHeld, undefined, { timeout: args[0] ?? 5000 });
    return true;
  }
  if (op === 'release_admission_commit') {
    return actor.page.evaluate(() => { window.admissionCommitHeld = false; return true; });
  }
  if (op === 'serve_progress_admission') {
    return actor.page.evaluate(([id, precode]) => {
      const exchange = window.node.serve_admission(precode);
      window.admissionReadReady = id;
      return exchange;
    }, [command.id, args[0]]);
  }
  if (op === 'wait_progress_admission') {
    await actor.page.waitForFunction(id => window.admissionReadReady === id, args[0], { polling: 10, timeout: 5000 });
    return true;
  }
  if (op === 'member_accept') {
    return actor.page.evaluate(async caller => {
      const attempt = window.node.member_accept_attempt(caller ?? 12000);
      try { window.member = await attempt.accept(); return JSON.parse(window.member.session_diagnostics()); }
      finally { attempt.free(); }
    }, args[0]);
  }
  if (op === 'member_connect') {
    return actor.page.evaluate(async target => {
      window.member = await window.node.open_member_connection(target);
      return JSON.parse(window.member.session_diagnostics());
    }, args[0]);
  }
  if (op === 'member_call') {
    return actor.page.evaluate(async ([method, values]) => window.member[method](...values), args);
  }
  if (op === 'data_open' || op === 'data_accept') {
    return actor.page.evaluate(async operation => {
      window.dataStream = await window.member[operation === 'data_open' ? 'open_data_stream' : 'accept_data_stream']();
      return true;
    }, op);
  }
  if (op === 'data_write') {
    return actor.page.evaluate(async ([size, value]) => {
      await window.dataStream.write_chunk(new Uint8Array(size).fill(value));
      return { written: size };
    }, args);
  }
  if (op === 'data_read') {
    return actor.page.evaluate(async value => {
      const bytes = await window.dataStream.read_chunk();
      return { length: bytes.length, matches: bytes.every(byte => byte === value) };
    }, args[0]);
  }
  if (op === 'data_cancel') {
    return actor.page.evaluate(() => { window.dataStream.cancel(); return true; });
  }
  if (op === 'data_drop') {
    return actor.page.evaluate(() => { window.dataStream.free(); delete window.dataStream; return true; });
  }
  if (op === 'file_api') {
    return actor.page.evaluate(() => ({
      send: typeof window.node.send_file === 'function',
      receive: typeof window.node.enable_files === 'function',
      stream: typeof window.api.BrowserDataStream === 'function',
      opfs: typeof navigator.storage?.getDirectory === 'function',
    }));
  }
  if (op === 'file_make') {
    return actor.page.evaluate(([name, size]) => {
      const chunk = new Uint8Array(65536);
      for (let i = 0; i < chunk.length; i++) chunk[i] = i % 251;
      const parts = [];
      for (let left = size; left > 0; left -= chunk.length)
        parts.push(chunk.subarray(0, Math.min(chunk.length, left)));
      const file = new File(parts, name, { type: 'application/octet-stream' });
      window.sourceFiles ??= new Map();
      window.sourceFiles.set(name, file);
      return { name: file.name, size: file.size };
    }, args);
  }
  if (op === 'file_send_source') {
    return actor.page.evaluate(([target, name]) => window.node.send_file(target, window.sourceFiles.get(name)), args);
  }
  if (op === 'file_pick_source') {
    await actor.page.evaluate(() => {
      const input = document.createElement('input');
      input.type = 'file';
      input.id = 'fixture-original-file';
      document.body.append(input);
    });
    await actor.page.locator('#fixture-original-file').setInputFiles(args[0]);
    return actor.page.evaluate(() => {
      const input = document.querySelector('#fixture-original-file');
      const file = input.files[0];
      input.remove();
      window.sourceFiles ??= new Map();
      window.sourceFiles.set(file.name, file);
      return {name: file.name, size: file.size};
    });
  }
  if (op === 'file_retain_source_handle') {
    return actor.page.evaluate(async name => {
      const files = await (await navigator.storage.getDirectory()).getDirectoryHandle('fixture-originals', {create: true});
      const handle = await files.getFileHandle(name, {create: true});
      const writer = await handle.createWritable();
      await writer.write(window.sourceFiles.get(name));
      await writer.close();
      window.sourceFiles.set(name, handle);
      return true;
    }, args[0]);
  }
  if (op === 'file_watch_original') {
    // Install before reopening the node, including when its OPFS source is gone.
    return actor.page.evaluate(async ([name, remove]) => {
      if (remove) {
        const root = await navigator.storage.getDirectory();
        const originals = await root.getDirectoryHandle('fixture-originals');
        await originals.removeEntry(name);
      }
      window.sourceReads = 0;
      for (const [prototype, method] of [[FileSystemFileHandle.prototype, 'getFile'],
                                         [Blob.prototype, 'slice']]) {
        const original = prototype[method];
        prototype[method] = function (...values) {
          if (this.name === name) window.sourceReads++;
          return original.apply(this, values);
        };
      }
      return true;
    }, args);
  }
  if (op === 'file_fail_settlement') {
    return actor.page.evaluate(([name, phase]) => {
      const probe = window.settlement = { aborted: false, warnings: [] };
      const warn = console.warn;
      console.warn = function (...values) {
        if (String(values[0]).startsWith('MioCube file sender ')) probe.warnings.push(values[0]);
        return warn.apply(this, values);
      };
      const put = IDBObjectStore.prototype.put;
      IDBObjectStore.prototype.put = function (rows, key) {
        if (key?.[0] === 'file-tasks-v1') {
          for (const row of Object.values(rows)) {
            const record = JSON.parse(row.record);
            if (record.state !== 'sent' || record.identity.offer.name !== name) continue;
            const operation = row.handle === null ? 'prune checkpoint' : 'persist receipt';
            if (operation !== phase) continue;
            IDBObjectStore.prototype.put = put;
            probe.aborted = true;
            this.transaction.abort();
            return;
          }
        }
        return put.apply(this, arguments);
      };
      return true;
    }, args);
  }
  if (op === 'file_settlement' || op === 'file_journal') {
    return actor.page.evaluate(async ([operation, id, seed]) => {
      const db = await new Promise((resolve, reject) => {
        const open = indexedDB.open('miocube-browser-network', 1);
        open.onsuccess = () => resolve(open.result);
        open.onerror = () => reject(open.error);
      });
      try {
        if (operation === 'file_journal') {
          const key = ['file-tasks-v1', window.node.id() + ':' + id];
          return await new Promise((resolve, reject) => {
            const tx = db.transaction('node', seed ? 'readwrite' : 'readonly');
            const store = tx.objectStore('node');
            if (seed) store.add(seed, key);
            // Accept both the pre-migration dictionary and scoped task rows.
            const request = store.getAll(IDBKeyRange.bound(key, [...key, []]));
            tx.oncomplete = () => resolve(Object.assign({}, ...request.result));
            tx.onabort = () => reject(tx.error);
          });
        }
        const rows = await new Promise((resolve, reject) => {
          const store = db.transaction('node').objectStore('node');
          const request = store.getAll(IDBKeyRange.bound(['file-tasks-v1'], ['file-tasks-v1', []]));
          request.onsuccess = () => resolve(request.result);
          request.onerror = () => reject(request.error);
        });
        const row = rows.find(tasks => Object.hasOwn(tasks, id))?.[id];
        if (!row) throw new Error('missing sender journal row');
        const record = JSON.parse(row.record);
        return { ...window.settlement, reads: window.sourceReads, state: record.state,
          receipt: record.receipt, saved: row.saved, handle: row.handle !== null,
          commitPossible: record.checkpoint?.commit_possible };
      } finally { db.close(); }
    }, [op, ...args]);
  }
  if (op === 'file_continue_source') {
    return actor.page.evaluate(([task, name]) => window.node.continue_file(task,
      name === undefined ? undefined : window.sourceFiles.get(name)), args);
  }
  if (op === 'file_hold_resume') {
    return actor.page.evaluate(() => {
      const proto = FileSystemFileHandle.prototype;
      const original = proto.getFile;
      let release;
      window.resumeOpening = {pending: false, release: () => release()};
      const held = new Promise(onRelease => { release = onRelease; });
      proto.getFile = async function() {
        if (this.name.startsWith('.partial-')) {
          window.resumeOpening.pending = true;
          proto.getFile = original;
          await held;
        }
        return original.call(this);
      };
    });
  }
  if (op === 'file_resume_pending') return actor.page.evaluate(() => window.resumeOpening?.pending);
  if (op === 'file_release_resume') return actor.page.evaluate(() => window.resumeOpening.release());
  if (op === 'file_partial_size') {
    return actor.page.evaluate(async task => {
      const root = await navigator.storage.getDirectory();
      const partials = await root.getDirectoryHandle('miocube-file-partials-' + window.node.id());
      const entry = await partials.getFileHandle('.partial-' + task);
      return (await entry.getFile()).size;
    }, args[0]);
  }
  if (op === 'file_hash' || op === 'file_partial_hash') {
    const size = await actor.page.evaluate(async ([operation, name, source]) => {
      if (operation === 'file_partial_hash') {
        const root = await navigator.storage.getDirectory();
        const partials = await root.getDirectoryHandle('miocube-file-partials-' + window.node.id());
        const file = await (await partials.getFileHandle('.partial-' + name)).getFile();
        if (file.size < source) throw new Error('OPFS file is shorter than its checkpoint');
        window.checksumFile = file.slice(0, source);
      } else {
        window.checksumFile = source ? window.sourceFiles.get(name) : await window.node.received_file(name);
      }
      return window.checksumFile.size;
    }, [op, ...args]);
    const hash = createHash('sha256');
    for (let offset = 0; offset < size; offset += 65536) {
      const encoded = await actor.page.evaluate(async offset => {
        const bytes = new Uint8Array(await window.checksumFile.slice(offset, offset + 65536).arrayBuffer());
        return btoa(String.fromCharCode(...bytes));
      }, offset);
      hash.update(Buffer.from(encoded, 'base64'));
    }
    await actor.page.evaluate(() => { delete window.checksumFile; });
    return { size, sha256: hash.digest('hex') };
  }
  if (op === 'file_list' || op === 'file_remove') {
    return actor.page.evaluate(async ([operation, args]) => {
      const root = await navigator.storage.getDirectory();
      const dir = await root.getDirectoryHandle('miocube-files-' + window.node.id());
      if (operation === 'file_remove') { await dir.removeEntry(args[0]); return true; }
      const names = [];
      for await (const name of dir.keys()) names.push(name);
      try {
        const partials = await root.getDirectoryHandle('miocube-file-partials-' + window.node.id());
        for await (const name of partials.keys()) names.push(name);
      } catch (error) {
        if (error.name !== 'NotFoundError') throw error;
      }
      return names.sort();
    }, [op, args]);
  }
  if (op === 'file_hold_save' || op === 'file_abort_save') {
    return actor.page.evaluate(operation => {
      const prototype = FileSystemFileHandle.prototype;
      const original = prototype.move;
      if (typeof original !== 'function') throw new Error('actual OPFS move prerequisite unavailable');
      prototype.move = async function (...values) {
        prototype.move = original;
        if (operation === 'file_abort_save') {
          throw new DOMException('owned OPFS write aborted before commit', 'AbortError');
        }
        await new Promise(resolve => { window.releaseFileSave = resolve; });
        return original.apply(this, values);
      };
      return true;
    }, op);
  }
  if (op === 'file_release_save') {
    await actor.page.waitForFunction(() => typeof window.releaseFileSave === 'function');
    return actor.page.evaluate(() => { window.releaseFileSave(); delete window.releaseFileSave; return true; });
  }
  if (op === 'file_hold_abort') {
    return actor.page.evaluate(() => {
      const prototype = FileSystemDirectoryHandle.prototype;
      const original = prototype.removeEntry;
      prototype.removeEntry = async function (...values) {
        if (values[0].startsWith('.partial-')) {
          prototype.removeEntry = original;
          await new Promise(resolve => { window.releaseFileAbort = resolve; });
        }
        return original.apply(this, values);
      };
      return true;
    });
  }
  if (op === 'file_release_abort') {
    return actor.page.evaluate(() => { window.releaseFileAbort(); delete window.releaseFileAbort; return true; });
  }
  if (op === 'file_abort_pending') {
    return actor.page.evaluate(() => typeof window.releaseFileAbort === 'function');
  }
  if (op === 'file_hold_publish') {
    return actor.page.evaluate(() => {
      const prototype = FileSystemFileHandle.prototype;
      const original = prototype.move;
      if (typeof original !== 'function') throw new Error('actual OPFS move prerequisite unavailable');
      prototype.move = async function (...values) {
        prototype.move = original;
        const result = await original.apply(this, values);
        await new Promise(resolve => { window.releaseFilePublish = resolve; });
        return result;
      };
      return true;
    });
  }
  if (op === 'file_publish_pending') {
    return actor.page.evaluate(() => typeof window.releaseFilePublish === 'function');
  }
  if (op === 'file_release_publish') {
    return actor.page.evaluate(() => { window.releaseFilePublish(); delete window.releaseFilePublish; return true; });
  }
  return actor.page.evaluate(async ([method, values]) => {
    if (['precode_invitation', 'issue_precode'].includes(method)) values = values.map(value => value == null ? value : BigInt(value));
    const result = await window.node[method](...values);
    if (method === 'finish_pairing') { window.node.free(); window.node = result; return JSON.parse(result.status()); }
    if (['status', 'state_snapshot', 'observe_state', 'admission_requests', 'admission_history', 'admission_material_receipt', 'pairing_status', 'resource_configuration', 'path_diagnostics', 'control_state', 'device_operations', 'rotation_progress', 'begin_admission_rotation', 'confirm_admission_rotation', 'migration_progress', 'begin_network_migration', 'confirm_migration_source_exit', 'propose_device_operation', 'confirm_device_operation', 'execute_device_operation', 'request_device_confirmation', 'collect_device_result', 'sync_replica', 'file_status'].includes(method)) return JSON.parse(result);
    return result ?? null;
  }, [op, args]);
}

const input = readline.createInterface({ input: process.stdin });
let closing = false;
input.on('line', line => {
  let command;
  try { command = JSON.parse(line); }
  catch { output({ id: null, ok: false, failureClass: 'InvalidCommand' }); return; }
  dispatch(command).then(result => output({ id: command.id, ok: true, result }), error => {
    // Error text is kept only in the private pipe, never a published receipt.
    output({ id: command.id, ok: false, failureClass: error.name, privateError: String(error) });
  }).finally(() => {
    if (command.op === 'close' && command.actor === 'runner') { closing = true; input.close(); process.stdin.pause(); }
  });
});
input.on('close', async () => {
  if (!closing) { closing = true; await dispatch({ actor: 'runner', op: 'close' }); }
});
output({ event: 'ready', localTechnicalHost: true });
