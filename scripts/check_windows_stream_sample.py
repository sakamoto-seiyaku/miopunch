#!/usr/bin/env python3
"""Verify a received desktop bitstream using local Linux FFmpeg 5.1 libraries.

This independently checks the sample's codec, dimensions and fresh decode
from its first access unit, and validates supplied Windows hardware evidence.
"""

import argparse
import ctypes as c
import errno
import json
from pathlib import Path
import re
import sys


DECODERS = {"h264": "h264", "hevc": "hevc", "av1": "libdav1d"}
SOFTWARE_CODEC = re.compile(r"software|libx26[45]|libaom|libsvt|dav1d|openh264|msmpeg|cpu|\bsw\b")
HARDWARE_ENCODERS = {
    "h264": {"h264_amf", "h264_nvenc", "h264_qsv"},
    "hevc": {"hevc_amf", "hevc_nvenc", "hevc_qsv"},
    "av1": {"av1_amf", "av1_nvenc", "av1_qsv"},
}
MAX_PACKET = 4 * 1024 * 1024
MAX_SAMPLE = 8 * 1024 * 1024
MAX_PACKETS = 90
AVERROR_EOF = -541478725
Pointer = c.c_void_p


# Both prefixes are from public FFmpeg 5.1 headers. The library owns the
# full objects; the ABI checks below apply before reading either prefix.
class Packet(c.Structure):
    _fields_ = [
        ("buf", Pointer), ("pts", c.c_int64), ("dts", c.c_int64),
        ("data", Pointer), ("size", c.c_int),
    ]


class Frame(c.Structure):
    _fields_ = [
        ("data", Pointer * 8), ("linesize", c.c_int * 8), ("extended_data", Pointer),
        ("width", c.c_int), ("height", c.c_int), ("nb_samples", c.c_int),
        ("format", c.c_int), ("key_frame", c.c_int), ("pict_type", c.c_int),
        ("sar_num", c.c_int), ("sar_den", c.c_int), ("pts", c.c_int64),
    ]


def bind(lib, name, args, result=c.c_int):
    function = getattr(lib, name)
    function.argtypes, function.restype = args, result
    return function


def check(status, action):
    if status < 0:
        raise ValueError(f"{action} failed (libavcodec error {status})")


def decode(codec, data, sizes, dimensions, on_first_frame=None):
    av = c.CDLL("libavcodec.so.59")
    util = c.CDLL("libavutil.so.57")
    version = bind(av, "avcodec_version", [], c.c_uint)()
    util_version = bind(util, "avutil_version", [], c.c_uint)()
    if version >> 16 != 59 or util_version >> 16 != 57:
        raise ValueError("the sample reader needs libavcodec ABI 59 and libavutil ABI 57")

    find = bind(av, "avcodec_find_decoder_by_name", [c.c_char_p], Pointer)
    alloc = bind(av, "avcodec_alloc_context3", [Pointer], Pointer)
    open_codec = bind(av, "avcodec_open2", [Pointer, Pointer, Pointer])
    packet_alloc = bind(av, "av_packet_alloc", [], Pointer)
    packet_new = bind(av, "av_new_packet", [Pointer, c.c_int])
    packet_unref = bind(av, "av_packet_unref", [Pointer], None)
    packet_free = bind(av, "av_packet_free", [c.POINTER(Pointer)], None)
    send = bind(av, "avcodec_send_packet", [Pointer, Pointer])
    receive = bind(av, "avcodec_receive_frame", [Pointer, Pointer])
    free_context = bind(av, "avcodec_free_context", [c.POINTER(Pointer)], None)
    frame_alloc = bind(util, "av_frame_alloc", [], Pointer)
    frame_free = bind(util, "av_frame_free", [c.POINTER(Pointer)], None)

    decoder_name = DECODERS[codec]
    decoder = find(decoder_name.encode())
    if not decoder:
        raise ValueError(f"installed libraries don't include {decoder_name}")
    context = Pointer(alloc(decoder))
    packet = Pointer(packet_alloc())
    frame = Pointer(frame_alloc())
    frames = []

    def drain():
        while True:
            status = receive(context, frame)
            if status in (-errno.EAGAIN, AVERROR_EOF):
                return status
            check(status, f"{decoder_name} receive frame")
            output = c.cast(frame, c.POINTER(Frame)).contents
            if (output.width, output.height) != dimensions:
                raise ValueError(f"decoded {output.width}×{output.height}; expected {dimensions[0]}×{dimensions[1]}")
            if not frames and on_first_frame is not None:
                # The frame is borrowed until the next receive operation.
                on_first_frame(output)
            frames.append({
                "packet": output.pts, "key_frame": output.key_frame == 1,
                "width": output.width, "height": output.height, "pixel_format": output.format,
            })

    try:
        if not (context and packet and frame):
            raise MemoryError("could not allocate the independent decoder")
        check(open_codec(context, decoder, None), f"open {decoder_name}")
        pos = 0
        for index, size in enumerate(sizes):
            check(packet_new(packet, size), f"allocate packet {index}")
            header = c.cast(packet, c.POINTER(Packet)).contents
            header.pts = header.dts = index
            c.memmove(header.data, data[pos:pos + size], size)
            pos += size
            check(send(context, packet), f"{decoder_name} submit packet {index}")
            packet_unref(packet)
            drain()
        check(send(context, None), f"flush {decoder_name}")
        if drain() != AVERROR_EOF:
            raise ValueError(f"{decoder_name} did not finish draining")
        return {
            "codec": codec,
            "decoder": decoder_name,
            "libavcodec_version": version,
            "libavutil_version": util_version,
            "packets": len(sizes),
            "bytes": len(data),
            "decoded_frames": frames,
        }
    finally:
        packet_free(c.byref(packet))
        frame_free(c.byref(frame))
        free_context(c.byref(context))


