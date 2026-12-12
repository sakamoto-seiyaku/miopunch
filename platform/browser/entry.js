import initialize, { BrowserNetwork } from './pkg/compiled.js';

let node;
let lifecycle = Promise.resolve();
const status = document.querySelector('#status');
const fileTasks = document.querySelector('#file-tasks');
const fileList = document.querySelector('#file-list');
const fileMessage = document.querySelector('#file-message');
const enableFiles = document.querySelector('#enable-files');
let fileRefresh;
let lastFileSnapshot;
let lastState = { active: false };
let lastStatusText;

// Only lifecycle and enable_files take a mutable WASM borrow. Shared file
// calls can run together, but must release their borrows before close/free.
const fileCalls = new Set();
function exclusive(operation) {
  const result = lifecycle.then(async () => {
    await Promise.allSettled(fileCalls);
    return operation();
  });
  lifecycle = result.catch(() => {});
  return result;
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
    ? { active: true, id: node.id(), status: projection.status }
    : { active: false };
  const text = JSON.stringify(lastState, null, 2);
  if (text !== lastStatusText) {
    lastStatusText = text;
    status.textContent = text;
  }
}

async function observe(owner, cursor) {
  while (owner === node) {
    // The Rust promise owns the subscription, not a borrow of BrowserNetwork.
    const update = JSON.parse(await owner.observe_state(cursor));
    await lifecycle;
    if (owner !== node) return;
    cursor = update.cursor;
    renderSnapshot(update);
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

function displayFiles() {
  clearTimeout(fileRefresh);
  fileTasks.hidden = !node;
  if (!node) {
    lastFileSnapshot = undefined;
    fileList.replaceChildren();
    return;
  }
  const snapshot = node.file_status();
  const {enabled, tasks} = JSON.parse(snapshot);
  const needsFastRefresh = tasks.some(task => ['preparing', 'transferring', 'saving', 'checking_result', 'cancelling'].includes(task.state));
  fileRefresh = setTimeout(() => lifecycle.then(displayFiles), needsFastRefresh ? 400 : 1500);
  if (snapshot === lastFileSnapshot) return;
  lastFileSnapshot = snapshot;
  fileList.replaceChildren();
  enableFiles.hidden = enabled || !tasks.some(task => task.direction === 'receive' && task.state === 'paused');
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
        source.onchange = () => { if (source.files[0]) continueFile(task.id, source.files[0]); };
        appendFileAction(row, 'Check original task', () => fileAction(network => network.check_file_result(task.id)));
      } else {
        button.onclick = () => continueFile(task.id);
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

function fileAction(action, mutable = false) {
  const owner = node;
  fileMessage.textContent = '';
  const run = async () => {
    if (owner !== node || !owner) return;
    try { await action(owner); }
    catch (error) { fileMessage.textContent = taskErrors[String(error)] || String(error); }
    displayFiles();
  };
  if (mutable) return exclusive(run);
  return lifecycle.then(() => {
    const call = run();
    fileCalls.add(call);
    return call.finally(() => fileCalls.delete(call));
  });
}

function continueFile(task, replacement) {
  return fileAction(network => network.continue_file(task, replacement));
}

const ready = (async () => {
  if (!isSecureContext || !navigator.locks || !globalThis.indexedDB) {
    throw new Error('Use HTTPS or localhost with IndexedDB and Web Locks enabled.');
  }
  await initialize();
  renderSnapshot();
  displayFiles();
  return snapshot();
})();

function start(mode, configuration = {}, invitation) {
  return exclusive(async () => {
    await ready;
    if (node) throw new Error('This page already owns a node.');
    const config = JSON.stringify(configuration);
    switch (mode) {
      case 'create': node = await BrowserNetwork.create(config); break;
      case 'open': node = await BrowserNetwork.start(config); break;
      case 'join': node = await BrowserNetwork.join(config, invitation); break;
      case 'guest': node = await BrowserNetwork.join_guest(config, invitation); break;
      default: throw new Error('Unknown node start mode.');
    }
    const owner = node;
    const initial = JSON.parse(owner.state_snapshot());
    renderSnapshot(initial);
    observe(owner, initial.cursor).catch(error => { if (node === owner) failure(error); });
    displayFiles();
    return snapshot();
  });
}

function close() {
  return exclusive(async () => {
    if (node) {
      const closing = node;
      node = undefined;
      renderSnapshot();
      displayFiles();
      fileMessage.textContent = '';
      try {
        await closing.close();
      } finally {
        closing.free();
      }
    }
    return snapshot();
  });
}

// The SDK itself owns the actual Web Lock and transactional IndexedDB state.
// The server receives static-asset requests only; there is no native proxy.
Object.defineProperty(globalThis, 'miocube', { value: Object.freeze({
  ready, create: configuration => start('create', configuration),
  open: configuration => start('open', configuration),
  join: (configuration, invitation) => start('join', configuration, invitation),
  joinGuest: (configuration, invitation) => start('guest', configuration, invitation),
  close, status: snapshot, get node() { return node; },
}) });

const failure = error => {
  lastStatusText = undefined;
  status.textContent = String(error);
};
document.querySelector('#open').onclick = () => start('open').catch(failure);
document.querySelector('#close').onclick = () => close().catch(failure);
document.querySelector('#refresh-files').onclick = () => lifecycle.then(displayFiles);
enableFiles.onclick = () => fileAction(network => network.enable_files(), true);
ready.catch(failure);
