#!/usr/bin/env python3
"""Own a disposable dual-NAT fixture and use the formal native node test entry."""
import argparse
import pathlib
import shlex
import shutil
import subprocess
import tempfile

from libtest_worker import resolve_test


TEST = "mqtt_native_node_worker"


def fixture_source(test_name):
    repo = pathlib.Path(__file__).resolve().parents[2]
    source = (repo / 'scripts/labs/udp_nat_lab.sh').read_text()
    source = source[:source.index('client_id=$(')]
    source = source.replace('/tmp/miopunch27.', '/tmp/miopunch42.').replace('prefix="m27$$"', 'prefix="m42$$"')
    source = source.replace('QAD_BIN', 'IROH_RELAY').replace('qad=$3', 'iroh_relay=$3')
    # QAD reports observed addresses in QUIC frames. Use Iroh's QAD server
    # without enabling data relay, and give both workers the local TLS root.
    start = source.index('ip netns exec "$wan" "$qad" serve ')
    end = source.index('ip netns exec "$wan" tcpdump ', start)
    source = source[:start] + r'''
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
  -subj '/CN=qad.miopunch.test' -addext 'subjectAltName=DNS:qad.miopunch.test' \
  -addext 'basicConstraints=critical,CA:FALSE' \
  -keyout "$runtime/qad.key" -out "$runtime/qad.pem" > "$evidence/qad-cert.log" 2>&1
openssl x509 -in "$runtime/qad.pem" -outform DER -out "$runtime/cert.der"
cat > "$runtime/qad.toml" <<EOF
enable_relay = false
enable_quic_addr_discovery = true
enable_metrics = false

[tls]
cert_mode = "Manual"
quic_bind_addr = "100.64.27.1:7842"
manual_cert_path = "$runtime/qad.pem"
manual_key_path = "$runtime/qad.key"
EOF
ip netns exec "$wan" env RUST_LOG=iroh_relay::quic=info "$iroh_relay" --dev \
  --config-path "$runtime/qad.toml" > "$evidence/qad.log" 2>&1 &
jobs+=("$!")
''' + source[end:]
    source = source.replace('grep -q QAD_READY', "grep -q 'QUIC server listening on'")
    source = source.replace('positive|no_prime|path_id_retry|blocked|wrong|stale|control_cut)', 'positive|duplicate|data_cut|no_prime|path_id_retry|blocked|wrong|stale|control_cut)')
    source = source.replace('  for ns in "${names[@]}"; do', '''  for nat in "$nat_a" "$nat_b"; do
    ip netns exec "$nat" iptables-save -c > "$evidence/$nat-rules.txt" 2>/dev/null || true
    ip netns exec "$nat" conntrack -L > "$evidence/$nat-conntrack.txt" 2>&1 || true
  done
  for ns in "${names[@]}"; do''', 1)
    source += r'''
cp "$runtime/cert.der" "$runtime/nodes/cert.der"
if [[ $case_name == duplicate || $case_name == data_cut ]]; then
  ip netns exec "$wan" env MIO42_CASE="$case_name" MIO42_ROLE=observe MIO42_DIRECTORY="$runtime/nodes" timeout 40 "$probe" --exact mqtt_native_node_worker --nocapture > "$evidence/observer.log" 2>&1 &
  jobs+=("$!")
  for _ in $(seq 1 100); do
    [[ -f "$runtime/nodes/observer-ready" ]] && break
    sleep 0.01
  done
  [[ -f "$runtime/nodes/observer-ready" ]]
fi
ip netns exec "$node_b" env MIO42_CASE="$case_name" MIO42_ROLE=serve MIO42_DIRECTORY="$runtime/nodes" timeout 40 "$probe" --exact mqtt_native_node_worker --nocapture > "$evidence/server.log" 2>&1 &
server_pid=$!
jobs+=("$server_pid")
for _ in $(seq 1 100); do
  [[ -f "$runtime/nodes/server-route" ]] && break
  kill -0 "$server_pid" 2>/dev/null || break
  sleep 0.1
done
[[ -f "$runtime/nodes/server-route" ]]
if [[ $case_name == control_cut || $case_name == data_cut ]]; then
  ip netns exec "$node_a" env MIO42_CASE="$case_name" MIO42_ROLE=connect MIO42_DIRECTORY="$runtime/nodes" timeout 40 "$probe" --exact mqtt_native_node_worker --nocapture > "$evidence/client.log" 2>&1 &
  client_pid=$!
  jobs+=("$client_pid")
  if [[ $case_name == control_cut ]]; then
    for _ in $(seq 1 100); do
      grep -q MQTT_BOOTSTRAP_START "$evidence/client.log" && break
      kill -0 "$client_pid" 2>/dev/null || break
      sleep 0.01
    done
    grep -q MQTT_BOOTSTRAP_START "$evidence/client.log"
    kill "${jobs[0]}"
  else
    for _ in $(seq 1 500); do
      [[ -f "$runtime/nodes/client-cut-ready" && -f "$runtime/nodes/server-cut-ready" ]] && break
      kill -0 "$client_pid" 2>/dev/null || break
      sleep 0.01
    done
    [[ -f "$runtime/nodes/client-cut-ready" && -f "$runtime/nodes/server-cut-ready" ]]
    ip netns exec "$wan" iptables -I FORWARD 1 -p udp -s 100.64.27.2 -d 100.64.27.6 -j DROP
    ip netns exec "$wan" iptables -I FORWARD 1 -p udp -s 100.64.27.6 -d 100.64.27.2 -j DROP
    date -u +'%s.%N' > "$evidence/data-cut-clock.txt"
    touch "$runtime/nodes/data-cut"
  fi
  wait "$client_pid"
else
  ip netns exec "$node_a" env MIO42_CASE="$case_name" MIO42_ROLE=connect MIO42_DIRECTORY="$runtime/nodes" timeout 40 "$probe" --exact mqtt_native_node_worker --nocapture > "$evidence/client.log" 2>&1
fi
wait "$server_pid"
if [[ $case_name == control_cut || $case_name == blocked ]]; then
  grep -q CONTROL_UNAVAILABLE "$evidence/client.log"
  grep -q CONTROL_UNAVAILABLE "$evidence/server.log"
  if grep -q DATA_OK "$evidence/client.log" || grep -q DATA_OK "$evidence/server.log"; then
    echo "Unexpected DATA_OK for ${case_name}" >&2
    exit 1
  fi
else
  grep -q DATA_OK "$evidence/client.log"
  grep -q DATA_OK "$evidence/server.log"
  if [[ $case_name == duplicate ]]; then
    grep -q MQTT_DUPLICATE "$evidence/observer.log"
    grep -q DUPLICATE_BOUNDED "$evidence/client.log"
    grep -q DUPLICATE_BOUNDED "$evidence/server.log"
  elif [[ $case_name == data_cut ]]; then
    grep -q DATA_FAILED "$evidence/client.log"
    grep -q DATA_FAILED "$evidence/server.log"
    ip netns exec "$wan" iptables-save -c > "$evidence/data-cut-rules.txt"
  fi
fi
echo "PASS formal MQTT dual NAT case=$case_name"
'''
    source = source.replace("printf 'listener 1883", '''env MIO42_ROLE=prepare MIO42_DIRECTORY="$runtime/nodes" "$probe" --exact mqtt_native_node_worker --nocapture > "$evidence/prepare.log" 2>&1
printf 'listener 1883''')
    return source.replace(f"--exact {TEST}", f"--exact {shlex.quote(test_name)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('worker', type=pathlib.Path)
    parser.add_argument('iroh_relay', nargs='?', default='iroh-relay',
                        help='iroh-relay executable with QAD support (default: iroh-relay on PATH)')
    parser.add_argument('output', type=pathlib.Path)
    parser.add_argument('case')
    args = parser.parse_args()
    iroh_relay = shutil.which(args.iroh_relay)
    if not iroh_relay:
        parser.error(f'iroh-relay executable not found: {args.iroh_relay}')

    source = fixture_source(resolve_test(args.worker, TEST))
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / 'fixture.sh').write_text(source)
    with tempfile.NamedTemporaryFile(mode='w', suffix='.sh', prefix='mio42-') as script:
        script.write(source)
        script.flush()
        result = subprocess.run(['bash', script.name, args.case, str(args.worker),
                                 iroh_relay, str(args.output)])
    raise SystemExit(result.returncode)


if __name__ == '__main__':
    main()
