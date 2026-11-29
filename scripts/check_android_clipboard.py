#!/usr/bin/env python3
"""Installed Android foreground clipboard public entry, using frozen SDK pins."""
import argparse
import json
from pathlib import Path

from check_android_host import AndroidActor
from check_clipboard import Desktop, Host
from check_web_service import OwnedNode, WebRunner


class ClipboardDesktop:
    def __init__(self, runner, name):
        self.runner, self.name, self.reader = runner, name, self
        runner.targets.append(self)
        self.desktop = Desktop(runner, name)

    def is_alive(self):
        return not self.desktop.terminal()

    def close(self):
        self.desktop.close()
        self.desktop.release_lease()
        assert self.desktop.terminal()
        return {"desktop": self.name, "owned_X11_terminal": True}


class ClipboardNode(Host):
    def __init__(self, runner, label, desktop, action="create", invitation=None):
        runner.nodes.append(self)
        super().__init__(runner, label, desktop, action, invitation)
        self.identity = self.node


class AndroidClipboardRunner(WebRunner):
    def scenario(self):
        resources = {
            "defaults": {"revision": 2, "resources": []},
            "replacement": [], "disabled": [],
            "disabled_uses": ["Observation", "Lookup", "Signaling", "DataRelay"],
            "lan_discovery": "Disabled", "port_mapping": "Disabled",
        }
        self.native_configuration = self.private / "resources.json"
        self.native_configuration.write_text(json.dumps(resources))
        self.configuration = self.native_configuration
        self.freeze_source(Path(__file__).with_name("check_android_host.py"))
        self.freeze_source(Path(__file__).with_name("check_clipboard.py"))
        self.hosts, self.desktops = [], []
        if self.args.tools:
            self.tools = self.args.tools.resolve()
            assert (self.tools / "xclip").is_file()
            desktop = ClipboardDesktop(self, "linux-clipboard").desktop
            desktop.copy("M121 independently owned Linux baseline")
            peer = ClipboardNode(self, "linux-peer", desktop)
        else:
            peer = OwnedNode(self, "linux-peer")
        android = AndroidActor(self)
        invitation = self.private / "android-invitation"
        peer.call("issue_precode", path=str(invitation), seconds=600, max_uses=1)
        private_invitation = android.write_private("invitation.json", invitation.read_bytes())
        started = android.call("start", mode={"action": "join", "invitation": invitation.read_text()}, resources=resources)
        assert started["ok"] and started["result"]["status"]["node"] != peer.identity
        assert android.sdk("request", path=private_invitation)["stage"] == "Complete"
        assert android.sdk("ping", address=peer.address)["reply"] == "PONG"
        self.until(lambda: android.call("snapshot")["window_focused"], "actual Android foreground window", seconds=15)
        self.record("controller", "clipboard_entry_preconditions", {
            "installed_APK": True, "actual_focused_Activity": True,
            "independent_admitted_peer": True, "authenticated_PING": True,
            "original_clipboard_not_read_or_changed_by_controller": True,
        })
        if self.args.tools:
            assert android.call("clipboard_begin", label="baseline", bytes=128)["matches"]
        response = android.call("request", request={"id": android.counter + 1, "op": "clipboard_enable"})
        assert not response["ok"], "Android advertised unavailable delayed relay"
        state = android.sdk("clipboard_status")
        assert not state["enabled"] and state["capability"]["formats"] == []
        assert android.sdk("ping", address=peer.address)["reply"] == "PONG"
        if self.args.tools:
            assert android.call("clipboard_expect", label="baseline", bytes=128)["matches"]
            restored = android.call("clipboard_restore")
            assert restored["restored_if_matching_owned_revision"] and not restored["original_clipboard_exported"]
        self.record("controller", "android_delayed_relay_unavailable", {
            "foreground_enable_rejected": True, "member_ping_continues": True,
        })
        android.call("finish")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["binary", "source-receipt", "apk-receipt", "output", "device-selection"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--tools", type=Path, help="Existing private xclip directory for independent clipboard observation")
    args = parser.parse_args()
    selected = json.loads(args.device_selection.read_text())
    args.adb, args.serial, args.case = Path(selected["adb"]), selected["serial"], "android-clipboard-entry"
    AndroidClipboardRunner(args).run()


if __name__ == "__main__":
    main()
