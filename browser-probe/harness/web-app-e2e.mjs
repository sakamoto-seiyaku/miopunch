// Exercise the assembled NSH shell, not a harness-specific copy of its entry point.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFile, readdir, stat } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

async function latestApp() {
  const receipts = fileURLToPath(new URL('../../.artifacts/receipts/', import.meta.url));
  const apps = [];
  for (const name of await readdir(receipts)) {
    if (!name.endsWith('-web-app')) continue;
    const directory = path.join(receipts, name, 'web-app');
    try {
      const { mtimeMs } = await stat(path.join(directory, 'release.json'));
      apps.push({ directory, mtimeMs });
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }
  assert.ok(apps.length, '未找到 web-app，请先运行 scripts/build_browser_client.py --with-web-app');
  return apps.sort((a, b) => b.mtimeMs - a.mtimeMs)[0].directory;
}

const root = path.resolve(process.env.MIOCUBE_WEB_APP_DIR || await latestApp());
const { mime } = JSON.parse(await readFile(path.join(root, 'release.json'), 'utf8'));
const server = createServer(async (req, res) => {
  try {
    const pathname = new URL(req.url, 'http://localhost').pathname;
    const name = pathname === '/' ? 'index.html' : decodeURIComponent(pathname.slice(1));
    const file = path.resolve(root, name);
    if (!Object.hasOwn(mime, name) || !file.startsWith(root + path.sep)) {
      res.writeHead(404).end();
      return;
    }
    const bytes = await readFile(file);
    res.writeHead(200, { 'Content-Type': mime[name], 'Cache-Control': 'no-store' }).end(bytes);
  } catch {
    res.writeHead(500).end();
  }
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
let browser;
const errors = [];
try {
  browser = await chromium.launch({ headless: true, executablePath: process.env.MIOCUBE_CHROMIUM || undefined });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const wasm = new Set();
  page.on('pageerror', error => errors.push(error.stack ?? error.message));
  page.on('console', entry => {
    if (entry.type() === 'error') errors.push(entry.text());
  });
  page.on('response', response => {
    const url = new URL(response.url());
    if (response.ok() && response.headers()['content-type']?.startsWith('application/wasm')) {
      wasm.add(url.pathname);
    }
  });
  await page.goto('http://127.0.0.1:' + server.address().port + '/', { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => window.__miocubeWebHost?.ready || /失败|无法启动/.test(document.querySelector('#startup').textContent));
  assert.equal(await page.locator('#startup').textContent(), '');
  assert.ok(await page.evaluate(() => window.__miocubeWebHost.nodeReady), 'BrowserNetwork 启动失败');
  await page.getByText('在此浏览器使用 MioCube', { exact: true }).waitFor();
  assert.ok(wasm.has('/miocube_ui_bg.wasm'), 'NSH UI WASM 未加载');
  assert.ok(wasm.has('/pkg/miocube_browser_bg.wasm'), 'BrowserNetwork WASM 未加载');

  // NSH Web uses DOM layout and individual CanvasViews, including the entry
  // header icon. Do not count the hidden video canvas or a transparent buffer.
  const painted = await page.waitForFunction(() => {
    for (const canvas of document.querySelectorAll('#app .nsh-root canvas')) {
      if (!canvas.width || !canvas.height || !canvas.clientWidth || !canvas.clientHeight) continue;
      const ctx = canvas.getContext('2d');
      if (!ctx) continue;
      const pixels = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
      for (let i = 3; i < pixels.length; i += 4) {
        if (pixels[i] && (pixels[i - 1] !== 255 || pixels[i - 2] !== 255 || pixels[i - 3] !== 255)) {
          return { width: canvas.width, height: canvas.height };
        }
      }
    }
  });
  const screen = await painted.jsonValue();
  const report = await page.evaluate(async () => {
    const { capabilities, desktopStream } = window.__miocubeWebHost;
    const sdk = await import('./pkg/miocube_browser.js');
    const methods = (obj, names) => names.filter(name => typeof obj?.[name] !== 'function');
    const missing = [
      ...methods(desktopStream, ['open', 'close', 'status', 'requestKeyframe']),
      ...methods(sdk.BrowserNetwork.prototype, ['open_desktop_stream']),
      ...methods(sdk.BrowserDesktopStream?.prototype, ['presented', 'send_input', 'request_keyframe', 'update_settings', 'close']),
    ];
    const video = {};
    const webCodecs = typeof VideoDecoder === 'function' && typeof EncodedVideoChunk === 'function';
    if (webCodecs) {
      for (const [family, codecs] of Object.entries({
        h264: ['avc1.640028', 'avc1.42E01E'], hevc: ['hev1.1.6.L120.90'], av1: ['av01.0.08M.08'],
      })) {
        for (const codec of codecs) {
          const config = { codec, optimizeForLatency: true };
          if ((await VideoDecoder.isConfigSupported(config).catch(() => null))?.supported) {
            video[family] = config;
            break;
          }
        }
      }
    }
    const opus = typeof AudioContext === 'function' && typeof AudioDecoder === 'function'
      && typeof EncodedAudioChunk === 'function' && !!(await AudioDecoder.isConfigSupported({
        codec: 'opus', numberOfChannels: 2, sampleRate: 48000,
      }).catch(() => null))?.supported;
    return {
      missing, capabilities, webCodecs, video, opus,
      mounted: document.querySelector('#desktop-stream-viewer canvas') instanceof HTMLCanvasElement,
      unavailable: desktopStream.status().unavailable,
    };
  });
  assert.deepEqual(report.missing, [], '缺少播放器或 SDK 接口');
  assert.ok(report.mounted);
  assert.equal(report.capabilities.webCodecs, report.webCodecs);
  assert.deepEqual(report.capabilities.video, report.video);
  assert.equal(report.capabilities.opus, report.opus);
  assert.equal(Boolean(report.unavailable), !Object.keys(report.video).length);
  assert.deepEqual(errors, []);
  console.log(JSON.stringify({ root, wasm: [...wasm], screen, capabilities: report.capabilities }));
} catch (error) {
  if (errors.length) console.error(errors.join('\n'));
  throw error;
} finally {
  await browser?.close();
  server.close();
}
