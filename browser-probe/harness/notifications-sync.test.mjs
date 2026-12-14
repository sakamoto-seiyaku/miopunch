import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { createNodeOwner } from '../src/storage.js';

// Execute the production page, including its lease and lifecycle handlers.
// Supply the two page imports locally so plain node --test needs no WASM or DOM.
const source = readFileSync(new URL('../../platform/nsh-onboarding/web/miocube_web_host.js', import.meta.url), 'utf8')
  .replace(/^import .*;$/gm, '').replace(/^export /gm, '').replaceAll('import.meta.url', 'undefined');
const peer = 'ab'.repeat(32);
const epoch = 'cd'.repeat(16);
const itemId = 'ef'.repeat(16);
const request = '12'.repeat(16);
const action = '34'.repeat(16);
const flush = () => new Promise(resolve => setImmediate(resolve));

async function mount(permission = 'granted', stage = 'Complete') {
  const calls = [], popups = [], storage = [], intents = [], prefs = [];
  let session = 0, active = false, emit;
  const document = Object.assign(new EventTarget(), {
    hidden: false, querySelectorAll: () => [], getElementById: () => ({ close() {} }),
  });
  const window = Object.assign(new EventTarget(), {
    isSecureContext: true, focus() { calls.push('focus'); },
  });
  class Notification {
    static permission = permission;
    static async requestPermission() {
      calls.push('prompt');
      return this.permission = 'denied';
    }
    constructor(title, options) {
      this.title = title;
      this.options = options;
      this.closed = false;
      popups.push(this);
    }
    close() { this.closed = true; }
  }
  const fire = (type, data, user = session, tag) => emit(JSON.stringify({
    [type]: { user_session: String(user), ...data },
  }), tag);
  const handle = {
    activate() {
      calls.push('activate');
      if (!active) session++;
      active = true;
      return String(session);
    },
    suspend() { calls.push('suspend'); active = false; },
    suspend_page_hidden() { calls.push('suspend_page_hidden'); active = false; },
    status: () => JSON.stringify({
      enabled: true, capture: 'unsupported', receive: active ? 'ready' : 'suspended',
      active_subscriptions: active ? 1 : 0,
    }),
    set_preferences(id, raw) { prefs.push([id, JSON.parse(raw)]); },
    send_intent(raw, viewer) {
      const input = JSON.parse(raw);
      intents.push([input, viewer]);
      const { intent, ...identity } = input;
      if (intent === 'click') fire('navigate', { target: { open_device_detail: { origin_device_id: peer } } });
      if (intent?.act) fire('pending', { ...identity, request_id: request });
      if (intent === 'hide_local') fire('hide', identity);
    },
    free() { calls.push('free-feed'); },
  };
  const never = () => new Promise(() => {});
  const node = {
    cancellation_handle: () => ({ cancel() { calls.push('cancel'); }, free() {} }),
    state_snapshot: () => JSON.stringify({ cursor: 1, status: { stage } }),
    observe_state: never, observe_files: never, file_revision: () => 1, file_status: () => '{}',
    service_status: () => '{}', guest_status: () => 'null',
    notification_feed(callback) { emit = callback; return handle; },
    close() { calls.push('close'); }, free() {},
  };
  const context = {
    window, document, Notification, structuredClone, queueMicrotask,
    navigator: { userActivation: { isActive: false }, onLine: true },
    requestAnimationFrame: fn => setImmediate(fn), cancelAnimationFrame: clearImmediate,
    init: async () => {}, createPlayer: async () => ({ runRust() {} }),
    BrowserNetwork: class {
      static node_owner = createNodeOwner;
      static async start() { return node; }
    },
  };
  for (const target of [window, context]) {
    for (const key of ['localStorage', 'sessionStorage', 'indexedDB', 'location', 'history']) {
      const reject = () => { storage.push(key); throw new Error('private data boundary'); };
      Object.defineProperty(target, key, { get: reject, set: reject });
    }
  }
  vm.runInNewContext(source + '\nwindow.readProjection = nextProjection; window.stop = closeNode;', context);
  await flush();
  const api = window.__miocubeWebHost;
  assert.equal(api.nodeReady, true);
  function show(revision = '1', popup = true, user = session, origin = peer) {
    fire('show', { popup, item: { origin_device_id: origin, epoch, remaining_ms: 10000,
      action_remaining_ms: 1000, card: { item_id: itemId, revision, app_name: 'Private app',
        title: 'Private title', preview: 'Private body', actions: [
          { action_id: action, kind: 'reply' }, { action_id: '98'.repeat(16), kind: 'dismiss' },
        ] },
    } }, user, origin === peer ? '56'.repeat(16) : '78'.repeat(16));
  }
  return { api, window, document, context, calls, intents, prefs, popups, storage, fire, show };
}

