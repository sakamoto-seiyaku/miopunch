"""In-memory Windows attempt directories and a stand-in for the local FFmpeg decoder."""

import io
import json
from pathlib import Path
import sys
import unittest
from unittest import mock

if __package__:
    from . import check_windows_stream_run as run
    from . import check_windows_stream_sample as sample
else:
    import check_windows_stream_run as run
    import check_windows_stream_sample as sample


VIEWER = Path("viewer/attempt-0002")
SENDER = Path("sender/attempt-0005")
VISIBLE = [1920, 1080]


def attempt(codec="h264", *, offset=0, count=3):
    # Session metadata uses Rust Debug names, while the v1 index uses wire names.
    name = {"h264": "H264", "hevc": "Hevc", "av1": "Av1"}[codec]
    vendor, backend, surface = {
        "h264": (0x10DE, "nvenc", "d3d11/nv12"),
        "hevc": (0x8086, "qsv", "qsv/nv12"),
        "av1": (0x1002, "amf", "d3d11/nv12"),
    }[codec]
    decoded = [1920, 1082] if codec == "av1" else VISIBLE
    encoder_gpu = {"name": "Sender GPU", "luid": "66599", "vendor_id": vendor, "device_id": 1}
    decoder_gpu = {"name": "Viewer GPU", "luid": "90123", "vendor_id": 0x8086, "device_id": 2}
    source = {
        "desktop_width": 2560, "desktop_height": 1440, "capture_adapter": encoder_gpu,
        "output_width": 1920, "output_height": 1080, "target_fps": 60,
        "target_bitrate_kbps": 10000, "vbv_buffer_bits": 333333, "min_qp": 18, "gop": 600,
        "codec": name,
        "encoder": {
            "codec": name, "implementation": f"{codec}_{backend}", "ffmpeg_version": "8.1",
            "adapter": encoder_gpu, "hardware_frame_format": surface, "visible_size": VISIBLE,
            "coded_size": decoded, "alignment": "1080p" if codec == "av1" else "",
        },
    }
    device = {
        "decoder": {
            "codec": name, "implementation": f"{codec}/d3d11va", "ffmpeg_version": "8.1",
            "adapter": decoder_gpu, "hardware_frame_format": "d3d11/nv12",
            "visible_size": decoded, "coded_size": decoded, "alignment": "",
        },
        "first_hardware_frame": {
            "sequence": 0, "adapter_luid": "90123", "format": "d3d11/nv12",
            "texture_size": [1920, 1152], "visible_size": decoded, "zero_copy": True, "present_us": 120,
        },
    }
    captures, queue, receives, paints = [], [], [], []
    for i in range(count):
        stamp = offset + 17000 * i
        arrival = 5000 + 17000 * i
        length = 11 if i == 0 else 4
        captures.append(dict(sender_capture_us=stamp, acquire_wait_us=900, encode_call_us=300, output_packets=1))
        queue.append(dict(video_sequence=i, sender_capture_us=stamp, encoded_bytes=length,
                          occupied_slots_before=0, enqueue_wait_us=5, enqueued=True))
        receives.append(dict(sequence=i, sender_capture_us=stamp, viewer_received_us=arrival,
                             decode_us=100, encoded_bytes=length, output_pictures=1))
        paints.append(dict(sequence=i, viewer_paint_us=arrival + 500))
    lengths = [row["encoded_bytes"] for row in receives[:90]]
    return {
        SENDER / "capture-source.json": source,
        SENDER / "captured.json": {"truncated": False, "points": captures},
        SENDER / "queued.json": {"truncated": False, "points": queue},
        VIEWER / "decode-device.json": device,
        VIEWER / "decoded.json": {"truncated": False, "points": receives},
        VIEWER / "painted.json": {"truncated": False, "points": paints},
        VIEWER / "sample.json": {"version": 1, "codec": codec, "packet_lengths": lengths},
        VIEWER / "received.es": b"x" * sum(lengths),
    }


def software_decode(codec, data, sizes, dimensions, on_first_frame):
    return {
        "decoder": sample.DECODERS[codec],
        "decoded_frames": [
            {"packet": i, "key_frame": i == 0, "width": dimensions[0], "height": dimensions[1]}
            for i in range(len(sizes))
        ],
    }


class WindowsStreamEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.files = attempt()

        def open_evidence(path, mode):
            self.assertEqual(mode, "rb")
            if path not in self.files:
                raise FileNotFoundError(str(path))
            record = self.files[path]
            return io.BytesIO(record if isinstance(record, bytes) else json.dumps(record).encode())

        self.enterContext(mock.patch.object(Path, "open", open_evidence))
        self.decode = self.enterContext(mock.patch.object(sample, "decode", side_effect=software_decode))

    def check(self):
        return sample.check_sample(VIEWER, SENDER, "h264", (1920, 1080), 3)

    def test_raw_attempt_cli_and_independent_decode(self):
        for codec in ("h264", "hevc", "av1"):
            with self.subTest(codec=codec):
                self.files = attempt(codec, count=91)
                del self.files[VIEWER / "painted.json"]  # The sample is independent of the paint window.
                args = ["check_windows_stream_sample.py", str(VIEWER), str(SENDER), "--codec", codec]
                with mock.patch.object(sys, "argv", args), mock.patch("sys.stdout", new_callable=io.StringIO) as out:
                    self.assertEqual(sample.main(), 0)
                proof = json.loads(out.getvalue())
                hardware = proof["windows_hardware"]
                encoder = self.files[SENDER / "capture-source.json"]["encoder"]
                self.assertEqual(hardware["encoder"], encoder["implementation"])
                self.assertEqual(hardware["decoder"], f"{codec}/d3d11va")
                self.assertEqual(hardware["matched_packets"], 90)
                self.assertEqual(hardware["visible_size"], VISIBLE)
                self.assertEqual(proof["decoder"], sample.DECODERS[codec])
                expected_size = (1920, 1082 if codec == "av1" else 1080)
                self.decode.assert_called_with(codec, self.files[VIEWER / "received.es"], [11] + [4] * 89,
                                               expected_size, None)

    def test_other_sender_timeline_with_same_sequences_and_lengths(self):
        other = attempt(offset=4000)
        for filename in ("captured.json", "queued.json"):
            self.files[SENDER / filename] = other[SENDER / filename]
        with self.assertRaisesRegex(ValueError, "disagree for frame 0"):
            self.check()
        self.decode.assert_not_called()

    def test_missing_device_cannot_be_replaced_by_flat_flags(self):
        del self.files[VIEWER / "decode-device.json"]
        self.files[VIEWER / "sample.json"].update(
            hardware_encode=True, hardware_decode=True, encoder="h264_nvenc", decoder="h264/d3d11va")
        with self.assertRaisesRegex(FileNotFoundError, "decode-device.json"):
            self.check()

    def test_every_packet_must_match_both_timelines_and_index(self):
        for filename in (SENDER / "queued.json", VIEWER / "decoded.json"):
            with self.subTest(filename=filename):
                self.files = attempt()
                self.files[filename]["points"][2]["encoded_bytes"] += 1
                with self.assertRaisesRegex(ValueError, "frame 2"):
                    self.check()
        self.files = attempt()
        self.files[VIEWER / "sample.json"]["packet_lengths"] = [10, 5, 4]  # Same total.
        with self.assertRaisesRegex(ValueError, "packet length"):
            self.check()

    def test_queue_and_capture_required_even_for_short_sample(self):
        self.files[SENDER / "queued.json"]["points"][1]["enqueued"] = False
        with self.assertRaisesRegex(ValueError, "disagree for frame 1"):
            self.check()
        self.files = attempt()
        self.files[SENDER / "captured.json"]["points"].pop()
        with self.assertRaisesRegex(ValueError, "missing sender capture for frame 2"):
            self.check()

    def test_hardware_must_match_codec_device_and_first_sampled_frame(self):
        for section, key, wrong in (
            ("encoder", "implementation", "libx264"),
            ("decoder", "codec", "Hevc"),
            ("decoder", "implementation", "h264"),
            ("first_hardware_frame", "adapter_luid", "66599"),
            ("first_hardware_frame", "sequence", 1),
            ("first_hardware_frame", "zero_copy", False),
            ("first_hardware_frame", "visible_size", [1280, 720]),
        ):
            with self.subTest(section=section, key=key):
                self.files = attempt()
                path = SENDER / "capture-source.json" if section == "encoder" else VIEWER / "decode-device.json"
                self.files[path][section][key] = wrong
                with self.assertRaises(ValueError):
                    self.check()
        self.decode.assert_not_called()

    def test_software_decode_still_requires_first_random_access_frame(self):
        self.decode.side_effect = None
        self.decode.return_value = {"decoded_frames": [{"packet": 0, "key_frame": False}] * 3}
        with self.assertRaisesRegex(ValueError, "random-access"):
            self.check()

    def test_padding_must_be_accounted_for_by_encoder(self):
        self.files = attempt("av1")
        self.files[SENDER / "capture-source.json"]["encoder"]["coded_size"] = [1920, 1080]
        with self.assertRaisesRegex(ValueError, "dimensions disagree"):
            sample.check_sample(VIEWER, SENDER, "av1", (1920, 1080), 3)
        self.decode.assert_not_called()

    def test_no_hardware_output_in_sample_prefix(self):
        self.files = attempt(count=91)
        for row in self.files[VIEWER / "decoded.json"]["points"][:90]:
            row["output_pictures"] = 0
        with self.assertRaisesRegex(ValueError, "no hardware picture"):
            self.check()

    def test_short_sample_is_not_a_steady_run(self):
        self.assertEqual(self.check()["windows_hardware"]["matched_packets"], 3)
        with self.assertRaisesRegex(ValueError, "need 600s"):
            run.summarize(VIEWER, SENDER)

    def test_sender_attempt_pressure_is_independent_of_received_window_and_fps(self):
        self.files = attempt(offset=900_000_000, count=63)
        queue = self.files[SENDER / "queued.json"]["points"]
        queue[20].update(occupied_slots_before=4, enqueued=False)
        for name in ("decoded.json", "painted.json"):
            self.files[VIEWER / name]["points"].pop(20)
        with mock.patch.object(run, "WINDOW_US", 1_000_000):
            result = run.summarize(VIEWER, SENDER)
            self.assertEqual(result["sender_enqueue_attempts"], 63)
            self.assertEqual(result["sender_dropped_before_enqueue"], 1)
            self.assertEqual(result["sender_max_pending_frames_before_enqueue"], 4)
            self.assertEqual(result["received_window_max_pending_frames_before_enqueue"], 0)
            self.assertTrue(result["meets_30_fps_on_average"])
            self.assertFalse(result["meets_sender_queue_limit"])
            self.assertFalse(result["meets_experiment_limits"])
            queue[21]["occupied_slots_before"] = 2
            with mock.patch.object(sys, "argv", ["check", str(VIEWER), str(SENDER)]), \
                    mock.patch("sys.stdout", new_callable=io.StringIO) as out:
                self.assertEqual(run.main(), 1)
            result = json.loads(out.getvalue())
            self.assertEqual(result["received_window_max_pending_frames_before_enqueue"], 2)
            self.assertEqual(result["sender_max_pending_frames_before_enqueue"], 4)
            self.assertGreater(result["average_painted_fps"], 30)
            queue.pop(20)
            self.assertFalse(run.summarize(VIEWER, SENDER)["meets_experiment_limits"])
            queue[20]["occupied_slots_before"] = 1
            self.assertTrue(run.summarize(VIEWER, SENDER)["meets_experiment_limits"])

    def test_rejects_truncated_or_unclassified_sender_attempts(self):
        queue = self.files[SENDER / "queued.json"]
        queue["truncated"] = True
        with self.assertRaisesRegex(ValueError, "incomplete"):
            run.summarize(VIEWER, SENDER)
        queue["truncated"] = False
        queue["points"][-1]["enqueued"] = 0
        with self.assertRaisesRegex(ValueError, "invalid enqueued"):
            run.summarize(VIEWER, SENDER)

    def test_steady_window_joins_only_its_frames(self):
        paints = self.files[VIEWER / "painted.json"]["points"]
        paints[-1]["viewer_paint_us"] = paints[0]["viewer_paint_us"] + 600_000_000
        self.files[VIEWER / "decoded.json"]["points"][-1]["viewer_received_us"] = paints[-1]["viewer_paint_us"]
        self.files[SENDER / "queued.json"]["points"][-1]["encoded_bytes"] += 1
        result = run.summarize(VIEWER, SENDER)
        self.assertEqual(result["painted_frames"], 2)
        self.assertFalse(result["meets_30_fps_on_average"])
        self.files[SENDER / "queued.json"]["points"][1]["encoded_bytes"] += 1
        with self.assertRaisesRegex(ValueError, "disagree for frame 1"):
            run.summarize(VIEWER, SENDER)


if __name__ == "__main__":
    unittest.main()
