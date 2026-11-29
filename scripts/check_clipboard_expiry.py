#!/usr/bin/env python3
"""A naturally expired Clipboard guest cannot render its pending Windows entry."""
import argparse

from check_clipboard_platform import PlatformRunner, WindowsHost, windows_arguments


class ExpiryRunner(PlatformRunner):
    def scenario(self):
        provider = WindowsHost(self, "main", "create")
        invitation = provider.export_invitation("guest_issue", provider=provider.address,
                                                 service="clipboard", seconds=65)
        guest = WindowsHost(self, "laptop", "join-guest", invitation)
        assert guest.call("guest_redeem")["stage"] == "GuestActive"
        for host in (provider, guest):
            host.call("clipboard_enable")
        marker = "MioCube unrendered offer before ordinary guest expiration 中文"
        provider.send("editor_copy", text=marker)
        self.until(lambda: guest.call("clipboard_status")["installed"] == 1, "pre-expiry offer installed")
        assert provider.call("clipboard_status")["body_bytes"] == 0
        self.until(lambda: guest.call("guest_status")["stage"] == "GuestExpired",
                   "natural guest deadline", seconds=70)
        assert not guest.send("read_saved", text=marker)["matches"]
        assert provider.call("clipboard_status")["body_bytes"] == 0
        self.record("guest", "ordinary_guest_deadline_retires_pending_offer", {"expired": True, "body_bytes": 0})
        for host in (provider, guest):
            host.call("clipboard_disable")
            assert host.send("editor_finish")["finished"]
            host.send("copy", label="final-owned", bytes=128)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    windows_arguments(parser)
    ExpiryRunner(parser.parse_args()).run()


if __name__ == "__main__":
    main()
