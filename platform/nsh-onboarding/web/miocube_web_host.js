import init, { BrowserNetwork } from './pkg/miocube_browser.js';
import { createPlayer } from './nsh.js';

// One SDK owner per binding. The page owns dialogs, subscriptions and the
// transition between bindings, never the borrow queue or the WASM destructor.
class PageLease {
  refreshNumber = 0;

  bind(node) {
    this.generation = BrowserNetwork.node_owner(node);
    this.node = node;
  }

  async run(method, action) {
    const owner = this.generation;
    if (!owner || this.closing) return;
    try {
      return await owner.run(method, action);
    } catch (error) {
      if (this.closing || owner !== this.generation) return;
      message = failure(error);
      repaint();
    }
  }

  // Never await close from inside a borrow of the same handle. Retire the
  // old identity before acquiring the next Web Lock, including on failure.
  transition(action) {
    if (this.closing || this.opening) return this.opening;
    this.opening = Promise.resolve().then(async () => {
      if (this.closing) return;
      try {
        await action();
      } catch (error) {
        if (!this.closing) message = failure(error);
      }
      if (this.closing) return;
      if (this.node) await this.run('state_snapshot', refresh);
      else publish({});
    }).finally(() => { this.opening = undefined; });
    return this.opening;
  }

  dismiss() {
    detachNotifications();
    pending = undefined;
    desktop?.close();
    terminal?.wait?.interrupt();
    inspection?.abort();
    previewOwner?.cancel();
    for (const id of ['picker', 'preview', 'share']) byId(id).close();
  }

  release() {
    const owner = this.generation;
    this.node = this.generation = this.watching = this.fileWatch = undefined;
    this.ready = false;
    this.refreshNumber++;
    const closed = owner?.close();
    this.dismiss();
    terminal = previousFiles = projection = undefined;
    exchanges.clear();
    cancelAnimationFrame(paint);
    paint = undefined;
    message = '';
    if (owner) replaced = true;
    return closed;
  }

  close(permanent = true) {
    if (permanent) this.stopped = true;
    if (!this.closing) {
      // Mark retirement before invoking cancellation callbacks. A pending
      // start can still acquire a handle; drain that binding as well.
      this.closing = Promise.resolve().then(async () => {
        await Promise.all([closed, this.opening]);
        if (this.generation) await this.release();
        if (!this.stopped) {
          this.closing = undefined;
          message = '节点观察已中断，请重新打开。';
          publish({});
        }
      });
      const closed = this.release();
    }
    return this.closing;
  }

  observe(cursor) {
    if (this.watching) return;
    const observer = this.node.observe_state(cursor);
    this.watching = observer;
    observer.then(() => {
      if (this.watching !== observer || this.closing) return;
      this.watching = undefined;
      this.run('state_snapshot', refresh);
    }, () => {
      if (this.watching !== observer || this.closing) return;
      return this.close(false);
    });
  }

  async result(action) {
    const owner = this.generation;
    const current = () => !this.closing && owner === this.generation;
    try {
      const outcome = await action();
      if (current()) message = outcome ?? '';
    } catch (error) {
      if (current()) message = failure(error);
    }
    if (current()) await refresh(this.node);
  }
}

const lease = new PageLease();
let replaced = false;
let message = '';
let terminal;
// Only the latest submission to each peer/protocol panel may settle its row.
const exchanges = new Map();
let attachment = 0;
let pending;
let wake;
let previousFiles;
let projection;
let paint;
let inspection;
let previewOwner;
let sdk;
let capabilities;
let desktop;

// Private, page-only bridge for the NSH drawer. Only status and cards are
// readable; neither is part of nextProjection. IDs and revisions stay strings.
// The WASM handle is independent of PageLease's mutable BrowserNetwork borrow.
const cards = new Map();
const popups = new Map();
const results = new Map();
const listeners = new Set();
let feed;
let userSession;
let submitting;
let popupUnavailable = false;
// A Show already on its way from WASM must still match the latest choice.
const presentation = new Map();

function shouldPresent(item) {
  const policy = presentation.get(item.origin_device_id);
  return !policy || (policy.enabled && !policy.hidden.has(item.card.app_name));
}

const cardKey = (origin, epoch, item) => origin + ':' + epoch + ':' + item;
const requestKey = event => cardKey(event.origin_device_id, event.epoch, event.request_id);

// Invalidate the drawer instead of queuing private card copies. Pending,
// Result and Navigate carry the shared command DTO for the interactive UI.
// Never re-enter the reducer or deliver an old session's navigation.
function feedChanged(command = null) {
  const owner = feed;
  const session = userSession;
  queueMicrotask(() => {
    if (owner !== feed || session !== userSession) return;
    for (const listener of listeners) {
      try { listener(command && structuredClone(command)); } catch { /* isolate UI listeners */ }
    }
  });
}

function popupState() {
  if (!window.isSecureContext || typeof Notification !== 'function' || popupUnavailable) return 'unsupported';
  if (Notification.permission === 'granted') return 'ready';
  if (Notification.permission === 'denied') return 'denied';
  return 'permission_required';
}

function closePopup(key) {
  const handle = popups.get(key);
  if (!handle) return;
  popups.delete(key);
  handle.onclick = handle.onclose = handle.onerror = null;
  try { handle.close(); } catch { /* already closed by the platform */ }
}

function showPopup(key, tag) {
  closePopup(key);
  if (!tag || popupState() !== 'ready') return;
  // Browser/OS history is outside the page's custody. Never give it text,
  // device identity, action tokens or an address to launch.
  try {
    const handle = new Notification('MioCube', {
      body: '收到一条通知', tag: 'miocube:' + tag,
      renotify: false,
    });
    popups.set(key, handle);
    handle.onclose = () => { if (popups.get(key) === handle) popups.delete(key); };
    handle.onerror = () => {
      if (popups.get(key) !== handle) return;
      closePopup(key);
      popupUnavailable = true;
      feedChanged();
    };
    handle.onclick = event => {
      event.preventDefault?.();
      if (popups.get(key) !== handle) return;
      const current = cards.get(key);
      closePopup(key);
      if (!current || document.hidden) return;
      window.focus();
      void sendNotificationIntent(current.origin_device_id, current.epoch,
        current.card.item_id, current.card.revision, 'click');
    };
  } catch {
    // Some secure mobile contexts expose Notification but forbid construction.
    popupUnavailable = true;
  }
}

function clearCards(scope) {
  const matches = item => !scope || (scope.origin_device_id === item.origin_device_id && scope.epoch === item.epoch);
  for (const [key, item] of cards) {
    if (!matches(item)) continue;
    closePopup(key);
    cards.delete(key);
  }
  for (const [key, pending] of results) {
    if (!matches(pending)) continue;
    results.delete(key);
    pending.resolve('unknown');
  }
}

function notificationCommand(raw, tag) {
  if (raw === null) return feedChanged();
  const command = JSON.parse(raw);
  const [name, event] = Object.entries(command)[0];
  if (!userSession || userSession !== event.user_session) return;
  switch (name) {
    case 'show': {
      if (document.hidden) return;
      const { item, popup } = event;
      const key = cardKey(item.origin_device_id, item.epoch, item.card.item_id);
      if (!shouldPresent(item)) {
        closePopup(key);
        cards.delete(key);
        break;
      }
      cards.set(key, item);
      if (popup === true) showPopup(key, tag);
      break;
    }
    case 'hide': {
      const key = cardKey(event.origin_device_id, event.epoch, event.item_id);
      closePopup(key);
      cards.delete(key);
      break;
    }
    case 'clear_scope': clearCards(event); break;
    case 'pending':
      if (submitting) {
        results.set(requestKey(event), { ...event, resolve: submitting });
        submitting = undefined;
      }
      return feedChanged(command);
    case 'result': {
      const key = requestKey(event);
      results.get(key)?.resolve(event.outcome);
      results.delete(key);
      return feedChanged(command);
    }
    case 'navigate': return feedChanged(command);
    default: return;
  }
  feedChanged();
}

function suspendNotifications(pageHidden = false) {
  userSession = undefined;
  try {
    if (pageHidden) feed?.suspend_page_hidden();
    else feed?.suspend();
  } finally {
    clearCards();
    for (const key of popups.keys()) closePopup(key);
    feedChanged();
  }
}

function detachNotifications() {
  if (!feed) return;
  suspendNotifications();
  const previous = feed;
  feed = undefined;
  presentation.clear();
  previous.free();
  feedChanged();
}

function attachNotifications(node) {
  if (document.hidden || lease.closing || userSession) return;
  try {
    if (!feed) {
      const handle = node.notification_feed((raw, tag) => {
        if (handle === feed) notificationCommand(raw, tag);
      });
      feed = handle;
    }
    userSession = feed.activate();
    feedChanged();
  } catch {
    detachNotifications();
  }
}

// The drawer checks this again after crossing the asynchronous UI queue.
export function getNotificationSession() {
  return document.hidden || lease.closing ? undefined : userSession;
}

// Synchronous NotificationHostStatus / NotificationFeedItemDto[].
// Reading the reducer status first expires leases after a throttled tab.
export function getNotificationStatus() {
  const status = feed ? JSON.parse(feed.status()) : {
    enabled: false, capture: 'unsupported', receive: 'detached', active_subscriptions: 0,
  };
  return { ...status, popup: popupState(), visible_cards: cards.size };
}

export function getNotificationCards() {
  if (!userSession || document.hidden || getNotificationStatus().receive !== 'ready') return [];
  return structuredClone([...cards.values()]);
}

