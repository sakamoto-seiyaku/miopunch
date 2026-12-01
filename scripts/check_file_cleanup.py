#!/usr/bin/env python3
"""Check real paused-file operations and independently read their storage effects."""
import hashlib
import json
from pathlib import Path
import signal
import time

from check_file_persistence import PersistenceRunner
from check_file_results import main


class CleanupRunner(PersistenceRunner):
    def share(self, sender, receiver, *paths):
        group = sender.call("file_share_send", peer=receiver.node, paths=list(map(str, paths)))["group"]
        status = next(row for row in sender.call("file_shares_status")["groups"] if row["id"] == group)
        return group, [item["task_id"] for item in status["items"]]

    def pause(self, sender, receiver, task, size):
        a = self.wait_task(sender, task, terminal=False, state="paused")
        b = self.wait_task(receiver, task, terminal=False, state="paused")
        assert 0 < b["bytes"] < size and a["attempts"] == b["attempts"] == 1, (a, b)
        assert a["receipt"] is None and b["receipt"] is None
        return a, b

    def wait_removed(self, receiver, task, still_exists):
        deadline = time.monotonic() + 30
        while self.task(receiver, task) is not None or still_exists():
            assert time.monotonic() < deadline, self.task(receiver, task)
            time.sleep(0.1)

    def wait_restart_required(self, sender, task):
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            status = self.task(sender, task)
            if status and status["state"] == "paused" and status["error"] == "restart_required":
                assert status["attempts"] == 1 and status["resumed_bytes"] == 0 and status["receipt"] is None, status
                return status
            time.sleep(0.1)
        raise AssertionError(self.task(sender, task))

    def native(self):
        if self.args.case == "guest":
            return self.guest()
        if self.args.case == "guest-original":
            return self.guest_original()
        if self.args.case in ("clear-intent", "unknown-entry"):
            return self.cleanup_fence(self.args.case)
        receiver, sender = self.paired("cleanup-native")
        folder = Path(self.enable(receiver, "cleanup-native"))
        assert not sender.call("files_status")["enabled"]
        terminal = self.terminal(sender, receiver)
        self.echo(sender, terminal, "before_file_cleanup")

        size = 12 * 1024**2 + 19
        source, _ = self.generate(sender, "abandoned.bin", size)
        directory = Path(self.path("清理不影响成品", False))
        leaf = directory / "原文件" / "nested.txt"
        leaf.parent.mkdir(parents=True)
        leaf.write_bytes(b"directory payload")
        (directory / "空目录").mkdir()
        receiver.call("file_cut_after", name="abandoned.bin", after=256 * 1024, permanent=True)
        group, (abandoned, saved) = self.share(sender, receiver, source, directory)
        _, prefix = self.pause(sender, receiver, abandoned, size)
        stage = Path(prefix["local_path"])
        with Path(source).open("rb") as original:
            assert stage.read_bytes() == original.read(prefix["bytes"])

        sent, received = self.complete_pair(sender, receiver, saved, 1)
        complete = folder / directory.name
        assert Path(received["local_path"]) == complete and sent["receipt"]["saved_name"] == directory.name
        assert sorted(path.relative_to(complete).as_posix() for path in complete.rglob("*")) == ["原文件", "原文件/nested.txt", "空目录"]
        assert (complete / leaf.relative_to(directory)).read_bytes() == leaf.read_bytes()

        allowed = dict(members=True, guests=True, allowed=[], denied=[])
        denial = receiver.call("service_rule", provider=receiver.node, service="files", previous=None,
                               rule=dict(allowed, denied=[sender.node]))["revision"]
        sender.call("service_sync", address=receiver.address)
        receiver.process.send_signal(signal.SIGSTOP)
        try:
            assert sender.call("file_abandon", task=abandoned)["removed"]
            assert self.task(sender, abandoned) is None
            current = next(row for row in sender.call("file_shares_status")["groups"] if row["id"] == group)
            assert [item["task_id"] for item in current["items"]] == [saved]
            assert stage.is_file() and stage.stat().st_size == prefix["bytes"]
        finally:
            receiver.process.send_signal(signal.SIGCONT)
        # A reachable member is not enough while its Files permission is denied.
        assert receiver.call("ping", address=sender.address)["reply"] == "PONG"
        time.sleep(11)
        assert self.task(receiver, abandoned) == prefix and stage.exists()
        receiver.call("service_rule", provider=receiver.node, service="files", previous=denial, rule=allowed)
        sender.call("service_sync", address=receiver.address)
        self.wait_removed(receiver, abandoned, stage.exists)
        assert not (folder / "abandoned.bin").exists()
        assert sender.call("file_abandon", task=saved)["removed"] and self.task(sender, saved) is None
        assert (complete / leaf.relative_to(directory)).read_bytes() == b"directory payload"
        assert self.task(receiver, saved)["receipt"] == received["receipt"]
        self.echo(sender, terminal, "after_independent_cleanup")
        self.record(receiver.label, "abandoned_offline_share_half_removed", {
            "task": abandoned, "bytes": prefix["bytes"], "saved_receipt": received["receipt"],
        })

        root = Path(self.path("中断的目录", False))
        (root / "子目录").mkdir(parents=True)
        (root / "开始.txt").write_bytes(b"retained tree")
        source, _ = self.generate(sender, str(Path(root.name) / "子目录" / "large.bin"), size)
        receiver.call("file_cut_after", name=root.name, after=256 * 1024, permanent=True)
        _, (cleared,) = self.share(sender, receiver, root)
        _, prefix = self.pause(sender, receiver, cleared, size + len(b"retained tree"))
        stage = Path(prefix["local_path"])
        partial = stage / "子目录" / "large.bin"
        assert partial.is_file() and partial.stat().st_size > 0
        with Path(source).open("rb") as original:
            assert partial.read_bytes() == original.read(partial.stat().st_size)
        sender.stop()
        self.hosts.remove(sender)
        # Allow a reconciliation round with the original identity offline.
        time.sleep(11)
        assert self.task(receiver, cleared) == prefix and partial.exists()
        sender = self.reopen_native(sender, "sender-retained")
        assert self.task(sender, cleared)["state"] == "paused"
        assert receiver.call("ping", address=sender.address)["reply"] == "PONG"
        # The same authorized identity after restart still retains the task.
        time.sleep(11)
        assert self.task(receiver, cleared) == prefix and partial.exists()
        sender.call("file_check_result", task=cleared)
        checked = self.wait_task(sender, cleared, terminal=False, state="paused")
        assert checked["attempts"] == 1 and self.task(receiver, cleared) == prefix

        # Clear from a reopened receiver with no live writer or original default.
        receiver.stop()
        self.hosts.remove(receiver)
        receiver = self.reopen_native(receiver, "receiver-clears")
        assert not receiver.call("files_status")["enabled"]
        assert receiver.call("file_clear_partial", task=cleared)["removed"]
        assert self.task(receiver, cleared) is None and not stage.exists()
        assert not (folder / root.name).exists() and (complete / leaf.relative_to(directory)).is_file()
        receiver.stop()
        self.hosts.remove(receiver)
        receiver = self.reopen_native(receiver, "clear-is-durable")
        receiver.call("files_enable", directory=str(folder))
        sender.call("service_sync", address=receiver.address)
        Path(source).unlink()  # A confirmed clear precedes asking for the source again.
        sender.call("file_continue", task=cleared)
        restart = self.wait_restart_required(sender, cleared)
        assert self.task(receiver, cleared) is None and not stage.exists()
        self.record(receiver.label, "retained_restart_then_cleared_only_the_original_directory", {
            "task": cleared, "bytes": prefix["bytes"], "sender": restart,
        })

    def guest(self):
        receiver = self.native_creator("guest-cleanup-provider")
        folder = Path(self.enable(receiver, "guest-cleanup-provider"))
        invitation = self.path("guest-cleanup-files.json", False)
        receiver.call("guest_issue", path=invitation, provider=receiver.address, seconds=300)
        sender = self.start("guest-cleanup-sender", False, "join-guest", invitation)
        assert sender.call("guest_redeem")["stage"] == "GuestActive"
        scope = sender.call("guest_status")["scope"]
        size = 8 * 1024**2 + 19
        for revoke in (False, True):
            name = "revoked-guest.bin" if revoke else "authorized-guest.bin"
            source, _ = self.generate(sender, name, size)
            receiver.call("file_cut_after", name=name, after=256 * 1024, permanent=True)
            task = sender.call("file_send", address=receiver.address, path=source)["task"]
            self.wait_task(receiver, task, terminal=False, state="awaiting_approval")
            assert receiver.call("file_approve", task=task)["approved"]
            _, paused = self.pause(sender, receiver, task, size)
            stage = Path(paused["local_path"])
            with Path(source).open("rb") as original:
                assert stage.read_bytes() == original.read(paused["bytes"])
            if revoke:
                receiver.call("guest_revoke", invitation=scope["invitation"])
            assert sender.call("file_abandon", task=task)["removed"]
            if revoke:
                time.sleep(12)
                assert self.task(receiver, task) == paused and stage.exists()
            else:
                self.wait_removed(receiver, task, stage.exists)
            assert not (folder / name).exists()
            self.record(receiver.label, "scoped_guest_reconciliation", {
                "task": task, "retainedAfterRevocation": revoke, "size": paused["bytes"],
            })

    def guest_original(self):
        provider = self.native_creator("guest-original-provider")
        self.enable(provider, "guest-original-provider")
        short = Path(self.path("guest-original-short", False))
        long = Path(self.path("guest-original-long", False))
        provider.call("guest_issue", path=str(short), provider=provider.address, seconds=140)
        provider.call("guest_issue", path=str(long), provider=provider.address, seconds=280)
        guest = self.start("guest-original-sender", False, "join-guest", str(short))
        assert guest.call("guest_redeem")["stage"] == "GuestActive"
        original = guest.call("guest_status")["scope"]

        # A profile has one selected invitation. Independently redeem both
        # signed invitations using its same real key, then select the shorter.
        selector = Path(guest.directory) / "services.guest-invitation"
        guest.stop()
        self.hosts.remove(guest)
        selector.write_bytes(long.read_bytes())
        guest = self.reopen_native(guest, "long")
        assert guest.call("guest_redeem")["stage"] == "GuestActive"
        alternative = guest.call("guest_status")["scope"]
        assert original["invitation"] != alternative["invitation"]
        assert original["expires"] < alternative["expires"]
        guest.stop()
        self.hosts.remove(guest)
        selector.write_bytes(short.read_bytes())
        guest = self.reopen_native(guest, "short")
        assert guest.call("guest_status")["scope"]["invitation"] == original["invitation"]
        assert {grant["invitation"] for grant in provider.call("service_status")["guests"]
                if grant["guest"] == guest.node and not grant["ended"]} == {
            original["invitation"], alternative["invitation"],
        }

        size = 8 * 1024**2 + 19
        for revoke in (False, True):
            name = "revoked-short-grant.bin" if revoke else "short-grant.bin"
            source, _ = self.generate(guest, name, size)
            provider.call("file_cut_after", name=name, after=256 * 1024, permanent=True)
            task = guest.call("file_send", address=provider.address, path=source)["task"]
            self.wait_task(provider, task, terminal=False, state="awaiting_approval")
            assert provider.call("file_approve", task=task)["approved"]
            _, paused = self.pause(guest, provider, task, size)
            stage = Path(paused["local_path"])
            with Path(source).open("rb") as selected:
                assert stage.read_bytes() == selected.read(paused["bytes"])
            for node in (guest, provider):
                record = Path(node.directory) / "file-tasks-v1" / f"{task}.json"
                bound = json.loads(record.read_text())["checkpoint"]["identity"]["guest_grant"]
                self.record(node.label, "two_files_grants_one_identity", {
                    "task": task, "chosen": original["invitation"], "other": alternative["invitation"], "stored": bound,
                })
                assert bound == original["invitation"], (bound, original, alternative)
            if revoke:
                provider.call("guest_revoke", invitation=original["invitation"])
            assert guest.call("file_abandon", task=task)["removed"]
            if revoke:
                time.sleep(12)
                assert self.task(provider, task) == paused and stage.stat().st_size == paused["bytes"]
                self.record(provider.label, "other_invitation_did_not_extend_original_files_grant", {
                    "task": task, "kept": paused["bytes"],
                })
            else:
                self.wait_removed(provider, task, stage.exists)
                self.record(provider.label, "reverse_lookup_kept_exact_files_grant", {
                    "task": task, "cleared": paused["bytes"],
                })
            assert not (stage.parent / name).exists()
        assert any(grant["invitation"] == alternative["invitation"] and not grant["ended"]
                   for grant in provider.call("service_status")["guests"])

    def cleanup_fence(self, case):
        phase = "tree-entry" if case == "unknown-entry" else "clear-intent"
        name = "02-entry.bin" if phase == "tree-entry" else "原目录"
        with self.file_fence(phase, name) as fence:
            receiver, sender = self.paired("cleanup-fence")
        folder = Path(self.enable(receiver, "cleanup-fence"))
        root = Path(self.path("原目录", False))
        root.mkdir()
        (root / "01-before.txt").write_bytes(b"first committed tree entry")
        size = 8 * 1024**2 + 35
        self.generate(sender, f"{root.name}/02-entry.bin", size)
        if phase == "clear-intent":
            receiver.call("file_cut_after", name=root.name, after=256 * 1024, permanent=True)
        _, (task,) = self.share(sender, receiver, root)
        if phase == "clear-intent":
            self.pause(sender, receiver, task, size + len(b"first committed tree entry"))
            # The normal public operation is killed after its actual journal write.
            self.sequence += 1
            receiver.process.stdin.write(json.dumps(dict(id=self.sequence, op="file_clear_partial", task=task)) + "\n")
            receiver.process.stdin.flush()
        self.wait_fence(fence, phase)
        stage = self.native_partial(folder)
        self.kill_native(receiver)
        displaced = folder / "outside-original-staging-name"
        if phase == "clear-intent":
            stage.rename(displaced)
            stage.write_bytes(b"unrelated file now at the staging name")
        else:
            pending = stage / "02-entry.bin"
            assert pending.stat().st_size == 0
            pending.rename(displaced)
            pending.touch()  # Same name, same size, different object.
            replacement_identity = pending.stat().st_ino
        receiver = self.reopen_native(receiver, "intent-replay")
        if phase == "clear-intent":
            assert self.task(receiver, task) is None
            assert stage.read_bytes() == b"unrelated file now at the staging name"
            assert (displaced / "01-before.txt").read_bytes() == b"first committed tree entry"
        else:
            receiver.call("file_clear_partial", task=task, ok=False)
            assert pending.stat().st_ino == replacement_identity
            assert self.task(receiver, task)["error"] == "save_failed"
            receiver.stop()
            self.hosts.remove(receiver)
            receiver = self.reopen_native(receiver, "intent-still-retryable")
            assert self.task(receiver, task)["error"] == "save_failed"
            assert pending.stat().st_ino == replacement_identity and displaced.is_file()
        # Qualify a new member session rather than reuse the live peer's
        # pre-crash session to a process that no longer exists.
        sender.stop()
        self.hosts.remove(sender)
        sender = self.reopen_native(sender, "intent-witness")
        sender.call("service_sync", address=receiver.address)
        assert sender.call("ping", address=receiver.address)["reply"] == "PONG"
        self.record(receiver.label, "cleanup_preserved_unowned_replacement_and_reopened_node", {"case": case, "task": task})

    def chromium(self):
        if self.args.case == "browser-abandon":
            return self.browser_abandon()
        if self.args.case == "browser-guest-scope":
            return self.browser_guest_scope()
        native = self.native_creator("cleanup-browser-native")
        browser = self.browser_member(native, "cleanup-browser")
        folder = Path(self.enable(native, "cleanup-browser-native"))
        self.browser.call(browser, "enable_files")
        self.wait_browser_relay_home(browser)
        native.call("service_sync", address=dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}]))
        original, expected = self.generate(native, "saved-in-opfs.bin", 85079)
        complete = self.send(native, browser, original)
        self.complete_pair(native, browser, complete, 1)
        assert self.browser.call(browser, "file_hash", "saved-in-opfs.bin", False) == expected

        size = 12 * 1024**2 + 19
        source, _ = self.generate(native, "receiver-clears-opfs.bin", size)
        task = self.send(native, browser, source)
        self.wait_live(native, browser, task)
        native.call("file_cut", task=task)
        paused, prefix = self.pause(native, browser, task, size)
        with Path(source).open("rb") as original_file:
            assert self.browser.call(browser, "file_partial_hash", task, prefix["bytes"]) == {
                "size": prefix["bytes"], "sha256": hashlib.sha256(original_file.read(prefix["bytes"])).hexdigest(),
            }
        self.reopen_browser(browser, task, True)
        self.browser.call(browser, "file_task_view_screenshot", str(self.output / "before-opfs-clear.png"))
        self.browser.call(browser, "file_task_view_continue", task, "Clear partial file")
        self.wait_removed(browser, task, lambda: ".partial-" + task in self.browser.call(browser, "file_list"))
        self.browser.call(browser, "file_task_view_gone", task)
        self.browser.call(browser, "enable_files")
        # Keep the original Native owner and exercise its very first business
        # request against the reopened profile, without a Browser warm-up Ping.
        address = dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}])
        native.call("service_sync", address=address)
        ping = native.call("ping", address=address)
        assert ping["reply"] == "PONG", ping
        connection = ping["transport"]["connection"]
        original = paused["transport"]["connection"]
        assert connection != original, ping
        assert self.task(native, task)["state"] == "paused"
        native.call("file_continue", task=task)
        restart = self.wait_restart_required(native, task)
        assert self.browser.call(browser, "file_list") == ["saved-in-opfs.bin"]
        assert self.browser.call(browser, "file_hash", "saved-in-opfs.bin", False) == expected
        # A plain redial after the original timed out is not this regression.
        replacements = [json.loads(line) for line in (self.output / (native.label + ".stderr")).read_text().splitlines()
                        if '"result":"original-replaced"' in line]
        assert any(row["stableId"] == connection and row["detail"]["previousStableId"] == original
                   for row in replacements), (original, connection, replacements)
        self.record(browser, "cleared_owned_opfs_after_chromium_restart", {
            "task": task, "bytes": prefix["bytes"], "sender": restart, "ping": ping, "originalConnection": original,
        })

    def browser_abandon(self):
        native = self.native_creator("browser-abandon-provider")
        browser = self.browser_member(native, "browser-abandon-sender")
        # Enter the real task view before any file opens. This case only
        # qualifies Abandon on an already healthy session, not a reconnect.
        native.stop()
        self.hosts.remove(native)
        self.reopen_browser(browser, None, True)
        native = self.reopen_native(native, "healthy-session")
        folder = Path(self.enable(native, "browser-abandon-provider"))
        address = dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}])
        native.call("service_sync", address=address)
        assert json.loads(self.browser.call(browser, "ping", native.node))["reply"] == "PONG"

        self.browser.call(browser, "enable_files")
        source, expected = self.generate(native, "refused-by-opfs.bin", 131089)
        self.browser.call(browser, "file_abort_save")
        failed = self.send(native, browser, source)
        sent, received = self.wait_task(native, failed), self.wait_task(browser, failed)
        assert sent["state"] == received["state"] == "failed"
        assert sent["error"] == received["error"] == "save_failed"
        assert sent["size"] == sent["bytes"] == received["bytes"] == expected["size"]
        assert sent["receipt"] is None and received["receipt"] is None
        assert self.browser.call(browser, "file_list") == []
        self.browser.call(browser, "disable_files")
        self.record(browser, "failed_opfs_publication_has_no_saved_result", {"task": failed, "bytes": expected["size"]})

        size = 12 * 1024**2 + 19
        source, _ = self.generate(native, "browser-sender-abandons.bin", size)
        assert self.browser.call(browser, "file_pick_source", source)["size"] == size
        native.call("file_cut_after", name="browser-sender-abandons.bin", after=256 * 1024, permanent=True)
        task = self.send(browser, native, "browser-sender-abandons.bin")
        _, prefix = self.pause(browser, native, task, size)
        stage = Path(prefix["local_path"])
        assert stage.is_file() and stage.stat().st_size == prefix["bytes"]
        self.browser.call(browser, "file_task_view_screenshot", str(self.output / "before-browser-abandon.png"))
        self.browser.call(browser, "file_task_view_continue", task, "Abandon")
        self.browser.call(browser, "file_task_view_gone", task)
        self.wait_removed(native, task, stage.exists)
        assert not list(folder.iterdir())
        self.record(browser, "browser_abandon_removed_native_staging", {"task": task, "bytes": prefix["bytes"]})

    def browser_guest_scope(self):
        provider = self.native_creator("browser-scoped-files-provider")
        folder = Path(self.enable(provider, "browser-scoped-files-provider"))
        invitation = Path(self.path("browser-scoped-files-invite", False))
        provider.call("guest_issue", path=str(invitation), provider=provider.address, seconds=240)
        browser = "browser-scoped-files-guest"
        started = self.browser.start(browser, "join_guest", invitation.read_text())
        self.browser_nodes[browser] = started["id"]
        active = json.loads(self.browser.call(browser, "redeem_guest"))
        assert active["stage"] == "GuestActive"
        grant = active["scope"]["invitation"]
        size = 8 * 1024**2 + 19
        name = "wasm-selected-files-grant.bin"
        source, _ = self.generate(provider, name, size)
        assert self.browser.call(browser, "file_pick_source", source)["size"] == size
        provider.call("file_cut_after", name=name, after=256 * 1024, permanent=True)
        task = self.send(browser, provider, name)
        self.wait_task(provider, task, terminal=False, state="awaiting_approval")
        assert provider.call("file_approve", task=task)["approved"]
        _, paused = self.pause(browser, provider, task, size)
        stage = Path(paused["local_path"])
        with Path(source).open("rb") as selected:
            assert stage.read_bytes() == selected.read(paused["bytes"])
        record = Path(provider.directory) / "file-tasks-v1" / f"{task}.json"
        assert json.loads(record.read_text())["checkpoint"]["identity"]["guest_grant"] == grant
        self.browser.call(browser, "abandon_file", task)
        assert self.task(browser, task) is None
        self.wait_removed(provider, task, stage.exists)
        assert not list(folder.iterdir())
        self.record(browser, "browser_guest_declared_and_answered_original_grant", {
            "task": task, "cleared": paused["bytes"],
        })


if __name__ == "__main__":
    def configure(parser):
        parser.add_argument("--case", choices=[
            "guest", "guest-original", "clear-intent", "unknown-entry",
            "browser-abandon", "browser-guest-scope",
        ])

    main(CleanupRunner, "file-cleanup", configure)
