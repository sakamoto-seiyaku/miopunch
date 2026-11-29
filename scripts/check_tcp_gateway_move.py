#!/usr/bin/env python3
"""Two real gateway namespaces, one unchanged listener and long NAT-PMP leases.

Run an already built tcp_portmap test executable inside a disposable user/network
namespace: unshare -Urnm python3 scripts/check_tcp_gateway_move.py --worker ...
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--worker', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    worker = args.worker.resolve()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    private = Path(tempfile.mkdtemp(prefix='miocube-gateway-move-'))
    names = {role: f'mgm-{os.getpid()}-{role}' for role in ('lan', 'node', 'a', 'b', 'remote')}
    jobs, streams = [], []
    root = Path(__file__).resolve().parents[1]

    def run(*command):
        result = subprocess.run(command, text=True, capture_output=True)
        if result.returncode:
            raise RuntimeError(f'{command}: {result.stderr.strip()}')
        return result.stdout

    def ns(role, *command):
        return run('ip', 'netns', 'exec', names[role], *command)

    def spawn(role, command, filename):
        stream = (output / filename).open('w')
        streams.append(stream)
        process = subprocess.Popen(['ip', 'netns', 'exec', names[role], *map(str, command)],
                                   stdout=stream, stderr=subprocess.STDOUT)
        jobs.append(process)
        return process

    def test(role, host):
        return spawn(host, ['env', f'MIO41_ROLE={role}', f'MIO41_DIRECTORY={private}',
                           'MIO41_CASE=gateway-move', worker, '--exact', 'gateway_node_worker', '--nocapture'], f'{role}.log')

    def wait_file(filename, process):
        deadline = time.monotonic() + 15
        while not (private / filename).exists():
            if process.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f'{filename}: worker exit={process.poll()}')
            time.sleep(.025)

    def pair(left, left_if, right, right_if):
        run('ip', 'link', 'add', 'gm-left', 'type', 'veth', 'peer', 'name', 'gm-right')
        for link, host, interface in [('gm-left', left, left_if), ('gm-right', right, right_if)]:
            run('ip', 'link', 'set', link, 'netns', names[host])
            run('ip', '-n', names[host], 'link', 'set', link, 'name', interface)
            run('ip', '-n', names[host], 'link', 'set', 'dev', interface, 'up')

    try:
        run('mount', '--make-rprivate', '/')
        run('mount', '-t', 'tmpfs', 'tmpfs', '/run')
        Path('/run/netns').mkdir(exist_ok=True)
        for name in names.values():
            run('ip', 'netns', 'add', name)
            run('ip', '-n', name, 'link', 'set', 'lo', 'up')
            run('ip', 'netns', 'exec', name, 'sysctl', '-qw', 'net.ipv6.conf.all.disable_ipv6=1')
        ns('lan', 'ip', 'link', 'add', 'br0', 'type', 'bridge')
        ns('lan', 'ip', 'link', 'set', 'br0', 'up')
        for role, interface in [('node', 'eth0'), ('a', 'lan0'), ('b', 'lan0')]:
            pair('lan', role, role, interface)
            ns('lan', 'ip', 'link', 'set', 'dev', role, 'master', 'br0')
        for role, address in [('node', '10.41.0.2/24'), ('a', '10.41.0.1/24'), ('b', '10.41.0.3/24')]:
            ns(role, 'ip', 'addr', 'add', address, 'dev', 'eth0' if role == 'node' else 'lan0')
        for role, subnet, remote_if in [('a', '41', 'eth0'), ('b', '42', 'eth1')]:
            pair(role, 'wan0', 'remote', remote_if)
            ns(role, 'ip', 'addr', 'add', f'100.64.{subnet}.1/24', 'dev', 'wan0')
            ns('remote', 'ip', 'addr', 'add', f'100.64.{subnet}.2/24', 'dev', remote_if)
            ns(role, 'sysctl', '-qw', 'net.ipv4.ip_forward=1')
            ns(role, 'iptables', '-P', 'FORWARD', 'DROP')
            ns(role, 'iptables', '-A', 'FORWARD', '-i', 'lan0', '-o', 'wan0', '-j', 'ACCEPT')
            ns(role, 'iptables', '-A', 'FORWARD', '-m', 'conntrack', '--ctstate', 'ESTABLISHED,RELATED', '-j', 'ACCEPT')
            ns(role, 'iptables', '-t', 'nat', '-A', 'POSTROUTING', '-o', 'wan0', '-j', 'MASQUERADE')
            # A foreign owner's mapping must survive both network change and close.
            ns(role, 'iptables', '-t', 'nat', '-A', 'PREROUTING', '-i', 'wan0', '-p', 'tcp',
               '--dport', '49041', '-j', 'DNAT', '--to-destination', '10.41.0.4:49041')
        ns('node', 'ip', 'route', 'add', 'default', 'via', '10.41.0.1')
        # Keep the existing TCP stream's route while the default mapping gateway moves.
        ns('node', 'ip', 'route', 'add', '100.64.41.2/32', 'via', '10.41.0.1')
        assert test('prepare', 'remote').wait(timeout=25) == 0
        for role, address, public in [('a', '10.41.0.1', '100.64.41.1'), ('b', '10.41.0.3', '100.64.42.1')]:
            directory = private / role
            directory.mkdir()
            spawn(role, ['python3', root / 'scripts/tcp_portmap_lab.py', 'gateway', directory,
                         address, public, '7200'], f'gateway-{role}.log')
        time.sleep(.1)
        server = test('serve', 'node')
        wait_file('mapped', server)
        client = test('connect', 'remote')
        wait_file('data-ready', server)
        before = json.loads(ns('node', 'ip', '-j', 'addr'))
        (output / 'node-addresses-before.json').write_text(json.dumps(before, indent=2))
        started = time.monotonic()
        ns('node', 'ip', 'route', 'replace', 'default', 'via', '10.41.0.3')
        wait_file('changed', server)
        elapsed = time.monotonic() - started
        after = json.loads(ns('node', 'ip', '-j', 'addr'))
        (output / 'node-addresses-after.json').write_text(json.dumps(after, indent=2))
        assert before == after, 'gateway-only change must preserve all node interface addresses'
        assert client.wait(timeout=15) == 0, 'original member stream must still work'
        assert test('unreachable', 'remote').wait(timeout=8) == 0, 'old external route must be withdrawn'
        assert test('reconnect', 'remote').wait(timeout=12) == 0, 'new mapping must admit real member data'
        assert server.wait(timeout=12) == 0
        events = {}
        for role in ('a', 'b'):
            deadline = time.monotonic() + 2
            while True:
                events[role] = [json.loads(line) for line in (private / role / 'gateway.jsonl').read_text().splitlines()]
                if any(event.get('released') == ['10.41.0.2', 41041, 'tcp'] for event in events[role]):
                    break
                assert time.monotonic() < deadline, f'owned mapping at {role} not released'
                time.sleep(.025)
            assert any(event.get('protocol') == 'tcp' and event.get('internal_port') == 41041
                       and event.get('external_port') == 41041 and event.get('granted_lifetime') == 7200
                       for event in events[role]), f'gateway {role} must grant the same port and long lease'
            rules = ns(role, 'iptables-save')
            (output / f'gateway-{role}-rules.txt').write_text(rules)
            assert '--dport 49041' in rules and '--dport 41041' not in rules
        report = dict(passed=True, gateway_change_ms=round(elapsed * 1000),
                      unchanged_interface_addresses=True, unchanged_listener_port=41041,
                      granted_lifetime_seconds=7200, original_stream_continues=True,
                      old_candidate_unavailable=True, new_mapping_authenticated=True, events=events)
        (output / 'result.json').write_text(json.dumps(report, indent=2) + '\n')
        print(f'PASS real gateway A -> B, same listener and port, 7200s leases, unchanged interfaces; {output}')
    finally:
        for process in jobs:
            if process.poll() is None:
                process.terminate()
        for process in jobs:
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        for stream in streams:
            stream.close()
        for role in ('a', 'b'):
            source = private / role / 'gateway.jsonl'
            if source.exists():
                shutil.copyfile(source, output / f'gateway-{role}.jsonl')
        for name in reversed(list(names.values())):
            subprocess.run(['ip', 'netns', 'del', name], capture_output=True)
        shutil.rmtree(private)


if __name__ == '__main__':
    main()
