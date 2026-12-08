#!/usr/bin/env python3
"""Regression checks for the verification driver's JSON-lines protocol."""

import io
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from verify import ProcessPipe


class ProcessPipeTests(unittest.TestCase):
    def pipe(self, *messages):
        process = SimpleNamespace(stdin=io.BytesIO())
        pipe = ProcessPipe(process, "native client")
        pipe.pending.extend(b"".join(json.dumps(message).encode() + b"\n" for message in messages))
        return pipe

    def test_async_events_do_not_replace_command_reply(self):
        pipe = self.pipe(
            {"event": "unified-control-ready", "restricted": True},
            {"event": "unified-path-ready"},
            {"id": 1, "ok": True, "result": {"requests": []}},
        )
        self.assertEqual(pipe.call("requests"), {"requests": []})
        self.assertEqual(json.loads(pipe.process.stdin.getvalue()), {"id": 1, "op": "requests"})

    def test_reply_id_is_still_checked_after_an_event(self):
        pipe = self.pipe({"event": "unified-control-ready"}, {"id": 2, "ok": True, "result": {}})
        with self.assertRaisesRegex(RuntimeError, "wrong reply for requests"):
            pipe.call("requests")

    def test_unexpected_ready_or_reply_with_event_is_not_discarded(self):
        for message in ({"event": "ready"}, {"id": 2, "event": "diagnostic", "ok": True}):
            with self.subTest(message=message):
                pipe = self.pipe(message)
                with self.assertRaisesRegex(RuntimeError, "wrong reply for requests"):
                    pipe.call("requests")

    def test_events_do_not_extend_the_command_deadline(self):
        pipe = self.pipe({"event": "unified-control-ready"}, {"event": "unified-path-ready"})
        with patch("verify.time.monotonic", side_effect=[100, 100, 160]):
            with self.assertRaisesRegex(RuntimeError, "timed out during requests"):
                pipe.call("requests")


if __name__ == "__main__":
    unittest.main()