// A hidden display name applies to every match on this origin only.
// Synchronous rejection means no subscription was opened.
export function setNotificationPreferences(peer, prefs) {
  if (!feed || (!userSession && prefs.enabled)) throw new Error('notification feed unavailable');
  feed.set_preferences(peer, JSON.stringify(prefs));
  presentation.set(peer, { enabled: prefs.enabled, hidden: new Set(prefs.hidden_app_names) });
  for (const [key, item] of cards) {
    if (item.origin_device_id === peer && !shouldPresent(item)) {
      closePopup(key);
      cards.delete(key);
    }
  }
  feedChanged();
}

// NotificationIntent (snake_case). The drawer can also pass 'dismiss' or
// { reply: { text } } to use the current action of that kind. Acts resolve to
// NotificationActionOutcomeDto, never replayed; click/hide resolve to null.
export async function sendNotificationIntent(originId, epoch, itemId, revision, intent) {
  if (!userSession || document.hidden || getNotificationStatus().receive !== 'ready') return 'stale';
  const item = cards.get(cardKey(originId, epoch, itemId));
  if (!item || (intent !== 'hide_local' && item.card.revision !== revision)) return 'stale';
  if (intent === 'dismiss' || intent?.reply) {
    const kind = intent === 'dismiss' ? 'dismiss' : 'reply';
    const action = item.card.actions.find(action => action.kind === kind);
    if (!action) return 'stale';
    intent = { act: { action_id: action.action_id, action: intent } };
  }
  const viewer = intent === 'click' && !desktopUnavailable() &&
    (!desktop || (desktop.peer === originId && desktop.inputIntent === 'view_only'));
  const input = JSON.stringify({ origin_device_id: originId, epoch, item_id: itemId, revision, intent });
  // Pending and even an immediate local Result are synchronous effects.
  // Bind the promise before crossing WASM; keep neither intent nor text.
  const outcome = intent?.act ? new Promise(resolve => { submitting = resolve; }) : null;
  try {
    feed.send_intent(input, viewer);
    return submitting ? 'stale' : outcome;
  } catch {
    return 'denied';
  } finally {
    submitting = undefined;
  }
}

// Call directly from the permission button, never from startup or refresh.
export async function requestBrowserNotificationPermission() {
  if (popupState() === 'permission_required' && !document.hidden &&
      navigator.userActivation?.isActive === true && typeof Notification.requestPermission === 'function') {
    try { await Notification.requestPermission(); } catch { popupUnavailable = true; }
    feedChanged();
  }
  return popupState();
}

// cb(null) invalidates the private view. cb(command) delivers the interactive
// Pending/Result/Navigate event; the caller owns opening the selected view.
export function onNotificationFeedChange(cb) {
  listeners.add(cb);
  return () => listeners.delete(cb);
}

export function nextProjection() {
  if (pending) {
    const next = pending;
    pending = undefined;
    replaced = false;
    return Promise.resolve(next);
  }
  return new Promise(resolve => { wake = resolve; });
}

function publish(state) {
  projection = JSON.stringify(state);
  repaint();
}

// Reuse the two independently serialized sections across terminal frames.
// The UI still consumes one complete JSON object, including lease changes.
function repaint() {
  if (paint || document.hidden || !projection || lease.closing) return;
  paint = requestAnimationFrame(() => {
    paint = undefined;
    if (!projection || lease.closing) return;
    const tail = JSON.stringify({
      message, replaced, offline: !navigator.onLine, forward: [...exchanges.values()],
      desktop: desktop?.projection() ?? { unavailable: desktopUnavailable() },
      terminal: terminal && {
        peer: terminal.peer, workspace: terminal.workspace, attachment: terminal.attachment,
        output: terminal.output, accepted: terminal.accepted,
      },
    });
    const prefix = projection === '{}' ? '{' : projection.slice(0, -1) + ',';
    const next = prefix + '"files":' + (previousFiles ?? 'null') + ',' + tail.slice(1);
    if (wake) {
      wake(next);
      wake = undefined;
      replaced = false;
    } else pending = next;
  });
}

function observeFiles(node) {
  if (document.hidden || lease.fileWatch || !lease.ready || !node) return;
  const revision = node.file_revision();
  previousFiles = node.file_status();
  const watch = lease.fileWatch = node.observe_files(revision);
  watch.then(() => {
    if (lease.fileWatch !== watch || lease.closing) return;
    lease.fileWatch = undefined;
    if (document.hidden || !lease.ready) return;
    requestAnimationFrame(() => lease.run('file_status', current => {
      if (node !== current || lease.fileWatch) return;
      observeFiles(current);
      repaint();
    }));
  }, () => {
    if (lease.fileWatch === watch && !lease.closing) lease.close(false);
  });
}

const UNSUPPORTED_GUEST = '此浏览器无法使用受邀功能，请用支持该功能的设备打开原邀请。';

function failure(error) {
  const detail = String(error);
  if (detail.includes(UNSUPPORTED_GUEST)) return UNSUPPORTED_GUEST;
  if (/service rule changed|stale.?revision/i.test(detail)) return '规则已更新，请检查后重新操作。';
  if (/already active|lock held/i.test(detail)) return '此身份已在另一个标签页使用。请先关闭该页，再重新打开。';
  if (/Web Locks required|not supported|storage unavailable/i.test(detail)) return '平台不支持所需存储或锁，请检查浏览器权限。';
  if (/disabled|not enabled/i.test(detail)) return '服务未启用，请在提供设备上开启。';
  if (/unauthorized|permission denied|access[_ ](revoked|unavailable)|not[_ ](allowed|authorized)/i.test(detail)) return '未授权，请联系服务提供者。';
  if (/quota|disk full/i.test(detail)) return '本站存储空间不足，请先导出重要文件并释放空间。';
  if (!navigator.onLine || /unreachable|deadline|timed out|offline/i.test(detail)) return '离线或暂时无法连接，请检查网络和对端状态。';
  if (/rejected|incomplete/i.test(detail)) return '请求被拒绝或材料不完整，请核对链接和授权。';
  return '操作未完成，请检查输入和节点状态。';
}

export function closeNode() {
  return lease.close();
}

async function refresh(node) {
  const number = ++lease.refreshNumber;
  const current = () => !lease.closing && number === lease.refreshNumber;
  if (!current()) return;
  if (!node) return publish({});
  try {
    const { cursor, status, pending_admissions, device_operations } = JSON.parse(node.state_snapshot());
    lease.observe(cursor);
    if (status.stage === 'Complete') attachNotifications(node);
    else detachNotifications();
    const ready = ['Complete', 'GuestActive'].includes(status.stage);
    const services = ready ? JSON.parse(await node.service_status()) : null;
    if (!current()) return;
    if (status.stage !== 'Complete') desktop?.close();
    if (!ready) {
      previewOwner?.cancel();
      byId('preview').close();
      terminal?.wait?.interrupt();
      if (terminal) await node.cancel_terminal(terminal.id).catch(() => {});
      if (!current()) return;
      terminal = undefined;
      exchanges.clear();
    }
    const scope = status.stage.startsWith('Guest') ? JSON.parse(node.guest_status())?.scope : null;
    if (status.stage === 'GuestEnded') {
      // Only a signed local decision has a delivery receipt. Failure to read
      // its confirmations does not put the guest back online.
      try {
        status.departure = JSON.parse(node.guest_departure());
      } catch {
        message = '来宾访问已结束，暂时无法读取送达结果。请检查本站存储权限。';
      }
    }
    lease.ready = ready;
    if (!ready) {
      previousFiles = undefined;
      lease.fileWatch = undefined;
    } else observeFiles(node);
    publish({ status, pending_admissions, device_operations, services, scope });
  } catch (error) {
    if (!current()) return;
    detachNotifications();
    message = failure(error);
    previousFiles = lease.fileWatch = undefined;
    lease.ready = false;
    publish({});
  }
}

async function open() {
  if (!lease.node && !lease.closing) lease.bind(await BrowserNetwork.start('{}'));
}

// Only an unadmitted identity can select a network. Close and await Web
// Lock release before reopening the same SDK store. Never retry as "create".
async function enter(node, kind, alias, link, guestServices) {
  if (!node) throw new Error('no node');
  const empty = await lease.run('state_snapshot', current => !JSON.parse(current.state_snapshot()).status.network);
  if (!empty || lease.closing) throw new Error('network already selected');
  if (kind === 'guest') {
    // Preflight on the same WASM boundary as join_guest. Neither release the
    // current page identity nor send a redemption for an unusable invitation.
    const scope = JSON.parse(BrowserNetwork.preflight_guest(link));
    if (!Array.isArray(guestServices) || !guestServices.includes(scope.service)) {
      throw new Error(UNSUPPORTED_GUEST);
    }
  }
  await lease.release();
  if (lease.closing) return;
  const name = alias.trim();
  const config = JSON.stringify(!name ? {} : kind === 'guest'
    ? { host_device_name: name } : { device_alias: name });
  try {
    if (kind === 'create') lease.bind(await BrowserNetwork.create(config));
    else if (kind === 'guest') lease.bind(await BrowserNetwork.join_guest(config, link));
    else lease.bind(await BrowserNetwork.join(config, link));
  } catch (error) {
    await open();
    throw error;
  }
  if (lease.closing) return;
  if (kind === 'guest') await lease.run('redeem_guest', current => current.redeem_guest());
  if (kind === 'join') await lease.run('request_join', current => current.request_join(false));
}

const byId = id => document.getElementById(id);
for (const button of document.querySelectorAll('[data-close]')) {
  button.onclick = () => button.closest('dialog').close();
}
function share(link) {
  if (lease.closing) return;
  byId('secret').value = link;
  byId('copy').textContent = '复制链接';
  byId('share').showModal();
  byId('secret').select();
}
byId('share').onclose = () => { byId('secret').value = ''; };
byId('copy').onclick = async () => {
  try {
    await navigator.clipboard.writeText(byId('secret').value);
    byId('copy').textContent = '已复制';
  } catch {
    byId('secret').select();
    byId('copy').textContent = '请手动复制';
  }
};

