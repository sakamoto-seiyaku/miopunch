import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {isDeepStrictEqual} from 'node:util';

const [measurements, scheduler] = process.argv.slice(2);
assert(measurements, 'usage: node scripts/check_member_relay_shared_exit.mjs MEASUREMENTS_JSONL [READY_SCHEDULER_LOG]');
const rows = readFileSync(measurements, 'utf8').trim().split('\n').map(line => JSON.parse(line));
const frozen = JSON.parse(readFileSync(new URL('../docs/evidence/member-relay-performance-thresholds-237.json', import.meta.url), 'utf8'));
const {file_workload: workload, interaction} = frozen;

function unique(event, label) {
  const found = rows.filter(row => row.event === event && row.label === label);
  assert.equal(found.length, 1, `expected exactly one ${event} ${label ?? ''}`);
  return found[0];
}

function selected(transport) {
  const paths = transport.paths.filter(path => path.selected);
  assert.equal(paths.length, 1, 'a single path must be selected');
  return paths[0];
}

function p95(values) {
  return values.length ? [...values].sort((a, b) => a - b)[Math.ceil(values.length * 0.95) - 1] : null;
}

function receipts(transfer) {
  return transfer.samples.filter((sample, index, samples) => sample.bytes > 0 && sample.bytes < workload.bytes
    && (!index || sample.bytes > samples[index - 1].bytes))
    .map(sample => ({ms: transfer.started_at_ms + sample.elapsed_ms, bytes: sample.bytes}));
}

function nativeStreamId(description) {
  const [, side, index] = /^(server|client) bidirectional stream (\d+)$/.exec(description);
  return Number(index) * 4 + Number(side === 'server');
}

function readyWitness(trace, {connection, path, peer, idle, local, overlap, pings, echoes}) {
  const relayIds = new Set();
  const services = new Map();
  const selections = [];
  for (const line of trace.split('\n')) {
    let match;
    if ((match = /^MIO243 MID1 (\d+) (\w+) (\d+)$/.exec(line))) {
      if (Number(match[1]) === connection && match[2] === peer) relayIds.add(Number(match[3]));
    } else if ((match = /^MIO243 SERVICE (\d+) (\w+) (\d+) (\d+)$/.exec(line))) {
      if (Number(match[1]) === connection && match[2] === peer) services.set(Number(match[4]), Number(match[3]));
    } else if ((match = /^MIO243 READY (\d+) (\d+) (\d+) (\d+) (\[.*\])$/.exec(line))) {
      const ms = Number(match[1]) - idle.time_origin_ms;
      if (Number(match[2]) === connection && match[3] === path && ms >= overlap.start_ms && ms <= overlap.finish_ms) {
        selections.push({ms, stream: Number(match[4]), remaining: JSON.parse(match[5])});
      }
    }
  }
  assert.equal(relayIds.size, 1, 'identify the MID1 egress on this exact original outer connection');
  const [relay] = relayIds;
  const file = nativeStreamId(local.receiver_transport.stream);
  const terminal = nativeStreamId(local.terminal_transport.before.stream);
  const sent = local.sender_transport;
  const received = local.receiver_transport;
  if (sent || received.control_stream != null) {
    // Stream IDs identify one carrier attempt within the shared connection.
    // The SERVICE witness for a paired open records its data half only.
    assert.equal(sent?.connection, connection, 'file uses the original C connection');
    assert.equal(sent.peer, peer);
    assert.match(sent.channel_id, /^[0-9a-f]{32}$/);
    assert.equal(sent.channel_id, received.channel_id);
    assert.equal(sent.channel_carrier_replacements, 0);
    assert.equal(received.channel_carrier_replacements, 0);
    assert.equal(nativeStreamId(sent.stream), file);
    assert.match(sent.control_stream, /^\d+$/);
    assert.equal(sent.control_stream, received.control_stream);
    assert.notEqual(Number(sent.control_stream), file);
    assert.equal(services.get(file), 10, 'match the FileChannel data stream to the C send stream');
  } else {
    // Historical measurements before FileChannel used the ordinary Files service.
    assert.equal(services.get(file), 1, 'match the destination Files stream to the C send stream');
  }
  const paired = local.terminal_transport.before.control_stream != null;
  assert.equal(services.get(terminal), paired ? 8 : 2, 'match the retained terminal data stream to the C send stream');
  const witness = {ping: [], terminal: []};
  const duringRequest = (samples, ms) => samples.some(sample => local.started_at_ms + sample.start_ms <= ms
    && local.started_at_ms + sample.finish_ms >= ms);
  for (const {ms, stream, remaining} of selections) {
    if (!remaining.includes(file) || !remaining.includes(relay)) continue;
    if (services.get(stream) === 0 && duringRequest(pings, ms)) witness.ping.push({ms, stream});
    if (stream === terminal && duringRequest(echoes, ms)) witness.terminal.push({ms, stream});
  }
  return {file_stream: file, relay_stream: relay, ping: witness.ping, terminal: witness.terminal};
}

