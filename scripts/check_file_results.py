#!/usr/bin/env python3
"""Verify task outcomes on actual Native and Chromium file entry points."""
import argparse
import json
from pathlib import Path
import subprocess
import time

from check_browser_files import BrowserFilesRunner
from check_browser_onboarding import BrowserControl

from check_native_client import Host


class ResultBrowser(BrowserControl):
    def start(self, actor, action, invitation=None, configuration=None):
        config = configuration or dict(rtc_enabled=False, relays=[self.runner.relay_url],
                                       maintenance=dict(contact_timeout_ms=4000))
        return super().start(actor, action, invitation, config)


class ResultRunner(BrowserFilesRunner):
    def __init__(self, args, relay_url):
        super().__init__(args)
        self.relay_url = relay_url
        self.configuration = self.private_root / "relay.json"
        self.configuration.write_text(json.dumps(dict(
            defaults=dict(revision=2, resources=[]),
            replacement=[dict(url=relay_url, uses=["DataRelay"], limitation="owned file outcome relay")],
            disabled=[], disabled_uses=["Observation", "Lookup", "Signaling"],
            lan_discovery="Disabled", port_mapping="Disabled",
            maintenance=dict(contact_timeout_ms=4000),
            udp_direct_disabled=True, tcp_direct_disabled=True,
        )))

    def native_configuration(self, _remote):
        return str(self.configuration)

    def send(self, source, target, path):
        if not isinstance(source, str) and isinstance(target, str):
            address = dict(id=self.browser_nodes[target], addrs=[{"Relay": self.relay_url}])
            return source.call("file_send", address=address, path=path)["task"]
        return super().send(source, target, path)

    def not_sent(self, sender, receiver, folder, name):
        if isinstance(sender, str):
            source, _ = self.generate_browser(sender, name, 39)
        else:
            source, _ = self.generate(sender, name, 39)
        receiver.stop()
        task = self.send(sender, receiver, source)
        unsent = self.wait_task(sender, task)
        assert unsent["state"] == "not_sent", unsent
        assert unsent["attempts"] == unsent["bytes"] == 0 and unsent["receipt"] is None, unsent

        # Prove the same identity can receive a new file without a preliminary
        # Ping, while the old task never appears or creates a file.
        reopened = Host(self, receiver.label + "-reopened", False, "open", receiver.directory)
        assert reopened.node == receiver.node
        if not reopened.call("files_status")["enabled"]:
            reopened.call("files_enable", directory=folder)
        if isinstance(sender, str):
            sent_now, expected = self.generate_browser(sender, name + ".online", 64)
        else:
            sent_now, expected = self.generate(sender, name + ".online", 64)
        self.delivered_mixed(sender, reopened, sent_now, expected, folder)
        assert self.task(reopened, task) is None
        assert self.task(sender, task) == unsent
        assert not self.listing(folder, False)
        self.record(reopened.label, "not_sent_did_not_queue", dict(task=task, elapsedState=unsent["state"]))
        return reopened

    def lost_reply(self, sender, receiver, folder, name):
        if isinstance(sender, str):
            path, expected = self.generate_browser(sender, name, 17531)
        else:
            path, expected = self.generate(sender, name, 17531)
        basename = Path(folder) / name

        receiver.call("file_drop_reply", name=name, reply="ready")
        task = self.send(sender, receiver, path)
        result = self.wait_task(sender, task)
        assert result["state"] == "result_unconfirmed", result
        assert result["receipt"] is None and result["attempts"] == 1 and result["bytes"] == 0, result
        seen = self.task(receiver, task)
        assert seen["state"] == "interrupted" and seen["receipt"] is None, seen
        assert len([item for item in receiver.call("files_status")["tasks"] if item["id"] == task]) == 1
        assert not basename.exists()
        self.cancel(receiver, task)
        assert self.wait_task(receiver, task)["state"] == "cancelled"
        assert not self.listing(folder, False)
        self.record(receiver.label, "only_original_offer_after_lost_ready", dict(task=task, result=result["state"]))

        # Seed an occupied basename to verify non-overwrite and ensure a
        # repeated receive would produce a distinguishable third file.
        basename.write_bytes(b"keep the existing file")
        receiver.call("file_drop_reply", name=name, reply="saved")
        task = self.send(sender, receiver, path)
        result = self.wait_task(sender, task)
        saved = self.wait_task(receiver, task)
        assert result["state"] == saved["state"] == "complete", (result, saved)
        assert result["attempts"] == saved["attempts"] == 1, (result, saved)
        assert result["receipt"] == saved["receipt"]
        saved_name = f"{basename.stem} (2){basename.suffix}"
        assert result["receipt"] == dict(id=task, saved_name=saved_name, **expected)
        assert self.hash_file(str(basename.with_name(saved_name)), False) == expected
        assert basename.read_bytes() == b"keep the existing file"
        assert set(self.listing(folder, False)) == {name, saved_name}
        basename.unlink()
        basename.with_name(saved_name).unlink()
        self.record(receiver.label, "read_only_lookup_after_lost_saved_reply",
                    dict(task=task, filesPreserved=2, receipt=result["receipt"]))

    def disabled_after_save(self, sender, receiver, folder):
        name = "saved-before-service-disabled.bin"
        if isinstance(sender, str):
            path, expected = self.generate_browser(sender, name, 65552)
        else:
            path, expected = self.generate(sender, name, 65552)
        receiver.call("file_drop_reply", name=name, reply="hold_saved")
        task = self.send(sender, receiver, path)
        saved = self.wait_task(receiver, task)
        assert saved["state"] == "complete", saved
        assert self.task(sender, task)["receipt"] is None
        receiver.call("files_disable")
        unresolved = self.wait_task(sender, task)
        assert unresolved["state"] == "result_unconfirmed", unresolved
        assert unresolved["attempts"] == 1 and unresolved["receipt"] is None
        assert unresolved["bytes"] == expected["size"]
        assert self.hash_file(str(Path(folder) / name), False) == expected
        assert self.listing(folder, False) == [name]
        (Path(folder) / name).unlink()
        receiver.call("files_enable", directory=folder)
        self.record(receiver.label, "service_stopped_after_real_save", dict(
            task=task, receiver=saved["state"], sender=unresolved["state"], bytes=expected["size"]))

    def native(self):
        receiver, sender = self.paired("native")
        folder = self.enable(receiver, "native-outcomes")
        sender.call("service_sync", address=receiver.address)
        receiver = self.not_sent(sender, receiver, folder, "native-offline.bin")
        self.lost_reply(sender, receiver, folder, "native-lost.bin")
        self.disabled_after_save(sender, receiver, folder)

    def chromium(self):
        receiver = self.native_creator("mixed-native")
        browser = self.browser_member(receiver, "mixed-browser")
        folder = self.enable(receiver, "mixed-outcomes")
        receiver = self.not_sent(browser, receiver, folder, "browser-offline.bin")
        self.lost_reply(browser, receiver, folder, "browser-lost.bin")
        self.disabled_after_save(browser, receiver, folder)

        self.browser.call(browser, "enable_files")
        path, expected = self.generate(receiver, "native-to-opfs.bin", 131089)
        self.browser.call(browser, "file_abort_save")
        task = self.send(receiver, browser, path)
        send = self.wait_task(receiver, task)
        receive = self.wait_task(browser, task)
        assert send["state"] == receive["state"] == "failed", (send, receive)
        assert send["error"] == receive["error"] == "save_failed", (send, receive)
        assert send["bytes"] == receive["bytes"] == expected["size"], (send, receive)
        assert send["receipt"] is None and receive["receipt"] is None
        assert not self.browser.call(browser, "file_list")
        self.record(browser, "full_bytes_did_not_mean_saved", dict(task=task, bytes=send["bytes"]))
        self.delivered_mixed(receiver, browser, path, expected, hold=True)

    def run(self):
        try:
            if self.args.package:
                self.browser = ResultBrowser(self, self.args)
                self.chromium()
            else:
                self.native()
        finally:
            try:
                if hasattr(self, "browser"):
                    assert self.browser.close()["exit"] == 0
            finally:
                assert all("error" not in entry for entry in self.cleanup())


