import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';

const [measurements] = process.argv.slice(2);
assert(measurements, 'usage: node scripts/check_member_relay_browser_host.mjs MEASUREMENTS_JSONL');
const rows = readFileSync(measurements, 'utf8').trim().split('\n').map(line => JSON.parse(line));
const frozen = JSON.parse(readFileSync(new URL('../docs/evidence/member-relay-performance-thresholds-237.json', import.meta.url), 'utf8'));
const {file_workload: workload, interaction, progress} = frozen;
const throughput = frozen.throughput.controlled_high_rtt.browser_native.minimum_mib_per_second;

function unique(event, label) {
  const found = rows.filter(row => row.event === event && row.label === label);
  assert.equal(found.length, 1, `expected exactly one ${event} ${label ?? ''}`);
  return found[0];
}

function p95(values) {
  return values.length ? [...values].sort((a, b) => a - b)[Math.ceil(values.length * 0.95) - 1] : null;
}

function selected(transport) {
  const paths = transport.paths.filter(path => path.selected);
  assert.equal(paths.length, 1, 'a single path must be selected');
  return paths[0];
}

const settings = unique('environment');
const ready = unique('ready');
const run = unique('run_result');
const auth = unique('ping_authorization');
const file = unique('transfer', 'mid1-browser-native');
assert(!ready.reference && !settings.diagnostic_mode && settings.delay_ms_per_tcp_leg === 50
  && settings.delay_pipeline === 'rust' && settings.file_bytes === workload.bytes,
  'acceptance requires the original 64 MiB member-relay workload with 50 ms per proxy leg');
assert.equal(file.sender, 'B');
assert.equal(file.receiver, 'D');

const original = selected(file.before.transport);
const current = selected(file.after.transport);
assert.equal(original.remote.Custom?.id, 0x6d696f646174);
assert.equal(Buffer.from(original.remote.Custom.data.slice(0, 32)).toString('hex'), ready.identities.C);
assert.equal(current.id, original.id);
assert.deepEqual(current.remote, original.remote);
assert(current.tx_bytes - original.tx_bytes >= workload.bytes, 'the original MID1 path must carry the file');
const idleRtt = original.rtt_us / 1000;
assert(Number.isFinite(idleRtt) && idleRtt > 0);
const hostLimit = Math.max(interaction.request_and_terminal_echo_p95_ms_floor,
  idleRtt * interaction.request_and_terminal_echo_p95_idle_rtt_multiplier);
const sdkLimit = Math.max(interaction.ping_sdk_response_p95_ms_floor,
  idleRtt * interaction.ping_sdk_response_p95_idle_rtt_multiplier);

const loadedPings = file.pings.filter(p => p.started_during_transfer && p.pong);
const loadedEchoes = file.terminals.filter(t => t.started_during_transfer && t.echo);
const queueP95 = p95(loadedPings.map(p => p.pong.timing.queue_ms));
const sdkP95 = p95(loadedPings.map(p => p.pong.timing.response_ms));
const hostP95 = p95(loadedPings.map(p => p.cli_total_ms));
const echoP95 = p95(loadedEchoes.map(t => t.cli_total_ms));
const callback = file.host_callback;
const summary = file.interaction_summary;
const changes = file.samples.filter((sample, index, samples) => sample.bytes > 0
  && (!index || sample.bytes > samples[index - 1].bytes));
const progressMs = changes.length ? changes.at(-1).elapsed_ms - changes[0].elapsed_ms : 0;
const silenceMs = Math.max(0, ...changes.slice(1).map((sample, index) => sample.elapsed_ms - changes[index].elapsed_ms));

const checks = {
  callback_during_file: callback?.started_during_transfer === true && !callback.error
    && Number.isFinite(callback.browser_wait_ms) && callback.finish_ms < file.file_completed_ms
    && changes.some(sample => sample.elapsed_ms > callback.finish_ms
      && sample.bytes > callback.bytes_at_start && sample.bytes < workload.bytes),
  verified_complete_file: file.collection_complete && file.file_verified && file.bytes === workload.bytes,
  file_throughput: file.mib_per_second >= throughput,
  file_progress: progressMs >= workload.minimum_receiver_progress_observation_seconds * 1000
    && silenceMs <= Math.max(progress.maximum_silence_ms_floor, idleRtt * progress.maximum_silence_idle_rtt_multiplier),
  sdk_ping: Number.isFinite(sdkP95) && sdkP95 <= sdkLimit,
  host_ping: Number.isFinite(hostP95) && hostP95 <= hostLimit,
  ping_request_deadline: file.pings.every(p => p.pong?.timing.response_ms <= interaction.original_ping_request_deadline_ms),
  terminal_measured: summary.terminal_requested && summary.terminal_setup_succeeded && Number.isFinite(echoP95),
  authorized_members_only: auth.unrelated_network_rejected && auth.current_member_ping_succeeded && auth.removed_member_rejected,
  no_errors: run.collection_failures === 0 && run.interaction_failures === interaction.allowed_errors && run.cleanup_failures === 0
    && !rows.some(row => row.event === 'cleanup_error' || row.event === 'browser_error'),
};
const passed = Object.values(checks).every(Boolean);
console.log(JSON.stringify({
  passed, checks, idle_rtt_ms: idleRtt, host_callback: callback,
  file: {mib_per_second: file.mib_per_second, minimum_mib_per_second: throughput, progress_ms: progressMs, maximum_silence_ms: silenceMs},
  ping: {samples: loadedPings.length, before_send_p95_ms: queueP95, sdk_p95_ms: sdkP95, sdk_limit_ms: sdkLimit, host_p95_ms: hostP95, host_limit_ms: hostLimit},
  // Echo is observed here; the full loaded terminal gate still belongs to MIOPUNCH-239.
  terminal: {samples: loadedEchoes.length, echo_p95_ms: echoP95, original_limit_ms: hostLimit, within_original_limit: echoP95 !== null && echoP95 <= hostLimit},
}, null, 2));
process.exitCode = passed ? 0 : 1;
