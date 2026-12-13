// node desktop-stream-session.mjs <miocube-test-hooks WASM package> <chromium> <relay-url>
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { chromium } from 'playwright-core';
import { checkWasmPackage } from './wasm-package.mjs';

const [pkg, executablePath, relay] = process.argv.slice(2);
if (!relay) throw new Error('expected WASM package, Chromium executable and relay URL');
const root = path.resolve(pkg);
const entry = checkWasmPackage(root) ?? 'miocube_browser.js';
const server = http.createServer(async (req, res) => {
  if (req.url === '/') return res.end('<!doctype html><title>MioCube desktop stream</title>');
  try {
    const file = path.resolve(root, '.' + new URL(req.url, 'http://localhost').pathname);
    if (!file.startsWith(root + path.sep)) throw new Error('outside package');
    const data = await readFile(file);
    res.setHeader('content-type', file.endsWith('.wasm') ? 'application/wasm' : 'text/javascript');
    res.end(data);
  } catch {
    res.writeHead(404).end();
  }
});

const browser = await chromium.launch({ executablePath, headless: true });
try {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const page = await browser.newPage();
  await page.goto('http://127.0.0.1:' + server.address().port);
  await page.evaluate(async ({ entry, relay }) => {
    const sdk = await import('/' + entry);
    await sdk.default();
    const check = (ok, why) => { if (!ok) throw new Error(why); };
    const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
    const events = [], controls = [];
    const peer = await sdk.DesktopStreamPeer.open(relay,
      (json, bytes) => events.push({ ...JSON.parse(json), bytes: [...bytes] }),
      json => controls.push(JSON.parse(json)));
    // The fixture first cancelled an opening while HostReady was withheld.
    check(events.length === 1 && events[0].type === 'ready', 'stale opening emitted events');
    const viewer = peer.viewer();
    const ready = events[0].ready;
    const session = BigInt(ready.session_id);
    const send = msg => peer.send(JSON.stringify(msg));
    const key = () => viewer.send_input(JSON.stringify({ type: 'key', data: { usage: 4, down: true } }));
    const wait = async (test, why, budget = 3000) => {
      const until = performance.now() + budget;
      while (!test()) {
        check(performance.now() < until, why + JSON.stringify({ events, controls }));
        await sleep(20);
      }
    };
    const count = (list, type) => list.filter(e => e.type === type).length;
    const idr = [0,0,1,0x40,1,1,0,0,1,0x42,1,1,0,0,1,0x44,1,1,0,0,1,0x28,1,1];
    const video = (epoch, seq) => {
      const bytes = new Uint8Array(25 + 21 + idr.length);
      const v = new DataView(bytes.buffer);
      v.setBigUint64(0, session);
      v.setBigUint64(8, BigInt(epoch));
      v.setUint8(16, 2);
      v.setUint32(17, 1280);
      v.setUint32(21, 720);
      v.setUint32(25, idr.length);
      v.setBigUint64(29, BigInt(seq));
      v.setBigUint64(37, BigInt(seq * 10000));
      v.setUint8(45, 1);
      bytes.set(idr, 46);
      return peer.track(false, bytes);
    };
    const reset = epoch => send({ type: 'media_reset', media_epoch: String(epoch),
      geometry_generation: String(epoch), rotation: 'r0', codec: 'hevc', width: 1280,
      height: 720, reason: 'settings_changed' });
    const grant = epoch => send({ type: 'input_granted', caps: ready.inputs, stamp: {
      session_id: ready.session_id, media_epoch: String(epoch), geometry_generation: String(epoch),
      input_epoch: String(epoch) } });
    const present = async (epoch, seq) => {
      await wait(() => count(events, 'video') === epoch, 'missing bootstrap');
      const frame = events.filter(e => e.type === 'video').at(-1);
      check(String(frame.bytes) === String(idr) && frame.sequence === String(seq), 'damaged IDR');
      check(count(events, 'media_reset') === epoch - 1, 'duplicate reset');
      viewer.presented(BigInt(epoch), BigInt(seq));
      await wait(() => count(controls, 'presented') === epoch, 'missing presentation');
      await grant(epoch);
      await wait(() => count(events, 'input_granted') === epoch, 'missing grant');
      viewer.presented(BigInt(epoch), BigInt(seq));
      key();
      await wait(() => controls.some(e => e.event?.type === 'key' &&
        e.stamp.media_epoch === String(epoch)), 'fresh key lost');
      check(count(controls, 'presented') === epoch, 'receipt repeated after grant');
    };
    const file = async n => check(String(await peer.file_chunk(Uint8Array.of(9, n))) === '9,' + n,
      'concurrent file stream interrupted');
    const header = new Uint8Array(16);
    new DataView(header.buffer).setBigUint64(0, session);
    header[15] = 1;
    let audio = await peer.track(true, header);
    const replaceAudio = async epoch => {
      await send({ type: 'audio_reset', audio_epoch: String(epoch), reason: 'device_changed' });
      await wait(() => events.some(e => e.type === 'audio_reset' && e.audio_epoch === String(epoch)),
        'missing audio reset');
      new DataView(header.buffer).setBigUint64(8, BigInt(epoch));
      audio = await peer.track(true, header);
    };
    const heartbeat = async n => {
      const packet = new Uint8Array(15);
      const v = new DataView(packet.buffer);
      v.setUint32(2, n);
      v.setBigUint64(6, BigInt(n * 20000));
      packet[14] = 1;
      await peer.append(audio, packet);
      await send({ type: 'keep_alive' });
      await wait(() => count(events, 'audio') === n, 'audio interrupted');
    };

    const a = await video(1, 1);
    await present(1, 1);
    await file(1);
    // Longer than the recovery deadline, with a motionless but open reader.
    for (let n = 1; n <= 7; ++n) { await heartbeat(n); await sleep(900); }
    check(count(controls, 'lease_pulse') > 10 && !count(events, 'released'), 'static desktop retired');
    const soundFence = controls.length;
    peer.finish(audio);
    await wait(() => count(events, 'audio_interrupted') === 1, 'missing isolated audio failure');
    check(events.find(e => e.type === 'audio_interrupted').audio_epoch === '1', 'wrong audio epoch');
    await file(4);
    check(!count(events, 'closed') && !count(events, 'released'), 'audio stopped video');
    check(!controls.slice(soundFence).some(e => e.audio_enabled === false), 'audio failure unsubscribed');
    await replaceAudio(2);
    await heartbeat(8);
    await wait(() => count(events, 'audio_recovered') === 1, 'new audio frame did not recover');
    const obsolete = audio;
    await replaceAudio(3);
    await heartbeat(9);
    peer.finish(obsolete);
    peer.finish(a);
    await wait(() => count(controls, 'request_keyframe') === 1, 'missing recovery');
    const release = controls.find(e => e.event?.type === 'release_input');
    check(release?.barrier === '1' && count(events, 'released') === 1, 'held key not released');
    const fence = controls.length;
    viewer.presented(1n, 1n);
    viewer.request_keyframe();
    await grant(1);
    await video(1, 2);
    key();
    await heartbeat(10);
    check(count(events, 'audio_interrupted') === 1, 'obsolete track overrode new audio');
    await file(2);
    await sleep(750);
    check(controls.slice(fence).every(e => e.type === 'keep_alive'), 'retired input escaped');
    check(count(events, 'video') === 1 && count(events, 'input_granted') === 1, 'stale reader or grant');

    const b = await video(2, 10);
    await sleep(150);
    check(count(events, 'video') === 1, 'unannounced frame');
    await reset(2);
    await wait(() => count(events, 'video') === 2, 'missing media-first frame');
    await grant(2);
    await heartbeat(11);
    key();
    await sleep(400);
    check(controls.slice(fence).every(e => e.type === 'keep_alive'), 'bootstrap alone granted input');
    await present(2, 10);
    await reset(3);
    await wait(() => count(events, 'media_reset') === 2, 'missing control-first reset');
    const c = await video(3, 11);
    await present(3, 11);
    peer.finish(b);
    await wait(() => controls.some(e => e.type === 'lease_pulse' && e.stamp.media_epoch === '3'),
      'obsolete reader interrupted new grant');
    check(count(controls, 'request_keyframe') === 1, 'obsolete reader requested recovery');

    await peer.append(c, Uint8Array.of(0, 0, 0));
    peer.finish(c);
    await wait(() => count(controls, 'request_keyframe') === 2, 'truncation not recovered');
    const cut = controls.length;
    for (let n = 12; n <= 16; ++n) { await heartbeat(n); key(); await sleep(900); }
    await wait(() => count(events, 'closed') === 1, 'unbounded recovery', 3500);
    check(events.at(-1).error === 'desktop video recovery timed out', 'wrong session failure');
    check(controls.slice(cut).every(e => e.type === 'keep_alive'), 'input after truncation');
    await file(3);
    viewer.free();
    peer.free();
  }, { entry, relay });
  console.log('Desktop stream recovery passed');
} finally {
  await browser.close();
  server.close();
}
