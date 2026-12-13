import init, { BrowserNetwork } from './pkg/miocube_browser.js';
import { createPlayer } from './nsh.js';

// An SDK observer owns its subscription, but async &mut self methods borrow
// the handle until settlement. Serialize *all* handle accesses, including reads.
let tail = Promise.resolve();
function serialized(run) {
  const result = tail.then(run);
  tail = result.catch(() => {});
  return result;
}

let node;
let watching;
let replaced = false;
let message = '';
let terminal;
let forward;
let pending;
let wake;
let previousFiles;
let stopping = false;
let capabilities;
let desktop;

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
  // Coalesce bursts, but don't lose the lease boundary in the process.
  const next = JSON.stringify({ ...state, message, replaced, offline: !navigator.onLine });
  if (wake) {
    wake(next);
    wake = undefined;
    replaced = false;
  } else {
    pending = next;
  }
}

function failure(error) {
  const detail = String(error);
  if (/already active|lock held/i.test(detail)) return '此身份已在另一个标签页使用。请先关闭该页，再重新打开。';
  if (/Web Locks required|not supported|storage unavailable/i.test(detail)) return '平台不支持所需存储或锁，请检查浏览器权限。';
  if (/disabled|not enabled/i.test(detail)) return '服务未启用，请在提供设备上开启。';
  if (/unauthorized|permission denied|access[_ ](revoked|unavailable)|not[_ ](allowed|authorized)/i.test(detail)) return '未授权，请联系服务提供者。';
  if (/quota|disk full/i.test(detail)) return '本站存储空间不足，请先导出重要文件并释放空间。';
  if (!navigator.onLine || /unreachable|deadline|timed out|offline/i.test(detail)) return '离线或暂时无法连接，请检查网络和对端状态。';
  if (/rejected|incomplete/i.test(detail)) return '请求被拒绝或材料不完整，请核对链接和授权。';
  return '操作未完成，请检查输入和节点状态。';
}

async function release() {
  desktop?.close();
  if (!node) return;
  const old = node;
  watching = undefined;
  await old.close();
  old.free();
  node = terminal = forward = previousFiles = undefined;
  replaced = true;
}

export function closeNode() {
  stopping = true;
  desktop?.close();
  byId('picker').close();
  return serialized(release);
}

function subscribe(current, cursor) {
  if (watching) return;
  const observer = current.observe_state(cursor); // opaque decimal string, never a JS number
  watching = observer;
  const changed = failed => serialized(async () => {
    if (observer !== watching || current !== node || stopping) return;
    watching = undefined;
    if (failed) {
      message = '节点观察已中断，请重新打开。';
      await release();
    }
    // Read the latest projection under the same queue as writes. A delayed
    // observer must never overwrite a newer command result.
    await refresh();
  });
  observer.then(() => changed(false), () => changed(true));
}

async function refresh() {
  if (stopping) return;
  if (!node) return publish({});
  try {
    const { cursor, status, pending_admissions, device_operations } = JSON.parse(node.state_snapshot());
    subscribe(node, cursor);
    const ready = ['Complete', 'GuestActive'].includes(status.stage);
    const services = ready ? JSON.parse(await node.service_status()) : null;
    if (status.stage !== 'Complete') desktop?.close();
    if (!ready) {
      if (terminal) await node.cancel_terminal(terminal.id).catch(() => {});
      terminal = forward = undefined;
    }
    const scope = status.stage.startsWith('Guest') ? JSON.parse(node.guest_status())?.scope : null;
    previousFiles = ready ? node.file_status() : null;
    publish({
      status, pending_admissions, device_operations, services, scope,
      files: JSON.parse(previousFiles), forward,
      desktop: desktop?.projection() ?? { unavailable: desktopUnavailable() },
      terminal: terminal && { peer: terminal.peer, workspace: terminal.workspace, output: terminal.output },
    });
  } catch (error) {
    message = failure(error);
    publish({});
  }
}

async function open() {
  if (!node) node = await BrowserNetwork.start('{}');
}