// Use a real file control: a queued WASM action may outlive user activation.
function pickFile(purpose) {
  const picker = byId('picker');
  const input = byId('file');
  const submit = byId('submit-file');
  byId('purpose').textContent = purpose;
  submit.disabled = true;
  input.onchange = () => { submit.disabled = input.files.length !== 1; };
  picker.ondragover = event => event.preventDefault();
  picker.ondrop = event => {
    event.preventDefault();
    input.files = event.dataTransfer.files;
    input.onchange();
  };
  return new Promise(resolve => {
    let selected;
    submit.onclick = () => {
      selected = input.files[0];
      picker.close();
    };
    picker.onclose = () => {
      input.value = '';
      picker.onclose = submit.onclick = null;
      resolve(selected);
    };
    picker.showModal();
  });
}

function download(blob, name) {
  if (lease.closing) return;
  const anchor = document.createElement('a');
  anchor.href = URL.createObjectURL(blob);
  anchor.download = name;
  anchor.click();
  setTimeout(() => URL.revokeObjectURL(anchor.href), 60000);
  return '已请求下载，请在浏览器中确认保存结果。';
}

async function inspect(node, passphrase, file) {
  if (file.size > 65536) return '恢复卡文件过大。';
  try {
    const text = await file.text();
    if (lease.closing || inspection) return;
    const worker = new Worker(new URL('./miocube_recovery_worker.js', import.meta.url), { type: 'module' });
    const owner = inspection = new AbortController();
    let anchor;
    try {
      const result = await new Promise((resolve, reject) => {
        worker.onmessage = ({ data }) => data ? resolve(data) : reject();
        worker.onerror = worker.onmessageerror = reject;
        owner.signal.onabort = reject;
        worker.postMessage({ text, passphrase });
      });
      anchor = JSON.parse(result);
    } finally {
      inspection = undefined;
      worker.terminate();
    }
    const status = JSON.parse(node.status());
    if (!status.network) return '已在本地核验恢复卡。网络：' + anchor.network;
    return anchor.network === status.network && anchor.genesis === status.genesis
      ? '核验通过：恢复卡属于当前网络。' : '此恢复卡与当前网络不匹配。';
  } catch {
    return '核验失败，请检查恢复卡和口令。';
  }
}

async function setRule(node, { provider, service, revision, peer, allow }) {
  if (service === 'notifications' && !peer && allow) return '通知同步仅限成员设备。';
  if (revision === undefined) return '规则版本缺失，请刷新后重试。';
  await node.edit_service_rule(provider, service, revision, peer, allow);
  return '已在本地保存规则，其他设备同步后生效。';
}

const MAX_PREVIEW_REDIRECTS = 5;

function previewRedirect(head, requested, visited) {
  if (head.preview?.kind !== 'redirect') return { error: '此重定向没有有效的目标地址。' };
  try {
    const source = new URL(head.url);
    const target = new URL(head.preview.location, source);
    if (!['http:', 'https:'].includes(target.protocol) || target.origin !== source.origin ||
        source.origin !== new URL(requested).origin || target.username || target.password) {
      return { error: '已停止预览：只能继续访问同一来源的 HTTP 网页。' };
    }
    source.hash = target.hash = '';
    visited.add(source.href);
    if (visited.has(target.href)) return { error: '已停止预览：网页反复重定向。' };
    if (visited.size > MAX_PREVIEW_REDIRECTS) return { error: '已停止预览：重定向次数过多。' };
    return { target: target.href };
  } catch {
    return { error: '此重定向没有有效的目标地址。' };
  }
}

// The preview owns one request at a time. Even confirmed redirects go
// through the same provider and its authorization checks, not the iframe.
async function preview(node, { peer, url }) {
  const dialog = byId('preview');
  if (previewOwner || dialog.open) return '请先关闭当前预览。';
  const frame = dialog.querySelector('iframe');
  const response = byId('response');
  const follow = byId('preview-follow');
  const generation = lease.generation;
  const visited = new Set();
  const owner = previewOwner = {
    cancel() {
      if (previewOwner !== owner) return;
      previewOwner = undefined;
      follow.onclick = null;
      follow.hidden = true;
      if (owner.id && generation === lease.generation && !lease.closing) {
        const id = owner.id;
        lease.run('cancel_web_request', current => current.cancel_web_request(id).catch(() => {}));
      }
    },
  };
  const active = () => previewOwner === owner && generation === lease.generation && !lease.closing && dialog.open;
  const fail = error => {
    if (!active()) return;
    owner.cancel();
    response.textContent = failure(error);
  };

  async function request(current, target) {
    if (!active()) return;
    follow.hidden = true;
    follow.onclick = null;
    frame.hidden = true;
    frame.srcdoc = '';
    response.textContent = '正在读取网页…';
    try {
      const { id } = JSON.parse(await current.begin_web_response(peer, JSON.stringify({ url: target })));
      if (!active()) {
        await current.cancel_web_request(id).catch(() => {});
        return;
      }
      owner.id = id;
      const decoder = new TextDecoder();
      const parts = [];
      let head;
      function finish() {
        owner.id = undefined;
        if (!head) throw new Error('incomplete Web response');
        if (head.preview?.kind === 'body') {
          parts.push(decoder.decode());
          showPreview(head, parts.join(''));
          frame.hidden = false;
          return;
        }
        const redirect = previewRedirect(head, target, visited);
        if (!redirect.target) {
          response.textContent = 'HTTP ' + head.status + ' · ' + redirect.error;
          return;
        }
        response.textContent = 'HTTP ' + head.status + ' · 重定向到 ' + redirect.target;
        follow.hidden = false;
        follow.onclick = () => {
          if (!active() || follow.hidden) return;
          follow.hidden = true;
          return lease.run('begin_web_response', current => request(current, redirect.target));
        };
      }
      const drain = async current => {
        try {
          for (let i = 0; i < 16 && active(); ++i) {
            const value = await current.read_web_binary(id);
            if (!active()) return;
            if (value === undefined) return schedule(25);
            if (value === null) return finish();
            if (typeof value === 'string') head = JSON.parse(value);
            else if (head?.preview?.kind === 'body') parts.push(decoder.decode(value, { stream: true }));
          }
          if (active()) schedule(0);
        } catch (error) {
          fail(error);
        }
      };
      function schedule(delay) {
        setTimeout(() => { if (active()) lease.run('read_web_binary', drain); }, delay);
      }
      schedule(0);
    } catch (error) {
      fail(error);
    }
  }

  dialog.onclose = () => {
    if (dialog.open) return;
    owner.cancel();
    frame.srcdoc = '';
  };
  dialog.showModal();
  await request(node, url);
}

function showPreview(result, body) {
  const frame = byId('preview').querySelector('iframe');
  const policy = '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; base-uri \'none\'; form-action \'none\'">';
  const template = document.createElement('template');
  const html = result.headers.some(([k, v]) => k.toLowerCase() === 'content-type' && /^text\/html/i.test(v));
  if (html) {
    // Parse in inert template content. Rebuild text and structural elements
    // only: no attributes, custom elements, URLs or foreign namespaces.
    const source = document.createElement('template');
    source.innerHTML = body;
    const tags = new Set('h1 h2 h3 h4 h5 h6 p br hr section div span b i strong em ul ol li pre code table tr th td'.split(' '));
    function copy(from, to) {
      for (const child of from.childNodes) {
        if (child.nodeType === Node.TEXT_NODE) to.append(child.data);
        if (child.nodeType !== Node.ELEMENT_NODE || child.matches('script,style,template,svg,math')) continue;
        const element = tags.has(child.localName) ? document.createElement(child.localName) : to;
        if (element !== to) to.append(element);
        copy(child, element);
      }
    }
    copy(source.content, template.content);
  } else {
    const pre = document.createElement('pre');
    pre.textContent = body;
    template.content.append(pre);
  }
  frame.srcdoc = policy + template.innerHTML;
  byId('response').textContent = 'HTTP ' + result.status + ' · 静态预览，脚本和外部资源已停用';

}

async function attach(node, { peer, workspace }) {
  if (terminal) return '请先分离当前终端。';
  if (!workspace) {
    const created = await node.request_terminal(peer, '{"operation":"create"}');
    workspace = JSON.parse(created).workspace;
  }
  if (lease.closing) return;
  const { id, max_chunk_bytes } = JSON.parse(await node.attach_terminal(peer, workspace, 80, 24));
  if (lease.closing) return;
  terminal = {
    peer, workspace, id, attachment: ++attachment, maxBytes: max_chunk_bytes,
    output: '', inputs: new Set(), turn: 0,
  };
  drainTerminal(terminal);
}

async function drainTerminal(session) {
  while (session === terminal && !lease.closing && !session.detaching) {
    const turn = session.turn;
    await lease.run('terminal_output', async node => {
      if (session !== terminal || session.detaching || turn !== session.turn) return;
      await readTerminal(node, session);
    });
  }
}

async function readTerminal(node, session) {
  const { id } = session;
  try {
    session.wait = node.terminal_wait();
    const raw = await node.terminal_output(session.wait, session.peer, id);
    if (!raw || session !== terminal || session.detaching || lease.closing) return;
    const event = JSON.parse(raw);
    if (event.pending) return;
    if (!event.attached) {
      await node.cancel_terminal(id);
      terminal = undefined;
      message = '终端连接已结束。';
    } else {
      // The attachment owns incremental UTF-8 decoding and the bounded tail.
      session.output = event.output;
    }
    repaint();
  } catch (error) {
    if (session !== terminal || session.detaching || lease.closing) return;
    terminal = undefined;
    await node.cancel_terminal(id).catch(() => {});
    message = failure(error);
    repaint();
  } finally {
    session.wait?.free();
    session.wait = undefined;
  }
}