def check_hardware(evidence, codec=None):
    if not isinstance(evidence, dict):
        raise ValueError("missing Windows hardware evidence")
    for flag, role in (("hardware_encode", "encoder"), ("hardware_decode", "decoder")):
        if evidence.get(flag) is not True:
            raise ValueError(f"{flag} must be true in the Windows hardware evidence")
        name = evidence.get(role)
        if not isinstance(name, str) or not name.strip():
            raise ValueError(f"missing Windows hardware {role} name")
        # Underscores and slashes delimit implementation suffixes such as sw.
        if SOFTWARE_CODEC.search(name.lower().replace("_", " ")):
            raise ValueError(f"software {role} is not valid Windows hardware evidence: {name!r}")
    if codec in HARDWARE_ENCODERS and evidence["encoder"] not in HARDWARE_ENCODERS[codec]:
        raise ValueError(
            f"unsupported hardware encoder {evidence['encoder']!r} for {codec}; "
            f"expected one of {sorted(HARDWARE_ENCODERS[codec])}"
        )
    return {key: evidence[key] for key in ("encoder", "decoder", "hardware_encode", "hardware_decode")}


def check_sample(directory, codec, dimensions, minimum, on_first_frame=None, *, evidence=None):
    index_path = directory / "sample.json"
    if index_path.stat().st_size > 8192:
        raise ValueError("oversized sample index")
    index = json.loads(index_path.read_text(encoding="utf-8"))
    if not isinstance(index, dict) or type(index.get("version")) is not int or index["version"] != 1:
        raise ValueError("unsupported received sample format")
    if index.get("codec") != codec:
        raise ValueError(f"index reports {index.get('codec')!r}; expected {codec}")
    hardware = check_hardware(index if evidence is None else evidence, codec=codec)
    sizes = index.get("packet_lengths")
    if not isinstance(sizes, list) or not 1 <= len(sizes) <= MAX_PACKETS or not all(
        type(size) is int and 0 < size <= MAX_PACKET for size in sizes
    ):
        raise ValueError("invalid received sample packet lengths")
    sample_path = directory / "received.es"
    with sample_path.open("rb") as sample:
        data = sample.read(MAX_SAMPLE + 1)
    if len(data) > MAX_SAMPLE or len(data) != sum(sizes):
        raise ValueError("sample bytes do not match the packet index")
    result = decode(codec, data, sizes, dimensions, on_first_frame)
    frames = result["decoded_frames"]
    if len(frames) < minimum:
        raise ValueError(f"decoded only {len(frames)} frames; need {minimum}")
    if frames[0]["packet"] != 0 or not frames[0]["key_frame"]:
        raise ValueError("first received packet did not produce the first decoded random-access frame")
    return {**result, "windows_hardware": hardware}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("attempt", type=Path, help="directory containing sample.json and received.es")
    parser.add_argument("--codec", required=True, choices=DECODERS)
    parser.add_argument("--evidence", type=Path,
                        help="JSON with encoder, decoder, hardware_encode and hardware_decode; defaults to fields in sample.json")
    parser.add_argument("--width", type=int, default=1920)
    parser.add_argument("--height", type=int, default=1080)
    parser.add_argument("--min-frames", type=int, default=30)
    args = parser.parse_args()
    if not (1 <= args.width <= 8192 and 1 <= args.height <= 8192 and 1 <= args.min_frames <= MAX_PACKETS):
        parser.error("dimensions or frame count out of range")
    try:
        evidence = None
        if args.evidence is not None:
            if args.evidence.stat().st_size > 8192:
                raise ValueError("oversized Windows hardware evidence")
            evidence = json.loads(args.evidence.read_text(encoding="utf-8"))
            if evidence is None:
                raise ValueError("missing Windows hardware evidence")
        proof = check_sample(args.attempt, args.codec, (args.width, args.height), args.min_frames,
                             evidence=evidence)
    except (OSError, ValueError, MemoryError) as error:
        print(f"sample check failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(proof, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