// Only an unadmitted identity can select a network. Close and await Web
// Lock release before reopening the same SDK store. Never retry as "create".
async function enter(kind, alias, link) {
  if (!node || JSON.parse(node.state_snapshot()).status.network) throw new Error('network already selected');
  await release();
  const config = JSON.stringify(alias.trim() ? { host_device_name: alias.trim() } : {});
  try {
    if (kind === 'create') node = await BrowserNetwork.create(config);
    else if (kind === 'guest') node = await BrowserNetwork.join_guest(config, link);
    else node = await BrowserNetwork.join(config, link);
  } catch (error) {
    await open();
    throw error;
  }
  if (kind === 'guest') await node.redeem_guest();
  if (kind === 'join') await node.request_join(false);
}

const byId = id => document.getElementById(id);
for (const button of document.querySelectorAll('[data-close]')) {
  button.onclick = () => button.closest('dialog').close();
}
function share(link) {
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
  const anchor = document.createElement('a');
  anchor.href = URL.createObjectURL(blob);
  anchor.download = name;
  anchor.click();
  setTimeout(() => URL.revokeObjectURL(anchor.href), 60000);
  return '已请求下载，请在浏览器中确认保存结果。';
}

async function inspect(passphrase, file) {
  if (file.size > 65536) return '恢复卡文件过大。';
  try {
    const anchor = JSON.parse(BrowserNetwork.inspect_recovery_card(await file.text(), passphrase));
    const status = JSON.parse(node.status());
    if (!status.network) return '已在本地核验恢复卡。网络：' + anchor.network;
    return anchor.network === status.network && anchor.genesis === status.genesis
      ? '核验通过：恢复卡属于当前网络。' : '此恢复卡与当前网络不匹配。';
  } catch {
    return '核验失败，请检查恢复卡和口令。';
  }
}

async function setRule({ provider, service, revision, peer, allow }) {
  const { policies } = JSON.parse(await node.service_status());
  const current = policies.find(row => row.provider === provider && row.service === service);
  if ((current?.revision ?? null) !== revision) return '规则已更新，请检查后重新操作。';
  const rule = current?.rule ?? { members: false, guests: false, allowed: [], denied: [] };
  if (peer) {
    rule.allowed = rule.allowed.filter(id => id !== peer);
    rule.denied = rule.denied.filter(id => id !== peer);
    (allow ? rule.allowed : rule.denied).push(peer);
  } else {
    rule.guests = allow;
  }
  await node.set_service_rule(provider, service, revision, JSON.stringify(rule));
  return '已在本地保存规则，其他设备同步后生效。';
}

// A bounded response, never a navigation in the node's origin. No script,
// network, forms, inherited credentials or follow-up navigation from content.
async function preview({ peer, url }) {
  const result = JSON.parse(await node.request_web(peer, JSON.stringify({ url })));
  const bytes = Uint8Array.from(atob(result.body), c => c.charCodeAt(0));
  const body = new TextDecoder().decode(bytes);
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
  byId('preview').onclose = () => { frame.srcdoc = ''; };
  byId('preview').showModal();
}

async function attach({ peer, workspace }) {
  if (terminal) return '请先分离当前终端。';
  if (!workspace) {
    const created = await node.request_terminal(peer, '{"operation":"create"}');
    workspace = JSON.parse(created).workspace;
  }
  const { id } = JSON.parse(await node.attach_terminal(peer, workspace, 80, 24));
  terminal = { peer, workspace, id, decoder: new TextDecoder(), output: '' };
}

async function readTerminal() {
  const { id, decoder } = terminal;
  try {
    const event = JSON.parse(await node.read_terminal(id, 50));
    if (event.pending) return false;
    if (!event.attached) {
      await node.cancel_terminal(id);
      terminal = undefined;
      message = '终端连接已结束。';
    } else if (event.message?.type === 'bytes') {
      const chunk = decoder.decode(new Uint8Array(event.message.data), { stream: true });
      terminal.output = (terminal.output + chunk).slice(-4096);
    }
    return true;
  } catch (error) {
    terminal = undefined;
    await node.cancel_terminal(id).catch(() => {});
    throw error;
  }
}