async function perform(node, [name, arg, second, third], file) {
  switch (name) {
    case 'retry': await node.request_join(false); return '';
    case 'retryManual':
    case 'rejoin':
      if (name === 'retryManual') await node.new_manual_attempt();
      else await node.new_rejoin_attempt(arg);
      if (!lease.closing) await node.request_join(false);
      return '';
    case 'redeem': await node.redeem_guest(); break;
    case 'endGuest': {
      const receipt = JSON.parse(await node.end_guest(arg));
      if (!receipt.ended_locally || (arg && arg !== receipt.record)) return '未能核对本机退出决定。';
      return receipt.delivery.every(row => row.saved)
        ? '本机访问已结束，所有相关设备已确认保存。'
        : '本机访问已结束，部分设备尚未确认保存。';
    }
    case 'alias':
      await node.set_device_display_name(arg);
      return '设备名称已保存，成员设备将在后续联系时同步。';
    case 'saved': await node.acknowledge_recovery_saved(); break;
    case 'export': {
      if (!arg) return '请先填写恢复卡口令。';
      const card = await node.export_recovery_in_worker(arg);
      if (lease.closing) return;
      const requested = download(new Blob([card], { type: 'text/plain' }), 'MioCube-恢复卡.txt');
      if (!requested || lease.closing) return;
      try {
        await node.record_recovery_delivery(card);
        return requested;
      } catch {
        return '已请求下载，但无法登记本次导出。请核对当前网络并重新导出。';
      }
    }
    case 'inspect': return inspect(node, arg, file);
    case 'invite': return share(node.invitation());
    case 'precode': return share(await node.precode_invitation(expires(arg), BigInt(second)));
    case 'decide':
      if (third) await node.approve_admission(arg, second);
      else await node.reject_admission(arg, second);
      break;
    case 'propose':
      await node.propose_device_operation(arg, second);
      return '已创建提案，请核对下方待确认操作。';
    case 'confirm': await node.confirm_device_operation(arg); break;
    case 'execute': await node.execute_device_operation(arg); break;
    case 'requestConfirmation':
    case 'collect': {
      const result = name === 'collect'
        ? await node.collect_device_result(arg.id, arg.peer)
        : await node.request_device_confirmation(arg.id, arg.peer);
      const entry = JSON.parse(result);
      if (entry.operation.id !== arg.id) return '操作不匹配，请重新读取。';
      if (entry.stage === 'confirmed') return '已取回该操作的确认结果。';
      return name === 'collect' ? '对方尚未确认，请稍后取回。' : '已请求对方确认，请稍后取回结果。';
    }
    case 'sync': await node.sync_services(arg); break;
    case 'rule': return setRule(node, arg);
    case 'guest': {
      if (arg.service === 'notifications') return '通知同步仅限成员设备。';
      const address = JSON.stringify({ id: arg.provider, addrs: [] });
      return share(await node.issue_service_guest(address, arg.service, expires(3600)));
    }
    case 'revoke': await node.revoke_guest(arg); break;
    case 'receive':
      if (arg) await node.enable_files();
      else await node.disable_files();
      if (lease.ready) previousFiles = node.file_status();
      break;
    case 'send':
    case 'resume': {
      if (name === 'send') await node.send_file(arg, file);
      else await node.continue_file(arg, file);
      break;
    }
    case 'accept': if (!node.approve_file(arg)) return '接收请求已结束。'; break;
    case 'reject': if (!node.reject_file(arg)) return '接收请求已结束。'; break;
    case 'cancel': if (!node.cancel_file(arg)) return '该任务已无法取消。'; break;
    case 'check': await node.check_file_result(arg); break;
    case 'abandon': await node.abandon_file(arg); return '已移除本机发送记录。';
    case 'clearPartial': await node.clear_file_partial(arg); return '已清理本机半文件。';
    case 'download': return download(await node.received_file(arg), arg);
    case 'terminal': return attach(node, arg);
    case 'input': {
      const session = terminal;
      try {
        await node.send_terminal_line(session.id, arg.line);
      } catch (error) {
        if (/terminal input too large/i.test(String(error))) {
          return '输入过长，含回车最多 ' + session.maxBytes + ' 字节。';
        }
        throw error;
      }
      if (session !== terminal || session.detaching || lease.closing) return;
      session.accepted = Math.max(session.accepted ?? 0, arg.edit);
      repaint();
      return '';
    }
    case 'detach':
      if (!terminal || terminal.peer !== arg) return '终端未连接。';
      try { await node.detach_terminal(terminal.id); }
      finally { terminal = undefined; }
      break;
    case 'web': return preview(node, arg);
    case 'openDesktopStream': return openDesktopStream(node, arg, second);
    case 'desktopResume':
      if (desktop?.peer === arg) desktop.show();
      return '';
    case 'closeDesktopStream':
      if (desktop?.peer === arg) desktop.close();
      return '已断开桌面串流。';
    default: return '平台不支持此操作。';
  }
  return '操作完成。';
}

function forward({ peer, protocol, target, input, size }) {
  const key = peer + ':' + protocol;
  const row = { peer, protocol, target, state: 'pending' };
  exchanges.set(key, row);
  repaint();
  const settle = result => {
    if (lease.closing || exchanges.get(key) !== row) return;
    Object.assign(row, result);
    repaint();
  };
  const payload = new TextEncoder().encode(input);
  const tcp = protocol === 'tcp';
  if (payload.length > 4096) return settle({ state: 'error', error: '请求最多 4096 字节。' });
  if (tcp && (!/^\d+$/.test(size) || Number(size) > 4096)) {
    return settle({ state: 'error', error: '请填写 0–4096 的响应字节数。' });
  }
  return lease.run('forward_exchange', async node => {
    try {
      const bytes = await node.forward_exchange(peer, protocol, target, payload, tcp ? Number(size) : undefined);
      settle({
        state: 'received', bytes: bytes.byteLength, truncated: bytes.byteLength > 4096,
        text: new TextDecoder().decode(bytes.subarray(0, 4096)),
      });
    } catch (error) {
      const detail = /response too large/i.test(String(error)) ? '回复超过单次交换上限。'
        : /timeout|timed out|deadline/i.test(String(error)) ? '等待回复超时。' : failure(error);
      settle({ state: 'error', error: detail });
    }
  });
}

const expires = seconds => BigInt(Math.floor(Date.now() / 1000) + seconds);

// Translate workbench verbs to SDK calls. The SDK classifies the borrow.
const methods = {
  retry: 'request_join', retryManual: 'new_manual_attempt', rejoin: 'new_rejoin_attempt',
  redeem: 'redeem_guest', endGuest: 'end_guest', alias: 'set_device_display_name',
  saved: 'acknowledge_recovery_saved', export: 'export_recovery_in_worker', inspect: 'status',
  invite: 'invitation', precode: 'precode_invitation', decide: 'approve_admission',
  propose: 'propose_device_operation', confirm: 'confirm_device_operation', execute: 'execute_device_operation',
  requestConfirmation: 'request_device_confirmation', collect: 'collect_device_result',
  sync: 'sync_services', rule: 'edit_service_rule', guest: 'issue_service_guest', revoke: 'revoke_guest',
  receive: 'enable_files', send: 'send_file', resume: 'continue_file', accept: 'approve_file',
  reject: 'reject_file', cancel: 'cancel_file', check: 'check_file_result', download: 'received_file',
  abandon: 'abandon_file', clearPartial: 'clear_file_partial', terminal: 'attach_terminal',
  input: 'send_terminal_line', detach: 'detach_terminal', web: 'begin_web_response',
  openDesktopStream: 'open_desktop_stream_cancellable', closeDesktopStream: 'state_snapshot',
  desktopResume: 'state_snapshot',
};

export async function dispatch(command) {
  await sdk;
  if (lease.closing) return;
  const args = JSON.parse(command);
  const [name, arg] = args;
  if (name === 'open') {
    void lease.transition(open);
    return;
  }
  if (!lease.generation || lease.opening) return;
  if (name === 'create' || name === 'join') {
    void lease.transition(() => name === 'create'
      ? enter(lease.node, name, arg)
      : enter(lease.node, arg.startsWith('miocube://guest/') ? 'guest' : 'join', args[2], arg, args[3]));
    return;
  }
  if (name === 'forward') {
    void forward(arg);
    return;
  }
  const purpose = name === 'send' ? '发送到 ' + arg
    : { resume: '重选原文件继续发送', inspect: '本地核验恢复卡' }[name];
  const generation = lease.generation;
  const file = purpose && await pickFile(purpose);
  if (lease.closing || generation !== lease.generation || (purpose && !file)) return;
  // The Rust command owner can immediately observe or shut down. The lease
  // retains the actual borrow and publishes its eventual result.
  const session = terminal;
  if (name === 'input' || name === 'detach') {
    if (!session || session.detaching || session.peer !== (name === 'input' ? arg.peer : arg)) return;
    if (name === 'detach') {
      session.detaching = true;
      session.wait?.interrupt();
    } else {
      if (arg.attachment !== session.attachment || session.inputs.has(arg.edit) ||
          session.accepted >= arg.edit) return;
      if (session.inputs.size >= 16) {
        message = '终端输入队列已满，请稍后重试。';
        return repaint();
      }
      session.inputs.add(arg.edit);
    }
  }
  if (session && name !== 'input') {
    session.turn++;
    session.wait?.interrupt();
  }
  if (name === 'terminal') {
    if (lease.attaching) return;
    lease.attaching = true;
  }
  if (name === 'closeDesktopStream' && desktop?.peer === arg) desktop.opening?.cancel();
  const method = name === 'decide' && !args[3] ? 'reject_admission'
    : name === 'receive' && !arg ? 'disable_files' : methods[name];
  lease.run(method, node => {
    if (name === 'input' || name === 'detach') {
      if (session !== terminal || (name === 'input' && session.detaching)) return;
    }
    return lease.result(() => perform(node, args, file));
  }).finally(() => {
    if (name === 'input') session.inputs.delete(arg.edit);
    if (name === 'terminal') lease.attaching = false;
  });
}

