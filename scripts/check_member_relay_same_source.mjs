import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';

const [measurements] = process.argv.slice(2);
assert(measurements, 'usage: node scripts/check_member_relay_same_source.mjs MEASUREMENTS_JSONL');

const rows = readFileSync(measurements, 'utf8').trim().split('\n').map(line => JSON.parse(line));
const frozen = JSON.parse(readFileSync(new URL('../docs/evidence/member-relay-performance-thresholds-237.json', import.meta.url), 'utf8'));
const workload = frozen.file_workload.bytes;
const minimumDuringPause = frozen.throughput.low_rtt.browser_native.minimum_mib_per_second;
const resourceLimits = frozen.stopped_reader_low_frequency_probe_only;
// MIOPUNCH-241 uses the MIOPUNCH-239 max-min share of the frozen shared A–C capacity.
const minimumPerFlow = 0.3995169157979938;
const minimumTotal = 0.7990338315959876;
const mibPerSecond = (bytes, ms) => ms > 0 ? bytes / (2 ** 20) / (ms / 1000) : 0;
const pausedLabel = 'slow-reader-same-source';
const healthyLabel = 'mid1-same-source-healthy';

function unique(event, label) {
  const found = rows.filter(row => row.event === event && row.label === label);
  assert.equal(found.length, 1, `expected exactly one ${event} ${label ?? ''}`);
  return found[0];
}

const settings = unique('environment');
const ready = unique('ready');
const run = unique('run_result');
assert(!ready.reference && settings.delay_ms_per_tcp_leg === 0 && !settings.diagnostic_mode,
  'acceptance requires the low RTT member relay workload without diagnostic interventions');
assert.equal(settings.file_bytes, workload);
assert.equal(run.collection_failures + run.interaction_failures + run.cleanup_failures, 0);
assert(!rows.some(row => row.event === 'cleanup_error' || row.event === 'browser_error'),
  'browser and fixture cleanup must succeed');

function selected(transport) {
  const paths = transport.paths.filter(path => path.selected);
  assert.equal(paths.length, 1, 'a single path must be selected');
  return paths[0];
}

function samePath(before, after, peer, relay) {
  assert.equal(before.peer, peer);
  assert.equal(after.peer, peer);
  assert.equal(after.connection, before.connection, 'shared session identity changed');
  const initial = selected(before);
  const current = selected(after);
  assert(initial.id, 'selected path ID is missing');
  assert.equal(current.id, initial.id, 'selected path identity changed');
  assert.deepEqual(current.remote, initial.remote, 'selected route changed');
  if (relay) {
    assert.equal(current.remote.Custom?.id, 0x6d696f646174);
    assert.equal(Buffer.from(current.remote.Custom.data.slice(0, 32)).toString('hex'), relay);
  } else {
    assert(current.remote.Relay, 'outer session must use its original relay route');
  }
}

function transfer(label, receiver) {
  const row = unique('transfer', label);
  const ids = ready.identities;
  assert.equal(row.sender, 'A');
  assert.equal(row.receiver, receiver);
  assert(row.collection_complete && row.file_verified, `${label} did not independently verify the saved file`);
  assert.equal(row.bytes, workload);
  samePath(row.before.transport, row.after.transport, ids[receiver], ids.C);
  samePath(row.receivedBefore.transport, row.receivedAfter.transport, ids.A, ids.C);
  samePath(row.receivedBefore.transport, row.receiver_transport, ids.A, ids.C);
  assert(selected(row.after.transport).tx_bytes - selected(row.before.transport).tx_bytes >= workload,
    'the original MID1 path must carry the file from the sender');
  assert(selected(row.receivedAfter.transport).rx_bytes - selected(row.receivedBefore.transport).rx_bytes >= workload,
    'the original MID1 path must deliver the file to the receiver');
  for (const [leg, peer] of Object.entries({source: ids.C, destination: ids.C, relay_source: ids.A, relay_destination: ids[receiver]})) {
    samePath(row.outerBefore[leg].transport, row.outerAfter[leg].transport, peer);
  }
  const samples = row.samples.filter(sample => !sample.reader_paused && sample.bytes >= 0)
    .map(sample => ({ms: row.started_at_ms + sample.elapsed_ms, bytes: sample.bytes}));
  assert.equal(samples.at(-1)?.bytes, workload, `${label} did not report complete receipt`);
  assert(Number.isFinite(row.file_completed_ms) && row.file_completed_ms > 0);
  const lastIncomplete = samples.findLast(sample => sample.bytes < workload);
  assert(lastIncomplete, `${label} must report progress before receiving the full file`);
  return {row,samples,lastIncomplete};
}

// Use only intervals bracketed by actual samples inside the window. Divide by the full
// window, so sampling gaps at its edges cannot inflate the reported throughput.
function bytesInWindow(samples, start, end) {
  const first = samples.find(sample => sample.ms >= start);
  const last = samples.findLast(sample => sample.ms <= end);
  return first && last && first.ms < last.ms ? last.bytes - first.bytes : 0;
}