async function perform([name, arg, second, third], file) {
  switch (name) {
    case 'open': return open();
    case 'create': return enter(name, arg);
    case 'join': return enter(arg.startsWith('miocube://guest/') ? 'guest' : 'join', second, arg);
    case 'retry': await node.request_join(false); return '';
    case 'retryManual': await node.new_manual_attempt(); await node.request_join(false); return '';
    case 'rejoin': await node.new_rejoin_attempt(arg); await node.request_join(false); return '';
    case 'redeem': await node.redeem_guest(); break;
    case 'endGuest': await node.end_guest(); break;
    case 'alias': await node.set_device_display_name(arg); break;
    case 'saved': await node.acknowledge_recovery_saved(); break;
    case 'export': {
      if (!arg) return '请先填写恢复卡口令。';
      const card = await node.export_recovery_card(arg);
      return download(new Blob([card], { type: 'text/plain' }), 'MioCube-恢复卡.txt');
    }
    case 'inspect': return inspect(arg, file);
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
    case 'requestConfirmation': await node.request_device_confirmation(arg.id, arg.peer); break;
    case 'collect': await node.collect_device_result(arg.id, arg.peer); break;
    case 'sync': await node.sync_services(arg); break;
    case 'rule': return setRule(arg);
    case 'guest': {
      const address = JSON.stringify({ id: arg.provider, addrs: [] });
      return share(await node.issue_service_guest(address, arg.service, expires(3600)));
    }
    case 'revoke': await node.revoke_guest(arg); break;
    case 'receive':
      if (arg) await node.enable_files();
      else await node.disable_files();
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
    case 'download': return download(await node.received_file(arg), arg);
    case 'terminal': return attach(arg);
    case 'input':
      if (!terminal || terminal.peer !== arg.peer) return '终端未连接。';
      await node.send_terminal(terminal.id, JSON.stringify({
        type: 'bytes', data: Array.from(new TextEncoder().encode(arg.line + '\r')),
      }));
      break;
    case 'detach':
      if (!terminal || terminal.peer !== arg) return '终端未连接。';
      await node.detach_terminal(terminal.id);
      terminal = undefined;
      break;
    case 'forward': {
      const payload = new TextEncoder().encode(arg.input);
      const size = Number(arg.size);
      if (payload.length > 4096 || !Number.isInteger(size) || size < 1 || size > 4096) {
        return '请求和响应均不能超过 4096 字节，响应至少 1 字节。';
      }
      const bytes = await node.forward_exchange(arg.peer, arg.protocol, arg.target, payload, size);
      forward = { peer: arg.peer, protocol: arg.protocol, text: new TextDecoder().decode(bytes) };
      break;
    }
    case 'web': return preview(arg);
    case 'openDesktopStream': return openDesktopStream(arg);
    case 'closeDesktopStream':
      if (desktop?.peer === arg) desktop.close();
      return '已断开桌面串流。';
    default: return '平台不支持此操作。';
  }
  return '操作完成。';
}

const expires = seconds => BigInt(Math.floor(Date.now() / 1000) + seconds);

export async function dispatch(command) {
  const args = JSON.parse(command);
  const [name, arg] = args;
  const purpose = name === 'send' ? '发送到 ' + arg
    : { resume: '重选原文件继续发送', inspect: '本地核验恢复卡' }[name];
  const owner = node;
  const file = purpose && await pickFile(purpose);
  if (purpose && !file) return;
  return serialized(async () => {
    if (stopping || owner !== node) return;
    try {
      message = await perform(args, file) ?? '';
    } catch (error) {
      message = failure(error);
    }
    await refresh();
  });
}

