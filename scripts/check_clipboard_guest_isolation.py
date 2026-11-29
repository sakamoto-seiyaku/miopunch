#!/usr/bin/env python3
"""A Windows Clipboard guest can fetch its current entry without member authority."""
import argparse

from check_clipboard_platform import PlatformRunner, WindowsHost, windows_arguments


class IsolationRunner(PlatformRunner):
    def scenario(self):
        provider = WindowsHost(self, "main", "create")
        invitation = provider.export_invitation("guest_issue", provider=provider.address,
                                                 service="clipboard", seconds=120)
        guest = WindowsHost(self, "laptop", "join-guest", invitation)
        assert guest.call("guest_redeem")["stage"] == "GuestActive"
        provider.call("clipboard_enable")
        guest.call("clipboard_enable")
        guest.call("ping", ok=False, address=provider.address)
        assert guest.call("guest_status")["stage"] == "GuestActive"
        assert guest.node not in [member["node"] for member in provider.call("status")["members"]]
        for count in (1, 2):
            marker = f"MioCube scoped Windows clipboard · {count} 中文"
            provider.send("editor_copy", text=marker)
            self.until(lambda: guest.call("clipboard_status")["installed"] == count,
                       "scoped guest receives its current metadata")
            assert provider.call("clipboard_status")["served"] == count - 1
            assert guest.send("read_saved", text=marker)["matches"]
            assert provider.call("clipboard_status")["served"] == count
        self.record("guest", "scoped_on_demand_reads_without_member_access", {
            "permitted_scoped_fetches": 2, "member_ping_rejected": True,
        })
        guest.call("guest_end")
        for host in (provider, guest):
            host.call("clipboard_disable")
            assert host.send("editor_finish")["finished"]
            host.send("copy", label="final-owned", bytes=128)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    windows_arguments(parser)
    IsolationRunner(parser.parse_args()).run()


if __name__ == "__main__":
    main()
