#!/usr/bin/env python3
"""Run native member streams in the retained two-gateway NAT lab.

Invoke in a disposable mount/user/network namespace with an empty /run/netns.
Pass an already built test executable containing the selected case's worker
and a new evidence directory.
"""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import subprocess
import time

from libtest_worker import resolve_test


TOPOLOGY = Path(__file__).with_name("member_fusion_topology.sh")
TEST = "enhanced_udp_through_translated_members"
RESTRICTED_TEST = "restricted_contact_delivers_the_first_native_reply_through_enhanced_udp"
WAN = "100.64.27.1"
PUBLIC = ("100.64.27.2", "100.64.27.6")
PRIVATE = ("10.27.1.2", "10.27.2.2")
PRIMARY = (42027, 43027)
OBSERVERS = (46761, 46762)
RANDOM_PROFILES = ((42040, 42080), (43028, 43030))


def run(*args):
    return subprocess.run(args, check=True, text=True, stdout=subprocess.PIPE).stdout


def topology(names):
    run("bash", str(TOPOLOGY), *names)


def rules(names, case, visitor, primary=PRIMARY):
    wan, *gateways, _, _ = names
    nat3 = case == "nat3-auto"
    random = case.startswith("random")
    blocked = case.endswith("blocked") or case == "random-cancel"
    # For this role table the random phase always has B sending to A's listeners.
    sender = 1 if random else 1 - visitor
    receiver = 1 - sender
    for side, gateway in enumerate(gateways):
        def iptables(*args):
            return run("ip", "netns", "exec", gateway, "iptables", *args)

        iptables("-t", "raw", "-A", "PREROUTING", "-i", "wan0", "-p", "udp",
                 "-m", "ttl", "--ttl-lt", "8", "-j", "DROP")
        if nat3:
            # Cone NAT3 (EIM + APDF): keep the topology's strict
            # FORWARD DROP + conntrack ESTABLISHED,RELATED filter with no
            # unconditional WAN->LAN UDP ACCEPT, and preserve the mapped port
            # across STUN observers and the peer.
            iptables("-t", "nat", "-I", "POSTROUTING", "1", "-o", "wan0", "-p", "udp",
                     "-s", PRIVATE[side], "--sport", str(primary[side]),
                     "-j", "SNAT", "--to-source", f"{PUBLIC[side]}:{primary[side]}")
            iptables("-t", "nat", "-I", "PREROUTING", "1", "-i", "wan0", "-p", "udp",
                     "-d", PUBLIC[side], "--dport", str(primary[side]),
                     "-j", "DNAT", "--to-destination", f"{PRIVATE[side]}:{primary[side]}")
            continue
        iptables("-I", "FORWARD", "1", "-i", "wan0", "-o", "lan0", "-p", "udp",
                 "-d", PRIVATE[side], "-j", "ACCEPT")
        iptables("-t", "nat", "-A", "PREROUTING", "-i", "wan0", "-p", "udp",
                 "-d", PUBLIC[side], "-j", "DNAT", "--to-destination", PRIVATE[side])
        iptables("-t", "nat", "-I", "POSTROUTING", "1", "-o", "wan0", "-p", "udp",
                 "-s", PRIVATE[side], "-j", "SNAT", "--to-source", PUBLIC[side])
        if random:
            for destination, mapped in zip(OBSERVERS, RANDOM_PROFILES[side]):
                iptables("-t", "nat", "-I", "POSTROUTING", "1", "-o", "wan0", "-p", "udp",
                         "-s", PRIVATE[side], "--sport", str(PRIMARY[side]), "-d", WAN,
                         "--dport", str(destination), "-j", "SNAT",
                         "--to-source", f"{PUBLIC[side]}:{mapped}")
        elif side == sender or case == "fixed-auto":
            # Preserve the real reply tuple through conntrack, with a peer-only port shift
            # on the sender. Either end can win the first automatic round.
            iptables("-t", "nat", "-I", "POSTROUTING", "1", "-o", "wan0", "-p", "udp",
                         "-s", PRIVATE[side], "--sport", str(primary[side]), "-d", PUBLIC[1 - side],
                         "-j", "SNAT", "--to-source", f"{PUBLIC[side]}:{primary[side] + 10}")

    def wan_rule(side, *args):
        return run("ip", "netns", "exec", wan, "iptables", "-A", "FORWARD", "-p", "udp",
                   "-s", PUBLIC[side], "-d", PUBLIC[1 - side], *args)

    if case.startswith("restricted-"):
        # The lab permits regular peer QUIC only after seeing the separate
        # traversal protocol in that direction. This leaves both STUN and the
        # WAN relay carrying the admitted outer links reachable.
        for side in (0, 1):
            if not blocked:
                marker = ("-m", "recent", "--name", f"m155-{side}")
                wan_rule(side, "-m", "string", "--algo", "bm", "--from", "28", "--to", "39",
                         "--hex-string", "|004d494f50554e43483633|", *marker, "--set", "-j", "ACCEPT")
                wan_rule(side, *marker, "--rcheck", "-j", "ACCEPT")
            wan_rule(side, "-j", "DROP")
    elif case == "validation-blocked":
        # Allow the 76-byte authenticated UDP message (104 including UDP/IPv4).
        # The same one-way fault then blocks padded QUIC validation on the return.
        wan_rule(receiver, "-m", "length", "!", "--length", "104", "-j", "DROP")
    elif blocked:
        wan_rule(receiver, "-j", "DROP")
    if random:
        for port in (PRIMARY[receiver], *RANDOM_PROFILES[receiver]):
            wan_rule(sender, "--dport", str(port), "-j", "DROP")
    for side in (0, 1):
        wan_rule(side, "-j", "ACCEPT")