const opus = { codec: 'opus', sampleRate: 48000, numberOfChannels: 2 };
const profiles = {
  h264: ['avc1.640028', 'avc1.42E01E'],
  hevc: ['hev1.1.6.L120.90'],
  av1: ['av01.0.08M.08'],
};

async function supported(decoder, config) {
  try {
    return (await decoder.isConfigSupported(config)).supported === true;
  } catch {
    return false;
  }
}

async function probeDesktop() {
  const video = {};
  const webCodecs = typeof VideoDecoder === 'function' && typeof EncodedVideoChunk === 'function';
  if (webCodecs) {
    for (const [name, ids] of Object.entries(profiles)) {
      for (const codec of ids) {
        const config = { codec, optimizeForLatency: true };
        if (await supported(VideoDecoder, config)) video[name] ??= Object.freeze(config);
      }
    }
  }
  const audio = typeof AudioContext === 'function' && typeof AudioDecoder === 'function'
    && typeof EncodedAudioChunk === 'function' && await supported(AudioDecoder, opus);
  const contacts = window.PointerEvent ? Math.min(navigator.maxTouchPoints || 0, 10) : 0;
  return Object.freeze({
    webCodecs, video: Object.freeze(video), opus: audio, secureContext: window.isSecureContext,
    inputs: Object.freeze({
      absolute_pointer: true, keyboard: true, extended_mouse_buttons: true, horizontal_scroll: true,
      native_touch: contacts > 0, max_contacts: contacts, text_commit: true, sas: false,
      relative_pointer: typeof byId('desktop-canvas').requestPointerLock === 'function',
    }),
  });
}

function desktopUnavailable() {
  if (!capabilities) return '正在检测视频解码能力…';
  if (!capabilities.secureContext) return '桌面观看需要安全连接，请使用 HTTPS 或 localhost。';
  if (!capabilities.webCodecs) return '当前浏览器不支持 WebCodecs 视频解码，请升级浏览器。';
  if (!Object.keys(capabilities.video).length) return '此浏览器无法解码 H.264、HEVC 或 AV1。';
  if (typeof BrowserNetwork.prototype.open_desktop_stream_cancellable !== 'function') return '此版本未包含桌面串流服务。';
  return null;
}

function desktopFailure(error) {
  if (/busy/i.test(error)) return '对端正在串流，请稍后重试。';
  if (/Denied|unauthorized|access/i.test(error)) return '桌面串流未获授权或权限已收回。';
  if (/NoDisplay/.test(error)) return '对端没有可共享的显示器。';
  if (/Hardware|NoCommonVideo/.test(error)) return '对端无法使用当前浏览器支持的视频编码。';
  if (/disabled/.test(error)) return '对端未启用桌面串流。';
  return '桌面串流已中断，请检查网络和对端状态后重新连接。';
}

async function openDesktopStream(node, peer, inputIntent) {
  if (inputIntent !== 'interactive' && inputIntent !== 'view_only') return '无法确认桌面观看方式。';
  const reason = desktopUnavailable();
  if (reason) return reason;
  if (desktop) {
    if (desktop.peer !== peer) return '请先断开另一台设备的桌面串流。';
    if (desktop.inputIntent !== inputIntent) return '请先断开现有串流，再切换观看方式。';
    desktop.show();
    return '';
  }
  const viewer = new DesktopViewer(peer, inputIntent);
  desktop = viewer;
  try {
    viewer.show();
    viewer.opening = node.desktop_opening();
    const handle = await node.open_desktop_stream_cancellable(viewer.opening, peer, JSON.stringify({
      typed_media: true,
      input_intent: inputIntent,
      codecs: Object.keys(capabilities.video), opus_48k_stereo: capabilities.opus, inputs: capabilities.inputs,
    }), (type, data, epoch, seq, time, flag, discontinuity) => {
      if (desktop !== viewer) return;
      // Media views are valid only until this callback returns. WebCodecs
      // copies the bytes during chunk construction, before we return credit.
      if (type === 'video') return viewer.decodeVideo({
        media_epoch: epoch, sequence: seq, capture_us: time, random_access: flag,
      }, data);
      if (type === 'audio') return viewer.decodeAudio({
        audio_epoch: epoch, seq, timestamp_us: time, silence: flag, discontinuity,
      }, data);
      viewer.receive(JSON.parse(type), data);
    });
    if (desktop !== viewer) {
      handle.close();
      handle.free();
      return '';
    }
    viewer.handle = handle;
    if (viewer.paused) handle.set_video_paused(true);
    viewer.settingsEnabled(true);
    viewer.soundLabel();
    viewer.present();
    return '';
  } catch (error) {
    if (desktop !== viewer) return '';
    viewer.close();
    return desktopFailure(error);
  } finally {
    viewer.opening?.free();
    viewer.opening = undefined;
  }
}

function dispose(decoder) {
  if (decoder && decoder.state !== 'closed') decoder.close();
}

// Rust validates every epoch's random access unit before this callback.
// Compare the initialization prefix exactly; never retain the borrowed view.
function initialization(codec, bytes) {
  const end = Math.min(65536, bytes.length);
  if (codec === 'av1') {
    for (let i = 0; i < end;) {
      const header = bytes[i];
      const type = (header >> 3) & 15;
      if (type === 3 || type === 6) return bytes.slice(0, i);
      i += header & 4 ? 2 : 1;
      let size = 0;
      for (let scale = 1; i < end; scale *= 128) {
        const part = bytes[i++];
        size += (part & 127) * scale;
        if (!(part & 128)) break;
      }
      i += size;
    }
  } else {
    for (let i = 2; i < end && i + 1 < bytes.length; i++) {
      if (bytes[i] !== 1 || bytes[i - 1] || bytes[i - 2]) continue;
      const nal = bytes[i + 1];
      if (codec === 'h264' ? (nal & 31) === 5 : [19, 20].includes((nal >> 1) & 63))
        return bytes.slice(0, i + 1);
    }
  }
}

class DesktopViewer {
  constructor(peer, inputIntent) {
    this.peer = peer;
    this.inputIntent = inputIntent;
    this.viewOnly = inputIntent === 'view_only';
    this.dialog = byId('desktop-stream-viewer');
    this.surface = byId('desktop-surface');
    this.canvas = byId('desktop-canvas');
    this.ctx = this.canvas.getContext('2d', { alpha: false });
    this.events = new AbortController();
    this.keys = new Set();
    this.buttons = new Set();
    this.touches = new Map();
    this.touchMode = navigator.maxTouchPoints > 0 && matchMedia('(any-hover: none)').matches;
    this.gesture = 0;
    this.pending = new Map();
    this.soundEpoch = 0;
    this.queuedSound = 0;
    this.muted = true;
    this.audioAvailable = false;
    this.frames = 0;
    this.retries = 0;
    this.status = '正在连接…';
    this.bindControls();
    this.bindInput();
    this.paused = undefined;
    this.soundGeneration = 0;
  }

  on(element, name, listener, options = {}) {
    element.addEventListener(name, listener, { ...options, signal: this.events.signal });
  }

  projection() {
    return { peer: this.peer, status: this.status };
  }

  settingsEnabled(enabled) {
    for (const id of ['resolution', 'fps', 'keyframe']) byId(id).disabled = !enabled;
  }

  show() {
    if (!this.dialog.open) this.dialog.showModal();
    this.visibility();
    this.canvas.focus();
    this.reveal();
    this.present();
  }

  reveal() {
    this.controlsUntil = performance.now() + 2600;
    const bar = byId('desktop-controls');
    bar.classList.remove('idle');
    if (!this.last || this.hideTimer) return;
    const expire = () => {
      const remaining = this.controlsUntil - performance.now();
      if (remaining > 0) this.hideTimer = setTimeout(expire, remaining);
      else {
        this.hideTimer = undefined;
        bar.classList.add('idle');
      }
    };
    this.hideTimer = setTimeout(expire, 2600);
  }

  visibility() {
    const paused = document.hidden || !this.dialog.open;
    if (paused === this.paused) return;
    const restoring = this.paused === true;
    this.paused = paused;
    if (paused) {
      clearInterval(this.timer);
      this.release();
      this.mute();
      this.clearVideo();
      this.last = undefined;
      this.recovering = true;
    } else {
      this.timer = setInterval(() => this.tick(), 1000);
      this.lastVideo = performance.now();
      if (restoring && this.format) this.recovering = true;
    }
    if (desktop === this) this.handle?.set_video_paused(paused);
  }

  notice(text) {
    byId('desktop-notice').textContent = text || (this.viewOnly ? '仅观看' : '');
    this.reveal();
  }

  tick() {
    if (!this.format) return;
    if (this.paused) return;
    const since = this.recovering || !this.last ? this.lastVideo : this.pendingSince;
    if (since !== undefined && performance.now() - since > 8000) {
      this.recover();
    }
    if (this.last) {
      this.status = this.canvas.width + ' × ' + this.canvas.height + ' · '
        + this.format.codec.toUpperCase() + ' · ' + this.frames + ' FPS';
      byId('desktop-stats').textContent = this.status;
    }
    this.frames = 0;
  }

  hide() {
    this.release();
    if (document.pointerLockElement === this.canvas) document.exitPointerLock();
    if (document.fullscreenElement === this.surface) {
      navigator.keyboard?.unlock();
      document.exitFullscreen().catch(() => {});
    }
    this.dialog.close();
    this.visibility();
  }

  close(reason) {
    if (desktop !== this) return;
    this.opening?.cancel();
    desktop = undefined;
    this.events.abort();
    clearInterval(this.timer);
    clearTimeout(this.hideTimer);
    this.hide();
    this.clearVideo();
    this.handle?.close();
    this.handle?.free();
    this.handle = undefined;
    dispose(this.video);
    this.pcm?.disconnect();
    this.pcm?.port.close();
    this.audioContext?.close().catch(() => {});
    this.canvas.width = 0;
    if (reason) lease.run('state_snapshot', () => lease.result(() => reason));
  }

