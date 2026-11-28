#!/usr/bin/env python3
"""Owned loopback relay and persisted signal ownership for forwarding checks."""
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import queue
import signal
import select
import socket
import subprocess
import threading
import time
from urllib.parse import urlsplit

from check_forwarding import isolated_environment


def identity(pid):
    root = Path("/proc") / str(pid)
    stat = (root / "stat").read_text()
    return {"pid": pid, "start_ticks": stat[stat.rfind(")") + 2:].split()[19],
            "cmdline_sha256": hashlib.sha256((root / "cmdline").read_bytes()).hexdigest()}


class OwnedProcess:
    """Only a registered Popen child; record intent before every possible signal."""
    def __init__(self, process, receipt):
        self.process, self.receipt = process, Path(receipt)
        self.expected = identity(process.pid)
        self.pidfd = os.pidfd_open(process.pid) if hasattr(os, "pidfd_open") else None
        self.record("registered", identity=self.expected, pidfd=self.pidfd is not None)

    def record(self, phase, **fields):
        with self.receipt.open("a") as output:
            output.write(json.dumps(dict(phase=phase, monotonic=time.monotonic(), **fields)) + "\n")
            output.flush()
            os.fsync(output.fileno())

    def send(self, number):
        if self.process.poll() is not None:
            self.record("already_terminal", exit=self.process.returncode)
            return
        current = identity(self.process.pid)
        if current != self.expected:
            self.record("refused_identity_change", expected=self.expected, observed=current, signal=number)
            raise RuntimeError("owned child identity changed; no signal sent")
        self.record("signal_intent", identity=self.expected, signal=number, pidfd=self.pidfd is not None)
        try:
            if self.pidfd is not None:
                signal.pidfd_send_signal(self.pidfd, number)
            else:
                self.process.send_signal(number)
            self.record("signal_sent", signal=number)
        except ProcessLookupError:
            self.record("exited_before_signal", signal=number)

    def close(self):
        if self.process.poll() is None:
            raise RuntimeError("cannot retire live owned child")
        if self.pidfd is not None:
            os.close(self.pidfd)
            self.pidfd = None
        self.record("retired", exit=self.process.returncode)


class LoopbackRelay:
    def __init__(self, runner, binary, receipt, owner_factory=OwnedProcess):
        build = json.loads(Path(receipt).read_text())
        binary = Path(binary).resolve()
        assert build["exit"] == 0 and build["binary"] == "browser-probe-native" and str(binary) == build["pin"]
        assert hashlib.sha256(binary.read_bytes()).hexdigest() == build["sha256"]
        runner.freeze_source(Path(__file__))
        self.stderr = (runner.output / "local-relay.stderr").open("w")
        self.process = subprocess.Popen([str(binary), "relay", "0"], env=isolated_environment(),
                                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=self.stderr, text=True)
        self.reader_error = None
        self.owner = None
        self.queue = queue.Queue(maxsize=32)
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader_started = False
        runner.nodes.append(self)
        self.owner = owner_factory(self.process, runner.output / "local-relay-owner.jsonl")
        self.reader.start()
        self.reader_started = True
        ready = self.queue.get(timeout=10)
        assert ready is not None and ready.startswith("RELAY ")
        self.url = "http://" + ready.split()[1] + "/"
        parts = urlsplit(self.url)
        assert parts.scheme == "http" and ipaddress.ip_address(parts.hostname).is_loopback and parts.port
        runner.record("controller", "owned_local_relay", {"origin": self.url, "pin_sha256": build["sha256"],
                      "source_receipt": str(receipt), "external_relay": False, "proxy_to_external": False})

    def read(self):
        try:
            for line in self.process.stdout:
                self.queue.put(line.strip(), timeout=2)
        except BaseException as failure:
            self.reader_error = type(failure).__name__

    def close(self):
        errors = []
        try:
            if self.owner is None:
                raise RuntimeError("relay launch identity unqualified; no signal sent")
            self.owner.send(signal.SIGINT)
            self.process.wait(timeout=10)
        except BaseException as failure:
            errors.append(type(failure).__name__)
        if self.process.poll() is None and self.owner is None:
            try:
                self.process.wait(timeout=3)
            except BaseException as failure:
                errors.append(type(failure).__name__)
        if self.process.poll() is None and self.owner:
            try:
                self.owner.send(signal.SIGTERM)
                self.process.wait(timeout=5)
            except BaseException as failure:
                errors.append(type(failure).__name__)
        if self.reader_started:
            self.reader.join(timeout=3)
        self.stderr.close()
        if self.process.poll() is not None and self.owner:
            self.owner.close()
        self.cleanup = {"owner": "local-relay", "exit": self.process.poll(), "reader_joined": not self.reader.is_alive(),
                        "reader_error": self.reader_error, "errors": errors}
        assert self.process.poll() == 0 and not self.reader.is_alive() and not self.reader_error and not errors, self.cleanup
        return self.cleanup

    def terminal(self):
        return self.process.poll() is not None and not self.reader.is_alive() and (self.owner is None or self.owner.pidfd is None)


