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

    def terminal_request_acknowledged(self, caller, provider, request):
        before = provider.call("terminal_status")
        response = self.browser.call(caller, "request_terminal", provider.node, json.dumps(request))

        def settled():
            status = provider.call("terminal_status")
            if status["active_operations"] == before["active_operations"]:
                return status

        after = self.until(settled, "terminal provider did not settle the browser management request")
        assert after["completed_operations"] == before["completed_operations"] + 1, (before, after)
        assert after["failed_operations"] == before["failed_operations"], (before, after)
        self.record(provider.label, "browser_terminal_management_receipt", dict(
            request=request, completedBefore=before["completed_operations"],
            completedAfter=after["completed_operations"], failedBefore=before["failed_operations"],
            failedAfter=after["failed_operations"]))
        return response

    def clipboard_snapshot_replaced(self, caller, provider, original):
        text = "clipboard-new-snapshot"
        result = self.browser.call(caller, "replace_during_clipboard_sample", text)
        assert result["rejected"] and result["name"] == "InvalidStateError", result
        assert result["message"].endswith("Clipboard data has changed"), result
        assert result["focused"] and result["visibility"] == "visible", result
        self.until(lambda: self.browser.call(provider, "read_text") == text,
                   "superseded clipboard sample ended the live pair")
        after = self.browser.call(caller, "clipboard_status")
        assert after["phase"] == "synchronizing" and after["failure"] is None, after
        assert after["transport"]["connection"] == original["connection"], after
        assert after["transport"]["stream"] == original["stream"], after
        self.record(caller, "clipboard_sample_replaced", dict(realHostRejection=result,
            sameConnection=True, sameStream=True, latestRealClipboardDelivered=True))

    def file_stop_causes(self, caller, provider, clipboard):
        b = self.browser
        for cause in ["cancelled", "service_disabled", "access_revoked"]:
            source, _ = self.make_browser(caller, "stopped-member.bin", 64 * 1024**2)
            task = self.send_mixed(caller, provider, source)
            progress = self.wait_progress(caller, provider, task)
            before_clipboard = {actor: b.call(actor, "clipboard_status") for actor in [caller, provider]}
            if cause == "cancelled":
                b.call(provider, "cancel_file", task)
            elif cause == "service_disabled":
                b.call(provider, "disable_files")
            else:
                previous = b.call(provider, "service_status")["services"][0]["policy"]["revision"]
                revision = b.call(provider, "set_service_rule", self.identity(provider), "files", previous,
                    json.dumps(dict(members=True, guests=True, allowed=[], denied=[self.identity(caller)])))
            sent, received = self.wait_task(caller, task), self.wait_task(provider, task)
            state = "cancelled" if cause == "cancelled" else "failed"
            for status in [sent, received]:
                assert status["state"] == state and status["error"] == cause, status
                assert status["receipt"] is None, status
            assert sent["attempts"] == 1, sent
            assert 0 < progress["bytes"] < progress["size"], progress
            assert b.call(provider, "file_list") == []
            if cause == "service_disabled":
                b.call(provider, "enable_files")
            elif cause == "access_revoked":
                b.call(provider, "set_service_rule", self.identity(provider), "files", revision,
                    json.dumps(dict(members=True, guests=True, allowed=[], denied=[])))
            b.call(caller, "sync_services", self.identity(provider))
            text = "clipboard-after-" + cause
            b.call(caller, "copy_text", text)
            try:
                self.until(lambda: b.call(provider, "read_text") == text,
                           "file stop ended the independent clipboard stream")
            except AssertionError:
                self.record(provider, "clipboard_after_file_stop_failure", dict(
                    cause=cause, copySucceeded=True, expected=text, originalTransport=clipboard,
                    before=before_clipboard,
                    after={actor: dict(status=b.call(actor, "clipboard_status"),
                        services=b.call(actor, "service_status"), context=b.call(actor, "clipboard_context"))
                        for actor in [caller, provider]}))
                raise
            transport = b.call(caller, "clipboard_status")["transport"]
            assert transport["connection"] == clipboard["connection"], transport
            self.record(provider, "browser_file_stop_cause", dict(cause=cause,
                sender=sent, receiver=received, bytesBeforeStop=progress["bytes"],
                sameClipboardConnection=True, independentOPFSCleanup=True))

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
        self.clipboard_snapshot_replaced(caller, provider, clipboard)
        workspace = self.terminal_request_acknowledged(caller, native, dict(operation="create"))["workspace"]
        workspaces = self.terminal_request_acknowledged(caller, native, dict(operation="list"))
        assert workspace in workspaces["workspaces"], workspaces
        attachment = b.call(caller, "attach_terminal", native.node, workspace, 80, 24)["id"]
        self.terminal_literal(caller, attachment, "SHARED_READY")
        operation = next(row for row in b.call(caller, "terminal_status")["operations"]
                         if row["id"] == attachment)
        terminal = operation["transport"]
        browser_file = self.transfer_and_compare(caller, provider, clipboard)
        native_file = self.transfer_and_compare(caller, native, terminal, directory)
        self.file_stop_causes(caller, provider, clipboard)

        b.call(caller, "stop_clipboard")
        self.transfer_and_compare(caller, provider, clipboard)
        b.call(caller, "start_clipboard", self.identity(provider))
        assert not b.call(caller, "detach_terminal", attachment)["failed"]
        self.transfer_and_compare(caller, native, terminal, directory)
        attachment = b.call(caller, "attach_terminal", native.node, workspace, 80, 24)["id"]

        denied = dict(members=True, guests=True, allowed=[], denied=[self.identity(caller)])
        previous = b.call(provider, "service_status")["services"][0]["policy"]["revision"]
        b.call(provider, "set_service_rule", self.identity(provider), "files", previous, json.dumps(denied))
        native.call("service_rule", provider=native.node, service="files", previous=None, rule=denied)
        for target in [provider, native]:
            source, _ = self.make_browser(caller, "denied.bin", 32)
            task = self.send_mixed(caller, target, source)
            failed = self.wait_task(caller, task)
            assert failed["state"] == "failed" and failed["error"] == "rejected", failed
            assert failed["receipt"] is None, failed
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
        self.terminal_request_acknowledged(provider, native, dict(operation="end", workspace=workspace))
        source, expected = self.generate(native, "browser-reopen.bin", 65536)
        task = self.send_mixed(native, provider, source)
        receipt = self.saved_mixed(native, provider, task, expected, retain=True)
        before = b.call(provider, "status")
        reopened = b.reopen(provider)
        assert reopened == before and reopened["stage"] == "Complete", (before, reopened)
        assert not b.call(provider, "file_status")["enabled"]
        assert b.call(provider, "file_hash", receipt["saved_name"], False) == expected
        b.call(provider, "file_remove", receipt["saved_name"])
        self.remove(source, False)
        self.record(provider, "browser_saved_file_reopen", dict(identity=reopened["id"],
            stage=reopened["stage"], savedFile=expected, independentlyReadAfterReopen=True))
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
    entry = next(name for name in build["artifacts"] if "/" not in name and name.endswith(".js"))
    assert args.package.joinpath(entry).is_file()
    assert args.package.joinpath(entry[:-3] + "_bg.wasm").is_file()
    args.package_sha = build.get("packageSHA256")
    args.windows = args.windows_sha = None
    args.local_only, args.failure_only, args.focus = True, False, "smoke"
    SharedMembers(args).run()


if __name__ == "__main__":
    main()
