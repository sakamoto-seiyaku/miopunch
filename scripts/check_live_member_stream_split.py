#!/usr/bin/env python3
"""Check physical split of an already-open Native terminal and TCP forward.

Run in a disposable user/network namespace with a nat-lab-test-hooks CLI pin.
"""
import argparse
from contextlib import ExitStack
import ipaddress
import json
import os
from pathlib import Path
import re
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

from check_member_stream_paths import (
    BACKUP, DIRECT, LINKS, allow_direct, command, direct_link, identity, nft_counters,
    paired_status, paths, prepare_relay, process, read_marker, record, send, setup_nodes,
    stream_number, topology, trace_positions, wait_direct,
)
from check_member_stream_warmup import FLOW, THIRD, TRACE


QNT = re.compile(r"QNT_PATH source=(\w+) stable=Some\((\d+)\) path=(\d+) target=(\S+) cid=([a-f0-9]+)")


class Echo(socketserver.StreamRequestHandler):
    def handle(self):
        self.server.accepted.append(self.client_address)
        for line in self.rfile:
            self.server.received.append(line.decode().strip())
            self.wfile.write(line)


def counts(namespace):
    return {side: {rule["expr"][0]["match"]["right"]: rule["expr"][2]["counter"]["packets"]
                   for entry in payload["nftables"] if (rule := entry.get("rule"))}
            for side, payload in nft_counters(namespace).items()}


def wait_for(predicate, seconds, purpose):
    deadline = time.monotonic() + seconds
    while True:
        if result := predicate():
            return result
        assert time.monotonic() < deadline, purpose
        time.sleep(.025)