def configure_local_resources(runner, args, owner_factory=OwnedProcess):
    relay = LoopbackRelay(runner, args.relay_binary, args.relay_receipt, owner_factory)
    resource = {"url": relay.url, "uses": ["DataRelay"], "limitation": "fresh owned loopback-only forwarding fixture"}
    config = {"defaults": {"revision": 2, "resources": []}, "replacement": [resource], "disabled": [],
              "disabled_uses": ["Observation", "Lookup", "Signaling"], "lan_discovery": "Disabled", "port_mapping": "Disabled"}
    runner.native_configuration = runner.private / "local-resources.json"
    runner.native_configuration.write_text(json.dumps(config))
    runner.native_configuration.chmod(0o600)
    runner.configuration = json.dumps({"rtc_enabled": False, "relays": [relay.url]})
    runner.record("controller", "local_resource_allow_list", {"native": config, "browser": json.loads(runner.configuration),
                  "inherited_proxy_removed": True, "desktop_context_removed": True})


class RelayBlackout:
    """Pause an owned relay's TCP legs without changing bytes or QUIC records."""

    def __init__(self, runner, target_url):
        target = urlsplit(target_url)
        assert target.scheme == "http" and ipaddress.ip_address(target.hostname).is_loopback
        self.target = (target.hostname, target.port)
        self.paused, self.stopped = threading.Event(), threading.Event()
        self.lock = threading.Lock()
        self.sockets, self.workers = set(), []
        self.forwarded, self.waits = 0, 0
        self.slots = threading.BoundedSemaphore(16)
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(16)
        self.listener.settimeout(.1)
        self.url = "http://127.0.0.1:%s/" % self.listener.getsockname()[1]
        self.reader = threading.Thread(target=self.accept, daemon=True)
        runner.targets.append(self)
        self.reader.start()

    def accept(self):
        while not self.stopped.is_set():
            try:
                client, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            if not self.slots.acquire(blocking=False):
                client.close()
                continue
            worker = threading.Thread(target=self.forward, args=(client,), daemon=True)
            self.workers.append(worker)
            worker.start()

    def forward(self, client):
        upstream = None
        try:
            upstream = socket.create_connection(self.target, timeout=2)
            client.settimeout(.2)
            upstream.settimeout(.2)
            with self.lock:
                self.sockets.update([client, upstream])
            while not self.stopped.is_set():
                if self.paused.is_set():
                    with self.lock:
                        self.waits += 1
                    self.stopped.wait(.05)
                    continue
                ready, _, _ = select.select([client, upstream], [], [], .1)
                for source in ready:
                    data = source.recv(16384)
                    if not data:
                        return
                    destination = upstream if source is client else client
                    destination.sendall(data)
                    with self.lock:
                        self.forwarded += len(data)
        except OSError:
            # Endpoints may close timed-out relay legs during the blackout.
            pass
        finally:
            for stream in [client, upstream]:
                if stream is not None:
                    with self.lock:
                        self.sockets.discard(stream)
                    stream.close()
            self.slots.release()

    def snapshot(self):
        with self.lock:
            return dict(paused=self.paused.is_set(), forwarded_bytes=self.forwarded,
                        paused_waits=self.waits, active_sockets=len(self.sockets))

    def close(self):
        self.stopped.set()
        self.listener.close()
        with self.lock:
            streams = list(self.sockets)
        for stream in streams:
            try:
                stream.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        self.reader.join(timeout=2)
        for worker in self.workers:
            worker.join(timeout=2)
        assert not self.reader.is_alive() and all(not worker.is_alive() for worker in self.workers)
        return dict(owner="relay-blackout", all_threads_joined=True, **self.snapshot())
