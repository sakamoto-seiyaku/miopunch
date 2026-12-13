#!/usr/bin/env python3
"""Measure the 10-minute steady-state window of one MioCube stream attempt."""
import argparse
import json
import math
from pathlib import Path
import sys


WINDOW_US = 600_000_000
MIN_FPS = 30
MAX_PENDING_FRAMES = 1


def points(directory, filename, fields):
    source = directory / filename
    with source.open("rb") as stream:
        contents = stream.read(40 * 1024 * 1024 + 1)
    if len(contents) > 40 * 1024 * 1024:
        raise ValueError(f"{filename} exceeds the experiment's evidence size")
    record = json.loads(contents)
    if not isinstance(record, dict) or record.get("truncated") is not False:
        raise ValueError(f"{filename} is incomplete")
    rows = record.get("points")
    if not isinstance(rows, list) or not rows or len(rows) > 100_000:
        raise ValueError(f"{filename} has no complete timeline")
    for row in rows:
        if not isinstance(row, dict) or any(
            type(row.get(field)) is not int or row[field] < 0 for field in fields
        ):
            raise ValueError(f"{filename} has missing or invalid values")
    return rows


def ordered(rows, key, *, unique=False):
    values = [row[key] for row in rows]
    if any(b < a or (unique and b == a) for a, b in zip(values, values[1:])):
        raise ValueError(f"timeline is not ordered by {key}")


def p95(values):
    values = sorted(values)
    if not values:
        raise ValueError("the measured interval has no observations")
    return values[math.ceil(0.95 * len(values)) - 1]


class AttemptPair:
    """Join viewer access units to enqueued frames and source captures, independent of paints."""

    def __init__(self, viewer, sender):
        self.receives = points(viewer, "decoded.json", (
            "sequence", "sender_capture_us", "viewer_received_us", "decode_us", "encoded_bytes", "output_pictures",
        ))
        captures = points(sender, "captured.json", ("sender_capture_us", "acquire_wait_us", "encode_call_us"))
        queue = points(sender, "queued.json", (
            "video_sequence", "sender_capture_us", "encoded_bytes", "occupied_slots_before", "enqueue_wait_us",
        ))
        ordered(self.receives, "sequence", unique=True)
        ordered(self.receives, "viewer_received_us")
        ordered(queue, "video_sequence", unique=True)
        if any(type(row.get("enqueued")) is not bool for row in queue):
            raise ValueError("queued.json has missing or invalid enqueued flags")
        ordered(captures, "sender_capture_us")
        self.queued = {row["video_sequence"]: row for row in queue}
        self.captures = {row["sender_capture_us"]: row for row in captures}

    def match(self, row):
        queued = self.queued.get(row["sequence"])
        if (not queued or queued.get("enqueued") is not True
                or queued["sender_capture_us"] != row["sender_capture_us"]
                or queued["encoded_bytes"] != row["encoded_bytes"]):
            raise ValueError(f"sender and viewer evidence disagree for frame {row['sequence']}")
        if row["sender_capture_us"] not in self.captures:
            raise ValueError(f"missing sender capture for frame {row['sequence']}")
        return queued


def queue_measurements(pair, matched):
    # The sender timeline covers the whole attempt, including rejected
    # offers. Only the matched subset can use the viewer's time window.
    attempts = pair.queued.values()
    return {
        "sender_queue_scope": "entire sender attempt",
        "sender_duration_scope": "matched receives in viewer steady window",
        "sender_enqueue_attempts": len(attempts),
        "sender_dropped_before_enqueue": sum(not row["enqueued"] for row in attempts),
        "sender_max_pending_frames_before_enqueue": max(row["occupied_slots_before"] for row in attempts),
        "received_window_max_pending_frames_before_enqueue": max(row["occupied_slots_before"] for row in matched),
    }


def experiment_verdict(fps, queue_peak):
    fps_ok = fps >= MIN_FPS
    queue_ok = queue_peak <= MAX_PENDING_FRAMES
    return {
        "meets_30_fps_on_average": fps_ok,
        "sender_pending_frame_limit": MAX_PENDING_FRAMES,
        "meets_sender_queue_limit": queue_ok,
        "meets_experiment_limits": fps_ok and queue_ok,
    }


def summarize(viewer, sender):
    pair = AttemptPair(viewer, sender)
    receives = pair.receives
    paints = points(viewer, "painted.json", ("sequence", "viewer_paint_us"))
    ordered(paints, "sequence", unique=True)
    ordered(paints, "viewer_paint_us")

    start = paints[0]["viewer_paint_us"]
    end = start + WINDOW_US
    if paints[-1]["viewer_paint_us"] < end:
        observed = (paints[-1]["viewer_paint_us"] - start) / 1_000_000
        raise ValueError(f"one attempt spans only {observed:.3f}s of actual paints; need 600s")
    displayed = [row for row in paints if start <= row["viewer_paint_us"] < end]
    receives_in_window = [row for row in receives if start <= row["viewer_received_us"] < end]
    received_by_sequence = {row["sequence"]: row for row in receives}

    wait_to_paint = []
    frames_per_second = [0] * (WINDOW_US // 1_000_000)
    for row in displayed:
        received = received_by_sequence.get(row["sequence"])
        if not received or row["viewer_paint_us"] < received["viewer_received_us"]:
            raise ValueError(f"no preceding receive for painted frame {row['sequence']}")
        pair.match(received)
        wait_to_paint.append(row["viewer_paint_us"] - received["viewer_received_us"])
        frames_per_second[(row["viewer_paint_us"] - start) // 1_000_000] += 1

    sent_packets = [pair.match(row) for row in receives_in_window]
    matched_capture_times = {row["sender_capture_us"] for row in sent_packets}
    measured_captures = [pair.captures[stamp] for stamp in matched_capture_times]
    if not sent_packets:
        raise ValueError("the measured interval has no received access units")
    queue = queue_measurements(pair, sent_packets)
    fps = len(displayed) * 1_000_000 / WINDOW_US
    return {
        "steady_window_us": [start, end],
        "observer_clock": "viewer monotonic time; sender durations measured only on the sender",
        "painted_frames": len(displayed),
        "average_painted_fps": fps,
        "minimum_one_second_painted_fps": min(frames_per_second),
        "painted_frames_per_second": frames_per_second,
        "received_access_units": len(receives_in_window),
        "encoded_payload_bps": sum(row["encoded_bytes"] for row in receives_in_window) * 8 * 1_000_000 / WINDOW_US,
        "sender_acquire_wait_p95_us": p95(row["acquire_wait_us"] for row in measured_captures),
        "sender_encode_call_p95_us": p95(row["encode_call_us"] for row in measured_captures),
        "sender_enqueue_wait_p95_us": p95(row["enqueue_wait_us"] for row in sent_packets),
        **queue,
        "viewer_decode_call_p95_us": p95(row["decode_us"] for row in receives_in_window),
        "viewer_receive_to_paint_p95_us": p95(wait_to_paint),
        **experiment_verdict(fps, queue["sender_max_pending_frames_before_enqueue"]),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("viewer_attempt", type=Path)
    parser.add_argument("sender_attempt", type=Path)
    args = parser.parse_args()
    try:
        result = summarize(args.viewer_attempt, args.sender_attempt)
    except (OSError, ValueError) as error:
        print(f"steady-run check failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0 if result["meets_experiment_limits"] else 1


if __name__ == "__main__":
    sys.exit(main())
