#!/usr/bin/env python3
"""One ordinary browser member using independent services on shared sessions."""
import argparse
import json
from pathlib import Path
import time
from types import SimpleNamespace

from check_browser_onboarding import BrowserControl, CONFIGURATION
from check_browser_services import BrowserServiceRunner
from forwarding_local_resources import LoopbackRelay


class SharedMembers(BrowserServiceRunner):
    def native_configuration(self, remote):
        assert not remote
        return str(self.resources)

    def until(self, predicate, message):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            result = predicate()
            if result:
                return result
            time.sleep(0.05)
        raise AssertionError(message)

    def transfer_and_compare(self, caller, provider, retained, directory=None):
        name = f"shared-{len(self.qualifications)}.bin"
        source, expected = self.make_browser(caller, name, 65536)
        task = self.send_mixed(caller, provider, source)
        sent = self.wait_task(caller, task)
        assert sent["state"] == "complete", sent
        transport = sent["transport"]
        assert transport["connection"] == retained["connection"], (transport, retained)
        assert transport["stream"] != retained["stream"], (transport, retained)
        self.saved_mixed(caller, provider, task, expected, directory)
        return transport

    def terminal_literal(self, caller, attachment, literal):
        command = "printf '" + literal[:6] + "'; printf '" + literal[6:] + "\\n'\n"
        self.browser.call(caller, "send_terminal", attachment,
                          json.dumps(dict(type="bytes", data=list(command.encode()))))
        received = bytearray()

        def read():
            result = self.browser.call(caller, "read_terminal", attachment, 200)
            message = result.get("message", {})
            if message.get("type") == "bytes":
                received.extend(message["data"])
            return literal.encode() in received

        self.until(read, "original terminal stopped while another service changed")

    def scenario(self):
        b = self.browser
        provider = self.browser_creator("browser-provider")
        invitation = b.call(provider, "precode_invitation", int(time.time()) + 300, 1)
        caller = "browser-caller"
        status = b.start(caller, "join", invitation)
        self.browser_nodes[caller] = status["id"]
        assert b.call(caller, "request_join", False) == "Complete"
        native = self.native_member(provider, "native-provider")
        directory = self.enable(native, native.label)
        native.call("terminal_enable", directory=self.path("workspaces", False))
        b.call(provider, "enable_files")
        for actor in [provider, caller]:
            assert b.call(actor, "grant_clipboard") == dict(focused=True, visible=True)
            assert b.call(actor, "enable_clipboard")["enabled"]
        b.call(caller, "sync_services", self.identity(provider))
        native.call("service_sync", address=self.address_of(provider))
        b.call(caller, "sync_services", native.node)
        b.call(caller, "start_clipboard", self.identity(provider))
        clipboard = self.until(lambda: b.call(caller, "clipboard_status").get("transport"),
                               "clipboard did not acquire its shared stream")
        b.call(caller, "copy_text", "shared-member-before")
        self.until(lambda: b.call(provider, "read_text") == "shared-member-before", "clipboard bytes absent")
        workspace = b.call(caller, "request_terminal", native.node,
                           json.dumps(dict(operation="create")))["workspace"]
        attachment = b.call(caller, "attach_terminal", native.node, workspace, 80, 24)["id"]
        self.terminal_literal(caller, attachment, "SHARED_READY")
        operation = next(row for row in b.call(caller, "terminal_status")["operations"]
                         if row["id"] == attachment)
        terminal = operation["transport"]
        browser_file = self.transfer_and_compare(caller, provider, clipboard)
        native_file = self.transfer_and_compare(caller, native, terminal, directory)

        b.call(caller, "stop_clipboard")
        self.transfer_and_compare(caller, provider, clipboard)
        b.call(caller, "start_clipboard", self.identity(provider))
        assert not b.call(caller, "detach_terminal", attachment)["failed"]
        self.transfer_and_compare(caller, native, terminal, directory)
        attachment = b.call(caller, "attach_terminal", native.node, workspace, 80, 24)["id"]

        denied = dict(members=True, guests=True, allowed=[], denied=[self.identity(caller)])
        b.call(provider, "set_service_rule", self.identity(provider), "files", None, json.dumps(denied))
        native.call("service_rule", provider=native.node, service="files", previous=None, rule=denied)
        for target in [provider, native]:
            source, _ = self.make_browser(caller, "denied.bin", 32)
            task = self.send_mixed(caller, target, source)
            failed = self.wait_task(caller, task)
            assert failed["state"] in {"failed", "cancelled"} and failed["receipt"] is None, failed
            assert failed["bytes"] == 0, failed
        b.call(caller, "copy_text", "shared-member-after")
        self.until(lambda: b.call(provider, "read_text") == "shared-member-after", "file denial stopped clipboard")
        assert b.call(caller, "clipboard_status")["transport"]["connection"] == clipboard["connection"]
        self.terminal_literal(caller, attachment, "SHARED_AFTER")

        session = b.call(provider, "begin_management_session")
        b.call(provider, "manage", session, "remove-member", self.identity(caller))
        native.call("service_sync", address=self.address_of(provider))
        self.until(lambda: b.call(provider, "clipboard_status")["peer"] is None,
                   "removed member retained provider clipboard")
        self.until(lambda: native.call("terminal_status")["active_operations"] == 0,
                   "removed member retained native terminal")
        b.call(provider, "request_terminal", native.node,
               json.dumps(dict(operation="end", workspace=workspace)))
        self.qualifications.append(dict(browserToBrowser=browser_file, browserToNative=native_file,
            sameConnections=True, independentStreams=True, serviceCloseIsolated=True,
            serviceRevocationIsolated=True, membershipRevocationEndsBoth=True))

    def run(self):
        passed = False
        relay = None
        browser_cleanup = None
        relay_owner = SimpleNamespace(output=self.output, nodes=[],
                                      freeze_source=lambda _: None, record=self.record)
        try:
            relay = LoopbackRelay(relay_owner, self.args.relay_binary, self.args.relay_receipt)
            resource = dict(url=relay.url, uses=["DataRelay"], limitation="owned shared-member qualification relay")
            self.resources = self.private_root / "resources.json"
            self.resources.write_text(json.dumps(dict(defaults=dict(revision=2, resources=[]),
                replacement=[resource], disabled=[], disabled_uses=["Observation", "Lookup", "Signaling"],
                lan_discovery="Disabled", port_mapping="Disabled")))
            CONFIGURATION.clear()
            CONFIGURATION.update(rtc_enabled=False, relays=[relay.url])
            self.browser = BrowserControl(self, self.args)
            self.scenario()
            passed = True
        finally:
            if hasattr(self, "browser"):
                try:
                    browser_cleanup = self.browser.close()
                except Exception as error:
                    browser_cleanup = dict(error=type(error).__name__)
            cleanup = self.cleanup()
            relay = relay or next(iter(relay_owner.nodes), None)
            relay_cleanup = relay.close() if relay else None
            passed = passed and browser_cleanup is not None and "error" not in browser_cleanup
            passed = passed and all("error" not in item for item in cleanup)
            (self.output / "result.json").write_text(json.dumps(dict(passed=passed,
                qualifications=self.qualifications, browserCleanup=browser_cleanup,
                cleanup=cleanup, relayCleanup=relay_cleanup), indent=2))
        assert passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", required=True, type=Path)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--package", required=True, type=Path)
    parser.add_argument("--build-receipt", required=True, type=Path)
    parser.add_argument("--relay-binary", required=True, type=Path)
    parser.add_argument("--relay-receipt", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--chromium", type=Path,
                        default=Path("/home/js/.cache/ms-playwright/chromium-1243/chrome-linux64/chrome"))
    args = parser.parse_args()
    args.harness = Path(__file__).resolve().parents[1] / "browser-probe/harness/service-policy.mjs"
    build = json.loads(args.build_receipt.read_text())
    assert build["exit"] == 0
    assert args.package.joinpath("miopunch_browser_probe.js").is_file()
    assert args.package.joinpath("miopunch_browser_probe_bg.wasm").is_file()
    args.package_sha = build.get("packageSHA256")
    args.windows = args.windows_sha = None
    args.local_only, args.failure_only, args.focus = True, False, "smoke"
    SharedMembers(args).run()


if __name__ == "__main__":
    main()