// Transfer progress and terminal bytes are not membership events. At most
// one timer read is outstanding; idle ticks never republish a projection.
async function poll() {
  await serialized(async () => {
    if (!node || stopping || !previousFiles) return;
    try {
      const changed = terminal && await readTerminal();
      if (changed || previousFiles !== node.file_status()) await refresh();
    } catch (error) {
      message = failure(error);
      await refresh();
    }
  });
  if (!stopping) setTimeout(poll, terminal ? 50 : 700);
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
  if (!capabilities.secureContext) return '桌面观看需要安全连接，请使用 HTTPS 或 localhost。';
  if (!capabilities.webCodecs) return '当前浏览器不支持 WebCodecs 视频解码，请升级浏览器。';
  if (!Object.keys(capabilities.video).length) return '此浏览器无法解码 H.264、HEVC 或 AV1。';
  if (typeof BrowserNetwork.prototype.open_desktop_stream !== 'function') return '此版本未包含桌面串流服务。';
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

async function openDesktopStream(peer) {
  const reason = desktopUnavailable();
  if (reason) return reason;
  if (desktop) {
    if (desktop.peer !== peer) return '请先断开另一台设备的桌面串流。';
    desktop.show();
    return '';
  }
  const viewer = new DesktopViewer(peer);
  desktop = viewer;
  try {
    viewer.show();
    const handle = await node.open_desktop_stream(peer, JSON.stringify({
      codecs: Object.keys(capabilities.video), opus_48k_stereo: capabilities.opus, inputs: capabilities.inputs,
    }), (meta, data) => {
      if (desktop === viewer) viewer.receive(JSON.parse(meta), data);
    });
    if (desktop !== viewer) {
      handle.close();
      handle.free();
      return '';
    }
    viewer.handle = handle;
    viewer.settingsEnabled(true);
    viewer.present();
    return '';
  } catch (error) {
    viewer.close();
    return desktopFailure(error);
  }
}

function dispose(decoder) {
  if (decoder && decoder.state !== 'closed') decoder.close();
}

class DesktopViewer {
  constructor(peer) {
    this.peer = peer;
    this.dialog = byId('desktop-stream-viewer');
    this.surface = byId('desktop-surface');
    this.canvas = byId('desktop-canvas');
    this.ctx = this.canvas.getContext('2d', { alpha: false });
    this.events = new AbortController();
    this.keys = new Set();
    this.buttons = new Set();
    this.touches = new Map();
    this.gesture = 0;
    this.pending = new Map();
    this.sources = new Set();
    this.muted = true;
    this.audioAvailable = false;
    this.frames = 0;
    this.retries = 0;
    this.status = '正在连接…';
    this.bindControls();
    this.bindInput();
    this.timer = setInterval(() => this.tick(), 1000);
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
    this.canvas.focus();
    this.reveal();
    this.present();
  }

  reveal() {
    clearTimeout(this.hideTimer);
    const bar = byId('desktop-controls');
    bar.classList.remove('idle');
    if (this.last) this.hideTimer = setTimeout(() => bar.classList.add('idle'), 2600);
  }

  notice(text) {
    byId('desktop-notice').textContent = text;
    this.reveal();
  }

  tick() {
    if (!this.format) return;
    if ((!this.last || this.recovering || this.pending.size) &&
        performance.now() - this.lastVideo > 8000 && !document.hidden) {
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
    this.silence();
  }

  close(reason) {
    if (desktop !== this) return;
    desktop = undefined;
    this.events.abort();
    clearInterval(this.timer);
    clearTimeout(this.hideTimer);
    this.hide();
    this.handle?.close();
    this.handle?.free();
    this.handle = undefined;
    dispose(this.video);
    this.audioContext?.close().catch(() => {});
    this.canvas.width = 0;
    if (reason) serialized(async () => { message = reason; await refresh(); });
  }

  receive(event, data) {
    switch (event.type) {
      case 'ready':
        this.audioEpoch = event.ready.audio_epoch;
        this.setAudio(event.ready.audio_state);
        this.resetVideo(event.ready);
        break;
      case 'input_granted':
        this.grant = event.stamp;
        if (!this.dialog.open || !document.hasFocus()) return this.release();
        this.caps = event.caps;
        byId('lock-pointer').disabled = !this.caps.relative_pointer;
        byId('ime-toggle').disabled = !this.caps.text_commit;
        break;
      case 'released':
        if (this.grant?.input_epoch === event.stamp.input_epoch) this.clearInput();
        if (this.dialog.open && document.hasFocus()) this.present();
        break;
      case 'media_reset': this.resetVideo(event); break;
      case 'video': this.decodeVideo(event, data); break;
      case 'cursor_update': this.canvas.style.cursor = event.visible ? 'default' : 'none'; break;
      case 'audio_reset':
        this.audioEpoch = event.audio_epoch;
        this.silence();
        break;
      case 'audio_state': this.setAudio(event.state); break;
      case 'audio': this.decodeAudio(event, data); break;
      case 'closed': this.close(desktopFailure(event.error)); break;
    }
  }

  resetVideo(format) {
    this.clearInput();
    this.last = undefined;
    this.lastVideo = performance.now();
    this.format = format;
    this.status = '等待关键帧…';
    byId('desktop-stats').textContent = this.status;
    this.pending.clear();
    this.waitKey = true;
    this.recovering = false;
    this.notice('等待关键帧…');
    dispose(this.video);
    const rotation = { r0: 0, r90: 1, r180: 2, r270: 3 }[format.rotation];
    this.rotation = rotation;
    this.canvas.width = rotation % 2 ? format.height : format.width;
    this.canvas.height = rotation % 2 ? format.width : format.height;
    const decoder = new VideoDecoder({
      output: frame => {
        try {
          if (decoder !== this.video || desktop !== this || this.recovering) return;
          const meta = this.pending.get(frame.timestamp);
          if (!meta) return;
          this.pending.delete(frame.timestamp);
          this.ctx.setTransform(1, 0, 0, 1, this.canvas.width / 2, this.canvas.height / 2);
          this.ctx.rotate(rotation * Math.PI / 2);
          this.ctx.drawImage(frame, -format.width / 2, -format.height / 2, format.width, format.height);
          const first = !this.last;
          this.last = meta;
          if (first) {
            this.notice('');
            this.status = this.canvas.width + ' × ' + this.canvas.height + ' · ' + format.codec.toUpperCase();
            byId('desktop-stats').textContent = this.status;
            serialized(refresh);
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
      error: () => { if (decoder === this.video) this.recover(); },
    });
    this.video = decoder;
    // Without description, AVC/HEVC accept Annex B, including in-band SPS/PPS.
    // The Rust receiver validates the IDR and parameter sets on each new epoch.
    decoder.configure(capabilities.video[format.codec]);
  }

  decodeVideo(meta, data) {
    if (this.recovering || meta.media_epoch !== this.format.media_epoch) return;
    if (this.waitKey && !meta.random_access) return;
    if (this.video.decodeQueueSize >= 6 || this.pending.size >= 12) return this.recover();
    this.waitKey = false;
    const timestamp = Math.max(Number(meta.capture_us), (this.pts ?? -1) + 1);
    this.pts = timestamp;
    this.pending.set(timestamp, meta);
    try {
      this.video.decode(new EncodedVideoChunk({ type: meta.random_access ? 'key' : 'delta', timestamp, data }));
    } catch {
      this.recover();
    }
  }

  recover() {
    if (desktop !== this || !this.handle) return;
    if (++this.retries > 3) return this.close('无法恢复桌面画面，请检查网络或更换浏览器。');
    this.lastVideo = performance.now();
    this.recovering = true;
    this.release();
    this.notice('正在重新同步画面…');
    this.handle.request_keyframe();
  }

  present() {
    if (this.last && this.handle && this.dialog.open && document.hasFocus() && !document.hidden && !this.recovering) {
      this.handle.presented(BigInt(this.last.media_epoch), BigInt(this.last.sequence));
    }
  }

  setAudio(state) {
    this.audioAvailable = capabilities.opus && !['unavailable', 'disabled_by_viewer'].includes(state);
    if (!this.audioAvailable) this.silence();
    this.soundLabel();
  }

  soundLabel() {
    const button = byId('sound');
    button.disabled = !this.audioAvailable;
    button.textContent = !this.audioAvailable ? '无音频' : this.muted ? '开启声音' : '静音';
  }

  silence() {
    dispose(this.audio);
    this.audio = undefined;
    for (const source of this.sources) source.stop();
    this.sources.clear();
    this.nextSound = 0;
    this.audioSeq = undefined;
  }

  async toggleSound() {
    if (this.muted) {
      try {
        this.audioContext ??= new AudioContext({ latencyHint: 'interactive', sampleRate: 48000 });
        await this.audioContext.resume();
        if (desktop !== this) return;
        this.muted = this.audioContext.state !== 'running';
      } catch {
        this.muted = true;
      }
      if (this.muted) this.notice('声音未开启，请检查浏览器的声音权限。');
    } else {
      this.muted = true;
      this.silence();
    }
    this.soundLabel();
  }

  decodeAudio(meta, data) {
    if (this.muted || !this.audioAvailable || !this.dialog.open || document.hidden || meta.audio_epoch !== this.audioEpoch) return;
    if (meta.discontinuity || (this.audioSeq !== undefined && meta.seq !== this.audioSeq)) this.silence();
    this.audioSeq = (meta.seq + 1) >>> 0;
    if (meta.silence) return;
    const fail = () => {
      this.muted = true;
      this.silence();
      this.soundLabel();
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
              if (this.nextSound > ctx.currentTime + 0.15) return;
              const buffer = ctx.createBuffer(frame.numberOfChannels, frame.numberOfFrames, frame.sampleRate);
              for (let i = 0; i < frame.numberOfChannels; i++) {
                frame.copyTo(buffer.getChannelData(i), { planeIndex: i, format: 'f32-planar' });
              }
              const source = ctx.createBufferSource();
              source.buffer = buffer;
              source.connect(ctx.destination);
              this.sources.add(source);
              source.onended = () => this.sources.delete(source);
              const when = Math.max(this.nextSound || 0, ctx.currentTime + 0.012);
              source.start(when);
              this.nextSound = when + buffer.duration;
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
      serialized(refresh);
    });
    click('minimize', () => {
      this.hide();
      serialized(refresh);
    });
    click('keyframe', () => this.handle?.request_keyframe());
    click('sound', () => this.toggleSound());
    click('ime-toggle', () => {
      const field = byId('desktop-ime');
      field.hidden = !field.hidden;
      if (!field.hidden) field.focus();
    });
    click('fullscreen', async () => {
      try {
        if (document.fullscreenElement) await document.exitFullscreen();
        else {
          await this.surface.requestFullscreen();
          if (document.fullscreenElement === this.surface) {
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

  send(type, data) {
    if (!this.grant || !this.handle) return;
    try {
      this.handle.send_input(JSON.stringify({ type, data }));
    } catch {
      this.close('输入通道异常，已断开串流。');
    }
  }

  clearInput() {
    this.grant = this.caps = undefined;
    this.keys.clear();
    this.buttons.clear();
    this.touches.clear();
    byId('lock-pointer').disabled = byId('ime-toggle').disabled = true;
    byId('desktop-ime').hidden = true;
    byId('desktop-ime').value = '';
  }

  release() {
    if (this.grant) this.send('release_input');
    this.clearInput();
  }

  point(event, clamp) {
    const { width, height } = this.canvas;
    const rect = this.canvas.getBoundingClientRect();
    const scale = Math.min(rect.width / width, rect.height / height);
    if (!scale) return;
    const x = (event.clientX - rect.left - (rect.width - width * scale) / 2) / (width * scale);
    const y = (event.clientY - rect.top - (rect.height - height * scale) / 2) / (height * scale);
    if (!clamp && (x < 0 || y < 0 || x > 1 || y > 1)) return;
    const [u, v] = [[x, y], [y, 1 - x], [1 - x, 1 - y], [1 - y, x]][this.rotation];
    return { x: unit(u), y: unit(v) };
  }

  touch(event, phase) {
    if (!this.caps?.native_touch) return;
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
    this.on(window, 'blur', () => this.release());
    this.on(window, 'focus', () => this.present());
    this.on(document, 'visibilitychange', () => {
      if (document.hidden) {
        this.release();
        this.silence();
      } else this.present();
    });
    this.on(canvas, 'blur', () => {
      if (this.keys.size || this.buttons.size || this.touches.size) this.release();
    });
    this.on(canvas, 'focus', () => this.present());
    for (const phase of ['down', 'move', 'up', 'cancel']) {
      this.on(canvas, 'pointer' + phase, event => {
        if (phase === 'down') canvas.focus();
        if (event.pointerType === 'mouse') {
          if (phase === 'down' && !locked()) canvas.setPointerCapture(event.pointerId);
          if (phase === 'cancel') this.release();
        } else {
          prevent(event);
          this.touch(event, phase);
        }
      });
    }
    // Mouse events include chord transitions that pointerdown/up omit.
    this.on(canvas, 'mousemove', event => {
      if (!this.grant) return;
      if (locked()) {
        this.send('relative_pointer', { dx: fixed(event.movementX), dy: fixed(event.movementY) });
      } else {
        const pos = this.point(event, this.buttons.size > 0);
        if (pos) this.send('pointer', pos);
      }
    });
    for (const down of [true, false]) {
      this.on(canvas, down ? 'mousedown' : 'mouseup', event => {
        prevent(event);
        const button = ['left', 'middle', 'right', 'x1', 'x2'][event.button];
        if (!this.grant || !button || (!down && !this.buttons.has(button))) return;
        if (!locked()) {
          const pos = this.point(event, !down);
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
        if (!usage || !this.caps?.keyboard) return;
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
      if (!this.grant || (!locked() && !this.point(event, false))) return;
      const step = [1 / 100, 1 / 3, 1][event.deltaMode];
      this.send('wheel', {
        delta_x: this.caps.horizontal_scroll ? fixed(event.deltaX * step) : 0,
        delta_y: fixed(-event.deltaY * step),
      });
    }, { passive: false });
    const field = byId('desktop-ime');
    this.on(field, 'compositionend', event => {
      field.value = '';
      if (!event.data || !this.grant) return;
      if (new TextEncoder().encode(event.data).length > 1024) return this.notice('每次最多提交 1024 字节。');
      this.send('text_commit', { geometry_generation: this.grant.geometry_generation, tx: '0', text: event.data });
    });
    this.on(field, 'keydown', event => {
      if (event.code === 'Escape' && !event.isComposing) {
        field.hidden = true;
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
  const [, player, support] = await Promise.all([
    init(),
    createPlayer(byId('app'), {
      wasm: './miocube_ui_bg.wasm', glue: './miocube_ui.js', dark: false,
      onError: () => { byId('startup').textContent = '界面运行失败，请刷新页面。'; },
    }),
    probeDesktop(),
  ]);
  capabilities = support;
  player.runRust();
  byId('startup').textContent = '';
  await dispatch('["open"]');
  window.__miocubeWebHost = Object.freeze({
    ready: true, capabilities,
    get nodeReady() { return Boolean(node); },
    desktopStream: Object.freeze({
      open: peer => dispatch(JSON.stringify(['openDesktopStream', peer])),
      close: () => dispatch(JSON.stringify(['closeDesktopStream', desktop?.peer])),
      status: () => desktop?.projection() ?? { unavailable: desktopUnavailable() },
      requestKeyframe: () => desktop?.handle?.request_keyframe(),
    }),
  });
  poll();
}

window.addEventListener('offline', () => serialized(refresh));
window.addEventListener('online', () => serialized(refresh));
window.addEventListener('pagehide', closeNode, { once: true });
window.addEventListener('pageshow', event => { if (event.persisted) location.reload(); });
start().catch(() => {
  byId('startup').textContent = '无法启动 MioCube，请检查 HTTPS、WASM 文件和服务器 MIME 配置。';
});
