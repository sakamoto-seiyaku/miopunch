import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createServer} from 'node:http';
import {createRequire} from 'node:module';
import {join} from 'node:path';

const require = createRequire(new URL('../browser-probe/harness/package.json', import.meta.url));
const {chromium} = require('playwright-core');
const [pkg] = process.argv.slice(2);
assert(pkg, 'usage: node scripts/check_browser_executor.mjs EXAMPLE_WASM_PACKAGE');
const assets = new Map([
  ['/browser_executor.js', ['text/javascript', readFileSync(join(pkg, 'browser_executor.js'))]],
  ['/browser_executor_bg.wasm', ['application/wasm', readFileSync(join(pkg, 'browser_executor_bg.wasm'))]],
]);
const server = createServer((request, response) => {
  if (request.url === '/') return response.writeHead(200, {'Content-Type': 'text/html'}).end('<!doctype html>');
  const asset = assets.get(request.url);
  if (!asset) return response.writeHead(404).end();
  response.writeHead(200, {'Content-Type': asset[0]}).end(asset[1]);
});

let browser;
try {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  browser = await chromium.launch({
    executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE ?? chromium.executablePath(),
    headless: true,
    args: ['--no-sandbox'],
  });
  const page = await browser.newPage();
  await page.goto(`http://127.0.0.1:${server.address().port}/`);
  const evaluate = page.evaluate(async () => {
    const {default: init, enqueue_callback, run_ready_work} = await import('/browser_executor.js');
    await init();

    let shortWorkUsedMicrotask = false;
    let microtasks = 0;
    const queueMicrotask = globalThis.queueMicrotask;
    globalThis.queueMicrotask = callback => { microtasks++; queueMicrotask(callback); };
    try {
      let shortWorkRan = false;
      const shortWork = run_ready_work(2, 0, () => { shortWorkRan = true; });
      await Promise.resolve();
      shortWorkUsedMicrotask = shortWorkRan;
      await shortWork;
    } finally {
      globalThis.queueMicrotask = queueMicrotask;
    }
    // The initial poll and a single repoll despite two wakes from the first poll.
    const duplicateWakesCoalesced = microtasks === 2;

    const channel = new MessageChannel();
    try {
      let workFinished = false;
      const browserTask = new Promise(resolve => {
        channel.port1.onmessage = () => resolve(!workFinished);
      });
      const readyWork = run_ready_work(64, 1, () => channel.port2.postMessage(null));
      const [hostRanDuringWork] = await Promise.all([
        browserTask, readyWork.then(() => { workFinished = true; }),
      ]);
      const exception = new Error('executor test poll failed');
      const observedException = new Promise(resolve => {
        window.addEventListener('error', event => {
          if (event.error === exception) {
            event.preventDefault();
            resolve();
          }
        }, {once: true});
      });
      enqueue_callback(() => { throw exception; });
      const alreadyQueued = run_ready_work(1, 0, () => {});
      await observedException;
      const queuedLater = run_ready_work(1, 0, () => {});
      let timeout;
      const workSurvivedException = await Promise.race([
        Promise.all([alreadyQueued, queuedLater]).then(() => true),
        new Promise(resolve => { timeout = setTimeout(() => resolve(false), 1000); }),
      ]).finally(() => clearTimeout(timeout));
      return {shortWorkUsedMicrotask, duplicateWakesCoalesced, hostRanDuringWork, workSurvivedException};
    } finally {
      channel.port1.close();
      channel.port2.close();
    }
  });
  let timeout;
  const observations = await Promise.race([
    evaluate,
    new Promise((_, reject) => { timeout = setTimeout(() => reject(Error('browser executor probe timed out')), 15000); }),
  ]).finally(() => clearTimeout(timeout));
  console.log(JSON.stringify(observations));
  assert(observations.shortWorkUsedMicrotask, 'isolated ready work should retain the microtask fast path');
  assert(observations.duplicateWakesCoalesced, 'duplicate wakes should schedule one repoll');
  assert(observations.hostRanDuringWork, 'ready WASM work must give a queued browser task a turn');
  assert(observations.workSurvivedException, 'a failing poll must not stop already queued or future work');
} finally {
  if (browser) await browser.close();
  server.close();
}