  receive(event, data) {
    switch (event.type) {
      case 'ready':
        this.audioEpoch = BigInt(event.ready.audio_epoch);
        this.setAudio(event.ready.audio_state);
        this.setInputs(event.ready.inputs);
        this.resetVideo(event.ready);
        break;
      case 'inputs_changed':
        this.clearInput();
        this.setInputs(event.caps);
        if (!event.caps.relative_pointer && document.pointerLockElement === this.canvas) {
          document.exitPointerLock();
        }
        if (this.viewOnly) this.notice('对端已停止输入控制，当前仅可观看。');
        else this.present();
        break;
      case 'input_granted':
        this.setInputs(event.caps);
        clearTimeout(this.receiptTimer);
        this.receiptTimer = undefined;
        this.grant = event.stamp;
        if (this.viewOnly || this.paused || this.recovering || !this.last ||
            !document.hasFocus() || !this.inputInScope()) return this.release();
        this.caps = event.caps;
        break;
      case 'released':
        if (this.grant?.input_epoch === event.stamp.input_epoch) this.clearInput();
        if (this.dialog.open && document.hasFocus()) this.present();
        break;
      case 'media_reset': this.resetVideo(event); break;
      case 'video': this.decodeVideo(event, data); break;
      case 'cursor_update': this.canvas.style.cursor = event.visible ? 'default' : 'none'; break;
      case 'audio_reset':
        this.audioEpoch = BigInt(event.audio_epoch);
        this.silence();
        break;
      case 'audio_interrupted':
        if (!this.muted && this.audioAvailable && BigInt(event.audio_epoch) === this.audioEpoch) {
          this.silence();
          this.audioInterrupted = true;
          this.soundLabel();
          this.notice('音频传输中断，画面仍可观看。');
        }
        break;
      case 'audio_recovered':
        if (this.audioInterrupted && BigInt(event.audio_epoch) === this.audioEpoch) {
          this.audioInterrupted = false;
          this.soundLabel();
          this.notice('音频传输已恢复。');
        }
        break;
      case 'audio_state': this.setAudio(event.state); break;
      case 'audio': this.decodeAudio(event, data); break;
      case 'closed': this.close(desktopFailure(event.error)); break;
    }
  }

  clearVideo() {
    this.pending.clear();
    this.pendingSince = undefined;
    this.pendingBytes = 0;
    this.resumeReader?.();
    this.resumeReader = undefined;
  }

  decoderProgress() {
    if (this.video?.decodeQueueSize < 6 && this.pending.size < 12 && this.pendingBytes < 8 * 1024 * 1024) {
      this.resumeReader?.();
      this.resumeReader = undefined;
    }
  }

  resetVideo(format) {
    format.media_epoch = BigInt(format.media_epoch);
    this.clearInput();
    this.last = undefined;
    this.lastVideo = performance.now();
    this.format = format;
    this.status = '等待关键帧…';
    byId('desktop-stats').textContent = this.status;
    this.clearVideo();
    this.waitKey = true;
    this.recovering = false;
    this.notice('等待关键帧…');
  }

  configureVideo(data) {
    const format = this.format;
    const previous = this.decoderFormat;
    const header = initialization(format.codec, data);
    const reuse = this.video?.state === 'configured' && !this.decoderFailed &&
      ['rotation', 'width', 'height', 'codec'].every(key => previous[key] === format[key]) &&
      header && header.length === this.header?.length && header.every((b, i) => this.header[i] === b);
    this.header = header;
    this.decoderFormat = format;
    this.decoderFailed = false;
    if (reuse) {
      try {
        this.video.reset();
        this.video.configure(capabilities.video[format.codec]);
        return;
      } catch { /* Replace a failed backend. */ }
    }
    dispose(this.video);
    const rotation = { r0: 0, r90: 1, r180: 2, r270: 3 }[format.rotation];
    this.rotation = rotation;
    const width = rotation % 2 ? format.height : format.width;
    const height = rotation % 2 ? format.width : format.height;
    if (this.canvas.width !== width) this.canvas.width = width;
    if (this.canvas.height !== height) this.canvas.height = height;
    const decoder = new VideoDecoder({
      output: frame => {
        try {
          if (decoder !== this.video || desktop !== this || this.recovering || this.paused) return;
          const meta = this.pending.get(frame.timestamp);
          if (!meta || meta.media_epoch !== this.format.media_epoch) return;
          this.pending.delete(frame.timestamp);
          this.pendingSince = this.pending.size ? performance.now() : undefined;
          this.pendingBytes -= meta.bytes;
          this.decoderProgress();
          this.ctx.setTransform(1, 0, 0, 1, this.canvas.width / 2, this.canvas.height / 2);
          this.ctx.rotate(rotation * Math.PI / 2);
          this.ctx.drawImage(frame, -format.width / 2, -format.height / 2, format.width, format.height);
          const first = !this.last;
          this.last = meta;
          if (first) {
            this.notice('');
            this.status = this.canvas.width + ' × ' + this.canvas.height + ' · ' + format.codec.toUpperCase();
            byId('desktop-stats').textContent = this.status;
            lease.run('state_snapshot', refresh);
          }
          this.frames++;
          this.retries = 0;
          this.lastVideo = performance.now();
          this.present();
        } catch {
          this.recover();
        } finally {
          frame.close();
        }
      },
      error: () => { if (decoder === this.video) { this.decoderFailed = true; this.recover(); } },
    });
    this.video = decoder;
    decoder.ondequeue = () => { if (this.video === decoder) this.decoderProgress(); };
    // Without description, AVC/HEVC accept Annex B, including in-band SPS/PPS.
    // The Rust receiver validates the IDR and parameter sets on each new epoch.
    decoder.configure(capabilities.video[format.codec]);
  }

  decodeVideo(meta, data) {
    if (this.paused || this.recovering || meta.media_epoch !== this.format.media_epoch) return;
    if (this.waitKey) {
      if (!meta.random_access) return;
      try { this.configureVideo(data); }
      catch { this.decoderFailed = true; return this.recover(); }
    }
    if (!this.pending.size) this.pendingSince = performance.now();
    meta.bytes = data.byteLength;
    this.pendingBytes += meta.bytes;
    this.waitKey = false;
    const timestamp = Math.max(Number(meta.capture_us), (this.pts ?? -1) + 1);
    this.pts = timestamp;
    this.pending.set(timestamp, meta);
    try {
      this.video.decode(new EncodedVideoChunk({ type: meta.random_access ? 'key' : 'delta', timestamp, data }));
      if (this.video.decodeQueueSize >= 6 || this.pending.size >= 12 || this.pendingBytes >= 8 * 1024 * 1024)
        return new Promise(resolve => { this.resumeReader = resolve; });
    } catch {
      this.decoderFailed = true;
      this.recover();
    }
  }

  recover() {
    if (desktop !== this || !this.handle || this.paused) return;
    this.clearVideo();
    if (++this.retries > 3) return this.close('无法恢复桌面画面，请检查网络或更换浏览器。');
    this.lastVideo = performance.now();
    this.recovering = true;
    this.release();
    this.notice('正在重新同步画面…');
    this.handle.request_keyframe();
  }

  setInputs(caps) {
    // The SDK validates the negotiated ceiling. Video resets and focus
    // changes must not restore a retired input capability.
    this.viewOnly ||= !(caps.absolute_pointer || caps.relative_pointer || caps.keyboard ||
      caps.native_touch || caps.text_commit || caps.sas);
    byId('lock-pointer').disabled = this.viewOnly || !caps.relative_pointer;
    byId('ime-toggle').disabled = this.viewOnly || !caps.text_commit;
  }

  mouseInPicture() {
    return document.pointerLockElement === this.canvas ||
      Boolean(this.mousePosition && this.point(this.mousePosition, false));
  }

  imeFocused() {
    const field = byId('desktop-ime');
    return !field.hidden && document.activeElement === field;
  }

  inputInScope() {
    return this.imeFocused() ||
      (document.activeElement === this.canvas && (this.touchMode || this.mouseInPicture()));
  }

  updateMouse(event) {
    this.touchMode = false;
    this.mousePosition = event && { clientX: event.clientX, clientY: event.clientY };
    const pos = event && this.point(event, false);
    if (pos || document.pointerLockElement === this.canvas) this.present();
    else if ((this.grant || this.receipts) && !this.imeFocused()) this.release();
    return pos;
  }

  present() {
    if (!this.last || !this.handle || this.grant || this.receiptTimer || this.paused ||
        !document.hasFocus() || this.recovering || this.receipts >= 3) return;
    // In interactive mode Presented can cause a new grant. While the
    // pointer is out, keep the video and channel alive without renewing input.
    if (!this.viewOnly && !this.inputInScope()) return;
    this.handle.presented(this.last.media_epoch, this.last.sequence);
    if (++this.receipts < 3) {
      this.receiptTimer = setTimeout(() => {
        this.receiptTimer = undefined;
        this.present();
      }, 750);
    }
  }

  setAudio(state) {
    this.audioAvailable = capabilities.opus && state !== 'unavailable';
    if (!this.audioAvailable) {
      this.audioInterrupted = false;
      this.silence();
    }
    this.soundLabel();
  }

  soundLabel() {
    const button = byId('sound');
    button.disabled = (!this.audioAvailable && this.muted) || !this.handle || this.soundStarting;
    button.textContent = !this.audioAvailable ? (this.muted ? '无音频' : '无音频 · 关闭声音')
      : this.muted ? '开启声音' : this.audioInterrupted ? '音频中断 · 关闭声音' : '静音';
  }