test('permission requires a gesture; denial or unsupported API keeps the drawer usable', async () => {
  const { api, context, calls, popups, show, window } = await mount('default');
  assert.equal(api.getNotificationStatus().popup, 'permission_required');
  await api.requestBrowserNotificationPermission();
  assert.ok(!calls.includes('prompt'));
  context.navigator.userActivation.isActive = true;
  assert.equal(await api.requestBrowserNotificationPermission(), 'denied');
  assert.equal(calls.filter(c => c === 'prompt').length, 1);
  show();
  assert.equal(api.getNotificationCards()[0].card.preview, 'Private body');
  context.Notification = undefined;
  show('2');
  assert.equal(api.getNotificationStatus().popup, 'unsupported');
  assert.equal(api.getNotificationCards()[0].card.revision, '2');
  assert.equal(popups.length, 0);
  await window.stop();
});

test('insecure pages never prompt; constructor failure falls back to the drawer', async () => {
  const { api, context, calls, window, show } = await mount('default');
  window.isSecureContext = false;
  context.navigator.userActivation.isActive = true;
  assert.equal(await api.requestBrowserNotificationPermission(), 'unsupported');
  assert.ok(!calls.includes('prompt'));
  window.isSecureContext = true;
  context.Notification = class {
    static permission = 'granted';
    constructor() { throw new TypeError('no page notifications'); }
  };
  show();
  assert.equal(api.getNotificationStatus().popup, 'unsupported');
  assert.equal(api.getNotificationCards().length, 1);
  await window.stop();
  assert.equal(api.getNotificationCards().length, 0);
  assert.ok(calls.indexOf('suspend') >= 0 && calls.indexOf('suspend') < calls.indexOf('close'));
});

test('only generic popups; replace by opaque tag, silently update, focus and click current revision', async () => {
  const { api, calls, intents, popups, show, fire, window } = await mount();
  const changes = [];
  const off = api.onNotificationFeedChange(event => { if (event) changes.push(event); });
  show();
  const oldClick = popups[0].onclick;
  show('2');
  assert.equal(popups[0].closed, true);
  assert.equal(popups[1].options.tag, popups[0].options.tag);
  assert.equal(popups[0].options.tag, 'miocube:' + '56'.repeat(16));
  assert.ok(!JSON.stringify(popups).includes(itemId));
  assert.ok(!JSON.stringify(popups).includes(peer));
  assert.doesNotMatch(JSON.stringify(popups), /Private/);
  show('3', false);
  assert.equal(popups.length, 2);
  oldClick({});
  assert.equal(intents.length, 0);
  popups[1].onclick({});
  await flush();
  assert.equal(calls.at(-1), 'focus');
  assert.equal(intents[0][0].intent, 'click');
  assert.equal(intents[0][0].revision, '3');
  assert.equal(intents[0][1], false);
  assert.equal(changes[0].navigate.target.open_device_detail.origin_device_id, peer);
  assert.equal(popups[1].closed, true);
  off();
  show('4');
  fire('hide', { origin_device_id: peer, epoch, item_id: itemId });
  assert.equal(popups[2].closed, true);
  assert.equal(api.getNotificationStatus().visible_cards, 0);
  await window.stop();
});

test('no card, preferences or reply in storage or node projection; correlate exactly one result', async () => {
  const { api, prefs, intents, storage, show, fire, window } = await mount();
  api.setNotificationPreferences(peer, { enabled: true, preview: 'never', allow_reply: true });
  assert.equal(prefs[0][1].allow_reply, true);
  show('9007199254740993');
  const copy = api.getNotificationCards();
  copy[0].card.title = 'changed';
  assert.equal(api.getNotificationCards()[0].card.title, 'Private title');
  const reply = { reply: { text: 'Private reply' } };
  const send = revision => api.sendNotificationIntent(peer, epoch, itemId, revision, reply);
  assert.equal(await send('1'), 'stale');
  const result = send('9007199254740993');
  assert.equal(intents[0][0].intent.act.action_id, action);
  assert.equal(intents[0][0].intent.act.action.reply.text, reply.reply.text);
  fire('result', { origin_device_id: peer, epoch: '00'.repeat(16), request_id: request, outcome: 'failed' });
  fire('result', { origin_device_id: peer, epoch, request_id: request, outcome: 'dispatched' });
  assert.equal(await result, 'dispatched');
  assert.equal(intents.length, 1);
  window.dispatchEvent(new Event('online'));
  await flush();
  const projection = await window.readProjection();
  assert.doesNotMatch(projection, /Private|allow_reply|item_id|request_id/);
  assert.deepEqual(storage, []);
  await window.stop();
});

