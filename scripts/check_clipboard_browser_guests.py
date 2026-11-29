#!/usr/bin/env python3
"""Scoped admission on current Native/Browser hosts without a delayed adapter."""
import argparse
import json
from pathlib import Path
import time

from check_clipboard import Desktop, Host
from check_clipboard_browser import Browser, BrowserRunner


class GuestBrowserRunner(BrowserRunner):
    def scenario(self):
        native_desktop, browser_desktop = Desktop(self, "guest-native"), Desktop(self, "guest-browser")
        native_desktop.copy("M117 owned native guest baseline")
        browser_desktop.copy("M117 owned browser guest baseline")
        browser = Browser(self, self.args, browser_desktop)
        browser.call("open")
        config = json.dumps({"rtc_enabled": False, "relays": ["https://aps1-1.relay.n0.iroh.link./"]})
        path = self.private / "mixed-clipboard-invitation"
        if self.args.role == "browser-guest":
            native = Host(self, "guest-native", native_desktop)
            native.call("clipboard_enable", ok=False)
            native.call("guest_issue", path=str(path), provider=native.address, service="clipboard",
                        seconds=60 if self.args.ending == "expiry" else 180)
            status = browser.call("start", "join_guest", config, path.read_text())
            browser.call("grant_clipboard")
            browser.call("enable_clipboard", ok=False)
            assert browser.call("redeem_guest")["scope"]["service"] == "clipboard"
        else:
            status = browser.call("start", "create", config)
            # Save the fresh test card privately, then acknowledge that save.
            card = self.private / "browser-provider-card"
            card.write_text(browser.call("export_recovery_card", None))
            card.chmod(0o600)
            browser.call("acknowledge_recovery_saved")
            browser.call("grant_clipboard")
            browser.call("enable_clipboard", ok=False)
            address = dict(id=status["id"], addrs=[{"Relay": "https://aps1-1.relay.n0.iroh.link./"}])
            path.write_text(browser.call("issue_service_guest", json.dumps(address), "clipboard", int(time.time()) + 180))
            path.chmod(0o600)
            native = Host(self, "guest-native", native_desktop, "join-guest", path)
            native.call("clipboard_enable", ok=False)
            assert native.call("guest_redeem")["scope"]["service"] == "clipboard"
        assert not native.call("clipboard_status")["enabled"]
        assert not browser.call("clipboard_status")["enabled"]
        assert native_desktop.read() == "M117 owned native guest baseline"
        assert browser_desktop.read() == "M117 owned browser guest baseline"
        if self.args.role == "browser-guest":
            status = lambda: browser.call("guest_status")
            leave = lambda: browser.call("end_guest")
        else:
            status = lambda: native.call("guest_status")
            leave = lambda: native.call("guest_end")
        assert status()["stage"] == "GuestActive"
        if self.args.ending == "expiry":
            self.until(lambda: status()["stage"] == "GuestExpired", "ordinary guest expiration", 65)
        else:
            ended = leave()
            assert ended["ended_locally"] and all(item["saved"] for item in ended["delivery"])
        self.record(self.args.role, "guest_scope_and_no_delayed_adapter", {"exact_invited_service": True,
                    "ordinary_guest_lifecycle": True, "independent_selections_unchanged": True})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", type=Path, required=True)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--tools", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--build-receipt", type=Path, required=True)
    parser.add_argument("--chromium", type=Path, default=Path("/home/js/.cache/ms-playwright/chromium-1243/chrome-linux64/chrome"))
    parser.add_argument("--role", choices=["browser-guest", "browser-provider"], required=True)
    parser.add_argument("--ending", choices=["acl-exit", "expiry"], default="acl-exit")
    args = parser.parse_args()
    args.case = args.role
    GuestBrowserRunner(args).run()


if __name__ == "__main__":
    main()
