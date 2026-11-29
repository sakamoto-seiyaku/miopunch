#!/usr/bin/env python3
"""Check the ready handshake before a Windows peer receives Clipboard metadata."""
import argparse

from check_clipboard_platform import PlatformRunner, WindowsHost, windows_arguments


class PeersRunner(PlatformRunner):
    def scenario(self):
        source = WindowsHost(self, "main", "create")
        invitation = source.export_invitation("issue_precode", seconds=3600, max_uses=1)
        peer = WindowsHost(self, "laptop", "join", invitation)
        assert peer.call("request", path=peer.runtime + "/invitation.json")["stage"] == "Complete"
        assert peer.call("ping", address=source.address)["reply"] == "PONG"
        source.call("clipboard_enable")
        first = "MioCube owned copy before peer enable 中文"
        source.send("editor_copy", text=first)
        assert not peer.send("read_saved", text=first)["matches"]
        assert peer.call("clipboard_status")["received"] == 0
        assert source.call("clipboard_status")["announced"] == 0
        peer.call("clipboard_enable")
        self.until(lambda: peer.call("clipboard_status")["installed"] == 1,
                   "newly enabled peer discovers the still-current entry")
        assert source.call("clipboard_status")["body_bytes"] == 0
        assert peer.send("read_saved", text=first)["matches"]
        second = "MioCube owned copy after peer enable 中文"
        source.send("editor_copy", text=second)
        self.until(lambda: peer.call("clipboard_status")["installed"] == 2, "ready peer's replacement offer")
        assert peer.send("read_saved", text=second)["matches"]
        assert source.call("clipboard_status")["served"] == 2
        for host in (source, peer):
            host.call("clipboard_disable")
            assert host.send("editor_finish")["finished"]
            host.send("copy", label="final-owned", bytes=128)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    windows_arguments(parser)
    PeersRunner(parser.parse_args()).run()


if __name__ == "__main__":
    main()