def worker(stack, names, binary, test_name, directory, case, visitor, role):
    index = {"setup": 0, "a": 3, "b": 4}[role]
    # nat3-auto exercises the same automatic UDP traversal + business verification worker
    # under Cone NAT3 (EIM + APDF) gateway rules instead of a +10 symmetric port shift.
    worker_case = "fixed-auto" if case == "nat3-auto" else case
    log = stack.enter_context((directory / f"{role}.log").open("w"))
    process = subprocess.Popen(
        ["ip", "netns", "exec", names[index], "env", f"MIO150_WORKER={role}",
         f"MIO150_ROOT={directory / 'members'}", f"MIO150_CASE={worker_case}",
         f"MIO150_VISITOR={'ab'[visitor]}", str(binary), test_name, "--exact", "--ignored", "--nocapture"],
        stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, process)
    return process


def assert_apdf_forward(forward_stats):
    """Verify Cone NAT3 gateways only admit WAN->LAN packets through conntrack."""
    lines = forward_stats.splitlines()
    assert lines and "Chain FORWARD (policy DROP" in lines[0], forward_stats
    wan_to_lan_accept = []
    for line in lines[2:]:
        fields = line.split()
        if len(fields) >= 7 and fields[0].isdigit() and fields[2] == "ACCEPT" and fields[5] == "wan0" and fields[6] == "lan0":
            assert "ctstate" in line and "ESTABLISHED" in line, forward_stats
            wan_to_lan_accept.append(int(fields[0]))
    assert wan_to_lan_accept and any(packets > 0 for packets in wan_to_lan_accept), forward_stats


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def read_result(log):
    lines = [line[len("MIO150 RESULT "):] for line in log.read_text().splitlines()
             if line.startswith("MIO150 RESULT ")]
    assert len(lines) == 1, log
    return json.loads(lines[0])


def restricted_stream_results(directory, visitor, success):
    """Check admission identity, original connection and first business stream."""
    ends = []
    for role, side in zip("ab", range(2)):
        log = (directory / f"{role}.log").read_text().splitlines()
        events = [json.loads(line) for line in log if line.startswith('{"attemptId":')]
        admission, = [event for event in events if event["phase"] == "member-admission"
                      and event["result"] == "succeeded"]
        route_dials = [event for event in events if event["phase"] == "route-dial"
                       and event["result"] == "started"]
        if side == visitor:
            dial, = route_dials
            (hint,) = dial["detail"]["input"]["routeHints"]
            assert hint["kind"] == "custom"
            # MemberSignaling is the only contact installed on the inner dial.
            assert hint["transportId"] == str(int.from_bytes(b"miomem", "big"))
            identity, = [event for event in events if event["phase"] == "quic-identity"]
            assert identity["stableId"] == admission["stableId"]
            reply, = [line for line in log if line.startswith("MIO155 FIRST_REPLY ")]
            assert f"success={str(success).lower()}" in reply
            elapsed = int(reply.rsplit("=", 1)[1])
        else:
            assert not route_dials
            initials, = [line for line in log if line.startswith("MIO155 MEMBER_INITIALS ")]
            assert initials == "MIO155 MEMBER_INITIALS 1"
        label = f"MIO155 {'CONSUMER' if side == visitor else 'PROVIDER'}_ORIGINAL "
        streams = [json.loads(line[len(label):]) for line in log if line.startswith(label)]
        assert len(streams) == int(success)
        if success:
            stream, = streams
            assert stream["connection"] == admission["stableId"]
            ends.append({"side": role, "attempt": admission["attemptId"], "transport": stream})
    if success:
        a, b = ends
        assert a["attempt"] == b["attempt"]
        assert a["transport"]["stream"] == b["transport"]["stream"]
    return ends, elapsed


