import initialize, { BrowserNetwork } from './pkg/compiled.js';

let current;
const status = document.querySelector('#status');
const fileTasks = document.querySelector('#file-tasks');
const fileList = document.querySelector('#file-list');
const fileMessage = document.querySelector('#file-message');
const enableFiles = document.querySelector('#enable-files');
let fileRefresh;
let lastFileSnapshot;
let lastState = { active: false };
let lastStatusText;

class Generation {
  #node;
  calls = new Set();
  barrier = Promise.resolve();

  get active() {
    return current === this && !!this.#node && !this.closing;
  }

  async start(create, configuration = {}, invitation) {
    await ready;
    if (this.closing) return snapshot();
    this.#node = await create(JSON.stringify(configuration), invitation);
    if (!this.closing) {
      this.observe(JSON.parse(this.#node.state_snapshot()));
      this.displayFiles();
    }
    return snapshot();
  }

  displayFiles() {
    if (this.active) displayFiles(this, this.#node.file_status());
  }

  // Shared calls can overlap. A mutable WASM borrow waits for both kinds
  // and blocks later borrows, but never waits for a subscription to fire.
  run(action, mutable = false) {
    if (!this.active) return Promise.reject(new Error('Node is closing.'));
    const previous = mutable ? Promise.allSettled(this.calls) : this.barrier;
    const call = previous.then(() => {
      if (!this.active) throw new Error('Node is closing.');
      return action(this.#node);
    }).finally(() => this.calls.delete(call));
    this.calls.add(call);
    // Keep only completion, not the result (which may be a recovery card).
    if (mutable) this.barrier = call.then(() => {}, () => {});
    return call;
  }

  observe(projection) {
    renderSnapshot(projection);
    // Rust owns the subscription until SDK close. End the page wait first
    // so an idle cursor cannot deadlock the drain.
    const update = this.#node.observe_state(projection.cursor);
    const stopped = new Promise(resolve => { this.stopObservation = resolve; });
    this.observation = Promise.race([update, stopped]).then(next => {
      if (this.active) return this.run(() => this.observe(JSON.parse(next)));
    }).catch(error => { if (this.active) failure(error); });
  }

  async release() {
    clearTimeout(fileRefresh);
    this.stopObservation?.();
    await Promise.allSettled([this.starting, ...this.calls, this.observation]);
    if (this.#node) {
      await this.#node.close();
      this.#node.free();
      this.#node = undefined;
    }
    current = undefined;
    renderSnapshot();
    fileTasks.hidden = true;
    fileList.replaceChildren();
    lastFileSnapshot = undefined;
    fileMessage.textContent = '';
    return snapshot();
  }
}

function cloneState(state) {
  return state.active
    ? { active: true, id: state.id, status: structuredClone(state.status) }
    : { active: false };
}

function snapshot() {
  return cloneState(lastState);
}

function renderSnapshot(projection) {
  lastState = projection
    ? { active: true, id: projection.status.id, status: projection.status }
    : { active: false };
  const text = JSON.stringify(lastState, null, 2);
  if (text !== lastStatusText) {
    lastStatusText = text;
    status.textContent = text;
  }
}

const stateLabels = {
  awaiting_approval: 'Awaiting approval', preparing: 'Preparing', transferring: 'Transferring',
  interrupted: 'Interrupted', paused: 'Paused', saving: 'Saving', checking_result: 'Checking result',
  cancelling: 'Cancelling', complete: 'Saved', not_sent: 'Not sent',
  result_unconfirmed: 'Send result unconfirmed', failed: 'Failed', cancelled: 'Cancelled',
};
const taskErrors = {
  source_failed: 'The original file is no longer available to this page.',
  integrity_mismatch: 'The contents do not match the original file.',
  unknown_task: 'The receiver could not verify the original task.',
  restart_required: 'The receiver cleared the partial file. Send it again from the beginning.',
  save_failed: 'The storage operation failed.',
  service_disabled: 'File receiving is disabled on the other device.',
  access_revoked: 'File access is no longer allowed.',
  rejected: 'The other device did not allow this transfer.',
  result_unconfirmed: 'The receiver may already have saved this file.',
};

function displayFiles(generation, snapshot) {
  clearTimeout(fileRefresh);
  fileTasks.hidden = false;
  const {enabled, tasks} = JSON.parse(snapshot);
  const needsFastRefresh = tasks.some(task => ['preparing', 'transferring', 'saving', 'checking_result', 'cancelling'].includes(task.state));
  fileRefresh = setTimeout(() => refreshFiles(generation), needsFastRefresh ? 400 : 1500);
  if (snapshot === lastFileSnapshot) return;
  lastFileSnapshot = snapshot;
  fileList.replaceChildren();
  enableFiles.hidden = enabled || !tasks.some(task => task.direction === 'receive' && task.state === 'paused');
  const fileAction = action => runFileAction(generation, action).catch(error => fileFailure(generation, error));
  for (const task of tasks.reverse()) {
    const row = document.createElement('li');
    row.dataset.task = task.id;
    const name = document.createElement('strong');
    name.textContent = task.name;
    row.append(name, ` — ${task.direction === 'send' ? 'Sending' : 'Receiving'} · ${stateLabels[task.state]}`);
    if (task.state === 'paused' && task.direction === 'receive') {
      row.append(` · ${task.bytes.toLocaleString()} bytes kept`);
    } else if (task.state !== 'paused') {
      row.append(` · ${task.bytes.toLocaleString()} of ${task.size.toLocaleString()} bytes`);
    }
    if (task.error && taskErrors[task.error]) row.append(` — ${taskErrors[task.error]}`);
    if (task.receipt) row.append(` — Saved as ${task.receipt.saved_name}`);
    if (task.direction === 'send' && task.can_check_saved && ['paused', 'result_unconfirmed'].includes(task.state)) {
      appendFileAction(row, 'Check saved result', () => fileAction(network => network.check_file_result(task.id)));
    } else if (task.direction === 'send' && task.state === 'paused' && task.error !== 'restart_required') {
      const needsSource = ['source_failed', 'integrity_mismatch'].includes(task.error);
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = needsSource ? 'Choose original file…' : 'Continue';
      row.append(' ', button);
      if (needsSource) {
        const source = document.createElement('input');
        source.type = 'file';
        source.hidden = true;
        row.append(source);
        button.onclick = () => source.click();
        source.onchange = () => {
          if (source.files[0]) fileAction(network => network.continue_file(task.id, source.files[0]));
        };
        appendFileAction(row, 'Check original task', () => fileAction(network => network.check_file_result(task.id)));
      } else {
        button.onclick = () => fileAction(network => network.continue_file(task.id));
      }
    }
    if (task.direction === 'receive' && task.state === 'paused') {
      appendFileAction(row, 'Clear partial file', () => fileAction(network => network.clear_file_partial(task.id)));
    } else if (task.direction === 'send' && ['paused', 'result_unconfirmed', 'complete'].includes(task.state)) {
      appendFileAction(row, task.state === 'complete' ? 'Remove record' : 'Abandon',
        () => fileAction(network => network.abandon_file(task.id)));
    }
    fileList.append(row);
  }
}

function appendFileAction(row, label, action) {
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = label;
  button.onclick = action;
  row.append(' ', button);
}

function fileFailure(generation, error) {
  if (generation.active) fileMessage.textContent = taskErrors[String(error)] || String(error);
}

function refreshFiles(generation) {
  generation.run(() => generation.displayFiles()).catch(error => fileFailure(generation, error));
}

function runFileAction(generation, action, mutable = false) {
  return generation.run(async node => {
    fileMessage.textContent = '';
    try { await action(node); }
    finally { generation.displayFiles(); }
  }, mutable);
}

const ready = (async () => {
  if (!isSecureContext || !navigator.locks || !globalThis.indexedDB) {
    throw new Error('Use HTTPS or localhost with IndexedDB and Web Locks enabled.');
  }
  await initialize();
  renderSnapshot();
  return snapshot();
})();

async function start(create, configuration, invitation) {
  if (current) throw new Error('This page already owns a node.');
  const generation = new Generation();
  current = generation;
  generation.starting = generation.start(create, configuration, invitation);
  try {
    return await generation.starting;
  } catch (error) {
    if (current === generation) await close();
    throw error;
  }
}

function close() {
  if (!current) return Promise.resolve(snapshot());
  current.closing ??= current.release();
  return current.closing;
}

// Only named, value-returning operations cross the page boundary. Neither
// a caller-provided callback nor an arbitrary SDK method can take ownership.
function command(method) {
  return async (...args) => {
    if (!current) throw new Error('No active node.');
    return current.run(node => node[method](...args), true);
  };
}

async function enableReceiving() {
  if (!current) throw new Error('No active node.');
  return runFileAction(current, node => node.enable_files(), true);
}

// The SDK itself owns the actual Web Lock and transactional IndexedDB state.
// The server receives static-asset requests only; there is no native proxy.
Object.defineProperty(globalThis, 'miocube', { value: Object.freeze({
  ready, create: configuration => start(BrowserNetwork.create, configuration),
  open: configuration => start(BrowserNetwork.start, configuration),
  join: (configuration, invitation) => start(BrowserNetwork.join, configuration, invitation),
  joinGuest: (configuration, invitation) => start(BrowserNetwork.join_guest, configuration, invitation),
  close, status: snapshot,
  exportRecoveryCard: command('export_recovery_card'),
  exportPaperRecoveryCard: command('export_paper_recovery_card'),
  acknowledgeRecoverySaved: command('acknowledge_recovery_saved'),
  invitation: command('invitation'),
  requestJoin: command('request_join'),
  redeemGuest: command('redeem_guest'),
  admissionRequests: command('admission_requests'),
  approveAdmission: command('approve_admission'),
  rejectAdmission: command('reject_admission'),
  beginManagementSession: command('begin_management_session'),
  manage: command('manage'),
  endManagementSession: command('end_management_session'),
  setServiceRule: command('set_service_rule'),
  setDeviceDisplayName: command('set_device_display_name'),
  enableFiles: enableReceiving,
}) });

const failure = error => {
  lastStatusText = undefined;
  status.textContent = String(error);
};
document.querySelector('#open').onclick = () => {
  if (!current) start(BrowserNetwork.start).catch(error => { if (!current) failure(error); });
};
document.querySelector('#close').onclick = () => close().catch(failure);
document.querySelector('#refresh-files').onclick = () => { if (current) refreshFiles(current); };
enableFiles.onclick = () => {
  const generation = current;
  if (generation) enableReceiving().catch(error => fileFailure(generation, error));
};
ready.catch(failure);