def main(runner=ResultRunner, focus="file-results", configure=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", type=Path, required=True)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--relay", type=Path, required=True)
    parser.add_argument("--package", type=Path, help="Chromium case; omit for Native-only")
    parser.add_argument("--build-receipt", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--chromium", type=Path, default=Path.home() / ".cache/ms-playwright/chromium-1243/chrome-linux64/chrome")
    if configure:
        configure(parser)
    args = parser.parse_args()
    args.focus = focus
    args.windows = args.windows_sha = None
    args.local_only, args.failure_only = True, False
    if args.package:
        import hashlib
        if not args.build_receipt:
            parser.error("--package requires --build-receipt")
        build = json.loads(args.build_receipt.read_text())
        assert build["exit"] == build["bindgenExit"] == 0 and build["sourceFrozenDuringBuild"]
        actual = {path.relative_to(args.package).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
                  for path in args.package.rglob("*") if path.is_file()}
        assert actual == build["artifacts"]

    with subprocess.Popen([str(args.relay.resolve()), "relay", "0"], stdout=subprocess.PIPE, text=True) as relay:
        try:
            ready = relay.stdout.readline().strip().split()
            assert len(ready) == 2 and ready[0] == "RELAY", ready
            runner(args, f"http://{ready[1]}/").run()
        finally:
            relay.terminate()
            relay.wait(timeout=10)


if __name__ == "__main__":
    main()
