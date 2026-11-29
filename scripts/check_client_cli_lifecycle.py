#!/usr/bin/env python3
"""Exercise observation, ordered commands and shutdown through the real CLI.

Consumes a pinned binary; never compiles. Run in the existing loopback-only
service namespace. Invitations and recovery cards stay in its private directory.
"""
import argparse
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import time

from check_forwarding import isolated_environment
from web_network_namespace import validate_namespace
from web_process_owner import register_process


class Cli:
    def __init__(self, run, label, action, directory=None, invitation=None):
        self.run, self.label = run, label
        self.directory = directory or run.output / label
        self.buffer, self.responses, self.sequence = b"", {}, 0
        self.stderr = (run.output / (label + ".stderr")).open("wb")
        command = [str(run.binary), action, str(self.directory)]
        if invitation:
            command.append(str(invitation))
        if action in {"create", "join"}:
            command.append(str(run.configuration))
        self.process = subprocess.Popen(command, env=isolated_environment(), stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.stderr)
        self.owner = register_process(self.process, run.output / (label + "-owner.jsonl"))
        run.nodes.append(self)
        self.ready = self.receive(15)
        assert self.ready.get("event") == "ready", self.ready
        self.identity = self.ready["status"]["node"]

    def write(self, data):
        self.process.stdin.write(data)
        self.process.stdin.flush()

    def send(self, operation, **fields):
        self.sequence += 1
        self.write((json.dumps(dict(id=self.sequence, op=operation, **fields)) + "\n").encode())
        return self.sequence

    def receive(self, timeout):
        deadline = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.process.stdout], [], [], remaining)[0]:
                raise TimeoutError(self.label + " CLI response deadline")
            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                raise EOFError(self.label + " CLI exited before response")
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line)

    def wait(self, identifier, timeout=8, ok=True):
        deadline = time.monotonic() + timeout
        while identifier not in self.responses:
            response = self.receive(max(0, deadline - time.monotonic()))
            assert response.get("id") not in self.responses, "duplicate CLI response ID"
            self.responses[response.get("id")] = response
        response = self.responses.pop(identifier)
        assert response["ok"] == ok, response
        return response

    def call(self, operation, ok=True, timeout=8, **fields):
        return self.wait(self.send(operation, **fields), timeout, ok).get("result")

    def pending(self, identifiers):
        try:
            response = self.receive(.2)
        except TimeoutError:
            return
        assert response.get("id") not in identifiers, "observation was not waiting"
        self.responses[response.get("id")] = response

    def finish(self):
        assert self.process.wait(timeout=8) == 0, self.label
        self.process.stdin.close()
        self.process.stdout.close()
        self.stderr.close()
        self.owner.close()
        return dict(exit=0, process_retired=True)