const settings = unique('environment');
const {identities, reference} = unique('ready');
const idle = unique('relay_local_idle');
const run = unique('run_result');
const local = unique('transfer', 'outer-relay-local-file');
const forwarded = unique('transfer', 'mid1-relay-local-forwarded-file');
assert(!reference && !settings.diagnostic_mode && settings.delay_pipeline === 'rust' && settings.delay_ms_per_tcp_leg === 50
  && settings.file_bytes === workload.bytes, 'expected normal, controlled 64 MiB MID1 transfers');
assert.deepEqual([local.sender, local.receiver, forwarded.sender, forwarded.receiver], ['C', 'D', 'B', 'D']);
const outerC = idle.pong.transport;
const outerD = local.receivedBefore.transport;
const outerPath = selected(outerC);
assert(outerPath.remote.Relay, 'the shared outer connection must use the owned carrier');
const idleRtt = outerPath.rtt_us / 1000;
const innerRtt = selected(forwarded.before.transport).rtt_us / 1000;
assert(idleRtt > 0 && innerRtt > 0);
const sdkLimit = Math.max(interaction.ping_sdk_response_p95_ms_floor,
  idleRtt * interaction.ping_sdk_response_p95_idle_rtt_multiplier);
const hostLimit = Math.max(interaction.request_and_terminal_echo_p95_ms_floor,
  idleRtt * interaction.request_and_terminal_echo_p95_idle_rtt_multiplier);
const samePath = (observed, expected) => observed?.connection === expected.connection
  && observed.peer === expected.peer && selected(observed).id === selected(expected).id
  && isDeepStrictEqual(selected(observed).remote, selected(expected).remote);
const isMid1 = transport => {
  if (!transport) return false;
  const carrier = selected(transport).remote.Custom;
  return carrier?.id === 0x6d696f646174
    && Buffer.from(carrier.data.slice(0, 32)).toString('hex') === identities.C;
};

const localBytes = receipts(local);
const forwardedBytes = receipts(forwarded);
assert(localBytes.length && forwardedBytes.length, 'both files must deliver effective bytes');
const overlap = {start_ms: Math.max(localBytes[0].ms, forwardedBytes[0].ms),
  finish_ms: Math.min(localBytes.at(-1).ms, forwardedBytes.at(-1).ms)};
const during = sample => local.started_at_ms + sample.start_ms >= overlap.start_ms
  && local.started_at_ms + sample.finish_ms <= overlap.finish_ms;
