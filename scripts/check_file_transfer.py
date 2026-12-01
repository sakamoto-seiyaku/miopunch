#!/usr/bin/env python3
"""Real public Native file operations using immutable SDK pins; never compiles.

Each OS generates its own source files. SSH carries commands, deployment and
private invitations only. Delivered file bytes travel over the admitted SDK
connection, and each receiving filesystem supplies an independent final hash.
"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import sys

from check_native_client import Host, Runner, quote


TERMINAL = {"complete", "failed", "cancelled", "not_sent", "result_unconfirmed"}


def transparently_recovered(sender, receiver):
    assert sender["attempts"] == receiver["attempts"] == 1, (sender, receiver)
    assert sender["resumed_bytes"] == receiver["resumed_bytes"] == 0, (sender, receiver)
    left, right = sender["transport"], receiver["transport"]
    assert left["channel_id"] == right["channel_id"]
    assert left["channel_carrier_replacements"] >= 1 and right["channel_carrier_replacements"] >= 1


class FileRunner(Runner):
    def __init__(self, args):
        super().__init__(args)
        self.private_root = Path(tempfile.mkdtemp(prefix="m114-files-private-"))
        self.focus = args.focus
        self.qualifications = []
        root = Path(__file__).resolve().parents[1]
        sources = {Path(__file__).resolve()}
        for module in tuple(sys.modules.values()):
            name = getattr(module, "__file__", None)
            if name:
                path = Path(name).resolve()
                if path.suffix == ".py" and path.is_relative_to(root / "scripts"):
                    sources.add(path)
        if "check_browser_onboarding" in sys.modules:
            sources.add(Path(getattr(args, "harness", root / "browser-probe/harness/client-onboarding.mjs")).resolve())
        main = getattr(sys.modules["__main__"], "__file__", None)
        if main and Path(main).resolve().is_relative_to(root):
            sources.add(Path(main).resolve())
        self.controller_sources = {}
        for path in sorted(sources):
            contents = path.read_bytes()
            self.controller_sources[str(path)] = hashlib.sha256(contents).hexdigest()
            destination = self.output / "controller-source" / path.relative_to(root)
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(contents)
        (self.output / "controller-sources.json").write_text(json.dumps(self.controller_sources, indent=2))

    def controller_drift(self):
        drift = []
        for name, expected in self.controller_sources.items():
            try:
                if hashlib.sha256(Path(name).read_bytes()).hexdigest() != expected:
                    drift.append(name)
            except OSError:
                drift.append(name)
        return drift

    def path(self, name, remote):
        return self.remote_root + "/" + name if remote else str(self.private_root / name)

    def transfer(self, name, source_remote, destination_remote):
        # This method is exclusively for private invitation material.
        assert name.endswith("-invite.json")
        if source_remote != destination_remote:
            source = "laptop:" + self.path(name, True) if source_remote else self.path(name, False)
            destination = "laptop:" + self.path(name, True) if destination_remote else self.path(name, False)
            subprocess.run(["scp", "-q", source, destination], check=True)
        return self.path(name, destination_remote)

    def paired(self, prefix, creator_remote=False):
        creator = self.start(prefix + "-creator", creator_remote)
        creator.call("export_recovery_card", path=self.path(prefix + "-card.json", creator_remote))
        creator.call("acknowledge_recovery_saved")
        name = prefix + "-invite.json"
        creator.call("invite", path=self.path(name, creator_remote))
        join_remote = not creator_remote if not self.local_only else False
        invitation = self.transfer(name, creator_remote, join_remote)
        member = self.start(prefix + "-member", join_remote, "join", invitation)
        member.call("files_enable", ok=False, directory=self.path(prefix + "-premature-receive", join_remote))
        source, _ = self.generate(member, prefix + "-premature-source.bin", 11)
        member.call("file_send", ok=False, address=creator.address, path=source)
        assert member.call("files_status")["tasks"] == []
        self.remove(source, join_remote)
        self.record(member.label, "file_before_membership_rejected", dict(noTaskStarted=True, receiveServiceClosed=True))
        assert member.call("request", path=invitation)["stage"] == "AwaitingApproval"
        pending = creator.call("requests")["requests"]
        assert len(pending) == 1 and pending[0]["applicant"] == member.node
        creator.call("approve", **pending[0])
        assert member.call("request", path=invitation)["stage"] == "Complete"
        return creator, member

    def generate(self, host, name, size):
        """Generate a deterministic stream on the source OS, without copying it."""
        path = self.path(name, host.remote)
        if host.remote:
            script = "$p=" + quote(path) + "; $b=New-Object byte[] 65536; "
            script += "for($i=0;$i -lt $b.Length;$i++){$b[$i]=[byte]($i % 251)}; "
            script += "$f=[IO.File]::Open($p,[IO.FileMode]::CreateNew); try {$left=[int64]" + str(size)
            script += "; while($left -gt 0){$n=[int][Math]::Min($left,$b.Length); $f.Write($b,0,$n); $left-=$n}; $f.Flush($true)} finally {$f.Dispose()}; "
            script += "@{size=(Get-Item -LiteralPath $p).Length;sha256=(Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLower()} | ConvertTo-Json -Compress"
            value = json.loads(self.remote(script))
        else:
            block = bytes(index % 251 for index in range(65536))
            with open(path, "xb") as file:
                remaining = size
                while remaining:
                    chunk = block[:min(len(block), remaining)]
                    file.write(chunk)
                    remaining -= len(chunk)
            value = self.hash_file(path, False)
        assert value["size"] == size
        self.record(host.label, "source_generated_on_endpoint", dict(name=name, **value))
        return path, value

    def hash_file(self, path, remote):
        if remote:
            return json.loads(self.remote("$p=" + quote(path) + "; @{size=(Get-Item -LiteralPath $p).Length;sha256=(Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLower()} | ConvertTo-Json -Compress"))
        digest = hashlib.sha256()
        with open(path, "rb") as file:
            while chunk := file.read(1024 * 1024):
                digest.update(chunk)
        return dict(size=Path(path).stat().st_size, sha256=digest.hexdigest())

    def remove(self, path, remote, directory=False):
        if remote:
            self.remote("Remove-Item -LiteralPath " + quote(path) + (" -Recurse" if directory else ""))
        elif directory:
            shutil.rmtree(path)
        else:
            Path(path).unlink()

    def listing(self, directory, remote):
        if remote:
            value = self.remote("@(@(Get-ChildItem -Force -LiteralPath " + quote(directory)
                                + ") | ForEach-Object {$_.Name}) | ConvertTo-Json -Compress").strip()
            result = json.loads(value) if value else []
            return [result] if isinstance(result, str) else result
        return sorted(path.name for path in Path(directory).iterdir())

    def task(self, host, identifier):
        tasks = host.call("files_status")["tasks"]
        matches = [task for task in tasks if task["id"] == identifier]
        return matches[0] if matches else None

    def wait_task(self, host, identifier, terminal=True, progress=False, state=None):
        deadline = time.monotonic() + 240
        while time.monotonic() < deadline:
            task = self.task(host, identifier)
            if task and ((terminal and task["state"] in TERMINAL)
                         or (progress and task["bytes"] > 0 and task["state"] == "transferring")
                         or (state and task["state"] == state)):
                return task
            time.sleep(0.02 if progress else 0.1)
        raise AssertionError("public file task did not reach the requested state")

    def enable(self, host, prefix):
        directory = self.path(prefix + "-received", host.remote)
        assert host.call("files_enable", directory=directory) == dict(enabled=True)
        return directory

    def delivered(self, sender, receiver, source, expected, directory, interrupt=False,
                  saved_name=None, keep=False):
        identifier = sender.call("file_send", address=receiver.address, path=source)["task"]
        if interrupt:
            self.wait_task(receiver, identifier, terminal=False, progress=True)
            sender.call("file_disconnect", task=identifier)
        result = self.wait_task(sender, identifier)
        assert result["state"] == "complete", result
        received = self.wait_task(receiver, identifier)
        assert received["state"] == "complete", received
        assert result["receipt"] == received["receipt"]
        receipt = result["receipt"]
        assert receipt["size"] == expected["size"] and receipt["sha256"] == expected["sha256"]
        if saved_name is None:
            saved_name = source.rsplit("/", 1)[-1]
        assert receipt["saved_name"] == saved_name, receipt
        assert received["local_path"].replace("\\", "/").removeprefix("//?/") == directory + "/" + saved_name
        assert result["local_path"] is None
        destination = directory + "/" + saved_name
        assert self.hash_file(destination, receiver.remote) == expected
        assert any(path["selected"] for path in result["transport"]["paths"])
        if interrupt:
            transparently_recovered(result, received)
        assert not any(name.endswith(".partial") for name in self.listing(directory, receiver.remote))
        self.qualifications.append(dict(source=sender.label, receiver=receiver.label, **expected,
                                        resumed=interrupt, receipt=receipt, attempts=result["attempts"],
                                        resumed_bytes=result["resumed_bytes"], transport=result["transport"]))
        if not keep:
            self.remove(destination, receiver.remote)
        return identifier

    def wait_share(self, host, identifier, predicate):
        deadline = time.monotonic() + 240
        while time.monotonic() < deadline:
            groups = host.call("file_shares_status")["groups"]
            group = next(group for group in groups if group["id"] == identifier)
            if predicate(group["items"]):
                return group["items"]
            time.sleep(0.03)
        raise AssertionError(f"selected files did not reach the requested state: {group!r}")

    @staticmethod
    def share_finished(items):
        return all(item["outcome"]["kind"] in {"not_started", "failed_to_start", "invalid_source"}
                   or (item["outcome"]["kind"] == "task"
                       and item["outcome"]["status"]["state"] in TERMINAL)
                   for item in items)

    def share_file(self, receiver, item, expected, directory, saved_name):
        task = item["outcome"]["status"]
        assert task["id"] == item["task_id"]
        received = self.wait_task(receiver, task["id"])
        assert task["state"] == received["state"] == "complete", (task, received)
        assert task["name"] == received["name"] == item["name"]
        assert task["receipt"] == received["receipt"]
        assert task["receipt"] == dict(id=task["id"], saved_name=saved_name, **expected)
        assert task["local_path"] is None
        path = directory + "/" + saved_name
        assert received["local_path"].replace("\\", "/").removeprefix("//?/") == path
        assert self.hash_file(path, receiver.remote) == expected
        return task

    def share_third_member(self, prefix, sender, receiver):
        name = prefix + "-third-invite.json"
        sender.call("invite", path=self.path(name, sender.remote))
        invitation = self.transfer(name, sender.remote, receiver.remote)
        third = self.start(prefix + "-third", receiver.remote, "join", invitation)
        assert third.call("request", path=invitation)["stage"] == "AwaitingApproval"
        pending = sender.call("requests")["requests"]
        assert len(pending) == 1 and pending[0]["applicant"] == third.node
        sender.call("approve", **pending[0])
        assert third.call("request", path=invitation)["stage"] == "Complete"

        return third

    def share_scenario(self, prefix, sender, receiver):
        third = self.share_third_member(prefix, sender, receiver)
        directory = self.enable(receiver, receiver.label)
        third_directory = self.enable(third, third.label)
        distinct_a, distinct_b = [prefix + suffix for suffix in ["-a", "-b"]]
        for folder in [distinct_a, distinct_b]:
            path = self.path(folder, sender.remote)
            if sender.remote:
                self.remote("New-Item -ItemType Directory -Path " + quote(path) + " | Out-Null")
            else:
                Path(path).mkdir()
        names = [prefix + "-zero.bin", prefix + "-中文 space.bin", distinct_a + "/重名.bin",
                 distinct_b + "/重名.bin", prefix + "-continued.bin", prefix + "-sixth.bin"]
        sizes = [0, 11, 31, 59, 256 * 1024**2, 19]
        files = [self.generate(sender, name, size) for name, size in zip(names, sizes, strict=True)]
        paths, expected = zip(*files, strict=True)
        identifier = sender.call("file_share_send", peer=receiver.node, paths=paths)["group"]
        all_items = [path.rsplit("/", 1)[-1] for path in paths]
        running = self.wait_share(sender, identifier, lambda items: (
            items[4]["outcome"]["kind"] == "task"
            and items[4]["outcome"]["status"]["state"] == "transferring"
        ))
        continued = running[4]["outcome"]["status"]
        self.wait_task(receiver, continued["id"], terminal=False, progress=True)
        sender.call("file_disconnect", task=continued["id"])
        items = self.wait_share(sender, identifier, self.share_finished)
        assert [item["entry_id"] for item in items] == list(range(len(files)))
        assert [item["task_id"] for item in items] == [item["task_id"] for item in running]
        assert [item["name"] for item in items] == all_items
        saved_names = [*all_items[:3], "重名 (2).bin", *all_items[4:]]
        tasks = [self.share_file(receiver, item, contents, directory, name)
                 for item, contents, name in zip(items, expected, saved_names, strict=True)]
        assert len({task["id"] for task in tasks}) == len(files)
        assert tasks[4]["id"] == continued["id"]
        transparently_recovered(tasks[4], self.task(receiver, continued["id"]))
        assert set(self.listing(directory, receiver.remote)) == set(saved_names)
        assert third.call("files_status")["tasks"] == []
        assert not self.listing(third_directory, third.remote)
        evidence = dict(group=identifier, receiver=receiver.label, sameResumedTask=True,
                        receipts=[task["receipt"] for task in tasks], thirdUnaffected=True)
        self.record(sender.label, "owned_file_share_delivered", evidence)
        self.qualifications.append(evidence)

        # One peer click starts a fresh share. Cancel after its first ACK and
        # after the next member owns a real partial on the receiver.
        cancel_zero, cancel_expected = self.generate(sender, prefix + "-cancel-zero.bin", 0)
        cancelled = sender.call("file_share_send", peer=receiver.node,
                                paths=[cancel_zero, paths[4], paths[5]])["group"]
        running = self.wait_share(sender, cancelled, lambda items: (
            items[1]["outcome"]["kind"] == "task"
            and items[1]["outcome"]["status"]["state"] == "transferring"
        ))
        active = running[1]["outcome"]["status"]
        self.wait_task(receiver, active["id"], terminal=False, progress=True)
        sender.call("file_share_cancel", group=cancelled)
        items = self.wait_share(sender, cancelled, self.share_finished)
        cancel_name = cancel_zero.rsplit("/", 1)[-1]
        self.share_file(receiver, items[0], cancel_expected, directory, cancel_name)
        assert items[1]["outcome"]["status"]["state"] == "cancelled", items
        assert items[2]["outcome"]["kind"] == "not_started", items
        assert [item["task_id"] for item in items] == [item["task_id"] for item in running]
        assert self.task(sender, items[2]["task_id"]) is None
        assert self.task(receiver, items[2]["task_id"]) is None
        assert self.wait_task(receiver, active["id"])["state"] == "cancelled"
        assert set(self.listing(directory, receiver.remote)) == {*saved_names, cancel_name}
        assert third.call("files_status")["tasks"] == []
        assert not self.listing(third_directory, third.remote)
        evidence = dict(group=cancelled, receiver=receiver.label, partialCleaned=True,
                        states=["complete", "cancelled", "not_started"], thirdUnaffected=True)
        self.record(sender.label, "owned_file_share_cancelled", evidence)
        self.qualifications.append(evidence)

        # Both clients use the group path even when the selection is one file.
        reverse_directory = self.enable(sender, sender.label)
        for source, target, folder in [(sender, receiver, directory), (receiver, sender, reverse_directory)]:
            path, expected = self.generate(source, source.label + "-one.bin", 23)
            group = source.call("file_share_send", peer=target.node, paths=[path])["group"]
            item, = self.wait_share(source, group, self.share_finished)
            self.share_file(target, item, expected, folder, path.rsplit("/", 1)[-1])
        assert third.call("files_status")["tasks"] == []
        assert not self.listing(third_directory, third.remote)
        third.stop()
        self.share_guest(prefix, receiver, directory)
        self.share_history(prefix, sender, receiver, directory)
        sender.call("files_disable")
        receiver.call("files_disable")

    def share_guest(self, prefix, receiver, directory):
        before = self.listing(directory, receiver.remote)
        name = prefix + "-share-guest-invite.json"
        receiver.call("guest_issue", path=self.path(name, receiver.remote),
                      provider=receiver.address, seconds=180)
        guest = self.start(prefix + "-share-guest", receiver.remote, "join-guest",
                           self.path(name, receiver.remote))
        rejected, _ = self.generate(guest, prefix + "-guest-rejected.bin", 10)
        approved, expected = self.generate(guest, prefix + "-guest-approved.bin", 20)
        guest.call("file_share_send", ok=False, peer=receiver.node, paths=[rejected, approved])
        assert guest.call("guest_redeem")["stage"] == "GuestActive"
        limit = guest.call("files_status")["active_limit"]
        held = [guest.call("file_send", address=receiver.address, path=rejected)["task"]
                for _ in range(limit)]
        for task in held:
            self.wait_task(receiver, task, terminal=False, state="awaiting_approval")
        group = guest.call("file_share_send", peer=receiver.node, paths=[rejected, approved])["group"]
        waiting = self.wait_share(guest, group, lambda items: (
            items[0]["outcome"]["kind"] == "queued" and items[0]["outcome"]["waiting_for_slot"]
            and items[1]["outcome"]["kind"] == "queued"
        ))
        # Swap the second item's path while the original file is still only
        # represented by the group's owned selection. The receiver must read
        # the original bytes even though the replacement has the same size.
        replacement = "x" * expected["size"]
        if guest.remote:
            self.remote("[IO.File]::Move(" + quote(approved) + "," + quote(approved + ".selected")
                        + "); [IO.File]::WriteAllBytes(" + quote(approved)
                        + ",[Text.Encoding]::ASCII.GetBytes(" + quote(replacement) + "))")
        else:
            Path(approved).rename(approved + ".selected")
            Path(approved).write_bytes(replacement.encode("ascii"))
        for task in held:
            assert receiver.call("file_reject", task=task)["rejected"]
            assert self.wait_task(guest, task)["state"] == "failed"
        for index, operation in enumerate(["file_reject", "file_approve"]):
            items = self.wait_share(guest, group, lambda items: items[index]["outcome"]["kind"] == "task")
            task = items[index]["outcome"]["status"]["id"]
            self.wait_task(receiver, task, terminal=False, state="awaiting_approval")
            assert self.listing(directory, receiver.remote) == before
            receiver.call(operation, task=task)
        items = self.wait_share(guest, group, self.share_finished)
        assert [item["task_id"] for item in items] == [item["task_id"] for item in waiting]
        denied = items[0]["outcome"]["status"]
        assert denied["state"] == "failed" and denied["error"] == "rejected" and denied["receipt"] is None
        self.share_file(receiver, items[1], expected, directory, approved.rsplit("/", 1)[-1])
        assert set(self.listing(directory, receiver.remote)) == {*before, approved.rsplit("/", 1)[-1]}
        self.record(guest.label, "owned_file_share_guest_decisions",
                    dict(group=group, occupiedSlots=limit, queuedAtLimit=True, rejected=1, saved=1))
        guest.stop()

    def share_history(self, prefix, sender, receiver, directory):
        history = sender.call("files_status")["history_limit"]
        before = self.listing(directory, receiver.remote)
        names = [f"{prefix}-history-{index}.bin" for index in range(history + 1)]
        files = [self.generate(sender, name, 0) for name in names]
        paths, content = zip(*files, strict=True)
        group = sender.call("file_share_send", peer=receiver.node, paths=paths)["group"]
        items = self.wait_share(sender, group, self.share_finished)
        assert [item["name"] for item in items] == names
        assert len(items) == len(files)
        for item, name, expected in zip(items, names, content, strict=True):
            task = item["outcome"]["status"]
            assert task["state"] == "complete", task
            assert task["receipt"] == dict(id=task["id"], saved_name=name, **expected)
            assert self.hash_file(directory + "/" + name, receiver.remote) == expected
        assert self.task(sender, items[0]["outcome"]["status"]["id"]) is None
        assert set(self.listing(directory, receiver.remote)) == {*before, *names}
        self.record(sender.label, "owned_file_share_retained_member_receipts",
                    dict(group=group, retained=len(items), taskHistory=history))

    def tree_scenario(self, prefix, sender, receiver):
        # Each node has its own profile. Only the verifier reads both filesystems.
        third = self.share_third_member(prefix, sender, receiver)
        destination = Path(self.enable(receiver, receiver.label))
        third_inbox = Path(self.enable(third, third.label))
        source = self.private_root / "selected"
        tree = source / "项目"
        for child in ["甲", "乙", "空目录"]:
            (tree / child).mkdir(parents=True)
        (tree / "甲/资料.pdf").write_bytes(b"%PDF-1.4 first document")
        (tree / "乙/资料.pdf").write_bytes(b"%PDF-1.4 different document")
        (tree / "空文件").touch()
        for index in range(48):
            (tree / (f"条目{index:02d}-" + "m" * 96)).touch()
        large, expected = self.generate(sender, "selected/项目/乙/body.bin", 16 * 1024**2)
        roots = [source / "中文一.txt", source / "中文二.txt", source / "空根", tree, source / "尾.txt"]
        for path in roots[:2] + roots[-1:]:
            path.write_text(path.name, encoding="utf-8")
        roots[2].mkdir()

        def submit(paths):
            return sender.call("file_share_send", peer=receiver.node, paths=list(map(str, paths)))["group"]

        def active_id(group, index):
            rows = self.wait_share(sender, group, lambda rows: rows[index]["outcome"]["kind"] == "task")
            task = rows[index]["task_id"]
            self.wait_task(receiver, task, terminal=False, progress=True)
            return task

        group = submit(roots)
        interrupted = active_id(group, 3)
        sender.call("file_disconnect", task=interrupted)
        items = self.wait_share(sender, group, self.share_finished)
        for item, path in zip(items, roots, strict=True):
            status = item["outcome"]["status"]
            assert status["state"] == "complete" and status["receipt"]["saved_name"] == path.name, status
            received = self.wait_task(receiver, item["task_id"])
            assert received["receipt"] == status["receipt"]
            assert Path(received["local_path"]) == destination / path.name
        resumed = items[3]["outcome"]["status"]
        assert resumed["id"] == interrupted
        transparently_recovered(resumed, self.task(receiver, interrupted))
        assert set(destination.iterdir()) == {destination / path.name for path in roots}
        for path in source.rglob("*"):
            saved = destination / path.relative_to(source)
            assert path.is_dir() == saved.is_dir()
            if path.is_file():
                checksum = expected if path == Path(large) else self.hash_file(path, False)
                assert self.hash_file(saved, False) == checksum
        assert {p.relative_to(destination) for p in destination.rglob("*")} == {
            p.relative_to(source) for p in source.rglob("*")}

        # Publication preserves occupied roots and a destination link's target.
        occupied = source / "原目录"
        occupied.mkdir()
        (occupied / "新文件").touch()
        sentinel = self.private_root / "existing"
        sentinel.mkdir()
        (sentinel / "keep").write_text("original")
        (destination / occupied.name).symlink_to(sentinel, target_is_directory=True)
        existing = submit([roots[2], occupied])
        for item in self.wait_share(sender, existing, self.share_finished):
            task = item["outcome"]["status"]
            assert task["state"] == "failed" and task["error"] == "name_conflict" and task["receipt"] is None, task
        assert list(sentinel.iterdir()) == [sentinel / "keep"] and (sentinel / "keep").read_text() == "original"
        (occupied / "link").symlink_to(sentinel, target_is_directory=True)
        refused, = self.wait_share(sender, submit([occupied]), self.share_finished)
        assert refused["outcome"]["kind"] == "invalid_source" and "link" in refused["outcome"]["detail"]

        # Cancel the next copy after the receiver has a partial in its private root.
        pending = source / "待取消"
        tree.rename(pending)
        cancellation = submit([roots[0], pending, roots[1]])
        active = active_id(cancellation, 1)
        sender.call("file_share_cancel", group=cancellation)
        completed, stopped, queued = self.wait_share(sender, cancellation, self.share_finished)
        assert completed["outcome"]["status"]["state"] == "complete"
        assert stopped["outcome"]["status"]["state"] == "cancelled"
        assert queued["outcome"]["kind"] == "not_started"
        assert self.wait_task(receiver, active)["state"] == "cancelled"
        assert not (destination / pending.name).exists() and not list(destination.glob(".miopunch-*.partial"))
        assert (destination / "中文一 (2).txt").read_bytes() == roots[0].read_bytes()
        assert not (destination / "中文二 (2).txt").exists()
        assert third.call("files_status")["tasks"] == [] and list(third_inbox.iterdir()) == []
        self.qualifications.append(dict(roots=len(roots), resumedTask=interrupted, checkedTree=True,
                                       rootConflictPreserved=True, cancelledTreeCleaned=True, thirdUnaffected=True))
        third.stop()

    def scenario(self, prefix, creator_remote=False):
        a, b = self.paired(prefix, creator_remote)
        if self.focus in {"share", "tree"}:
            if self.focus == "tree":
                self.tree_scenario(prefix, a, b)
            else:
                self.share_scenario(prefix, a, b)
            for host in [a, b]:
                host.stop()
            return
        if self.focus == "bounds":
            for source, receiver in [(a, b), (b, a)]:
                directory = self.enable(receiver, receiver.label)
                path, expected = self.generate(source, source.label + "-concurrent.bin", 64 * 1024**2)
                tasks = [source.call("file_send", address=receiver.address, path=path)["task"] for _ in range(4)]
                source.call("file_send", ok=False, address=receiver.address, path=path)
                saved_names = set()
                for identifier in tasks:
                    sending = self.wait_task(source, identifier)
                    assert sending["state"] == "complete", sending
                    receiving = self.wait_task(receiver, identifier)
                    assert receiving["state"] == "complete" and receiving["receipt"] == sending["receipt"]
                    receipt = sending["receipt"]
                    destination = directory + "/" + receipt["saved_name"]
                    assert self.hash_file(destination, receiver.remote) == expected
                    saved_names.add(receipt["saved_name"])
                stem = source.label + "-concurrent"
                assert saved_names == {stem + ".bin", *(f"{stem} ({n}).bin" for n in range(2, 5))}
                assert set(self.listing(directory, receiver.remote)) == saved_names
                for name in saved_names:
                    self.remove(directory + "/" + name, receiver.remote)
                outsider = self.start(source.label + "-other-network", receiver.remote)
                outsider.call("export_recovery_card", path=self.path(outsider.label + "-card.json", outsider.remote))
                outsider.call("acknowledge_recovery_saved")
                other_directory = self.enable(outsider, outsider.label)
                existing_tasks = source.call("files_status")["tasks"]
                source.call("file_send", ok=False, address=outsider.address, path=path)
                assert source.call("files_status")["tasks"] == existing_tasks
                assert outsider.call("files_status")["tasks"] == []
                assert not self.listing(other_directory, outsider.remote)
                outsider.call("files_disable")
                outsider.stop()
                self.record(source.label, "other_network_file_rejected", dict(noSavedFile=True, noReceiverTask=True))
                self.remove(path, source.remote)
                receiver.call("files_disable")
                self.record(source.label, "bounded_concurrent_tasks", dict(completed=4, fifthRejected=True,
                    independentTaskIds=len(set(tasks)), savedHashes=expected, activeLimit=4))
            for host in [a, b]:
                host.stop()
            return
        for source, receiver in [(a, b), (b, a)]:
            assert receiver.call("files_status")["enabled"] is False
            path, expected = self.generate(source, source.label + "-disabled.bin", 11)
            identifier = source.call("file_send", address=receiver.address, path=path)["task"]
            failed = self.wait_task(source, identifier)
            assert failed["state"] == "failed" and failed["error"] == "service_disabled", failed
            self.remove(path, source.remote)
            directory = self.enable(receiver, receiver.label)
            source.call("file_send", ok=False, address=receiver.address, path=self.path("absent", source.remote))
            sizes = [0, 11] if self.focus == "smoke" else [0, 11, 4 * 1024**2, 64 * 1024**2]
            for index, size in enumerate(sizes):
                path, expected = self.generate(source, source.label + f"-中文 space-{index}.bin", size)
                self.delivered(source, receiver, path, expected, directory)
                self.remove(path, source.remote)
            original = "报价单.pdf"
            copies = [original, "报价单 (2).pdf", "报价单 (3).pdf"]
            expected_copies = {}
            for index, saved_name in enumerate(copies, 1):
                path, expected = self.generate(source, original, index * 31)
                self.delivered(source, receiver, path, expected, directory,
                               saved_name=saved_name, keep=True)
                self.remove(path, source.remote)
                expected_copies[saved_name] = expected
            assert set(self.listing(directory, receiver.remote)) == set(copies)
            for saved_name, expected in expected_copies.items():
                destination = directory + "/" + saved_name
                assert self.hash_file(destination, receiver.remote) == expected
                self.remove(destination, receiver.remote)
            if self.focus != "smoke":
                path, expected = self.generate(source, source.label + "-continued.bin", 256 * 1024**2)
                self.delivered(source, receiver, path, expected, directory, interrupt=True)
                # Cancellation must stop a live receiver and clean its partial.
                identifier = source.call("file_send", address=receiver.address, path=path)["task"]
                self.wait_task(receiver, identifier, terminal=False, progress=True)
                source.call("file_cancel", task=identifier)
                assert self.wait_task(source, identifier)["state"] == "cancelled"
                assert self.wait_task(receiver, identifier)["state"] == "cancelled"
                assert not self.listing(directory, receiver.remote)
                self.remove(path, source.remote)
            receiver.call("files_disable")
            assert not receiver.call("files_status")["enabled"]
            # A real save failure after enabling cannot produce a completion.
            receiver.call("files_enable", directory=directory)
            self.remove(directory, receiver.remote, directory=True)
            path, expected = self.generate(source, source.label + "-save-failure.bin", 11)
            identifier = source.call("file_send", address=receiver.address, path=path)["task"]
            failed = self.wait_task(source, identifier)
            assert failed["state"] == "failed" and failed["error"] == "save_failed", failed
            assert failed["receipt"] is None
            self.remove(path, source.remote)
            receiver.call("files_disable")
        for host in [a, b]:
            status = host.call("files_status")
            assert status["chunk_bytes"] == 65536 and status["active_limit"] == 4 and status["history_limit"] == 64
            assert all(task["state"] in TERMINAL for task in status["tasks"])
            host.stop()

    def cleanup(self):
        results = super().cleanup()
        try:
            shutil.rmtree(self.private_root)
            results.append(dict(host="host", action="remove_owned_private_runtime", removed=True))
        except Exception as error:
            results.append(dict(host="host", action="remove_owned_private_runtime", error=type(error).__name__))
        if self.remote_owned and not any(item.get("remaining") for item in results):
            try:
                self.remote("Remove-Item -LiteralPath " + quote(self.remote_root) + " -Recurse")
                results.append(dict(host="laptop", action="remove_owned_private_runtime", removed=True))
            except Exception as error:
                results.append(dict(host="laptop", action="remove_owned_private_runtime", error=type(error).__name__))
        return results

    def run(self):
        passed = False
        try:
            self.deploy()
            self.scenario("linux-creates")
            if not self.local_only:
                self.scenario("windows-creates", creator_remote=True)
            passed = True
        finally:
            cleanup = self.cleanup()
            drift = self.controller_drift()
            passed = passed and not drift and all("error" not in item for item in cleanup)
            result = dict(passed=passed, qualifications=self.qualifications, cleanup=cleanup,
                          controller_sha256=self.controller_sources[str(Path(__file__).resolve())],
                          controllerSourceDrift=drift,
                          ssh_business_transfer=False, scope="local Linux only" if self.local_only else "actual Windows laptop and Linux host; available VPN/IP")
            (self.output / "result.json").write_text(json.dumps(result, indent=2))
        assert passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", type=Path, required=True)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--windows", type=Path)
    parser.add_argument("--windows-sha")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--local-only", action="store_true")
    parser.add_argument("--focus", choices=["smoke", "full", "bounds", "share", "tree"], default="full")
    args = parser.parse_args()
    if args.focus == "tree" and not args.local_only:
        parser.error("the tree filesystem fixture requires --local-only")
    args.failure_only = False
    if not args.local_only and not (args.windows and args.windows_sha):
        parser.error("actual Windows pin and hash required")
    FileRunner(args).run()


if __name__ == "__main__":
    main()