const b = transfer(pausedLabel, 'B');
const d = transfer(healthyLabel, 'D');
samePath(b.row.outerBefore.source.transport, d.row.outerBefore.source.transport, ready.identities.C);
samePath(b.row.outerBefore.relay_source.transport, d.row.outerBefore.relay_source.transport, ready.identities.A);
const paused = unique('reader_paused', pausedLabel);
const resumed = unique('reader_resumed', pausedLabel);
const pauseStart = b.row.started_at_ms + paused.elapsed_ms;
const resumedAt = b.row.started_at_ms + resumed.elapsed_ms;
const pauseMs = resumedAt - pauseStart;
assert(resumed.debugger_disabled && resumed.cpu_throttling_rate === 1);
assert(paused.bytes > 0 && d.samples.some(sample => sample.ms < pauseStart && sample.bytes > 0),
  'both receivers must see file bytes before the page is paused');

// Compare to the exact snapshot taken in the page task that was suspended. Include the
// first observed increment, and start its clock before disabling the debugger.
const newDelivery = b.samples.find(sample => sample.ms >= resumedAt && sample.bytes > paused.bytes);
const recoveryMs = newDelivery ? newDelivery.ms - resumedAt : null;
const commonStart = newDelivery?.ms ?? Infinity;
// Neither file is known to have finished receiving at these samples. Do not count
// saving or an acknowledgement after one receiver has already read its last byte.
const commonEnd = Math.min(b.lastIncomplete.ms, d.lastIncomplete.ms);
const commonMs = Math.max(0, commonEnd - commonStart);
const bMibPerSecond = mibPerSecond(bytesInWindow(b.samples, commonStart, commonEnd), commonMs);
const dMibPerSecond = mibPerSecond(bytesInWindow(d.samples, commonStart, commonEnd), commonMs);
const dDuringPause = mibPerSecond(bytesInWindow(d.samples, pauseStart, resumedAt), pauseMs);

const resourceSamples = b.row.samples.filter(sample => sample.resources?.C)
  .map(sample => ({ms: sample.elapsed_ms, ...sample.resources.C}));
const resourceBefore = resourceSamples.findLast(sample => sample.ms <= paused.elapsed_ms);
const duringPause = resourceSamples.filter(sample => paused.elapsed_ms <= sample.ms && sample.ms <= resumed.elapsed_ms);
const tail = duringPause.filter(sample => resumed.elapsed_ms-sample.ms <= resourceLimits.tail_window_seconds*1000);
assert(resourceBefore && duringPause.length >= 2 && tail.length >= 2 && settings.clock_ticks_per_second > 0,
  'relay CPU and RSS observations are required throughout the page pause');
const pauseCpu = (duringPause.at(-1).cpu_ticks - duringPause[0].cpu_ticks) / settings.clock_ticks_per_second
  / ((duringPause.at(-1).ms - duringPause[0].ms) / 1000);
const peakExtraRss = Math.max(0, ...duringPause.map(sample => sample.rss_kib-resourceBefore.rss_kib)) * 1024;
const tailRssGrowth = (tail.at(-1).rss_kib - tail[0].rss_kib) * 1024;

let lastProgress = newDelivery;
let silenceMs = newDelivery ? 0 : null;
if (lastProgress) {
  for (const sample of b.samples) {
    if (sample.ms > lastProgress.ms && sample.bytes > lastProgress.bytes) {
      silenceMs = Math.max(silenceMs, sample.ms - lastProgress.ms);
      lastProgress = sample;
    }
  }
}

const checks = {
  page_paused_for_ten_seconds: pauseMs >= resourceLimits.pause_seconds * 1000,
  d_during_whole_pause: dDuringPause >= minimumDuringPause,
  b_recovery_within_five_seconds: recoveryMs !== null && recoveryMs <= frozen.progress.resume_progress_deadline_ms,
  ten_seconds_of_common_transfer: commonMs >= frozen.file_workload.minimum_receiver_progress_observation_seconds * 1000,
  b_common_throughput: bMibPerSecond >= minimumPerFlow,
  d_common_throughput: dMibPerSecond >= minimumPerFlow,
  common_total_throughput: bMibPerSecond + dMibPerSecond >= minimumTotal,
  b_progress_after_recovery: silenceMs !== null && silenceMs <= frozen.progress.maximum_silence_ms_floor,
  relay_rss_bounded_during_pause: peakExtraRss <= resourceLimits.relay_peak_rss_extra_bytes
    && tailRssGrowth <= resourceLimits.tail_first_to_last_rss_growth_maximum_bytes,
};
const passed = Object.values(checks).every(Boolean);
console.log(JSON.stringify({
  passed, checks, pause_ms: pauseMs, restore_ms: resumed.restored_elapsed_ms - resumed.elapsed_ms,
  b_recovery_ms: recoveryMs, b_maximum_silence_ms: silenceMs, common_ms: commonMs,
  d_during_pause_mib_s: dDuringPause, minimum_d_during_pause_mib_s: minimumDuringPause,
  b_common_mib_s: bMibPerSecond, d_common_mib_s: dMibPerSecond,
  total_common_mib_s: bMibPerSecond + dMibPerSecond,
  minimum_per_flow_mib_s: minimumPerFlow, minimum_total_mib_s: minimumTotal,
  b_complete_ms: b.row.file_completed_ms, d_complete_ms: d.row.file_completed_ms,
  relay_pause_cpu_cores: pauseCpu, relay_pause_peak_extra_rss_bytes: peakExtraRss,
  relay_pause_tail_rss_growth_bytes: tailRssGrowth,
}, null, 2));
process.exitCode = Number(!passed);