const pings = local.pings.filter(during);
const echoes = local.terminals.filter(during);
const sdkP95 = p95(pings.map(p => p.pong?.timing.response_ms));
const hostP95 = p95(pings.map(p => p.cli_total_ms));
const echoP95 = p95(echoes.map(t => t.cli_total_ms));
function progressDuringOverlap(received) {
  const observed = received.filter(sample => sample.ms >= overlap.start_ms && sample.ms <= overlap.finish_ms);
  const times = [overlap.start_ms, ...observed.map(sample => sample.ms), overlap.finish_ms];
  const silence = Math.max(...times.slice(1).map((ms, index) => ms - times[index]));
  return {bytes: observed.length > 1 ? observed.at(-1).bytes - observed[0].bytes : 0, maximum_silence_ms: silence};
}
const localProgress = progressDuringOverlap(localBytes);
const forwardedProgress = progressDuringOverlap(forwardedBytes);
const checks = {
  verified_files: [local, forwarded].every(file => file.collection_complete && file.file_verified && file.bytes === workload.bytes),
  shared_outer: outerC.peer === identities.D && outerD.peer === identities.C
    && [local.before.transport, local.after?.transport, local.terminal_transport?.before, local.terminal_transport?.after,
      forwarded.outerBefore.relay_destination.transport, forwarded.outerAfter?.relay_destination.transport]
      .every(transport => samePath(transport, outerC))
    && [local.receiver_transport, forwarded.outerBefore.destination.transport, forwarded.outerAfter?.destination.transport]
      .every(transport => samePath(transport, outerD)),
  original_inner: [forwarded.before, forwarded.after, forwarded.receivedBefore, forwarded.receivedAfter]
    .every(pong => isMid1(pong?.transport))
    && samePath(forwarded.after.transport, forwarded.before.transport)
    && [forwarded.receivedAfter.transport, forwarded.receiver_transport]
      .every(transport => samePath(transport, forwarded.receivedBefore.transport)),
  common_progress: overlap.finish_ms > overlap.start_ms && localProgress.bytes > 0 && forwardedProgress.bytes > 0,
  loaded_ping: pings.length > 0 && pings.every(p => p.pong?.reply === 'PONG' && samePath(p.pong.transport, outerC)),
  original_ping_deadline: local.pings.every(p => p.cli_total_ms <= interaction.original_ping_request_deadline_ms
    && p.pong?.timing.response_ms <= interaction.original_ping_request_deadline_ms),
  loaded_terminal: echoes.length > 0 && echoes.every(t => t.echo),
  no_errors: run.collection_failures === 0 && run.interaction_failures === interaction.allowed_errors && run.cleanup_failures === 0
    && !rows.some(row => row.event === 'cleanup_error' || row.event === 'browser_error'),
};
const applicationDelivery = Object.values(checks).every(Boolean);
const performanceChecks = {
  sdk_ping_p95: Number.isFinite(sdkP95) && sdkP95 <= sdkLimit,
  host_ping_p95: Number.isFinite(hostP95) && hostP95 <= hostLimit,
  terminal_echo_p95: Number.isFinite(echoP95) && echoP95 <= hostLimit,
};
const performancePassed = Object.values(performanceChecks).every(Boolean);
const readiness = scheduler ? readyWitness(readFileSync(scheduler, 'utf8'), {
  connection: outerC.connection, path: outerPath.id, peer: identities.D, idle, local, overlap, pings, echoes,
}) : null;
// Ping and terminal share one send class; the queue must witness that class
// competing with both bulk streams. The application gate exercises both services.
const deliveryPassed = readiness ? applicationDelivery && readiness.ping.length + readiness.terminal.length > 0 : null;
const passed = deliveryPassed === null ? null : deliveryPassed && performancePassed;
console.log(JSON.stringify({passed, delivery_passed: deliveryPassed, performance_passed: performancePassed,
  application_delivery_passed: applicationDelivery, checks, performance_checks: performanceChecks,
  readiness, outer_connection: outerC.connection,
  outer_path: outerPath.id, outer_idle_rtt_ms: idleRtt, inner_idle_rtt_ms: innerRtt, overlap,
  local: localProgress, forwarded: forwardedProgress,
  ping: {samples: pings.length, sdk_p95_ms: sdkP95, sdk_limit_ms: sdkLimit, host_p95_ms: hostP95, host_limit_ms: hostLimit,
    maximum_e2e_ms: Math.max(...local.pings.map(p => p.cli_total_ms)), original_deadline_ms: interaction.original_ping_request_deadline_ms},
  terminal: {samples: echoes.length, echo_p95_ms: echoP95, p95_limit_ms: hostLimit,
    maximum_e2e_ms: Math.max(...local.terminals.map(t => t.cli_total_ms))}}, null, 2));
process.exitCode = (passed ?? (applicationDelivery && performancePassed)) ? 0 : 1;
