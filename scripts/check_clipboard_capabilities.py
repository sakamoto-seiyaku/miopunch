#!/usr/bin/env python3
"""Actual headless and X11 capability for a Linux node without delayed relay."""
import argparse
from pathlib import Path
from types import SimpleNamespace

from check_clipboard import Desktop, Host, Runner


class CapabilityRunner(Runner):
    def scenario(self):
        desktop = Desktop(self, "headless-control")
        environment = dict(desktop.env)
        environment.pop("DISPLAY", None)
        environment.pop("WAYLAND_DISPLAY", None)
        headless = Host(self, "headless", SimpleNamespace(env=environment))
        headless.call("clipboard_enable", ok=False)
        absent = headless.call("clipboard_status")
        assert not absent["enabled"] and not absent["capability"]["read"] and absent["capability"]["reason"]
        assert not next(item for item in headless.call("service_status")["services"] if item["service"] == "clipboard")["capable"]
        self.record("headless", "truthful_no_desktop", {"no_fake_buffer": True, "unavailable_and_disabled": True})
        headless.close()
        self.core()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linux", type=Path, required=True)
    parser.add_argument("--linux-sha", required=True)
    parser.add_argument("--tools", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.case = "capabilities"
    CapabilityRunner(args).run()


if __name__ == "__main__":
    main()
