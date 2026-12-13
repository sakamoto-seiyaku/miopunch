#!/usr/bin/env python3
"""Run the original three-UID test and a disposable two-daemon Linux TUN lab."""
import argparse
from contextlib import ExitStack, contextmanager
import ipaddress
import json
import os
from pathlib import Path
import platform
import re
import secrets
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

UID_TEST = "unix_peer_credentials_enforce_vn_permissions"
LAN = "198.18.0.0/24"
TARGET = "198.18.0.10"
PORT = 24002
ROUTE = "lab-lan"
OP, RO = 61001, 61002


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def until(label, probe, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.25)
    raise RuntimeError("timeout: " + label)


def invoke(argv, timeout=30):
    result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    require(result.returncode == 0, f"{argv[0]}: {result.stderr.strip()[:400]}")
    return result.stdout.strip()


def endpoint(role, address):
    """C and D have identical IPs. Echo the actual observed source and site."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp, socket.socket() as tcp:
        udp.bind((address, PORT))
        tcp.bind((address, PORT))
        tcp.listen()
        print("ready", flush=True)
        while True:
            for sock in select.select([udp, tcp], [], [])[0]:
                if sock is udp:
                    body, peer = udp.recvfrom(2048)
                    udp.sendto(role.encode() + b":" + peer[0].encode() + b":" + body, peer)
                else:
                    conn, peer = tcp.accept()
                    with conn:
                        require(conn.recv(64) == b"live", "invalid TCP payload")
                        conn.sendall(peer[0].encode())
                        try:
                            require(not conn.recv(64), "late data after revoke")
                        except ConnectionResetError:
                            pass
                        print("closed", flush=True)


def udp_probe(address):
    family = socket.AF_INET6 if ":" in address else socket.AF_INET
    with socket.socket(family, socket.SOCK_DGRAM) as sock:
        sock.settimeout(1.5)
        body = secrets.token_hex(16).encode()
        sock.connect((address, PORT))
        sock.send(body)
        try:
            reply = sock.recv(2048)
        except socket.timeout:
            print("timeout")
            return
        site, source, echoed = reply.split(b":", 2)
        require(echoed == body, "wrong datagram")
        print(site.decode() + ":" + source.decode())


def long_flow(address):
    with socket.create_connection((address, PORT), timeout=5) as conn:
        conn.sendall(b"live")
        print(conn.recv(64).decode(), flush=True)
        # Keep the consuming end open until the independent LAN observer
        # confirms the provider closed the physical connection.
        sys.stdin.readline()


def read_event(child, expected, timeout=5):
    ready = select.select([child.stdout], [], [], max(0, timeout))[0]
    require(ready and child.stdout.readline().strip() == expected, "missing event: " + expected)


def stop_child(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=8)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
            raise RuntimeError("child did not drain")


@contextmanager
def awake(serial):
    if not serial:
        yield
        return
    adb = ["adb", "-s", serial, "shell"]
    key = "stay_on_while_plugged_in"
    original = invoke([*adb, "settings", "get", "global", key])
    require(original == "null" or original.isdecimal(), "invalid Android power setting")
    try:
        invoke([*adb, "input", "keyevent", "KEYCODE_WAKEUP"])
        invoke([*adb, "svc", "power", "stayon", "true"])
        yield
    finally:
        restore = ["delete", "global", key] if original == "null" else ["put", "global", key, original]
        invoke([*adb, "settings", *restore])


class Lab:
    def __init__(self, args, data, report, stack):
        self.args = args
        self.data = data
        self.report = report
        self.stack = stack
        self.binary = data / "miocube"
        self.daemons = {}
        self.ns = {name: "mc-" + secrets.token_hex(5) + name for name in "abcd"}

    def prefix(self, node):
        return ["ip", "netns", "exec", self.ns[node]]

    def ip(self, node, *args):
        return invoke(["ip", "-n", self.ns[node], *args])

    def pair(self, left, right, dev, first, second):
        self.ip(left, "link", "add", dev, "type", "veth", "peer", "name", dev + "p",
                "netns", self.ns[right])
        for node, name, addr in [(left, dev, first), (right, dev + "p", second)]:
            self.ip(node, "addr", "add", addr + "/24", "dev", name)
            self.ip(node, "link", "set", name, "up")

    def kernel(self, node):
        result = {"links": [link["ifname"] for link in json.loads(self.ip(node, "-j", "link"))]}
        for family in ("-4", "-6"):
            result[family] = {
                "rules": json.loads(self.ip(node, "-j", family, "rule", "show")),
                "owned_routes": [route for route in json.loads(self.ip(node, "-j", family, "route",
                                                                       "show", "table", "all"))
                                 if str(route.get("table")) == "5200" or str(route.get("protocol")) == "242"],
            }
        return result

    def setup(self):
        require(os.geteuid() == 0, "root and independent network namespaces required")
        require(Path("/dev/net/tun").is_char_device(), "missing /dev/net/tun")
        require(Path("/usr/bin/socat").is_file(), "missing /usr/bin/socat")
        for tool in ("ip", "ping", "setpriv"):
            require(shutil.which(tool), f"missing {tool}")
        for kind in ("uid", "gid"):
            mapping = Path(f"/proc/self/{kind}_map").read_text().splitlines()
            ranges = [list(map(int, row.split())) for row in mapping]
            for uid in (OP, RO):
                require(any(start <= uid < start + count for start, _, count in ranges),
                        f"{kind} {uid} not mapped")
        self.data.chmod(0o711)
        shutil.copyfile(self.args.binary, self.binary)
        self.binary.chmod(0o755)
        for node, name in self.ns.items():
            invoke(["ip", "netns", "add", name])
            self.stack.callback(invoke, ["ip", "netns", "del", name])
            self.ip(node, "link", "set", "lo", "up")
        self.pair("a", "b", "uplink", "10.77.0.1", "10.77.0.2")
        self.pair("b", "c", "office", "198.18.0.1", TARGET)
        self.report["before"] = {n: self.kernel(n) for n in "ab"}

    def original(self):
        proc = subprocess.run([*self.prefix("b"), self.args.services_it.resolve(),
                               "--ignored", UID_TEST, "--test-threads=1"],
                              capture_output=True, text=True, timeout=180)
        require(proc.returncode == 0 and re.search(r"\b1 passed; 0 failed;", proc.stdout)
                and UID_TEST in proc.stdout, "original UID integration test failed or not selected")
        self.report[UID_TEST] = "passed"

    def start(self, node):
        path = self.data / (node + ".sock")
        env = {k: v for k, v in os.environ.items()
               if k not in ("DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE", "DBUS_SESSION_BUS_ADDRESS")}
        child = subprocess.Popen([*self.prefix(node), self.binary, "daemon", "--data-dir",
                                  self.data / (node + "-state"), "--socket", path, "--operator-uid", str(OP)],
                                 env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.daemons[node] = child
        self.stack.callback(stop_child, child)

        def listening():
            require(child.poll() is None, node + ": daemon exited")
            return path.is_socket() and path.stat().st_mode & 0o777 == 0o666
        until(node + " public UDS", listening)

    def cli(self, node, *args, uid=0, expected=0):
        argv = self.prefix(node)
        if uid:
            argv += ["setpriv", "--reuid", str(uid), "--regid", str(uid), "--clear-groups"]
        argv += [self.binary, "--socket", self.data / (node + ".sock"), "--json", *args]
        try:
            result = subprocess.run(argv, capture_output=True, text=True, timeout=60)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"{node}: {args[0]} timed out") from None
        # Never retain argv, raw invitations, recovery cards or diagnostic logs.
        require(result.returncode == expected, f"{node}: {args[0]} UID {uid}: exit {result.returncode}, expected {expected}")
        if expected == 0:
            return json.loads(result.stdout)

    def vn(self, node):
        return self.cli(node, "route", "status")["network_status"]

    def route(self, node, approval=None, installed=False):
        for route in self.vn(node)["routes"]:
            if route["route_id"] == ROUTE and (not installed or route["installed"] and route["active_provider"]):
                if not approval or any(offer["approval"] == approval for offer in route["offers"]):
                    return route
        return None

    def join(self):
        for node in "ab":
            self.start(node)
        self.cli("a", "init", "--alias", "consumer")
        private = self.data / "private"
        private.mkdir(mode=0o700)
        self.cli("a", "recovery-card", "export", private / "card", "--paper-plaintext", "--confirm-plaintext-paper")
        self.cli("a", "recovery-card", "ack")
        invitation = self.cli("a", "invite", "--precode", "--uses", "1", "--ttl", "300")
        self.cli("b", "join", invitation["invitation_text"], "--precode", "--alias", "provider")
        ids = {}
        for node in "ab":
            def ready():
                snapshot = self.cli(node, "status")["snapshot"]
                return snapshot if snapshot["stage"] == "running" else None
            ids[node] = until(node + " joined", ready)
        require(ids["a"]["network_id"] == ids["b"]["network_id"] and
                ids["a"]["node_id"] != ids["b"]["node_id"], "inconsistent node identities")
        self.report["uids"] = {}
        for uid, tier in [(0, "admin"), (OP, "operator"), (RO, "read_only")]:
            snapshot = self.cli("b", "status", uid=uid)["snapshot"]
            require(snapshot["access_tier"] == tier and snapshot["node_id"] == ids["b"]["node_id"],
                    f"wrong tier or node for UID {uid}")
            self.report["uids"][uid] = tier
        self.cli("b", "set", "--vnet", "on", uid=RO, expected=4)
        self.cli("b", "set", "--clear-operator", uid=OP, expected=4)
        for node in "ab":
            self.cli(node, "set", "--vnet", "on", uid=OP)

        def connected(node):
            status = self.vn(node)
            if (status["running"] and status["local_ipv4"] and status["local_ipv6"] and
                    any(p["online"] and p["ipv4"] and p["ipv6"] for p in status["peers"])):
                return status
        self.nodes = {n: until(n + " dual-stack TUN", lambda: connected(n)) for n in "ab"}
        self.report["running"] = {n: self.kernel(n) for n in "ab"}
        for n in "ab":
            require(self.nodes[n]["interface_name"] in self.report["running"][n]["links"], "missing kernel TUN")
        require(LAN in self.nodes["b"]["local_physical_subnets"], "B did not classify its physical subnet")

    def ping(self, node, address, success):
        v6 = ":" in address
        result = subprocess.run([*self.prefix(node), "ping", "-6" if v6 else "-4", "-n", "-c", "1",
                                 "-W", "2", "-s", "1232" if v6 else "1252", address],
                                capture_output=True, timeout=6)
        require(result.returncode == (0 if success else 1), f"{node}: unexpected echo result {result.returncode}")

    def worker(self, node, *args):
        return [*self.prefix(node), sys.executable, str(Path(__file__).resolve()), "_worker", *args]

    def spawn(self, node, *args):
        child = subprocess.Popen(self.worker(node, *args), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL, text=True)
        self.stack.callback(stop_child, child)
        return child

    def udp(self, destination, expected):
        result = invoke(self.worker("a", "udp", destination), timeout=5)
        require(result == expected, f"UDP {destination}: expected {expected}, observed {result}")
        self.report.setdefault("datagrams", []).append({"destination": destination, "observed": result})

    def forward(self):
        vip = self.nodes["b"]["local_ipv4"]
        self.ping("a", vip, False)
        for node, other, alias in [("b", "a", "consumer"), ("a", "b", "provider")]:
            self.cli(node, "acl", "vnet-set", "--rule", f"allow:{alias}:any", uid=OP)
            for family in ("local_ipv4", "local_ipv6"):
                self.ping(other, self.nodes[node][family], True)
        self.report["l1"] = "default deny; bidirectional IPv4/IPv6 1280-byte echo"
        lan = self.spawn("c", "server", "C", TARGET)
        read_event(lan, "ready")
        self.cli("b", "route", "advertise", LAN, "--site-route-id", ROUTE, uid=OP)
        pending = until("offer publication", lambda: self.route("a", "pending"))
        require(not pending["installed"], "pending route installed")
        self.cli("a", "route", "approve", ROUTE)
        approved = until("provider approval", lambda: self.route("b", "approved"))
        require(not self.route("a", "approved")["installed"], "route installed before acceptance")
        self.cli("a", "route", "accept", ROUTE, uid=OP)
        until("bare route", lambda: self.route("a", installed=True))
        self.udp(TARGET, "timeout")
        self.cli("b", "acl", "subnet-set", "--rule", f"allow:consumer:{ROUTE}:any:any", uid=OP)
        self.udp(TARGET, "C:198.18.0.1")
        self.report["bare"] = self.route("a")
        self.pair("a", "d", "roam", "198.18.0.2", TARGET)
        local = self.spawn("d", "server", "D", TARGET)
        read_event(local, "ready")
        self.udp(TARGET, "D:198.18.0.2")
        path = json.loads(self.ip("a", "-j", "route", "get", TARGET))[0]
        require(path["dev"] == "roam", "physical route not preferred")
        self.report["physical"] = path
        self.cli("a", "route", "accept", ROUTE, "on", "--via6", uid=OP)
        route = until("4via6 route", lambda: self.route("a", installed=True))
        prefix = ipaddress.IPv6Network(route["via6_prefix"])
        require(prefix.prefixlen == 96 and route["site_id"] == approved["site_id"], "invalid site mapping")
        mapped = str(prefix.network_address + int(ipaddress.IPv4Address(TARGET)))
        self.udp(mapped, "C:198.18.0.1")
        self.report["via6"] = route
        flow = self.spawn("a", "flow", mapped)
        read_event(flow, "198.18.0.1")
        started = time.monotonic()
        self.cli("b", "acl", "subnet-set", "--rule", f"deny:consumer:{ROUTE}:any:any", uid=OP)
        read_event(lan, "closed", started + 2 - time.monotonic())
        elapsed = time.monotonic() - started
        require(elapsed <= 2, "L3 revocation exceeded 2s")
        self.report["revoke_ms"] = round(1000 * elapsed)
        self.udp(mapped, "timeout")
        self.udp(TARGET, "D:198.18.0.2")
        self.ping("a", vip, True)
        self.cli("b", "acl", "vnet-set", "--rule", "deny:consumer:any", uid=OP)
        self.ping("a", vip, False)
        self.report["acl_after"] = self.cli("b", "acl", "vnet")["snapshot"]

    def shutdown(self):
        for child in self.daemons.values():
            child.send_signal(signal.SIGINT)
        for node, child in self.daemons.items():
            require(child.wait(timeout=15) == 0, node + " daemon did not drain")
            require(not (self.data / (node + ".sock")).exists(), "leftover UDS")
        self.report["after"] = {n: self.kernel(n) for n in "ab"}
        for n, state in self.report["after"].items():
            before = self.report["before"][n]
            require(set(state["links"]) == set(before["links"]) | ({"roam"} if n == "a" else set()),
                    n + ": leftover TUN or lost physical link")
            for family in ("-4", "-6"):
                require(state[family] == before[family], n + ": residual policy rules/routes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/miocube"))
    parser.add_argument("--services-it", type=Path, required=True, help="already-built services_it test executable")
    parser.add_argument("--adb-keep-awake", metavar="SERIAL")
    parser.add_argument("--output", type=Path, help="new JSON report file (always printed to stdout)")
    args = parser.parse_args()
    report = {"kernel": platform.release(), "arch": platform.machine(), "passed": False}
    try:
        with ExitStack() as stack:
            stack.enter_context(awake(args.adb_keep_awake))
            directory = stack.enter_context(tempfile.TemporaryDirectory(prefix="mc-vn-", dir="/tmp"))
            lab = Lab(args, Path(directory), report, stack)
            for step in (lab.setup, lab.original, lab.join, lab.forward, lab.shutdown):
                report["stage"] = step.__name__
                step()
            report["stage"] = "cleanup"
        names = {line.split()[0] for line in invoke(["ip", "netns", "list"]).splitlines() if line}
        require(not names.intersection(lab.ns.values()), "residual namespaces")
        report.update(passed=True, stage="complete")
    except (OSError, RuntimeError, subprocess.SubprocessError, KeyError, ValueError, TypeError, KeyboardInterrupt) as e:
        report["error"] = str(e) or type(e).__name__
    data = json.dumps(report, indent=2)
    print(data)
    if args.output:
        with args.output.open("x") as f:
            f.write(data + "\n")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    if sys.argv[1:2] == ["_worker"]:
        {"server": endpoint, "udp": udp_probe, "flow": long_flow}[sys.argv[2]](*sys.argv[3:])
    else:
        signal.signal(signal.SIGTERM, signal.default_int_handler)
        raise SystemExit(main())