class Run:
    def __init__(self, args):
        self.binary, self.output = args.binary.resolve(), args.output.resolve()
        self.output.mkdir(mode=0o700, parents=True, exist_ok=False)
        self.nodes, self.results = [], {}
        self.configuration = self.output / "resources.json"
        self.configuration.write_text(json.dumps(dict(
            defaults=dict(revision=2, resources=[]), replacement=[], disabled=[],
            disabled_uses=["Observation", "Lookup", "Signaling"],
            lan_discovery="Disabled", port_mapping="Disabled", tcp_direct_disabled=True,
            maintenance=dict(contact_timeout_ms=1000))))

    def idle(self, eof=False, capacity=False):
        label = "bound" if capacity else "eof" if eof else "stop"
        node = Cli(self, label, "create")
        cursor = node.call("state_snapshot")["cursor"]
        identifiers = [node.send("observe_state", after=cursor) for _ in range(16 if capacity else 1)]
        node.pending(identifiers)
        if capacity:
            rejected = node.wait(node.send("observe_state", after=cursor), ok=False)
            assert rejected["error"] == "host_busy"
        started = time.monotonic()
        if eof:
            node.process.stdin.close()
        else:
            stop = node.send("stop")
        for identifier in identifiers:
            assert node.wait(identifier, ok=False)["error"] == "operation_failed"
        if not eof:
            assert node.wait(stop)["result"] == {"stopped": True}
        node.finish()
        elapsed = time.monotonic() - started
        reopened = Cli(self, node.label + "-reopened", "open", directory=node.directory)
        assert reopened.identity == node.identity
        assert reopened.call("stop") == {"stopped": True}
        reopened.finish()
        self.results[node.label] = dict(waiting_observations=len(identifiers), extra_observation_rejected=capacity,
            seconds=elapsed, same_identity_reopened=True, node_and_lease_closed=True)

    def order_and_framing(self):
        provider = Cli(self, "provider", "create")
        provider.call("export_recovery_card", path=str(self.output / "private-card"))
        provider.call("acknowledge_recovery_saved")
        invitation = self.output / "private-invitation"
        provider.call("invite", path=str(invitation))
        applicant = Cli(self, "applicant", "join", invitation=invitation)

        cursor = provider.call("state_snapshot")["cursor"]
        observing = provider.send("observe_state", after=cursor)
        provider.pending([observing])
        provider.sequence += 1
        partial_id = provider.sequence
        line = (json.dumps(dict(id=partial_id, op="status")) + "\n").encode()
        provider.write(line[:12])
        assert applicant.call("request", path=str(invitation))["stage"] == "AwaitingApproval"
        assert provider.wait(observing)["result"]["pending_admissions"]
        provider.write(line[12:])
        assert provider.wait(partial_id)["result"]["node"] == provider.identity

        observing = provider.send("observe_state", after=provider.call("state_snapshot")["cursor"])
        first = provider.send("set_device_display_name", display_name="First Cube")
        second = provider.send("set_device_display_name", display_name="Second Cube")
        snapshot = provider.send("state_snapshot")
        provider.wait(first)
        provider.wait(second)
        assert provider.wait(snapshot)["result"]["status"]["display_name"] == "Second Cube"
        provider.wait(observing)
        assert provider.call("stop") == {"stopped": True}
        provider.finish()

        before = applicant.call("status")["admission_attempt"]
        response = applicant.wait(applicant.send("request", path=str(invitation)), timeout=12, ok=False)
        assert response["error"] == "admission_timeout", response
        assert applicant.call("status")["admission_attempt"] == before
        directory, identity = applicant.directory, applicant.identity
        assert applicant.call("stop") == {"stopped": True}
        applicant.finish()
        applicant = Cli(self, "applicant-reopened", "open", directory=directory)
        assert applicant.identity == identity and applicant.call("status")["admission_attempt"] == before
        applicant.call("stop")
        applicant.finish()
        self.results["ordered_commands_and_partial_line"] = dict(
            observation_triggered_by_real_peer=True, partial_line_preserved=True,
            mutations_executed_in_input_order=True, response_ids_preserved=True)
        self.results["admission_timeout"] = dict(error=response["error"],
            same_attempt_and_progress_after_reopen=True)

    def run(self):
        failure = None
        try:
            self.results["namespace"] = validate_namespace()
            self.idle()
            self.idle(eof=True)
            self.idle(capacity=True)
            self.order_and_framing()
        except BaseException as error:
            failure = error
        finally:
            cleanup = []
            for node in self.nodes:
                forced = False
                if node.process.poll() is None:
                    node.process.stdin.close()
                    try:
                        node.process.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        forced = True
                        node.owner.send(signal.SIGKILL)
                        node.process.wait(timeout=5)
                node.process.stdout.close()
                node.stderr.close()
                node.owner.close()
                cleanup.append(dict(node=node.label, exit=node.process.returncode, forced=forced))
            self.results["cleanup"] = cleanup
            self.results["passed"] = failure is None
            (self.output / "result.json").write_text(json.dumps(self.results, indent=2) + "\n")
        if failure is not None:
            raise failure
        assert all(item["exit"] == 0 and not item["forced"] for item in cleanup)
        print(json.dumps(self.results))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    Run(parser.parse_args()).run()
