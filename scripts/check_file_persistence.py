#!/usr/bin/env python3
"""Restart real file hosts mid-transfer, then reopen and continue the original task."""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import signal
import time

from check_file_results import main
from check_file_resume import ResumeRunner
from check_native_client import Host


class PersistenceRunner(ResumeRunner):
    @contextmanager
    def file_fence(self, phase, name):
        marker = self.private_root / "file-fence"
        os.environ["MIOPUNCH_TEST_FILE_FENCE"] = f"{phase}:{name}"
        os.environ["MIOPUNCH_TEST_FILE_FENCE_MARKER"] = str(marker)
        try:
            yield marker
        finally:
            del os.environ["MIOPUNCH_TEST_FILE_FENCE"]
            del os.environ["MIOPUNCH_TEST_FILE_FENCE_MARKER"]

    def wait_fence(self, marker, phase):
        deadline = time.monotonic() + 30
        while not marker.is_file() or marker.read_text() != phase:
            assert time.monotonic() < deadline, marker
            time.sleep(0.02)

    def kill_native(self, host):
        host.process.kill()
        assert host.process.wait(timeout=10) == -signal.SIGKILL
        host.reader.join(timeout=5)
        host.process.stdin.close()
        host.stderr.close()
        self.hosts.remove(host)
        self.record(host.label, "terminated_running_native_node", {"signal": "SIGKILL"})

    def reopen_native(self, host, case):
        reopened = Host(self, host.label + "-" + case, False, "open", host.directory)
        assert reopened.node == host.node
        return reopened

    def reopen_browser(self, browser, task, restart_process):
        assert self.browser.call(browser, "reopen_file_task_view", task, restart_process) == self.browser_nodes[browser]
        self.wait_browser_relay_home(browser)

    def wait_browser_relay_home(self, browser):
        # A previously admitted browser can show the durable task while still
        # offline. Do not spend the original service deadline before its own
        # permitted relay carrier reports that it is connected and published.
        deadline = time.monotonic() + 20
        while True:
            path = self.browser.call(browser, "path_diagnostics")["relayHome"]
            if path["connectedCount"] > 0 and path["publishedCount"] > 0:
                break
            assert time.monotonic() < deadline, path
            time.sleep(0.25)

    def advance_to_pause(self, sender, receiver, task, both_reopened=False):
        a = self.task(sender, task)
        b = self.task(receiver, task)
        assert a is not None and b is not None, (a, b, task)
        # An abrupt exit does not emit a close: the original QUIC connection
        # may not detect the loss until its idle timeout, then spends the
        # normal 60-second carrier recovery window on the old channel.
        deadline = time.monotonic() + 125
        while a["state"] != "paused" or b["state"] != "paused":
            assert time.monotonic() < deadline and a["state"] not in ("failed", "complete") \
                and b["state"] not in ("failed", "complete"), (a, b)
            time.sleep(0.25)
            a, b = self.task(sender, task), self.task(receiver, task)
        assert a["attempts"] == b["attempts"] == 1, (a, b)
        assert a["id"] == b["id"] == task and a["receipt"] is None and b["receipt"] is None
        if both_reopened:
            # With neither old runtime around, qualify both newly opened
            # identities on the ordinary service-sync entry before Ping.
            if isinstance(sender, str):
                receiver.call("service_sync", address=dict(id=self.browser_nodes[sender], addrs=[{"Relay": self.relay_url}]))
            else:
                address = dict(id=self.browser_nodes[receiver], addrs=[{"Relay": self.relay_url}]) \
                    if isinstance(receiver, str) else receiver.address
                sender.call("service_sync", address=address)
        if isinstance(sender, str):
            assert json.loads(self.browser.call(sender, "ping", receiver.node))["reply"] == "PONG"
        else:
            address = dict(id=self.browser_nodes[receiver], addrs=[{"Relay": self.relay_url}]) \
                if isinstance(receiver, str) else receiver.address
            assert sender.call("ping", address=address)["reply"] == "PONG"
        time.sleep(0.25)
        assert self.task(sender, task) == a and self.task(receiver, task) == b
        return a, b

    def native(self):
        if self.args.case == "tree-entry-fence":
            with self.file_fence("tree-entry", "large.bin") as fence:
                receiver, sender = self.paired("restart-entry-fence")
            folder = Path(self.enable(receiver, "restart-entry-fence"))
            self.native_tree(sender, receiver, folder, fence)
            return
        receiver, sender = self.paired("restart-native")
        folder = Path(self.enable(receiver, "restart-native"))
        cases = [self.args.case] if self.args.case else ["sender", "receiver", "both", "close", "directory"]
        for case in cases:
            if case == "directory":
                self.native_tree(sender, receiver, folder)
                continue
            name = "restart-" + case + ".bin"
            source, expected = self.generate(sender, name, 12 * 1024**2 + 19)
            occupied = folder / name
            occupied.write_bytes(b"existing file")
            task = self.send(sender, receiver, source)
            a = self.wait_task(sender, task, terminal=False, state="transferring")
            before = self.wait_live(sender, receiver, task)
            partial = self.native_partial(folder)
            assert 0 < before["bytes"] < before["size"], before
            with partial.open("rb") as file:
                assert file.read(1), partial
            if case in ["sender", "both", "close"]:
                sender.stop() if case == "close" else self.kill_native(sender)
            if case in ["receiver", "both", "close"]:
                receiver.stop() if case == "close" else self.kill_native(receiver)
                receiver = self.reopen_native(receiver, case)
                assert not receiver.call("files_status")["enabled"]
            if case in ["sender", "both", "close"]:
                sender = self.reopen_native(sender, case)
            paused = self.advance_to_pause(sender, receiver, task, both_reopened=case in ["both", "close"])
            if case in ["receiver", "both", "close"]:
                sender.call("file_continue", task=task)
                blocked = self.wait_task(sender, task, terminal=False, state="paused")
                assert blocked["error"] == "service_disabled" and blocked["attempts"] == 1, blocked
                assert self.task(receiver, task) == paused[1]
                # A changed default must not rebind the original task's destination.
                receiver.call("files_enable", directory=self.path("changed-default-" + case, False))
            if case == "receiver":
                allowed = dict(members=True, guests=True, allowed=[], denied=[])
                denied = receiver.call("service_rule", provider=receiver.node, service="files", previous=None,
                                       rule=dict(allowed, denied=[sender.node]))["revision"]
                sender.call("service_sync", address=receiver.address)
                before_attempt = self.task(sender, task)
                sender.call("file_continue", task=task, ok=False)
                assert self.task(sender, task) == before_attempt and self.task(receiver, task) == paused[1]
                receiver.call("service_rule", provider=receiver.node, service="files", previous=denied, rule=allowed)
                sender.call("service_sync", address=receiver.address)
            self.finish_after_restart(sender, receiver, task, a, paused[1], partial, source, expected, occupied)
            if case in ["receiver", "both", "close"]:
                assert not list(Path(self.path("changed-default-" + case, False)).iterdir())
                receiver.call("files_disable")
                receiver.call("files_enable", directory=str(folder))

    def finish_after_restart(self, sender, receiver, task, old, b, partial, source, expected, occupied):
        checkpoint = b["bytes"]
        assert 0 < checkpoint < expected["size"]
        assert partial.read_bytes()[:checkpoint] == Path(source).read_bytes()[:checkpoint]
        wrong = Path(source).parent / ("wrong-" + occupied.stem) / occupied.name
        wrong.parent.mkdir()
        wrong.write_bytes(b"X" * expected["size"])
        sender.call("file_continue", task=task, path=str(wrong))
        a = self.wait_task(sender, task, terminal=False, state="paused")
        assert a["attempts"] == 1 and a["error"] == "integrity_mismatch", a
        assert self.task(receiver, task) == b
        sender.call("file_continue", task=task)
        sent, saved = self.complete_pair(sender, receiver, task, 2)
        assert sent["resumed_bytes"] == saved["resumed_bytes"] == checkpoint
        assert sent["transport"]["channel_id"] != old["transport"]["channel_id"]
        destination = occupied.with_stem(occupied.stem + " (2)")
        assert Path(saved["local_path"]) == destination and not partial.exists()
        assert occupied.read_bytes() == b"existing file"
        assert self.hash_file(destination, False) == expected
        self.record(receiver.label, "continued_reopened_native_task", {"offset": checkpoint, "sender": sent, "receiver": saved})

    def native_tree(self, sender, receiver, folder, fence=None):
        root = Path(self.path("项目", False))
        (root / "02-资料").mkdir(parents=True)
        (root / "03-空目录").mkdir()
        (root / "01-readme.txt").write_bytes(b"first complete file")
        (root / "02-资料" / "空文件").touch()
        _, expected = self.generate(sender, str(Path(root.name) / "02-资料" / "large.bin"), 12 * 1024**2 + 41)
        group = sender.call("file_share_send", peer=receiver.node, paths=[str(root)])["group"]
        share = next(task for task in sender.call("file_shares_status")["groups"] if task["id"] == group)
        task = share["items"][0]["task_id"]
        original = self.wait_task(sender, task, terminal=False, state="transferring")
        deadline = time.monotonic() + 15
        record = Path(receiver.directory) / "file-tasks-v1" / f"{task}.json"
        manifest = record.with_suffix(".tree")
        if fence:
            self.wait_fence(fence, "tree-entry")
        while True:
            stage = self.native_partial(folder)
            growing = stage / "02-资料" / "large.bin"
            if record.exists() and growing.exists():
                checkpoint = json.loads(record.read_text())["checkpoint"]
                entry_path = manifest / f"{checkpoint['next_entry']}.json"
                if entry_path.exists():
                    entry = json.loads(entry_path.read_text())
                    if entry["entry"]["name"] == "large.bin":
                        if fence:
                            assert checkpoint["current_offset"] is None and entry["identity"] is None
                            assert growing.stat().st_size == 0
                            break
                        if 0 < (checkpoint["current_offset"] or 0) <= growing.stat().st_size:
                            break
            assert time.monotonic() < deadline
            time.sleep(0.02)
        self.kill_native(sender)
        self.kill_native(receiver)
        sender = self.reopen_native(sender, "tree")
        receiver = self.reopen_native(receiver, "tree")
        _, paused = self.advance_to_pause(sender, receiver, task, both_reopened=True)
        assert paused["directory"] and Path(paused["local_path"]) == stage
        assert (stage / "01-readme.txt").read_bytes() == b"first complete file"
        assert 0 < checkpoint["offset"] <= paused["bytes"]
        if fence:
            assert paused["bytes"] == len(b"first complete file")
        else:
            assert 0 < (paused["bytes"] - len(b"first complete file")) <= growing.stat().st_size
        receiver.call("files_enable", directory=str(folder))
        sender.call("file_continue", task=task)
        sent, saved = self.complete_pair(sender, receiver, task, 2)
        assert sent["transport"]["channel_id"] != original["transport"]["channel_id"]
        assert sent["resumed_bytes"] == saved["resumed_bytes"] == paused["bytes"]
        result = folder / "项目"
        assert Path(saved["local_path"]) == result and not stage.exists()
        assert (result / "03-空目录").is_dir() and (result / "02-资料" / "空文件").stat().st_size == 0
        assert (result / "01-readme.txt").read_bytes() == b"first complete file"
        assert self.hash_file(result / "02-资料" / "large.bin", False) == expected
        self.record(receiver.label, "continued_reopened_directory_task", {"offset": paused["bytes"], "created_before_ownership_record": bool(fence), "sender": sent, "receiver": saved})

    def chromium(self):
        if self.args.case == "before-save":
            self.interrupted_after_takeover_before_save()
            return
        if self.args.case in ("native-save-fence", "browser-save-fence"):
            self.saved_without_receipt(self.args.case == "browser-save-fence")
            return
        native = self.native_creator("restart-mixed-native")
        browser = self.browser_member(native, "restart-mixed-browser")
        folder = self.enable(native, "restart-mixed")
        self.browser.call(browser, "enable_files")
        native.call("service_sync", address=dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}]))
        size = 12 * 1024**2 + 23

        cases = [self.args.case] if self.args.case else ["browser-sender", "browser-receiver", "both-with-handle"]
        for case in cases:
            name = case + ".bin"
            input_path, expected = self.generate(native, name, size)
            sender, receiver = (native, browser) if case == "browser-receiver" else (browser, native)
            if receiver == browser and not self.browser.call(browser, "file_status")["enabled"]:
                self.browser.call(browser, "enable_files")
            if sender == browser:
                assert self.browser.call(browser, "file_pick_source", input_path) == {"name": name, "size": size}
                if case == "both-with-handle":
                    assert self.browser.call(browser, "file_retain_source_handle", name)
            task = self.send(sender, receiver, input_path if sender == native else name)
            old = self.wait_task(sender, task, terminal=False, state="transferring")
            before = self.wait_live(sender, receiver, task)
            assert 0 < before["bytes"] < size
            if receiver == browser:
                assert self.browser.call(browser, "file_partial_size", task) > 0
            else:
                with self.native_partial(folder).open("rb") as file:
                    assert file.read(1)
            if case == "both-with-handle":
                self.kill_native(native)
            self.reopen_browser(browser, task, case != "browser-sender")
            if case == "both-with-handle":
                native = self.reopen_native(native, case)
                receiver = native
                assert not native.call("files_status")["enabled"]
            if case == "browser-receiver":
                assert not self.browser.call(browser, "file_status")["enabled"]
            a, b = self.advance_to_pause(sender, receiver, task, both_reopened=case == "both-with-handle")
            displayed = self.browser.call(browser, "file_task_view_text", task)
            assert name in displayed and "Paused" in displayed, displayed
            offset = b["bytes"]
            assert 0 < offset < size
            with Path(input_path).open("rb") as original:
                if receiver == browser:
                    assert self.browser.call(browser, "file_partial_hash", task, offset) == {
                        "size": offset, "sha256": hashlib.sha256(original.read(offset)).hexdigest(),
                    }
                    assert self.browser.call(browser, "file_partial_size", task) >= offset
                else:
                    with self.native_partial(folder).open("rb") as partial:
                        assert partial.read(offset) == original.read(offset)

            if case == "browser-receiver":
                sender.call("file_continue", task=task)
                blocked = self.wait_task(sender, task, terminal=False, state="paused")
                assert blocked["error"] == "service_disabled" and blocked["attempts"] == 1, blocked
                assert self.task(receiver, task) == b
                self.browser.call(browser, "file_task_view_enable_receive")
                sender.call("file_continue", task=task)
            elif case == "browser-sender":
                assert a["error"] == "source_failed", a
                assert "Choose original file" in displayed, displayed
                assert self.browser.call(browser, "file_task_view_screenshot", str(self.output / "paused-reselect.png"))
                self.browser.call(browser, "file_continue_source", task)
                no_source = self.wait_task(sender, task, terminal=False, state="paused")
                assert no_source["error"] == "source_failed" and no_source["attempts"] == 1
                assert self.task(receiver, task) == b
                wrong = Path(input_path).parent / "wrong-browser" / name
                wrong.parent.mkdir()
                wrong.write_bytes(b"!" * size)
                self.browser.call(browser, "file_task_view_choose", task, str(wrong))
                assert self.browser.call(browser, "file_task_view_wait_text", task, "contents do not match")
                rejected = self.wait_task(sender, task, terminal=False, state="paused")
                assert rejected["error"] == "integrity_mismatch" and rejected["attempts"] == 1, rejected
                assert self.task(receiver, task) == b
                self.browser.call(browser, "file_task_view_choose", task, input_path)
            else:
                assert a["error"] is None
                native.call("files_enable", directory=folder)
                self.browser.call(browser, "file_task_view_continue", task)

            sent, saved = self.complete_pair(sender, receiver, task, 2)
            assert sent["resumed_bytes"] == saved["resumed_bytes"] == offset
            assert sent["transport"]["channel_id"] != old["transport"]["channel_id"]
            assert saved["receipt"] == dict(id=task, saved_name=name, **expected)
            if receiver == browser:
                assert self.browser.call(browser, "file_hash", name, False) == expected
                assert self.browser.call(browser, "file_task_view_wait_text", task, "Saved as " + name)
                assert self.browser.call(browser, "file_task_view_screenshot", str(self.output / "file-task-saved.png"))
            else:
                assert Path(saved["local_path"]) == Path(folder) / name
                assert self.hash_file(saved["local_path"], False) == expected
            self.record("mixed", "continued_reopened_chromium_task", {"case": case, "offset": offset, "sender": sent, "receiver": saved})

    def interrupted_after_takeover_before_save(self):
        native = self.native_creator("sender-before-save")
        browser = self.browser_member(native, "receiver-before-save")
        self.browser.call(browser, "enable_files")
        address = dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}])
        native.call("service_sync", address=address)
        name = "taken-over-not-saved.bin"
        source, expected = self.generate(native, name, 4 * 1024**2 + 23)
        self.browser.call(browser, "file_hold_save")
        task = self.send(native, browser, source)
        try:
            receiving = self.wait_task(browser, task, terminal=False, state="saving")
            deadline = time.monotonic() + 10
            while True:
                sending = self.task(native, task)
                if sending["bytes"] == expected["size"] and sending["transport"]["channel_unconfirmed_bytes"] == 0:
                    break
                assert time.monotonic() < deadline, sending
                time.sleep(0.02)
            assert sending["state"] != "complete" and sending["receipt"] is None, sending
            assert receiving["bytes"] == expected["size"] and receiving["receipt"] is None, receiving
            assert name not in self.browser.call(browser, "file_list")
            self.record("mixed", "takeover_before_storage_publication", dict(
                task=task, sender=sending, receiver=receiving))
        except BaseException:
            self.browser.call(browser, "file_release_save")
            raise

        self.kill_native(native)
        self.reopen_browser(browser, task, True)
        native = self.reopen_native(native, "before-save")
        paused, received = self.advance_to_pause(native, browser, task, both_reopened=True)
        assert paused["receipt"] is None and received["receipt"] is None
        assert self.browser.call(browser, "file_partial_size", task) == expected["size"]
        assert name not in self.browser.call(browser, "file_list")
        self.browser.call(browser, "enable_files")
        native.call("file_continue", task=task)
        sent, saved = self.complete_pair(native, browser, task, 2)
        assert sent["transport"]["channel_id"] != sending["transport"]["channel_id"]
        assert sent["resumed_bytes"] == saved["resumed_bytes"] == expected["size"]
        assert saved["receipt"] == dict(id=task, saved_name=name, **expected)
        assert self.browser.call(browser, "file_hash", name, False) == expected
        self.record("mixed", "explicit_continue_saves_previously_taken_over_bytes", dict(
            sender=sent, receiver=saved, independent_readback=expected))

    def saved_without_receipt(self, browser_receives):
        name = "published-before-receipt.bin"
        if browser_receives:
            native = self.native_creator("sender-before-receipt")
        else:
            with self.file_fence("published", name) as fence:
                native = self.native_creator("receiver-before-receipt")
        browser = self.browser_member(native, "browser-before-receipt")
        folder = self.enable(native, "published-before-receipt")
        self.browser.call(browser, "enable_files")
        browser_address = dict(id=self.browser_nodes[browser], addrs=[{"Relay": self.relay_url}])
        native.call("service_sync", address=browser_address)
        source, expected = self.generate(native, name, 4 * 1024**2 + 23)
        if browser_receives:
            self.browser.call(browser, "file_hold_publish")
            task = self.send(native, browser, source)
            deadline = time.monotonic() + 30
            while not self.browser.call(browser, "file_publish_pending"):
                assert time.monotonic() < deadline
                time.sleep(0.02)
            assert self.browser.call(browser, "file_hash", name, False) == expected
            assert self.task(browser, task)["receipt"] is None
        else:
            assert self.browser.call(browser, "file_pick_source", source) == {"name": name, "size": expected["size"]}
            task = self.send(browser, native, name)
            self.wait_fence(fence, "published")
            assert self.hash_file(Path(folder) / name, False) == expected
            assert self.task(native, task)["receipt"] is None

        self.kill_native(native)
        self.reopen_browser(browser, task, True)
        native = self.reopen_native(native, "publication-fence")
        native.call("service_sync", address=browser_address)
        sender, receiver = (native, browser) if browser_receives else (browser, native)
        a = self.task(sender, task)
        b = self.task(receiver, task)
        assert a["state"] == "paused" and a["error"] == "result_unconfirmed" and a["attempts"] == 1, a
        assert b["state"] == "complete" and b["attempts"] == 1 and b["receipt"] == dict(id=task, saved_name=name, **expected), b
        if browser_receives:
            self.browser.call(browser, "enable_files")
            native.call("file_continue", task=task)
        else:
            native.call("files_enable", directory=folder)
            assert self.browser.call(browser, "file_task_view_continue", task, "Check saved result")
        saved = self.wait_task(sender, task)
        assert saved["state"] == "complete" and saved["attempts"] == 1 and saved["receipt"] == b["receipt"], saved
        if browser_receives:
            assert self.browser.call(browser, "file_list") == [name]
            assert self.browser.call(browser, "file_hash", name, False) == expected
        else:
            assert self.listing(folder, False) == [name]
            assert self.hash_file(Path(folder) / name, False) == expected
        self.record("mixed", "recovered_actual_publication_without_receipt", {"browser_receiver": browser_receives, "task": task, "receipt": b["receipt"]})


if __name__ == "__main__":
    def configure(parser):
        parser.add_argument("--case", choices=["sender", "receiver", "both", "close", "directory", "tree-entry-fence",
                                               "browser-sender", "browser-receiver", "both-with-handle",
                                               "before-save", "native-save-fence", "browser-save-fence"])

    main(PersistenceRunner, "file-persistence", configure)
