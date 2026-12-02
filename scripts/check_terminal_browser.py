#!/usr/bin/env python3
"""Independent sandboxed Browser/WASM terminal client, on fresh owned actors."""
import argparse
import hashlib
import json
from pathlib import Path
import sys
import time
from concurrent.futures import ThreadPoolExecutor

from check_forwarding import Runner
from check_terminal_service import TerminalRunner, WorkspaceObserver
from check_web_service import HttpTarget, OwnedNode
from forwarding_local_resources import RelayBlackout, configure_local_resources
from web_browser_runtime import WebBrowser
from web_content_gateway import ContentGateway
from web_process_owner import register_process
from terminal_browser_access import BrowserAccess


class BrowserTerminalNode:
    def __init__(self, browser, identity, actor="wasm"):
        self.browser, self.identity, self.actor = browser, identity, actor

    def call(self, operation, ok=True, **arguments):
        target = arguments.get("address", {}).get("id")
        if operation in {"terminal_create", "terminal_list", "terminal_end"}:
            request = {"operation": operation.removeprefix("terminal_")}
            if operation == "terminal_end":
                request["workspace"] = arguments["workspace"]
            return self.browser.call("request_terminal", target, json.dumps(request), ok=ok, actor=self.actor)
        if operation == "terminal_attach":
            return self.browser.call("attach_terminal", target, arguments["workspace"], arguments.get("columns",80), arguments.get("rows",24), ok=ok, actor=self.actor)
        if operation == "terminal_send":
            return self.browser.call("send_terminal", arguments["attachment"], json.dumps(arguments["message"]), ok=ok, actor=self.actor)
        if operation == "terminal_read":
            return self.browser.call("read_terminal", arguments["attachment"], arguments.get("timeout_ms",100), ok=ok, actor=self.actor)
        if operation in {"terminal_detach", "terminal_cancel"}:
            method = "detach_terminal" if operation == "terminal_detach" else "cancel_terminal"
            return self.browser.call(method, arguments["attachment"], ok=ok, actor=self.actor)
        if operation == "terminal_status":
            return self.browser.call("terminal_status", ok=ok, actor=self.actor)
        raise ValueError("unknown terminal adapter operation")