def run(output, cli, relay, case):
    output.mkdir()
    os.environ["MIOPUNCH_TRACE_STREAM_PATHS"] = "1"
    if case == "replacement":
        os.environ["MIOPUNCH_TRACE_PATH_RTT"] = "1"
    os.environ.setdefault("TOKIO_WORKER_THREADS", "2")
    with tempfile.TemporaryDirectory(prefix="mio246-") as private, ExitStack() as stack:
        ns = stack.enter_context(process(["unshare", "-n", "sleep", "1800"]))
        if case in ("opened", "replacement"):
            LINKS[THIRD] = "10.94.0."
        topology(ns.pid)
        allow_direct(ns.pid, "neither")
        for namespace in (None, ns.pid):
            command("nft", "add", "chain", "inet", "warm", "arrival", "{", "type", "filter",
                    "hook", "input", "priority", "0", ";", "}", namespace=namespace)
            for link in LINKS:
                command("tc", "qdisc", "add", "dev", link, "root", "handle",
                        "1:", "prio", "bands", "3", namespace=namespace)
                for band in range(1, 4):
                    command("tc", "qdisc", "add", "dev", link, "parent", f"1:{band}",
                            "handle", f"{band}0:", "netem", "delay", "4ms", namespace=namespace)
                command("tc", "filter", "add", "dev", link, "parent", "1:", "protocol", "ip", "prio",
                        "1", "u32", "match", "ip", "protocol", "17", "0xff", "flowid", "1:1",
                        namespace=namespace)
        url = prepare_relay(output, stack, relay)
        nodes, phone, provider, attachment, workspace, directory = setup_nodes(
            output, Path(private), ns.pid, url, cli, DIRECT,
            path_preference="PreferRelay" if case.startswith("prefer-relay") else None)
        for node in nodes:
            stack.callback(node.close)
        reports = {}

        def terminal_status(label):
            return paired_status(output, phone, provider, label)

        terminal_ids = {side: identity(op) for side, op in terminal_status("original").items()}

        def trace(transport, offsets, expected, label):
            allowed = {expected} if isinstance(expected, str) else expected
            observed = {}
            for side, row in transport.items():
                stable, stream = row["connection"], stream_number(row["stream"])
                assert stable == terminal_ids[side][2], (label, side, row)
                bindings = {int(path["id"]): path for path in row["paths"]}
                raw = (output / f"{side}.stderr").read_bytes()[offsets[side]:].decode(errors="replace")
                observed[side] = {"connection": stable, "stream": stream}
                for direction in ("tx", "rx"):
                    frames = [(int(m[4]), int(m[5]), int(m[6])) for m in TRACE.finditer(raw)
                              if m[1] == direction and int(m[2]) == stable and int(m[3]) == stream
                              and int(m[6]) > 0]
                    seen = set()
                    for path, _, _ in frames:
                        binding = bindings[path]
                        if link := direct_link(binding):
                            assert binding["local"].startswith(f"Ip(Some({LINKS[link]}"), binding
                            seen.add(link)
                        else:
                            assert "Relay" in binding["remote"], binding
                            seen.add("relay")
                    assert len(seen) == 1 and seen <= allowed, (label, side, direction, stream, seen, allowed)
                    observed[side][direction] = {
                        "link": next(iter(seen)), "path_ids": sorted({path for path, _, _ in frames}),
                        "first_offset": min(offset for _, offset, _ in frames),
                        "last_offset": max(offset + size for _, offset, size in frames),
                    }
            for source, dest in (("phone", "provider"), ("provider", "phone")):
                tx, rx = observed[source]["tx"], observed[dest]["rx"]
                assert tx["link"] == rx["link"], (label, source, dest, tx, rx)
                assert max(tx["first_offset"], rx["first_offset"]) < min(tx["last_offset"], rx["last_offset"])
            reports[label] = observed
            record(output, "witness", label=label, sends=observed)
            return observed

        def probes(link, offsets):
            """Attribute actual QNT encoding, even for packets blocked by the gate."""
            evidence = []
            for side, offset in offsets.items():
                raw = (output / f"{side}.stderr").read_bytes()[offset:].decode(errors="replace")
                for source, stable, path, target, cid in QNT.findall(raw):
                    host, _ = target.rsplit(":", 1)
                    ip = ipaddress.ip_address(host.strip("[]"))
                    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
                        ip = ip.ipv4_mapped
                    if str(ip).startswith(LINKS[link]):
                        evidence.append(dict(side=side, source=source, stable=int(stable),
                                             path=int(path), target=target, cid=cid,
                                             original=int(stable) == terminal_ids[side][2]))
            return evidence

        terminal_tokens = []

        def terminal_round(label, link):
            offset = trace_positions(output)
            marker = "SPLIT_" + label
            terminal_tokens.append(marker)
            send(phone, attachment, f"printf '%s\\n' $$ > shell-after; printf '%s\\n' {marker} >> split; "
                 f"printf SPLIT_; printf '{label}\\n'\n")
            read_marker(phone, attachment, marker)
            observed = terminal_status(label)
            assert {side: identity(op) for side, op in observed.items()} == terminal_ids
            trace({side: op["transport"] for side, op in observed.items()}, offset, link, label)

        def gate(open_links):
            for namespace in (None, ns.pid):
                command("nft", "flush", "chain", "inet", "warm", "out", namespace=namespace)
                for link in LINKS:
                    rule = ["nft", "add", "rule", "inet", "warm", "out", "oifname", link,
                            "meta", "l4proto", "udp", "counter"]
                    command(*rule, *(["drop"] if link not in open_links else []), namespace=namespace)

        def delay(link, milliseconds):
            for namespace in (None, ns.pid):
                command("tc", "qdisc", "change", "dev", link, "parent", "1:1", "handle",
                        "10:", "netem", "delay", f"{milliseconds}ms", namespace=namespace)

        def hold_udp(link, milliseconds):
            delay(link, milliseconds)
            for namespace in (None, ns.pid):
                command("nft", "flush", "chain", "inet", "warm", "arrival", namespace=namespace)
                command("nft", "add", "rule", "inet", "warm", "arrival", "iifname", link,
                        "meta", "l4proto", "udp", "counter", namespace=namespace)

        def release_udp(link, milliseconds=4):
            def captured():
                for namespace in (None, ns.pid):
                    raw = command("nft", "-j", "list", "chain", "inet", "warm", "arrival",
                                  namespace=namespace)
                    if any(expr.get("counter", {}).get("packets", 0) > 0
                           for row in json.loads(raw)["nftables"] if "rule" in row
                           for expr in row["rule"]["expr"]):
                        return True

            wait_for(captured, 5, f"real first UDP datagram arrived over {link}")
            delay(link, milliseconds)

        def qualify(links, condition, stable_for=0, maintain=False):
            since = {}
            qualified = {}
            next_ping = 0
            ping_baseline = {}
            ping_progress = {}

            def measure():
                nonlocal next_ping
                status = terminal_status("qualify")
                fresh = {
                    side: {direct_link(path): path for path in paths(op) if direct_link(path) in links
                           and path["last_ack_age_ms"] is not None and path["last_ack_age_ms"] < 2000}
                    for side, op in status.items()}
                rtts = {side: {link: path["rtt_us"] for link, path in row.items()}
                        for side, row in fresh.items()}
                now = time.monotonic()
                both_have_fresh_paths = all(set(row) == links for row in rtts.values())
                if maintain and both_have_fresh_paths and now >= next_ping:
                    next_ping = now + .125
                    for node in (phone, provider):
                        side = node.label
                        transport = status[side]["transport"]
                        stable = terminal_ids[side][2]
                        assert transport["connection"] == stable
                        ids = [int(fresh[side][link]["id"]) for link in sorted(links)]
                        response = node.call("test_ping_member_paths", peer=transport["peer"],
                                             stable=stable, paths=ids)
                        assert response["connection"] == stable and response["paths"] == ids
                        sent = response["ping_tx_before"]
                        if side not in ping_baseline or ping_baseline[side][0] != ids:
                            ping_baseline[side] = (ids, sent)
                        ping_progress[side] = min(after - before for before, after in zip(
                            ping_baseline[side][1], sent))
                        record(output, "matched_path_ping", side=side, links=sorted(links), **response)
                maintenance_sent = (not maintain or
                                    (set(ping_progress) == set(rtts)
                                     and min(ping_progress.values()) >= 2))
                if not maintenance_sent:
                    return None
                # Each peer evaluates its own sending direction. Hold each
                # candidate for the existing one-second reevaluation interval;
                # the two independently sampled intervals need not overlap.
                for side, row in rtts.items():
                    if set(row) == links and condition(row):
                        if now - since.setdefault(side, now) >= stable_for:
                            qualified[side] = row
                    else:
                        since.pop(side, None)
                if set(qualified) == set(rtts) and both_have_fresh_paths:
                    return qualified

            return wait_for(measure, 25, f"qualified and measured {links}")

        same_quality = lambda row: max(row.values()) - min(row.values()) < 5000
        prefer_relay = case.startswith("prefer-relay")
        original_link = "relay" if case == "from-relay" or prefer_relay else DIRECT
        if case != "from-relay":
            gate({DIRECT})
            if prefer_relay:
                qualify({DIRECT}, lambda row: True)
            else:
                wait_direct(output, phone, provider, DIRECT)
        # Discard the first contact's QNT work before measuring the concurrency-triggered round.
        time.sleep(8)
        terminal_round("terminal_before", original_link)

        if case == "prefer-relay-return":
            # The relay uses TCP on B's interface. Drop just the phone's
            # relay circuit; leave either UDP direct binding untouched.
            port = url.strip("/").rsplit(":", 1)[1]
            for chain, hook, side, field in (("relay_tx", "output", "oifname", "dport"),
                                             ("relay_rx", "input", "iifname", "sport")):
                command("nft", "add", "chain", "inet", "warm", chain, "{", "type", "filter",
                        "hook", hook, "priority", "-5", ";", "}", namespace=ns.pid)
                command("nft", "add", "rule", "inet", "warm", chain, side, BACKUP,
                        "tcp", field, port, "drop", namespace=ns.pid)
            send(phone, attachment, "printf 'WARM_'; printf 'DIRECT\\n'\n")
            read_marker(phone, attachment, "WARM_DIRECT")
            wait_direct(output, phone, provider, DIRECT)
            original_link = DIRECT
        if original_link == DIRECT:
            # Use the original terminal to settle A's RTT estimate before
            # comparing its steady state with a newly validated carrier.
            for index in range(12):
                terminal_round(f"warm_original_{index}", original_link)
        before_probing = trace_positions(output)
        if case != "failed":
            # Delay the first actual validation datagram, rather than losing
            # the full permitted round and depending on a second probe.
            hold_udp(BACKUP, 1200)
        if case != "from-relay":
            gate({DIRECT} if case == "failed" else {DIRECT, BACKUP})

        server = stack.enter_context(socketserver.ThreadingTCPServer(("127.0.0.1", 0), Echo))
        server.accepted = []
        server.received = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        target = f"127.0.0.1:{server.server_address[1]}"
        provider.call("forward_enable", protocol="tcp", targets=[target])
        forward = phone.call("forward_start", address=provider.relay_address(tuple(LINKS)),
                             protocol="tcp", target=target, bind="127.0.0.1:0")
        client = stack.enter_context(process(
            ["nsenter", "-t", str(ns.pid), "-n", "--", sys.executable, "-c", FLOW, forward["listen"]],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))
        flow_ids = None
        tokens = []

        def forward_round(label, link):
            nonlocal flow_ids
            offset = trace_positions(output)
            tokens.append(label)
            client.stdin.write(label + "\n")
            client.stdin.flush()
            assert client.stdout.readline() == label + "\n", label
            live = {node.label: node.call("forward_status")["flows"] for node in (phone, provider)}
            assert all(len(rows) == 1 for rows in live.values()), live
            flows = {side: rows[0] for side, rows in live.items()}
            current = {side: (flow["id"], flow["transport"]["stream"], flow["transport"]["connection"])
                       for side, flow in flows.items()}
            if flow_ids is None:
                flow_ids = current
            assert current == flow_ids, (current, flow_ids)
            return trace({side: flow["transport"] for side, flow in flows.items()}, offset, link, label)

        def await_split(label, link):
            attempt = 0

            def delivered_on_new_path():
                nonlocal attempt
                attempt += 1
                observed = forward_round(f"{label}_{attempt}", {DIRECT, link})
                if all(row["tx"]["link"] == link for row in observed.values()):
                    reports[label] = observed
                    return True

            # Do not equate ACK publication with routing. Each sender can
            # apply the decision on its next existing reevaluation, so keep
            # checking actual delivery on one live TCP socket and both IDs.
            wait_for(delivered_on_new_path, 2, f"both original TCP senders actually use {link}")

        forward_round("forward_started", original_link)
        if case == "from-relay":
            terminal_round("terminal_on_relay", original_link)
            gate({DIRECT, BACKUP})
            wait_direct(output, phone, provider, DIRECT)
            original_link = DIRECT

        # Both original objects independently deliver before B has a fresh ACK.
        forward_round("forward_during_validation", original_link)
        terminal_round("terminal_during_validation", original_link)
        wait_for(lambda: any(probe["original"] for probe in probes(BACKUP, before_probing))
                 and any(row[BACKUP] for row in counts(ns.pid).values()), 3,
                 "original connection encoded and sent a B probe")
        before_b = counts(ns.pid)
        if THIRD in LINKS:
            assert not any(probe["original"] for probe in probes(THIRD, before_probing))
        assert all(path["last_ack_age_ms"] is None
                   for op in terminal_status("before_B_ack").values()
                   for path in paths(op) if direct_link(path) == BACKUP)
        slower = lambda row: row[BACKUP] - row[DIRECT] >= 40000
        if case == "failed":
            time.sleep(5.25)
            assert all(path["last_ack_age_ms"] is None
                       for op in terminal_status("failed_B").values()
                       for path in paths(op) if direct_link(path) == BACKUP)
            rtts = None
        else:
            release_udp(BACKUP, 50 if case in ("slow", "single-left") else 4)
            if case in ("slow", "single-left"):
                rtts = qualify({DIRECT, BACKUP}, slower)
            elif case == "prefer-relay":
                rtts = qualify({DIRECT, BACKUP}, lambda row: True)
            else:
                rtts = qualify({DIRECT, BACKUP}, same_quality, stable_for=1)
            if case == "single-left":
                # Let B validate while it is ineligible for a split. Release
                # TCP before the now-equal B can be considered for allocation.
                client.stdin.close()
                assert client.wait(timeout=3) == 0
                wait_for(lambda: all(not node.call("forward_status")["flows"] for node in (phone, provider)),
                         5, "TCP business released before two paths are comparable")
                delay(BACKUP, 4)
                reports["slow_B_before_TCP_release_us"] = rtts
                rtts = qualify({DIRECT, BACKUP}, same_quality, stable_for=1)
        expected = BACKUP if case in ("opened", "from-relay", "replacement", "prefer-relay-return") else original_link
        if case == "replacement":
            await_split("same_forward_after_validation", expected)
        elif case != "single-left":
            forward_round("same_forward_after_validation", expected)
        terminal_round("same_terminal_after_validation", original_link)
        if THIRD in LINKS:
            unrelated = probes(THIRD, before_probing)
            assert not any(probe["original"] for probe in unrelated), unrelated
            reports["C_while_A_and_B_ready"] = unrelated

        if case == "replacement":
            # A and B have already carried distinct live streams. Cut B but
            # leave its TCP relay untouched, and observe a new C probe while A
            # is carrying both original businesses.
            replacement_probing = trace_positions(output)
            hold_udp(THIRD, 2500)
            gate({DIRECT, THIRD})
            record(output, "old_split_path_B_cut", trace_offsets=replacement_probing)
            priming = "forward_recovers_from_B_loss"
            tokens.append(priming)
            client.stdin.write(priming + "\n")
            client.stdin.flush()
            assert client.stdout.readline() == priming + "\n"
            forward_round("same_forward_on_A_while_C_validates", DIRECT)
            terminal_round("same_terminal_on_A_while_C_validates", DIRECT)
            reports["original_C_probes_after_loss"] = wait_for(
                lambda: [probe for probe in probes(THIRD, replacement_probing) if probe["original"]],
                5, "original connection encoded a C probe after loss of B")
            assert all(path["last_ack_age_ms"] is None
                       for op in terminal_status("before_C_ack").values()
                       for path in paths(op) if direct_link(path) == THIRD)
            release_udp(THIRD)
            reports["replacement_rtts_us"] = qualify(
                {DIRECT, THIRD}, same_quality, stable_for=1, maintain=True)
            await_split("same_forward_on_C_after_B_loss", THIRD)
            terminal_round("same_terminal_still_on_A_after_B_loss", DIRECT)

        if case == "prefer-relay-return":
            for chain in ("relay_tx", "relay_rx"):
                command("nft", "flush", "chain", "inet", "warm", chain, namespace=ns.pid)
            wait_for(lambda: all(any(path["selected"] and "Relay" in path["remote"]
                                     and path["last_ack_age_ms"] is not None for path in paths(op))
                                 for op in terminal_status("restored_relay").values()),
                     20, "healthy relay selected again on the original connection")
            forward_round("same_forward_on_restored_relay", "relay")
            terminal_round("same_terminal_on_restored_relay", "relay")

        assert server.received == tokens and len(server.accepted) == 1, server.received
        shell_dir = directory / workspace
        assert (shell_dir / "split").read_text().splitlines() == terminal_tokens
        assert (shell_dir / "shell-after").read_bytes() == (shell_dir / "shell-before").read_bytes()
        if not client.stdin.closed:
            client.stdin.close()
            assert client.wait(timeout=3) == 0
        phone.call("forward_stop", task=forward["id"])
        phone.call("terminal_detach", attachment=attachment)
        phone.call("terminal_end", address=provider.relay_address(), workspace=workspace)
        (output / "result.json").write_text(json.dumps(
            dict(case=case, sends=reports, rtts_us=rtts, probe_counters=before_b,
                 terminal_ids=terminal_ids, tcp_ids=flow_ids,
                 independent_tcp=server.received, independent_shell=terminal_tokens), indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--relay", type=Path, required=True)
    parser.add_argument("--case", default="opened", choices=(
        "opened", "from-relay", "replacement", "prefer-relay", "prefer-relay-return",
        "slow", "failed", "single-left"))
    options = parser.parse_args()
    run(options.output, options.cli.resolve(), options.relay.resolve(), options.case)