  silence() {
    dispose(this.audio);
    this.audio = undefined;
    this.pcm?.port.postMessage({ reset: ++this.soundEpoch });
    this.queuedSound = 0;
    this.audioSeq = undefined;
  }

  mute() {
    this.soundGeneration++;
    const notify = !this.muted && this.handle && desktop === this;
    this.muted = true;
    this.audioInterrupted = false;
    this.silence();
    this.audioContext?.suspend().catch(() => {});
    this.soundLabel();
    if (notify) this.handle.update_settings('{"type":"update_settings","audio_enabled":false}');
  }

  async toggleSound() {
    if (!this.muted) return this.mute();
    if (this.soundStarting || this.paused || !this.handle) return;
    const generation = ++this.soundGeneration;
    this.soundStarting = true;
    this.soundLabel();
    try {
      const ctx = this.audioContext ??= new AudioContext({ latencyHint: 'interactive', sampleRate: 48000 });
      await ctx.resume();
      if (desktop !== this || generation !== this.soundGeneration) return;
      if (ctx.state !== 'running' || ctx.sampleRate !== 48000) throw new Error('audio unavailable');
      if (!this.pcm) {
        await ctx.audioWorklet.addModule(this.handle.audio_worklet_url());
        if (desktop !== this || generation !== this.soundGeneration) return;
        this.pcm = new AudioWorkletNode(ctx, 'miocube-pcm', {
          numberOfInputs: 0, numberOfOutputs: 1, outputChannelCount: [2],
        });
        this.pcm.port.postMessage({ reset: this.soundEpoch });
        this.pcm.port.onmessage = ({data}) => {
          if (data.epoch === this.soundEpoch) this.queuedSound = Math.max(0, this.queuedSound - data.frames);
        };
        this.pcm.onprocessorerror = () => { if (desktop === this) this.mute(); };
        this.pcm.connect(ctx.destination);
      }
      if (!this.audioAvailable) return;
      this.handle.update_settings('{"type":"update_settings","audio_enabled":true}');
      this.muted = false;
    } catch {
      if (desktop === this) {
        this.mute();
        this.notice('声音未开启，请检查浏览器的声音权限。');
      }
    } finally {
      this.soundStarting = false;
      if (desktop === this) this.soundLabel();
    }
  }

  decodeAudio(meta, data) {
    if (this.muted || !this.audioAvailable || !this.dialog.open || document.hidden || meta.audio_epoch !== this.audioEpoch) return;
    if (meta.discontinuity || (this.audioSeq !== undefined && meta.seq !== this.audioSeq)) this.silence();
    this.audioSeq = (meta.seq + 1) >>> 0;
    if (meta.silence) return;
    const fail = () => {
      this.mute();
      this.notice('音频播放中断，可重新开启声音。');
    };
    try {
      if (!this.audio) {
        const decoder = new AudioDecoder({
          output: frame => {
            try {
              if (this.audio !== decoder || this.muted) return;
              const ctx = this.audioContext;
              if (ctx.state !== 'running') return fail();
              if (this.queuedSound + frame.numberOfFrames > 7200) return;
              const planes = [];
              for (let i = 0; i < frame.numberOfChannels; i++) {
                const plane = new Float32Array(frame.numberOfFrames);
                frame.copyTo(plane, { planeIndex: i, format: 'f32-planar' });
                planes.push(plane);
              }
              this.queuedSound += frame.numberOfFrames;
              this.pcm.port.postMessage(planes, planes.map(plane => plane.buffer));
            } catch {
              fail();
            } finally {
              frame.close();
            }
          },
          error: () => { if (decoder === this.audio) fail(); },
        });
        this.audio = decoder;
        decoder.configure(opus);
      }
      if (this.audio.decodeQueueSize > 6) return this.silence();
      this.audio.decode(new EncodedAudioChunk({ type: 'key', timestamp: Number(meta.timestamp_us), data }));
    } catch {
      fail();
    }
  }

  bindControls() {
    const click = (id, fn) => this.on(byId(id), 'click', () => {
      this.canvas.focus();
      fn();
    });
    this.canvas.style.cursor = 'default';
    byId('lock-pointer').disabled = byId('ime-toggle').disabled = true;
    this.settingsEnabled(false);
    byId('desktop-stats').textContent = this.status;
    byId('fps').value = 'fps60';
    byId('resolution').value = 'original';
    byId('fullscreen').disabled = !document.fullscreenEnabled;
    byId('fullscreen').textContent = '全屏';
    byId('lock-pointer').textContent = '锁定指针';
    this.soundLabel();
    this.clearInput();
    this.notice('正在连接远程桌面…');
    click('disconnect', () => {
      this.close();
      lease.run('state_snapshot', refresh);
    });
    click('minimize', () => {
      this.hide();
      lease.run('state_snapshot', refresh);
    });
    click('keyframe', () => this.handle?.request_keyframe());
    click('sound', () => this.toggleSound());
    this.on(byId('ime-toggle'), 'click', () => {
      const field = byId('desktop-ime');
      const opening = field.hidden;
      this.release();
      if (opening) {
        field.hidden = false;
        field.focus();
        this.present();
      } else {
        this.canvas.focus();
      }
    });
    click('fullscreen', async () => {
      try {
        if (document.fullscreenElement) await document.exitFullscreen();
        else {
          await this.surface.requestFullscreen();
          if (!this.viewOnly && document.fullscreenElement === this.surface) {
            // Keyboard Lock is optional; the UA may retain reserved shortcuts.
            await navigator.keyboard?.lock([...hid.keys()].filter(code => code !== 'Escape')).catch(() => {});
          }
        }
      } catch {
        this.notice('浏览器未允许全屏。');
      }
    });
    click('lock-pointer', async () => {
      try {
        if (document.pointerLockElement === this.canvas) document.exitPointerLock();
        else await this.canvas.requestPointerLock();
      } catch {
        this.notice('浏览器未允许锁定指针。');
      }
    });
    this.on(document, 'pointerlockerror', () => this.notice('浏览器未允许锁定指针。'));
    this.on(document, 'pointerlockchange', () => {
      this.release();
      const locked = document.pointerLockElement === this.canvas;
      if (!locked) this.mousePosition = undefined;
      byId('lock-pointer').textContent = locked ? '解除锁定' : '锁定指针';
      this.notice(locked ? '按 Esc 解除指针锁定' : '');
      this.present();
    });
    this.on(document, 'fullscreenchange', () => {
      this.release();
      const full = document.fullscreenElement === this.surface;
      if (!full) navigator.keyboard?.unlock();
      byId('fullscreen').textContent = full ? '退出全屏' : '全屏';
      this.present();
    });
    this.on(this.dialog, 'cancel', event => {
      event.preventDefault();
      this.reveal();
    });
    for (const id of ['resolution', 'fps']) {
      this.on(byId(id), 'change', () => {
        this.handle?.update_settings(JSON.stringify({
          type: 'update_settings', resolution_cap: byId('resolution').value, target_fps: byId('fps').value,
        }));
        this.canvas.focus();
      });
    }
    this.on(this.dialog, 'pointermove', () => this.reveal());
    this.on(this.dialog, 'pointerdown', () => this.reveal());
  }

  queueMotion(type, dx = 0, dy = 0) {
    const old = this.motion;
    if (old && (old.type !== type || Math.abs(old.dx + dx) > 2147483647 ||
        Math.abs(old.dy + dy) > 2147483647)) this.flushMotion();
    if (!this.motion) {
      this.motion = { type, dx: 0, dy: 0 };
      this.motionTimer = setTimeout(() => this.flushMotion(), 12);
    }
    this.motion.dx += dx;
    this.motion.dy += dy;
  }

  flushMotion() {
    const motion = this.motion;
    if (!motion) return;
    clearTimeout(this.motionTimer);
    this.motion = undefined;
    if (!this.grant || !this.handle) return;
    try {
      if (motion.type === 'relative') this.handle.relative_pointer(motion.dx, motion.dy);
      else {
        const points = new Uint16Array(this.touches.size * 4);
        let i = 0;
        for (const p of this.touches.values()) {
          points[i++] = p.pointer_id;
          points[i++] = p.x;
          points[i++] = p.y;
          points[i++] = p.pressure;
        }
        this.handle.finger_moves(BigInt(this.gesture), BigInt(Math.floor(performance.now() * 1000)), points);
      }
    } catch {
      this.close('输入通道异常，已断开串流。');
    }
  }

  send(type, data) {
    this.flushMotion();
    if (!this.grant || !this.handle || (this.viewOnly && type !== 'release_input')) return;
    try {
      if (type === 'pointer') this.handle.pointer(data.x, data.y);
      else this.handle.send_input(JSON.stringify({ type, data }));
    } catch {
      this.close('输入通道异常，已断开串流。');
    }
  }

  clearInput() {
    clearTimeout(this.receiptTimer);
    this.receiptTimer = undefined;
    this.receipts = 0;
    clearTimeout(this.motionTimer);
    this.motion = undefined;
    this.grant = this.caps = undefined;
    this.keys.clear();
    this.buttons.clear();
    this.touches.clear();
    byId('desktop-ime').hidden = true;
    byId('desktop-ime').value = '';
  }

  release() {
    clearTimeout(this.motionTimer);
    this.motion = undefined;
    if (this.grant) this.send('release_input');
    this.clearInput();
  }

  point(event, clamp) {
    const { width, height } = this.canvas;
    const rect = this.canvas.getBoundingClientRect();
    const scale = Math.min(rect.width / width, rect.height / height);
    if (!scale || !Number.isFinite(scale)) return;
    const x = (event.clientX - rect.left - (rect.width - width * scale) / 2) / (width * scale);
    const y = (event.clientY - rect.top - (rect.height - height * scale) / 2) / (height * scale);
    if (!clamp && (x < 0 || y < 0 || x > 1 || y > 1)) return;
    const [u, v] = [[x, y], [y, 1 - x], [1 - x, 1 - y], [1 - y, x]][this.rotation];
    return { x: unit(u), y: unit(v) };
  }