class BrowserRunner(TerminalRunner):
    def __init__(self, args):
        self.reused_sources = {}
        self.source_reuse = getattr(args, "reuse_controller_sources", None)
        self.source_reuse_manifest = {}
        if self.source_reuse:
            self.source_reuse = self.source_reuse.resolve()
            previous = json.loads((self.source_reuse / "result.json").read_text())
            assert previous["all_owned_terminal"] and not previous["controller_drift"]
            self.source_reuse_manifest = json.loads((self.source_reuse / "controller-start.json").read_text())
        super().__init__(args)
        # Freeze every imported local controller before scenario effects.
        # This prospective custody does not qualify held helper changes.
        scripts = Path(__file__).resolve().parent
        imported = {}
        for module in list(sys.modules.values()):
            source = getattr(module, "__file__", None)
            if source:
                path = Path(source).resolve()
                if path.suffix == ".py" and path.is_relative_to(scripts):
                    self.freeze_source(path)
                    imported[str(path)] = self.controller_sources[str(path)]
        self.record("controller", "imported_local_controllers_frozen_before_effects", imported)

    def freeze_source(self, path):
        path = Path(path).resolve()
        root = Path(__file__).resolve().parents[1]
        expected = self.source_reuse_manifest.get(str(path))
        if expected and path.is_relative_to(root) and hashlib.sha256(path.read_bytes()).hexdigest() == expected:
            archived = self.source_reuse / "controller-sources" / path.relative_to(root)
            if archived.is_file() and hashlib.sha256(archived.read_bytes()).hexdigest() == expected:
                Runner.freeze_source(self, path)
                self.reused_sources[str(path)] = {"path": str(archived), "sha256": expected}
                (self.output / "controller-source-reuse.json").write_text(json.dumps(self.reused_sources, indent=2) + "\n")
                return
        super().freeze_source(path)

    def browser(self):
        target = HttpTarget(self)
        gateway = ContentGateway(target.url, lambda _: None, self.private, self.nodes, browser_origins=True)
        gateway.record = lambda operation, result: self.record("controller", operation, result)
        browser = WebBrowser(self, self.args, gateway)
        assert not browser.call("open")["browserSandboxDisabledByHarness"]
        return browser

    def guests(self):
        """Ordinary small-command flows on immutable SDK3/WASM1 versions."""
        configure_local_resources(self, self.args, owner_factory=register_process)
        provider = OwnedNode(self, "provider")
        directory = self.private / "browser-terminal-guests"
        provider.call("terminal_enable", directory=str(directory))
        browser = self.browser()
        invitation = self.private / "browser-member-invitation"
        provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        status = browser.call("start", "join", self.configuration, invitation.read_text())
        assert status["id"] != provider.identity
        assert browser.call("request_join", False) == "Complete"
        browser.call("sync_services", provider.identity)
        operation = provider.call("genesis_propose", action="appoint-administrator", target=status["id"])["operation"]["id"]
        provider.call("genesis_confirm", operation=operation)
        browser.call("sync_services", provider.identity)
        administrator = BrowserTerminalNode(browser, status["id"])
        observer = WorkspaceObserver(self, directory)
        workspace = administrator.call("terminal_create", address=provider.address)["workspace"]
        observer.observe_server()

        def denied(node):
            before = sorted(path.name for path in directory.glob("mio-*"))
            node.call("terminal_create", address=provider.address, ok=False)
            node.call("terminal_attach", address=provider.address, workspace=workspace, ok=False)
            assert sorted(path.name for path in directory.glob("mio-*")) == before
            time.sleep(2.05)  # Preserve the existing refused-contact backoff.

        def attach_effect(node, filename, value):
            identifier = node.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
            self.send(node, identifier, "stty -echo; printf 'GUEST_'; printf 'READY\\n'\n")
            self.read_until(node, identifier, b"GUEST_READY")
            self.send(node, identifier, "printf '%s' " + value + " > " + filename + "; printf 'SMALL_'; printf 'COMPLETE\\n'\n")
            self.read_until(node, identifier, b"SMALL_COMPLETE")
            assert (directory/workspace/filename).read_bytes() == value.encode()
            return identifier

        def provider_settled():
            self.until(lambda: provider.call("terminal_status")["active_operations"] == 0
                       and provider.call("terminal_status")["attachment_process_owners"] == 0,
                       "normal guest access end retained provider attachment owners", seconds=10)

        invitation = self.private / "browser-issued-terminal-invitation"
        invitation.write_text(browser.call("issue_service_guest", json.dumps(provider.address), "terminal", int(time.time())+180))
        invitation.chmod(0o600)
        native = OwnedNode(self, "native-guest", "join-guest", invitation)
        denied(native)
        scope = native.call("guest_redeem")
        assert scope["stage"] == "GuestActive" and scope["scope"]["service"] == "terminal"
        assert scope["scope"]["provider"] == provider.identity and scope["scope"]["guest"] == native.identity
        browser.call("sync_services", provider.identity)
        identifier = attach_effect(native, "browser-issued", "owned-browser-issued")
        browser.call("revoke_guest", scope["scope"]["invitation"])
        browser.call("sync_services", provider.identity)
        provider_settled()
        outcome = native.call("terminal_read", attachment=identifier, timeout_ms=100)
        assert not outcome["attached"] and outcome.get("failed"), outcome
        native.call("terminal_send", attachment=identifier,
                    message={"type":"bytes","data":list(b"printf forbidden > forbidden\n")}, ok=False)
        assert not (directory/workspace/"forbidden").exists()
        native.call("terminal_cancel", attachment=identifier)
        denied(native)
        self.record("controller", "ordinary_browser_issuer_native_terminal_guest", {
            "small_command_independent_file":True,"pending_no_effect":True,"issuer_revoke_closes_live_attachment":True,
            "new_operations_and_input_denied_after":True,"version":"NativeSDK3+WASM1"})

        invitation = self.private / "native-issued-terminal-invitation"
        provider.call("guest_issue", provider=provider.address, service="terminal", seconds=180, path=str(invitation))
        assert not browser.call("open", actor="guest")["browserSandboxDisabledByHarness"]
        status = browser.call("start", "join_guest", self.configuration, invitation.read_text(), actor="guest")
        guest = BrowserTerminalNode(browser, status["id"], actor="guest")
        denied(guest)
        scope = browser.call("redeem_guest", actor="guest")
        assert scope["stage"] == "GuestActive" and scope["scope"]["service"] == "terminal"
        assert scope["scope"]["guest"] == status["id"] and scope["scope"]["provider"] == provider.identity
        original_deadline = scope["scope"]["expires"]
        identifier = attach_effect(guest, "browser-consumed", "owned-browser-consumed")
        assert not guest.call("terminal_detach", attachment=identifier)["failed"]
        browser.call("reload", actor="guest")
        reopened = browser.call("start", "start", self.configuration, None, actor="guest")
        retained = browser.call("redeem_guest", actor="guest")
        assert reopened["id"] == status["id"] and retained["scope"]["expires"] == original_deadline
        assert time.time() < original_deadline
        identifier = attach_effect(guest, "browser-reopened", "owned-browser-reopened")
        ended = browser.call("end_guest", actor="guest")
        assert ended["ended_locally"] and all(row["saved"] for row in ended["delivery"])
        provider_settled()
        guest.call("terminal_read", attachment=identifier, timeout_ms=100, ok=False)
        guest.call("terminal_send", attachment=identifier,
                   message={"type":"bytes","data":list(b"printf forbidden > forbidden\n")}, ok=False)
        assert not (directory/workspace/"forbidden").exists()
        denied(guest)
        assert workspace in administrator.call("terminal_list", address=provider.address)["workspaces"]
        assert administrator.call("terminal_end", address=provider.address, workspace=workspace)["ended"]
        provider_settled()
        self.record("controller", "ordinary_native_issuer_browser_terminal_guest", {
            "small_commands_independent_files":True,"pending_no_effect":True,"guest_end_closes_live_attachment":True,
            "same_saved_identity_original_deadline_after_reopen":True,"new_operations_and_input_denied_after":True,
            "retained_workspace_publicly_ended":True,"version":"NativeSDK3+WASM1"})

    def bounds(self, provider, consumer, directory, browser):
        self.input_boundary(provider, consumer, directory)
        observer = WorkspaceObserver(self, directory)
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer.observe_server()
        identifiers = [consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
                       for _ in range(8)]
        assert consumer.call("terminal_status")["attachment_handles"] == 8
        assert provider.call("terminal_status")["attachment_process_owners"] == 8
        consumer.call("terminal_attach", address=provider.address, workspace=workspace, ok=False)
        assert provider.call("terminal_status")["attachment_process_owners"] == 8
        for identifier in identifiers:
            consumer.call("terminal_cancel", attachment=identifier)
        self.until(lambda: provider.call("terminal_status")["attachment_process_owners"] == 0,
                   "cancelled browser attachments retained processes", seconds=7)
        consumer.call("terminal_end", address=provider.address, workspace=workspace)
        self.pressure(provider, consumer, directory, browser, mode="burst")
        self.pressure(provider, consumer, directory, browser, mode="queued")
        self.record("controller", "actual_browser_terminal_bounds", {"eight_attachments_ninth_no_effect": True,
                    "max_input_16384_exact": True, "burst_and_queued_cancellation_bounded": True})

    def pressure(self, provider, consumer, directory, browser, mode="burst"):
        observer = WorkspaceObserver(self, directory)
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer.observe_server()
        identifier = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, identifier, "stty -echo; printf 'BOUND_'; printf 'READY\\n'\n")
        self.read_until(consumer, identifier, b"BOUND_READY")
        consumer.call("terminal_send", attachment=identifier, message={"type":"bytes","data":[81]*16385}, ok=False)
        self.send(consumer, identifier, "stty -icanon; printf 'started' > pressure-start; sleep 20\n")
        self.until((directory/workspace/"pressure-start").exists, "real finite input stall did not start")
        result = browser.call("terminal_input_pressure", identifier, mode)
        before = result["before"]
        assert result["seconds"] < 6.25, result
        assert before["pending"] > 0 and before["rejected"] == 0, result
        if mode == "queued":
            assert before["accepted"] >= 16, result
        assert before["terminal"]["active_operations"] == 1, result
        assert result["after"]["accepted"] + result["after"]["rejected"] == 1024, result
        assert result["terminal"]["active_operations"] == result["terminal"]["attachment_handles"] == 0
        self.until(lambda: provider.call("terminal_status")["attachment_process_owners"] == 0,
                   "input pressure retained browser provider attachment", seconds=7)
        assert workspace in consumer.call("terminal_list", address=provider.address)["workspaces"]
        consumer.call("terminal_end", address=provider.address, workspace=workspace)
        self.record("controller", "actual_browser_terminal_input_pressure", {"mode": mode,
            "oversized_input_rejected": True, "actual_pending_callers": before["pending"],
            "accepted_before_close": before["accepted"], "all_callers_settled": True,
            "detach_seconds": result["seconds"], "detach_result": result["result"],
            "workspace_retained_then_publicly_ended": True})

    def output_pressure(self, provider, consumer, directory):
        observer = WorkspaceObserver(self, directory)
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer.observe_server()
        identifier = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, identifier, "stty -echo; printf 'OUTPUT_'; printf 'READY\\n'\n")
        self.read_until(consumer, identifier, b"OUTPUT_READY")
        sibling = consumer.call("terminal_create", address=provider.address)["workspace"]
        sibling_id = consumer.call("terminal_attach", address=provider.address, workspace=sibling)["id"]
        failures = provider.call("terminal_status")["failed_operations"]
        before = provider.call("terminal_status")["operations"]
        producer = ('import os,sys,threading; '
                    'reader=threading.Thread(target=lambda: open("reverse-effect","w").write(sys.stdin.readline())); '
                    'reader.start(); open("output-start","w").write("started"); '
                    'os.write(1,b"BEGIN_PAYLOAD"); '
                    '[os.write(1,format(n,"08x").encode()+b"P"*16376) for n in range(1024)]; '
                    'os.write(1,b"END_PAYLOAD"); reader.join(); open("output-done","w").write("completed")')
        self.send(consumer, identifier, "python3 -c '" + producer + "'\n")
        self.until((directory/workspace/"output-start").exists, "real output producer did not start")
        self.until(lambda: provider.call("terminal_status")["channel_buffers"]["terminal_send_bytes"] > 0,
                   "unread browser output did not backpressure the provider")
        started = time.monotonic()
        self.send(consumer, sibling_id, "stty -echo; printf executed > sibling-effect; printf 'SIBLING_'; printf 'READY\\n'\n")
        self.read_until(consumer, sibling_id, b"SIBLING_READY")
        echo_seconds = time.monotonic() - started
        assert echo_seconds < 5
        assert (directory/sibling/"sibling-effect").read_bytes() == b"executed"
        self.send(consumer, sibling_id, "printf started > interrupt-started; sleep 30; printf forbidden > interrupt-finished\n")
        self.until((directory/sibling/"interrupt-started").exists, "foreground command did not start")
        self.send(consumer, sibling_id, "\x03")
        self.send(consumer, sibling_id, "printf 'CTRL_'; printf 'C_DONE\\n'\n")
        self.read_until(consumer, sibling_id, b"CTRL_C_DONE")
        assert not (directory/sibling/"interrupt-finished").exists()
        # A separate reader in the same PTY can consume input while its writer is blocked.
        self.send(consumer, identifier, "reverse\n")
        self.until(lambda: (directory/workspace/"reverse-effect").is_file()
                   and (directory/workspace/"reverse-effect").read_bytes() == b"reverse\n",
                   "stopped browser output blocked input to the original terminal program")
        assert (directory/workspace/"reverse-effect").read_bytes() == b"reverse\n"
        assert not (directory/workspace/"output-done").exists(), "finite output must still be blocked before reading resumes"
        status = provider.call("terminal_status")
        assert status["enabled"] and status["failed_operations"] == failures
        assert consumer.call("terminal_status")["active_operations"] == 2
        assert status["channel_buffers"]["terminal_send_bytes"] > 0, "the output reader is still stopped during interaction"
        original = {(row["channel"], row["transport"]["connection"], row["transport"]["stream"])
                    for row in before}
        assert original == {(row["channel"], row["transport"]["connection"], row["transport"]["stream"])
                            for row in status["operations"]}
        output = consumer.browser.call("terminal_output_collect", identifier, actor=consumer.actor)
        expected = b"".join(format(n, "08x").encode() + b"P" * 16376 for n in range(1024))
        assert output["bytes"] == len(expected) and output["sha256"] == hashlib.sha256(expected).hexdigest(), \
            "resumed output must be exact, ordered and nonduplicated"
        self.until((directory/workspace/"output-done").exists, "finite producer did not finish after resume")
        self.send(consumer, sibling_id, 'python3 -c \'import os; open("cancel-start","w").write("started"); [os.write(1,b"S"*16384) for _ in range(1024)]; open("cancel-done","w").write("completed")\'\n')
        self.until((directory/sibling/"cancel-start").exists, "cancellation producer did not start")
        self.until(lambda: provider.call("terminal_status")["channel_buffers"]["terminal_send_bytes"] > 0,
                   "cancellation attachment did not reach actual output pressure")
        started = time.monotonic()
        consumer.call("terminal_cancel", attachment=sibling_id)
        cancel_seconds = time.monotonic() - started
        assert cancel_seconds < 6.25
        self.until(lambda: provider.call("terminal_status")["attachment_process_owners"] == 1,
                   "cancelled stopped-output attachment retained a provider process", seconds=7)
        self.send(consumer, identifier, "printf survived > survived-cancel; printf 'ORIGINAL_'; printf 'SURVIVED\\n'\n")
        self.read_until(consumer, identifier, b"ORIGINAL_SURVIVED")
        assert (directory/workspace/"survived-cancel").read_bytes() == b"survived"
        started = time.monotonic()
        detached = consumer.call("terminal_detach", attachment=identifier)
        elapsed = time.monotonic() - started
        assert elapsed < 6.25 and not detached["failed"] and not detached["workspace_ended"]
        self.until(lambda: provider.call("terminal_status")["attachment_process_owners"] == 0,
                   "resumed browser output retained a provider process", seconds=7)
        assert (directory/workspace/"output-done").read_bytes() == b"completed"
        self.until((directory/sibling/"cancel-done").exists, "cancel ended the retained finite job")
        assert workspace in consumer.call("terminal_list", address=provider.address)["workspaces"]
        consumer.call("terminal_end", address=provider.address, workspace=workspace)
        consumer.call("terminal_end", address=provider.address, workspace=sibling)
        self.record("controller", "actual_browser_terminal_output_pressure", {"produced_bytes": 16777216,
                    "reader_stopped_during_interaction": True, "sibling_echo_seconds": echo_seconds,
                    "ctrl_c_as_business_input": True, "reverse_input_executed": True,
                    "original_streams": True, "resumed_bytes_exact": True,
                    "output_read": output,
                    "detach_seconds": elapsed, "cancel_seconds": cancel_seconds, "original_survived_cancel": True,
                    "retained_job_completed": True, "workspaces_publicly_ended": True})

    def contact_isolation(self):
        configure_local_resources(self, self.args, owner_factory=register_process)
        # Keep the offline dial owned by this request, not background standby.
        configuration = json.loads(self.native_configuration.read_text())
        configuration.update(udp_direct_disabled=True, tcp_direct_disabled=True,
                             maintenance=dict(standby_member_limit=0))
        self.native_configuration.write_text(json.dumps(configuration))
        provider = OwnedNode(self, "healthy-provider")
        offline = self.member(provider, "offline-provider")
        directory = self.private / "healthy-terminal"
        provider.call("terminal_enable", directory=str(directory))
        offline.call("terminal_enable", directory=str(self.private / "offline-terminal"))
        offline.call("service_sync", address=provider.address)
        browser = self.browser()
        invitation = self.private / "browser-terminal-invitation"
        provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        status = browser.call("start", "join", self.configuration, invitation.read_text())
        assert browser.call("request_join", False) == "Complete"
        browser.call("sync_services", provider.identity)
        consumer = BrowserTerminalNode(browser, status["id"])
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        first = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, first, "stty -echo; printf 'CONTACT_'; printf 'READY\\n'\n")
        self.read_until(consumer, first, b"CONTACT_READY")
        offline.close()
        started = browser.call("terminal_contact_start", offline.identity)
        assert started["dialStarted"] and not started["settled"], started
        begin = time.monotonic()
        with ThreadPoolExecutor(max_workers=2) as workers:
            listed = workers.submit(consumer.call, "terminal_list", address=provider.address)
            attached = workers.submit(consumer.call, "terminal_attach", address=provider.address, workspace=workspace)
            assert workspace in listed.result(timeout=5)["workspaces"]
            second = attached.result(timeout=5)["id"]
        elapsed = time.monotonic() - begin
        pending = browser.call("terminal_contact_state")
        assert not pending["settled"] and pending["terminal"]["active_operations"] == 3, pending
        self.send(consumer, second, "printf 'CONTACT_'; printf 'PARALLEL\\n'\n")
        self.read_until(consumer, first, b"CONTACT_PARALLEL")
        self.read_until(consumer, second, b"CONTACT_PARALLEL")
        # Public browser cancellation before an attachment id exists is global.
        # It releases A and both B attachments; the workspaces remain retained.
        browser.call("stop_terminals")
        cancelled = browser.call("terminal_contact_state")
        assert cancelled["settled"] and not cancelled["ok"], cancelled
        assert cancelled["terminal"]["active_operations"] == cancelled["terminal"]["attachment_handles"] == 0
        assert workspace in consumer.call("terminal_list", address=provider.address)["workspaces"]
        resumed = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, resumed, "printf 'CONTACT_'; printf 'AFTER_CANCEL\\n'\n")
        self.read_until(consumer, resumed, b"CONTACT_AFTER_CANCEL")
        assert not consumer.call("terminal_detach", attachment=resumed)["failed"]
        consumer.call("terminal_end", address=provider.address, workspace=workspace)
        self.record("controller", "terminal_contacts_isolated_by_peer", {
            "offline_actual_dial_started": True, "parallel_public_list_and_attach": True,
            "healthy_seconds": elapsed, "offline_still_pending": True,
            "same_peer_attachments_both_received_output": True,
            "global_cancel_released_pending_and_attachment_owners": True,
            "healthy_peer_reattached_after_cancel": True})

    def pair_replacement(self, provider, consumer, directory):
        """A reset control stream replaces only its pair on the healthy member."""
        shells = []
        for _ in range(2):
            workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
            attachment = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
            self.send(consumer, attachment, "stty -echo; printf '%s' $$ > shell; printf 'before\\n' > observed; printf 'PAIR_'; printf 'READY\\n'\n")
            self.read_until(consumer, attachment, b"PAIR_READY")
            shells.append((attachment, workspace, (directory/workspace/"shell").read_bytes()))
        before = consumer.call("terminal_status")["operations"]
        a, b = [next(row for row in before if row["id"] == attachment) for attachment, _, _ in shells]
        assert a["transport"]["connection"] == b["transport"]["connection"]
        provider_before = provider.call("terminal_status")["operations"]
        provider_a = next(row for row in provider_before
                          if row["transport"]["control_stream"] == str(a["transport"]["control_stream"]))
        assert provider.call("test_interrupt_terminal_control", attachment=provider_a["id"])["interrupted"]
        for attachment, _, _ in reversed(shells):
            self.send(consumer, attachment, "printf '%s' $$ > shell-after; printf 'after\\n' >> observed; printf 'PAIR_'; printf 'AFTER\\n'\n")
            received = self.read_until(consumer, attachment, b"PAIR_AFTER")
            assert received.count(b"PAIR_AFTER") == 1
            for _ in range(3):
                reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
                assert reply["attached"], reply
                assert b"PAIR_AFTER" not in bytes(reply.get("message", {}).get("data", []))
        after = consumer.call("terminal_status")["operations"]
        provider_after = provider.call("terminal_status")["operations"]
        for index, (attachment, workspace, shell) in enumerate(shells):
            old = (a, b)[index]
            current = next(row for row in after if row["id"] == attachment)
            old_provider = next(row for row in provider_before
                                if row["transport"]["control_stream"] == str(old["transport"]["control_stream"]))
            current_provider = next(row for row in provider_after if row["id"] == old_provider["id"])
            assert current_provider["channel"] == old_provider["channel"]
            assert current_provider["transport"]["connection"] == old_provider["transport"]["connection"]
            assert current_provider["transport"]["control_stream"] == str(current["transport"]["control_stream"])
            assert current["transport"]["connection"] == old["transport"]["connection"]
            assert not current["carrier_closed"]
            for key in ["stream", "control_stream"]:
                assert (current["transport"][key] == old["transport"][key]) == (index == 1), (old, current)
            assert (directory/workspace/"shell-after").read_bytes() == shell
            assert (directory/workspace/"observed").read_bytes() == b"before\nafter\n"
            assert not consumer.call("terminal_detach", attachment=attachment)["failed"]
            assert consumer.call("terminal_end", address=provider.address, workspace=workspace)["ended"]
        self.record("controller", "terminal_control_pair_replaced_on_healthy_browser_member", {
            "same_member_connection": True, "same_shells": True, "exact_input_and_output": True,
            "affected_pair_replaced": True, "sibling_pair_unchanged": True,
            "before": before, "after": after, "provider_before": provider_before, "provider_after": provider_after})

    def recovery_retry(self):
        self.poll_seconds = .1
        cancelling = self.case == "recovery-cancel"
        expiring = self.case == "recovery-expiry"
        retry_ms = 5000 if cancelling else 1000
        configure_local_resources(self, self.args, owner_factory=register_process)
        configured = json.loads(self.native_configuration.read_text())
        blackout = RelayBlackout(self, configured["replacement"][0]["url"])
        configured["replacement"][0]["url"] = blackout.url
        # Idle retention is not the fault under test. Keep the member used by
        # create available until attach opens its paired business streams.
        configured.update(udp_direct_disabled=True, tcp_direct_disabled=True,
                          maintenance=dict(standby_member_limit=1, exploration_interval_ms=60000,
                                           contact_timeout_ms=10000))
        self.native_configuration.write_text(json.dumps(configured))
        self.configuration = json.dumps(dict(rtc_enabled=False, relays=[blackout.url],
            maintenance=dict(contact_timeout_ms=10000, path_retry_base_ms=retry_ms,
                             exploration_interval_ms=60000)))
        provider = OwnedNode(self, "recovery-provider")
        directory = self.private / "recovery-terminal"
        provider.call("terminal_enable", directory=str(directory))
        browser = self.browser()
        invitation = self.private / "recovery-invitation"
        provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        status = browser.call("start", "join", self.configuration, invitation.read_text())
        assert browser.call("request_join", False) == "Complete"
        browser.call("sync_services", provider.identity)
        consumer = BrowserTerminalNode(browser, status["id"])
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer = WorkspaceObserver(self, directory)
        observer.observe_server()
        attachment = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, attachment, "stty -echo; printf '%s' $$ > shell-before; printf 'before\\n' > observed; printf 'RECOVERY_'; printf 'READY\\n'\n")
        self.read_until(consumer, attachment, b"RECOVERY_READY")
        shell = (directory/workspace/"shell-before").read_bytes()
        before = provider.call("terminal_status")
        channel = next(flow["channel"] for flow in before["operations"] if flow["channel"])
        if expiring:
            producer = ('import sys; sys.stdout.buffer.write(b"EXPIRY_UNREAD_BEGIN" + '
                        'b"".join(format(n,"08x").encode()+b"T"*1016 for n in range(1024))); '
                        'sys.stdout.buffer.flush()')
            self.send(consumer, attachment, "python3 -c '" + producer + "'\n")
            self.until(lambda: browser.call("forwarding_status")["channel_buffers"]["terminal_receive_bytes"] > 0,
                       "the browser must hold accepted unread terminal bytes before the outage")
            retained_before = browser.call("forwarding_status")["channel_buffers"]["terminal_receive_bytes"]
            assert retained_before > 0
        assert browser.call("terminal_recovery_watch")
        started = time.monotonic()
        blackout.paused.set()
        try:
            def attempted_again():
                current = browser.call("terminal_recovery_state")
                assert current["terminal"]["active_operations"] == 1, current
                if cancelling:
                    return bool(current["dials"] and current["dials"][0].get("result") == "failed")
                return len(current["dials"]) >= 2

            self.until(attempted_again,
                       "a failed first dial must retry the original terminal attachment", seconds=80)
            waiting = browser.call("terminal_recovery_state")
            first = waiting["dials"][0]
            assert first["result"] == "failed" and first["reason"] == "transport", waiting
            assert 59000 <= first["budgetMs"] <= 60000, first
            assert waiting["terminal"]["active_operations"] == waiting["terminal"]["attachment_handles"] == 1
            paused = blackout.snapshot()
            assert paused["paused_waits"] > 0 and paused["forwarded_bytes"] > 0, paused
            if cancelling:
                assert len(waiting["dials"]) == 1, waiting
                self.send(consumer, attachment, "printf 'cancelled\\n' >> observed\n")
                cancel_started = time.monotonic()
                cancelled = consumer.call("terminal_cancel", attachment=attachment)
                cancel_seconds = time.monotonic() - cancel_started
                assert cancel_seconds < 2 and cancelled["cancelled"], cancelled
                blackout.paused.clear()
                time.sleep(retry_ms/1000 + .25)
                stopped = browser.call("terminal_recovery_state")
                assert stopped["terminal"]["active_operations"] == stopped["terminal"]["attachment_handles"] == 0
                assert len(stopped["dials"]) == 1, stopped
                assert (directory/workspace/"observed").read_bytes() == b"before\n"
                assert observer.is_alive(), "cancelling an attachment must retain its workspace"
                assert workspace in consumer.call("terminal_list", address=provider.address)["workspaces"]
                self.record("controller", "terminal_retry_cancelled_during_peer_backoff", {
                    "cancel_seconds": cancel_seconds, "configured_retry_ms": retry_ms,
                    "first_failed_route": first, "later_dials": 0,
                    "queued_input_not_executed_after_transport_restored": True,
                    "workspace_retained": True, "same_peer_setup_queue_released": True})
                return
            second = waiting["dials"][1]
            assert second["startedMs"] - first["endedMs"] >= retry_ms - 50, waiting
            assert abs((first["startedMs"] + first["budgetMs"])
                       - (second["startedMs"] + second["budgetMs"])) <= 100, waiting
            if expiring:
                self.send(consumer, attachment, "printf 'expired\\n' >> observed\n")
                remaining_started = time.monotonic()
                # Expiry must drain accepted output, so its owner may remain
                # active until the application resumes reading after the deadline.
                time.sleep(second["budgetMs"]/1000 + .2)
                received = bytearray()
                read_deadline = time.monotonic() + 2.5
                while time.monotonic() < read_deadline:
                    reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
                    if reply.get("message", {}).get("type") == "bytes":
                        received.extend(reply["message"]["data"])
                        assert len(received) <= 1024 * 1024 + 65536
                    if not reply.get("attached"):
                        break
                assert not reply.get("attached") and reply["failed"], reply
                remaining_seconds = time.monotonic() - remaining_started
                assert second["budgetMs"]/1000 - 2 <= remaining_seconds <= second["budgetMs"]/1000 + 3
                marker = b"EXPIRY_UNREAD_BEGIN"
                assert received.count(marker) == 1, received[:100]
                payload = received[received.index(marker) + len(marker):]
                expected = b"".join(format(n, "08x").encode() + b"T" * 1016 for n in range(1024))
                assert len(payload) >= retained_before and payload == expected[:len(payload)], \
                    "accepted unread output must drain in order without duplication before failure"
                detached = consumer.call("terminal_detach", attachment=attachment)
                assert detached["failed"] and not detached["workspace_ended"], detached
                blackout.paused.clear()
                self.until(lambda: provider.call("terminal_status")["attachment_process_owners"] == 0,
                           "provider's retained attachment must also expire", seconds=5)
                assert (directory/workspace/"observed").read_bytes() == b"before\n"
                assert observer.is_alive(), "recovery expiry must retain its workspace"
                self.record("controller", "terminal_retry_expires_at_original_deadline", {
                    "first_failed_route": first, "second_attempt": second,
                    "same_original_deadline": True, "remaining_seconds": remaining_seconds,
                    "retained_before_outage": retained_before, "ordered_output_before_failure": len(payload),
                    "failed_reported_after_recovery_expiry": True,
                    "queued_input_not_executed": True, "workspace_retained": True})
                return
            self.send(consumer, attachment, "printf '%s' $$ > shell-after; printf 'recovered\\n' >> observed; printf 'RECOVERY_'; printf 'ONCE\\n'\n")
        finally:
            blackout.paused.clear()
        # Relay reconnection may itself be in backoff. Keep the original
        # channel window, then allow the ordinary application read to finish.
        delivered = bytearray()
        deadline = time.monotonic() + second["budgetMs"] / 1000 + 5
        while b"RECOVERY_ONCE" not in delivered and time.monotonic() < deadline:
            reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
            assert reply.get("attached"), reply
            if reply.get("message", {}).get("type") == "bytes":
                delivered.extend(reply["message"]["data"])
        assert delivered.count(b"RECOVERY_ONCE") == 1, bytes(delivered)
        restored = browser.call("terminal_recovery_state")["dials"][1]
        assert restored["result"] == "succeeded", restored
        assert restored["endedMs"] <= first["startedMs"] + first["budgetMs"] + 100, restored
        # A later read must not deliver the same confirmed application bytes.
        for _ in range(3):
            reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
            if reply.get("message", {}).get("type") == "bytes":
                delivered.extend(reply["message"]["data"])
        assert delivered.count(b"RECOVERY_ONCE") == 1, bytes(delivered)
        assert (directory/workspace/"observed").read_bytes() == b"before\nrecovered\n"
        assert (directory/workspace/"shell-after").read_bytes() == shell
        after = provider.call("terminal_status")
        assert after["attachment_process_owners"] == 1
        assert next(flow["channel"] for flow in after["operations"] if flow["channel"]) == channel
        assert not consumer.call("terminal_detach", attachment=attachment)["failed"]
        assert observer.is_alive(), "detaching the recovered channel must retain its workspace"
        ended = consumer.call("terminal_end", address=provider.address, workspace=workspace)
        assert ended["ended"] is True and ended["workspace"] == workspace, ended
        self.until(lambda: not observer.is_alive(), "ending the last workspace must stop its tmux server")
        self.record("controller", "terminal_retry_retains_original_channel", {
            "same_attachment": attachment, "same_provider_channel": channel,
            "same_shell": True, "exactly_once_input_and_output": True,
            "workspace_retained_after_detach": True,
            "last_workspace_ended": True,
            "first_failed_route": first, "second_attempt": restored,
            "same_original_deadline": True, "configured_retry_ms": retry_ms,
            "outage_and_recovery_seconds": time.monotonic() - started,
            "relay_blackout": paused})

    def member_replacement(self):
        """Use an admitted browser handle after its whole member QUIC expires."""
        configure_local_resources(self, self.args, owner_factory=register_process)
        configured = json.loads(self.native_configuration.read_text())
        blackout = RelayBlackout(self, configured["replacement"][0]["url"])
        configured["replacement"][0]["url"] = blackout.url
        configured.update(udp_direct_disabled=True, tcp_direct_disabled=True,
                          maintenance=dict(standby_member_limit=1, exploration_interval_ms=60000,
                                           contact_timeout_ms=10000))
        self.native_configuration.write_text(json.dumps(configured))
        self.configuration = json.dumps(dict(rtc_enabled=False, relays=[blackout.url],
            maintenance=dict(contact_timeout_ms=10000, exploration_interval_ms=60000)))
        provider = OwnedNode(self, "member-replacement-provider")
        directory = self.private / "terminal"
        provider.call("terminal_enable", directory=str(directory))
        browser = self.browser()
        invitation = self.private / "invitation"
        provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        status = browser.call("start", "join", self.configuration, invitation.read_text())
        assert browser.call("request_join", False) == "Complete"
        browser.call("sync_services", provider.identity)
        consumer = BrowserTerminalNode(browser, status["id"])
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer = WorkspaceObserver(self, directory)
        observer.observe_server()
        attachment = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, attachment, "stty -echo; printf '%s' $$ > shell-before; printf 'before\\n' > observed; printf 'MIO245_'; printf 'READY\\n'\n")
        self.read_until(consumer, attachment, b"MIO245_READY")
        workspace_path = directory / workspace
        shell = (workspace_path / "shell-before").read_bytes()

        def carrier():
            return next(flow for flow in provider.call("terminal_status")["operations"] if flow["channel"])

        before = carrier()
        browser_connection = consumer.call("terminal_status")["operations"][0]["transport"]["connection"]

        def closed_original_carrier():
            current = consumer.call("terminal_status")
            assert current["active_operations"] == current["attachment_handles"] == 1, current
            operation, = current["operations"]
            assert operation["id"] == attachment and operation["transport"]["connection"] == browser_connection
            return operation["carrier_closed"]

        blackout.paused.set()
        try:
            self.send(consumer, attachment, "printf '%s' $$ > shell-after; printf 'recovered\\n' >> observed; printf 'MIO245_'; printf 'RECOVERED\\n'\n")
            self.until(closed_original_carrier,
                       "the original browser QUIC must close while still blackholed", seconds=40)
            blocked = blackout.snapshot()
            assert blocked["paused_waits"] > 0 and blocked["forwarded_bytes"] > 0, blocked
            assert (workspace_path / "observed").read_bytes() == b"before\n"
        finally:
            blackout.paused.clear()

        output = bytearray()
        end = time.monotonic() + 50
        while b"MIO245_RECOVERED" not in output and time.monotonic() < end:
            reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
            assert reply["attached"], reply
            if reply.get("message", {}).get("type") == "bytes":
                output.extend(reply["message"]["data"])
        for _ in range(3):
            reply = consumer.call("terminal_read", attachment=attachment, timeout_ms=100)
            assert reply["attached"], reply
            if reply.get("message", {}).get("type") == "bytes":
                output.extend(reply["message"]["data"])
        assert output.count(b"MIO245_RECOVERED") == 1, output
        after = carrier()
        assert before["channel"] == after["channel"]
        assert before["transport"]["connection"] != after["transport"]["connection"], (before, after)
        assert (workspace_path / "shell-after").read_bytes() == shell
        assert (workspace_path / "observed").read_bytes() == b"before\nrecovered\n"
        assert not consumer.call("terminal_detach", attachment=attachment)["failed"]
        assert consumer.call("terminal_end", address=provider.address, workspace=workspace)["ended"]
        self.until(lambda: not observer.is_alive(), "last workspace must exit")
        self.record("controller", "terminal_member_replacement_retains_the_browser_handle", {
            "attachment": attachment, "channel": after["channel"], "same_shell": True,
            "exact_input_and_output": True, "relay_blackout": blocked,
            "original_browser_quic_closed_during_blackout": browser_connection,
            "before": before["transport"]["connection"], "after": after["transport"]["connection"]})

    def scenario(self):
        if self.case == "member-replacement":
            self.member_replacement()
            return
        if self.case in {"recovery-retry", "recovery-cancel", "recovery-expiry"}:
            self.recovery_retry()
            return
        if self.case == "contact-isolation":
            self.contact_isolation()
            return
        if self.case == "browser-open":
            self.browser()
            self.record("controller", "actual_browser_launch_entry", {"owned_chromium_opened": True, "sdk_started": False})
            return
        if self.case in {"access-policy", "access-scope", "access-expiry"}:
            BrowserAccess(self, BrowserTerminalNode).run()
            return
        if self.case == "guests":
            self.guests()
            return
        configure_local_resources(self, self.args, owner_factory=register_process)
        provider = OwnedNode(self, "provider")
        directory = self.private / "browser-terminal"
        provider.call("terminal_enable", directory=str(directory))
        browser = self.browser()
        invitation = self.private / "browser-invitation"
        provider.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        status = browser.call("start", "join", self.configuration, invitation.read_text())
        assert status["id"] != provider.identity
        assert browser.call("request_join", False) == "Complete"
        if self.case != "entry":
            browser.call("sync_services", provider.identity)
        consumer = BrowserTerminalNode(browser, status["id"])
        self.record("controller", "independent_terminal_wasm_admission", {"distinct_identity":True,"real_admission":True,"service_sync":self.case != "entry"})
        if self.case == "pair-replacement":
            self.pair_replacement(provider, consumer, directory)
            return
        if self.case == "output-pressure":
            self.output_pressure(provider, consumer, directory)
            return
        if self.case in {"pressure", "pressure-burst", "pressure-queued"}:
            self.pressure(provider, consumer, directory, browser, mode="queued" if self.case == "pressure-queued" else "burst")
            return
        if self.case == "bounds":
            self.bounds(provider, consumer, directory, browser)
            return
        self.workspaces(provider, consumer, directory)
        if self.case == "entry":
            return
        observer = WorkspaceObserver(self, directory)
        workspace = consumer.call("terminal_create", address=provider.address)["workspace"]
        observer.observe_server()
        attachment = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, attachment, "stty -echo; printf 'TAB_'; printf 'READY\\n'\n")
        self.read_until(consumer, attachment, b"TAB_READY")
        self.send(consumer, attachment, "printf 'started' > tab-start; (sleep 1; printf 'retained-tab-work' > tab-done) &\n")
        self.until((directory/workspace/"tab-start").exists, "actual tab-owned job did not start")
        assert browser.call("close_tab")["closedWithoutSdkClose"]
        self.until((directory/workspace/"tab-done").exists, "actual tab close ended retained work")
        assert (directory/workspace/"tab-done").read_bytes() == b"retained-tab-work"
        reopened = browser.call("start", "start", self.configuration, None)
        assert reopened["id"] == status["id"]
        consumer = BrowserTerminalNode(browser, reopened["id"])
        assert workspace in consumer.call("terminal_list", address=provider.address)["workspaces"]
        attachment = consumer.call("terminal_attach", address=provider.address, workspace=workspace)["id"]
        self.send(consumer, attachment, "printf 'REATTACHED_'; printf 'TAB\\n'; cat tab-done\n")
        self.read_until(consumer, attachment, b"retained-tab-work")
        detached = consumer.call("terminal_detach", attachment=attachment)
        assert detached == {"attached":False,"workspace_ended":False,"failed":False}
        assert consumer.call("terminal_end", address=provider.address, workspace=workspace)["ended"]
        self.until(lambda: provider.call("terminal_status")["active_operations"] == 0
                   and provider.call("terminal_status")["attachment_process_owners"] == 0,
                   "old and new tab terminal owners did not settle", seconds=6.25)
        self.record("controller", "actual_closed_tab_retains_workspace", {"no_awaited_sdk_close":True,"same_saved_identity":True,
                    "same_workspace_reattached":True,"background_job_retained":True,"all_provider_owners_settled":True})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--source-receipt", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--relay-binary", type=Path, required=True)
    parser.add_argument("--relay-receipt", type=Path, required=True)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--browser-receipt", type=Path, required=True)
    parser.add_argument("--chromium", type=Path, default=Path("/home/js/.cache/ms-playwright/chromium-1243/chrome-linux64/chrome"))
    parser.add_argument("--case", default="tab")
    parser.add_argument("--reuse-controller-sources", type=Path, help="Reuse verified snapshots from a settled prior run")
    parser.add_argument("--current-builds", action="store_true", help="Verify selected sources of supplied current build receipts")
    BrowserRunner(parser.parse_args()).run()
