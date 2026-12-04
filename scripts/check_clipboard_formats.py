#!/usr/bin/env python3
"""Observe real image-only and empty-text clipboard values independently of relay."""
import argparse
import json
from pathlib import Path
import subprocess

from check_clipboard import Desktop, Host
from check_clipboard_browser import Browser, BrowserRunner


class FormatsRunner(BrowserRunner):
    def scenario(self):
        native_desktop, browser_desktop = Desktop(self, "format-native"), Desktop(self, "format-browser")
        native_desktop.copy("M117 owned native format baseline")
        browser_desktop.copy("M117 owned browser format baseline")
        native = Host(self, "format-native", native_desktop)
        invitation = self.private / "format-invitation"
        native.call("issue_precode", path=str(invitation), seconds=3600, max_uses=1)
        try:
            browser = Browser(self, self.args, browser_desktop)
            browser.call("open")
            configuration = json.dumps({"rtc_enabled": False, "relays": ["https://aps1-1.relay.n0.iroh.link./"]})
            browser.call("start", "join", configuration, invitation.read_text())
            assert browser.call("request_join", False) == "Complete"
            browser.call("grant_clipboard")
            browser.call("enable_clipboard", ok=False)
            clipboard = browser.call("clipboard_status")
            assert clipboard["capability"]["formats"] == []
            assert clipboard["current_formats"] == []
            assert clipboard["served"] == clipboard["rendered"] == clipboard["body_bytes"] == 0
            browser.call("copy_owned_png")
            self.until(lambda: browser_desktop.read() is None, "owned image has no text target")
            image = subprocess.run(
                [str(self.tools / "xclip"), "-selection", "clipboard", "-out", "-target", "image/png"],
                env=browser_desktop.env, capture_output=True, check=True, timeout=3).stdout
            assert image[:16] == b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"
            assert image[16:24] == b"\0\0\0\1\0\0\0\1"
            browser_desktop.copy("")
            assert browser_desktop.read() == ""
            assert native_desktop.read() == "M117 owned native format baseline"
            # Local image/text clipboard operations do not make unsupported
            # browser relay formats appear in status or transfer a body.
            after = browser.call("clipboard_status")
            assert after["current_formats"] == []
            assert after["served"] == after["rendered"] == after["body_bytes"] == 0
            self.record("formats", "independent_system_formats", {"image_has_no_text": True,
                        "png_target_contains_expected_dimensions": True,
                        "empty_text_target_exists": True, "other_selection_unchanged": True})
        finally:
            if hasattr(self, "browser"):
                self.browser.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", type=Path, required=True)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--tools", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--build-receipt", type=Path, required=True)
    parser.add_argument("--chromium", type=Path, default=Path("/home/js/.cache/ms-playwright/chromium-1243/chrome-linux64/chrome"))
    args = parser.parse_args()
    args.case = "formats"
    FormatsRunner(args).run()


if __name__ == "__main__":
    main()