test('dismiss dispatch is not confirmation; hide_local acts only on the current copy', async () => {
  const { api, show, fire, intents, window, popups } = await mount();
  show();
  const pending = api.sendNotificationIntent(peer, epoch, itemId, '1', 'dismiss');
  assert.deepEqual(intents[0][0].intent, { act: { action_id: '98'.repeat(16), action: 'dismiss' } });
  fire('result', { origin_device_id: peer, epoch, request_id: request, outcome: 'dispatched' });
  assert.equal(await pending, 'dispatched');
  assert.equal(api.getNotificationCards().length, 1);
  assert.equal(await api.sendNotificationIntent(peer, epoch, itemId, '1', 'hide_local'), null);
  assert.equal(intents[1][0].intent, 'hide_local');
  assert.equal(intents.length, 2);
  assert.equal(api.getNotificationCards().length, 0);
  assert.ok(popups[0].closed);
  await window.stop();
});

test('clear by scope, then pagehide immediately retires handles and settles pending action as unknown', async () => {
  const { api, window, show, fire, calls, popups, storage } = await mount();
  const other = '01'.repeat(32);
  show();
  show('1', true, 1, other);
  assert.notEqual(popups[0].options.tag, popups[1].options.tag);
  fire('clear_scope', { origin_device_id: other, epoch });
  assert.equal(popups[1].closed, true);
  assert.equal(popups[0].closed, false);
  const result = api.sendNotificationIntent(peer, epoch, itemId, '1', { reply: { text: 'Private reply' } });
  window.dispatchEvent(new Event('pagehide'));
  assert.ok(calls.includes('suspend'));
  assert.ok(popups.every(handle => handle.closed));
  show('2');
  assert.equal(api.getNotificationCards().length, 0);
  assert.equal(await result, 'unknown');
  await window.stop();
  assert.equal(calls.filter(c => c === 'suspend').length, 1);
  assert.ok(!calls.includes('suspend_page_hidden'));
  assert.deepEqual(storage, []);
});

test('visibility starts a fresh session; beforeunload and node stop retire the drawer', async () => {
  const { api, window, document, calls, popups, show } = await mount();
  const first = api.getNotificationSession();
  assert.ok(first);
  show();
  document.hidden = true;
  document.dispatchEvent(new Event('visibilitychange'));
  assert.deepEqual(calls, ['activate', 'suspend_page_hidden']);
  assert.ok(popups[0].closed);
  assert.equal(api.getNotificationStatus().visible_cards, 0);
  assert.equal(api.getNotificationStatus().receive, 'suspended');
  show('2');
  assert.equal(api.getNotificationStatus().visible_cards, 0);
  assert.equal(popups.length, 1);
  document.hidden = false;
  document.dispatchEvent(new Event('visibilitychange'));
  await flush();
  const current = api.getNotificationSession();
  assert.ok(current && current !== first);
  show('2', true, first);
  assert.equal(api.getNotificationCards().length, 0);
  show('3');
  assert.equal(api.getNotificationCards().length, 1);
  window.dispatchEvent(new Event('beforeunload'));
  assert.equal(api.getNotificationCards().length, 0);
  assert.ok(popups[1].closed);
  await window.stop();
  assert.equal(calls.filter(c => c === 'suspend').length, 2);
  assert.equal(calls.filter(c => c === 'suspend_page_hidden').length, 1);
});

test('guest membership cannot attach the private feed', async () => {
  const { api, calls, window } = await mount('granted', 'GuestActive');
  assert.ok(!calls.includes('activate'));
  assert.equal(api.getNotificationStatus().receive, 'detached');
  assert.throws(() => api.setNotificationPreferences(peer, { enabled: true }));
  await window.stop();
});

test('deferred drawer commands retain their original visible session', async () => {
  const { api, document, window, fire } = await mount();
  const backlog = [];
  const off = api.onNotificationFeedChange(command => { if (command) backlog.push(command); });
  const first = api.getNotificationSession();
  const target = { open_device_detail: { origin_device_id: peer } };
  fire('navigate', { target });
  fire('pending', { origin_device_id: peer, epoch, item_id: itemId, request_id: request });
  fire('result', { origin_device_id: peer, epoch, request_id: request, outcome: 'failed' });
  await flush();
  assert.equal(backlog.length, 3);
  assert.ok(backlog.every(command => Object.values(command)[0].user_session === first));
  document.hidden = true;
  document.dispatchEvent(new Event('visibilitychange'));
  assert.equal(api.getNotificationSession(), undefined);
  document.hidden = false;
  document.dispatchEvent(new Event('visibilitychange'));
  await flush();
  const current = api.getNotificationSession();
  assert.ok(current && current !== first);
  fire('navigate', { target }, first);
  fire('navigate', { target });
  await flush();
  assert.equal(backlog.length, 4);
  assert.deepEqual(backlog.filter(command => Object.values(command)[0].user_session === current)
    .map(command => Object.keys(command)[0]), ['navigate']);
  off();
  await window.stop();
});