def restricted_result(directory, case, visitor, trial, stats):
    success = not case.endswith("blocked")
    ends, elapsed = restricted_stream_results(directory, visitor, success)
    if success:
        a, b = ends
        assert a["transport"]["enhanced_udp"]["round"] == b["transport"]["enhanced_udp"]["round"]
        # Each directions' WAN rule saw the separate raw protocol and allowed
        # follow-up QUIC on the learned mapping. A drop alone proves neither.
        for side in (0, 1):
            marker = [line.split() for line in stats.splitlines() if f"name: m155-{side}" in line]
            assert len(marker) == 2 and all(int(rule[0]) > 0 for rule in marker), stats
    else:
        assert any(rule[2] == "DROP" and int(rule[0]) > 0
                   for line in stats.splitlines() if (rule := line.split()) and rule[0].isdigit()), stats
    result = {"case": case, "visit": "ab"[visitor], "trial": trial,
              "success": success, "elapsed_ms": elapsed, "ends": ends}
    (directory / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def cell(binary, test_name, output, case, visitor, trial):
    directory = output / f"{case}-{'ab'[visitor]}-{trial}"
    directory.mkdir()
    names = [f"m150-{role}" for role in ("wan", "na", "nb", "a", "b")]
    try:
        topology(names)
        restricted = case.startswith("restricted-")
        if not restricted:
            rules(names, case, visitor)
        if case == "standby-retry":
            for side in (0, 1):
                run("ip", "netns", "exec", names[0], "iptables", "-I", "FORWARD", "1", "-p", "udp",
                    "-s", PUBLIC[side], "-d", PUBLIC[1-side], "-j", "DROP")
        with ExitStack() as stack:
            setup = worker(stack, names, binary, test_name, directory, case, visitor, "setup")
            ready = directory / "setup.log"
            deadline = time.monotonic() + 35
            while "MIO150 LAB_READY" not in ready.read_text():
                assert setup.poll() is None and time.monotonic() < deadline, ready
                time.sleep(0.05)
            processes = [worker(stack, names, binary, test_name, directory, case, visitor, role) for role in "ba"]
            deadline = time.monotonic() + 72
            if restricted:
                members = directory / "members"
                ports = [members / f"port-{role}" for role in "ab"]
                while any(not port.exists() or not port.stat().st_size for port in ports):
                    assert all(process.poll() is None for process in processes) and time.monotonic() < deadline
                    time.sleep(0.02)
                rules(names, case, visitor, tuple(int(port.read_text()) for port in ports))
                (members / "start").touch()
            if case == "standby-retry":
                while not all((directory / "members" / f"failed-{role}").exists() for role in "ab"):
                    assert all(p.poll() is None for p in processes) and time.monotonic() < deadline, directory
                    time.sleep(0.02)
                dropped = run("ip", "netns", "exec", names[0], "iptables", "-nvxL", "FORWARD")
                assert any(line.split()[2] == "DROP" and int(line.split()[0]) > 0
                           for line in dropped.splitlines() if line.split() and line.split()[0].isdigit())
                for side in (0, 1):
                    run("ip", "netns", "exec", names[0], "iptables", "-D", "FORWARD", "-p", "udp",
                        "-s", PUBLIC[side], "-d", PUBLIC[1-side], "-j", "DROP")
            exits = [process.wait(timeout=max(1, deadline - time.monotonic())) for process in processes]
            assert exits == [0, 0], (directory, exits)
        stats = run("ip", "netns", "exec", names[0], "iptables", "-nvxL", "FORWARD")
        (directory / "wan-forward.txt").write_text(stats)
        gateway_forwards = {}
        for role, name in zip("ab", names[1:3]):
            (directory / f"gateway-{role}.txt").write_text(
                run("ip", "netns", "exec", name, "iptables", "-t", "nat", "-nvxL"))
            forward_stats = run("ip", "netns", "exec", name, "iptables", "-nvxL", "FORWARD")
            gateway_forwards[role] = forward_stats
            (directory / f"gateway-{role}-forward.txt").write_text(forward_stats)
        if restricted:
            return restricted_result(directory, case, visitor, trial, stats)
        a, b = (read_result(directory / f"{role}.log") for role in "ab")
        if case == "standby-retry":
            assert all(a[key] == b[key] for key in ("attempt", "failed", "winner", "stream"))
            assert a["success"] and b["success"] and a["failed"] != a["winner"]
            result = {"case": case, "visit": "ab"[visitor], "trial": trial, "ends": [a,b]}
            (directory / "result.json").write_text(json.dumps(result, indent=2) + "\n")
            return result
        for field in ("round", "attempt", "stream", "mode", "index", "success"):
            assert a[field] == b[field], (field, a, b)
        assert a["frp_role"] != b["frp_role"]
        assert "Sender" in (a["frp_role"], b["frp_role"])
        for side, evidence in enumerate((a, b)):
            assert evidence["visitor"] == (side == visitor)
            assert len(evidence["samples"]) == 2
            assert evidence["probes"] + evidence["responses"] <= evidence["packet_limit"]
            assert evidence["released"] + evidence["retained"] == evidence["listener_bound"]
        if case.endswith("blocked"):
            assert not a["success"] and not b["success"]
            assert a["relay_after"] and b["relay_after"]
            assert any(line.split()[0].isdigit() and int(line.split()[0]) > 0 and
                       line.split()[2] == "DROP" for line in stats.splitlines() if line.strip())
        if case == "validation-blocked":
            assert a["match"] and b["match"] and a["winner"] and b["winner"]
            assert a["ack_ms"] is None and b["ack_ms"] is None
        if case == "nat3-auto":
            assert a["success"] and b["success"]
            assert a["mode"] == 0 and b["mode"] == 0
            for forward_stats in gateway_forwards.values():
                assert_apdf_forward(forward_stats)
            sender = 0 if a["frp_role"] == "Sender" else 1
            receiver = (a, b)[1 - sender]
            expected_remote = f"{PUBLIC[sender]}:{PRIMARY[sender]}"
            assert receiver["match"]["remote"] == expected_remote
            assert receiver["winner"]["remote"] == expected_remote
            assert receiver["winner"]["remote"] in (a, b)[sender]["samples"]
        if case in ("fixed", "fixed-auto"):
            assert a["success"]
            sender = 1 - visitor
            if case == "fixed-auto":
                sender = 0 if a["frp_role"] == "Sender" else 1
            receiver = (a, b)[1 - sender]
            assert receiver["match"]["remote"] == f"{PUBLIC[sender]}:{PRIMARY[sender] + 10}"
            assert receiver["winner"]["remote"] == receiver["match"]["remote"]
            assert receiver["winner"]["remote"] not in (a, b)[sender]["samples"]
        if case in ("nat3-auto", "fixed-auto", "random-auto"):
            assert a["automatic_business_verified"] and b["automatic_business_verified"]
            assert not a["learned"] and not b["learned"]
        if case.startswith("random"):
            assert a["mode"] == 4 and a["listener_attempted"] == 256
            assert a["retained"] == int(a["success"])
        if case == "random-cancel":
            assert not a["success"] and a["relay_after"] and b["relay_after"]
            assert a["released"] == 256
            assert "MIO150 SLOT_REUSED" in (directory / f"{'ab'[visitor]}.log").read_text()
        result = {"case": case, "visit": "ab"[visitor], "trial": trial, "ends": [a, b]}
        (directory / "result.json").write_text(json.dumps(result, indent=2) + "\n")
        return result
    finally:
        for name in names:
            subprocess.run(["ip", "netns", "del", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("evidence", type=Path)
    cases = ("fixed", "fixed-blocked", "validation-blocked", "random", "random-blocked", "random-cancel")
    parser.add_argument("--case", action="append", choices=(*cases, "nat3-auto", "fixed-auto", "random-auto", "standby-retry", "restricted-fixed", "restricted-fixed-blocked"))
    parser.add_argument("--random-trials", type=int, default=2)
    args = parser.parse_args()
    binary = args.test_binary.resolve(strict=True)
    cases = args.case or cases
    assert args.random_trials > 0
    case_tests = {case: RESTRICTED_TEST if case.startswith("restricted-") else TEST for case in cases}
    test_names = {name: resolve_test(binary, name, ignored=True) for name in dict.fromkeys(case_tests.values())}
    output = args.evidence.resolve()
    output.mkdir()
    summary = []
    for case in cases:
        for visitor in (0, 1):
            for trial in range(1, (args.random_trials if case == "random" else 1) + 1):
                result = cell(binary, test_names[case_tests[case]], output, case, visitor, trial)
                summary.append(result)
                (output / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
                success = result["success"] if "success" in result else result["ends"][0]["success"]
                print(f"{case} visitor={result['visit']} trial={trial} success={success}", flush=True)


if __name__ == "__main__":
    main()