  touch(event, phase) {
    if (!this.caps?.native_touch) return;
    if (phase !== 'move') this.flushMotion();
    const points = this.touches;
    const id = event.pointerId;
    if (phase === 'down') {
      if (points.size >= this.caps.max_contacts || points.has(id)) return;
      if (!points.size) {
        this.gesture++;
        this.nextContact = 0;
      }
      if (this.nextContact >= 32) return;
      const pos = this.point(event, false);
      if (!pos) return;
      this.canvas.setPointerCapture(id);
      points.set(id, { pointer_id: this.nextContact++, tool: event.pointerType === 'pen' ? 'stylus' : 'finger' });
    }
    if (!points.has(id)) return;
    Object.assign(points.get(id), this.point(event, true), { pressure: unit(event.pressure) });
    if (phase === 'move' && Array.from(points.values()).every(p => p.tool === 'finger'))
      return this.queueMotion('touch');
    const contacts = Array.from(points, ([key, contact]) => ({
      ...contact, phase: phase === 'cancel' || key === id ? phase : 'move',
    }));
    this.send('touch_frame', {
      geometry_generation: this.grant.geometry_generation, seq: '0',
      gesture_id: String(this.gesture), sample_us: String(Math.floor(performance.now() * 1000)), contacts,
    });
    if (phase === 'up') points.delete(id);
    if (phase === 'cancel') points.clear();
  }

  bindInput() {
    const canvas = this.canvas;
    const locked = () => document.pointerLockElement === canvas;
    const prevent = event => event.preventDefault();
    this.on(canvas, 'contextmenu', prevent);
    this.on(canvas, 'auxclick', prevent);
    this.on(window, 'blur', () => {
      this.mousePosition = undefined;
      this.release();
    });
    this.on(window, 'focus', () => this.present());
    this.on(document, 'visibilitychange', () => this.visibility());
    this.on(canvas, 'blur', event => {
      if (event.relatedTarget !== byId('desktop-ime')) this.release();
    });
    this.on(canvas, 'focus', () => this.present());
    this.on(window, 'resize', () => {
      if (!this.inputInScope()) this.release();
      else this.present();
    });
    this.on(canvas, 'pointerenter', event => {
      if (!this.viewOnly && event.pointerType === 'mouse' && !locked()) this.updateMouse(event);
    });
    this.on(canvas, 'pointerleave', event => {
      if (!this.viewOnly && event.pointerType === 'mouse' && !locked()) this.updateMouse();
    });
    for (const phase of ['down', 'move', 'up', 'cancel']) {
      this.on(canvas, 'pointer' + phase, event => {
        if (this.viewOnly) return;
        if (phase === 'down') canvas.focus();
        if (event.pointerType === 'mouse') {
          if (locked()) {
            if (phase === 'move' && this.grant)
              this.queueMotion('relative', fixed(event.movementX), fixed(event.movementY));
          } else if (phase !== 'cancel') {
            const pos = this.updateMouse(event);
            if (phase === 'down' && pos) canvas.setPointerCapture(event.pointerId);
            if (phase === 'move' && pos && !this.imeFocused()) this.send('pointer', pos);
          }
          if (phase === 'cancel') this.updateMouse();
        } else {
          prevent(event);
          if (phase === 'down' && this.point(event, false)) {
            this.touchMode = true;
            this.present();
          }
          this.touch(event, phase);
        }
      });
    }
    // Mouse events include chord transitions that pointerdown/up omit.
    for (const down of [true, false]) {
      this.on(canvas, down ? 'mousedown' : 'mouseup', event => {
        prevent(event);
        const button = ['left', 'middle', 'right', 'x1', 'x2'][event.button];
        if (this.viewOnly || this.touchMode || !this.grant || !button ||
            (!down && !this.buttons.has(button))) return;
        if (!locked()) {
          const pos = this.updateMouse(event);
          if (!pos) return;
          this.send('pointer', pos);
        }
        if (down) this.buttons.add(button);
        else this.buttons.delete(button);
        this.send('button', { button, down });
      });
      this.on(canvas, down ? 'keydown' : 'keyup', event => {
        if (event.isComposing || event.keyCode === 229) return;
        if (event.code === 'Backquote' && event.ctrlKey && event.altKey) {
          prevent(event);
          this.release();
          if (locked()) document.exitPointerLock();
          this.reveal();
          return;
        }
        if (event.code === 'Escape') {
          this.reveal();
          if (locked() || document.fullscreenElement) return;
        }
        const usage = hid.get(event.code);
        if (!usage || !this.caps?.keyboard || !this.mouseInPicture()) return;
        event.preventDefault();
        event.stopPropagation();
        if (event.repeat || this.keys.has(usage) === down) return;
        if (down) this.keys.add(usage);
        else this.keys.delete(usage);
        this.send('key', { usage, down });
      });
    }
    this.on(canvas, 'wheel', event => {
      prevent(event);
      if (this.viewOnly || !this.grant) return;
      if (!locked()) {
        const pos = this.updateMouse(event);
        if (!pos) return;
        this.send('pointer', pos);
        if (!this.grant) return;
      }
      const step = [1 / 100, 1 / 3, 1][event.deltaMode];
      this.send('wheel', {
        delta_x: this.caps.horizontal_scroll ? fixed(event.deltaX * step) : 0,
        delta_y: fixed(-event.deltaY * step),
      });
    }, { passive: false });
    const field = byId('desktop-ime');
    this.on(field, 'blur', () => {
      if (!field.hidden) this.release();
    });
    this.on(field, 'compositionend', event => {
      field.value = '';
      if (field.hidden || !event.data || !this.grant || !this.caps.text_commit) return;
      if (new TextEncoder().encode(event.data).length > 1024) return this.notice('每次最多提交 1024 字节。');
      this.send('text_commit', { geometry_generation: this.grant.geometry_generation, tx: '0', text: event.data });
    });
    this.on(field, 'keydown', event => {
      if (event.code === 'Escape' && !event.isComposing) {
        this.release();
        canvas.focus();
      }
    });
  }
}

const fixed = n => Math.max(-2147483648, Math.min(2147483647, Math.round(n * 65536)));
const unit = n => Math.round(Math.max(0, Math.min(1, n)) * 65535);
const hid = new Map();
function usages(first, codes) {
  codes.split(' ').forEach((code, index) => hid.set(code, first + index));
}
for (let i = 0; i < 26; i++) hid.set('Key' + String.fromCharCode(65 + i), i + 4);
for (let i = 1; i <= 24; i++) hid.set('F' + i, i <= 12 ? 57 + i : 91 + i);
usages(30, 'Digit1 Digit2 Digit3 Digit4 Digit5 Digit6 Digit7 Digit8 Digit9 Digit0');
usages(40, 'Enter Escape Backspace Tab Space Minus Equal BracketLeft BracketRight Backslash');
usages(51, 'Semicolon Quote Backquote Comma Period Slash CapsLock');
usages(70, 'PrintScreen ScrollLock Pause Insert Home PageUp Delete End PageDown ArrowRight ArrowLeft ArrowDown ArrowUp');
usages(83, 'NumLock NumpadDivide NumpadMultiply NumpadSubtract NumpadAdd NumpadEnter');
usages(89, 'Numpad1 Numpad2 Numpad3 Numpad4 Numpad5 Numpad6 Numpad7 Numpad8 Numpad9 Numpad0 NumpadDecimal IntlBackslash ContextMenu Power NumpadEqual');
usages(135, 'IntlRo KanaMode IntlYen Convert NonConvert');
usages(224, 'ControlLeft ShiftLeft AltLeft MetaLeft ControlRight ShiftRight AltRight MetaRight');

async function start() {
  sdk = init();
  const probe = probeDesktop();
  const player = await createPlayer(byId('app'), {
    wasm: './miocube_ui_bg.wasm', glue: './miocube_ui.js', dark: false,
    onError: () => { byId('startup').textContent = '界面运行失败，请刷新页面。'; },
  });
  player.runRust();
  byId('startup').textContent = '';
  await sdk;
  probe.then(support => { capabilities = support; repaint(); });
  await lease.transition(open);
  if (lease.closing) return;
  window.__miocubeWebHost = Object.freeze({
    ready: true, get capabilities() { return capabilities; },
    get nodeReady() { return Boolean(lease.node && !lease.closing); },
    getNotificationSession, getNotificationStatus, getNotificationCards, setNotificationPreferences,
    sendNotificationIntent, requestBrowserNotificationPermission, onNotificationFeedChange,
    desktopStream: Object.freeze({
      open: (peer, inputIntent = 'interactive') =>
        dispatch(JSON.stringify(['openDesktopStream', peer, inputIntent])),
      close: () => dispatch(JSON.stringify(['closeDesktopStream', desktop?.peer])),
      status: () => desktop?.projection() ?? { unavailable: desktopUnavailable() },
      requestKeyframe: () => desktop?.handle?.request_keyframe(),
    }),
  });

}

document.addEventListener('visibilitychange', () => {
  if (document.hidden) return suspendNotifications(true);
  // Expiry timers may have been throttled while this tab was hidden.
  lease.run('state_snapshot', refresh);
});
window.addEventListener('offline', () => lease.run('state_snapshot', refresh));
window.addEventListener('online', () => lease.run('state_snapshot', refresh));
window.addEventListener('beforeunload', () => suspendNotifications());
window.addEventListener('pagehide', closeNode, { once: true });
window.addEventListener('pageshow', event => { if (event.persisted) location.reload(); });
start().catch(() => {
  byId('startup').textContent = '无法启动 MioCube，请检查 HTTPS、WASM 文件和服务器 MIME 配置。';
});
