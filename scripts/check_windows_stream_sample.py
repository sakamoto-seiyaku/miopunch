#!/usr/bin/env python3
"""Match a MioCube viewer sample to its sender and Windows hardware records,
then independently decode the received bitstream with Linux FFmpeg 5.1.
"""

import argparse
import ctypes as c
import errno
import json
from pathlib import Path
import sys

if __package__:
    from .check_windows_stream_run import AttemptPair
else:
    from check_windows_stream_run import AttemptPair


DECODERS = {"h264": "h264", "hevc": "hevc", "av1": "libdav1d"}
ENCODER_BACKENDS = {
    0x1002: ("amf", "d3d11/nv12"),
    0x10DE: ("nvenc", "d3d11/nv12"),
    0x8086: ("qsv", "qsv/nv12"),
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


def read_record(path):
    with path.open("rb") as stream:
        contents = stream.read(8193)
    if len(contents) > 8192:
        raise ValueError(f"oversized {path.name}")
    record = json.loads(contents)
    if not isinstance(record, dict):
        raise ValueError(f"expected a JSON object in {path.name}")
    return record


def section(record, key):
    value = record.get(key)
    if not isinstance(value, dict):
        raise ValueError(f"missing or invalid hardware evidence: {key}")
    return value


def size(record, key):
    value = record.get(key)
    if not (isinstance(value, list) and len(value) == 2 and all(type(n) is int and n > 0 for n in value)):
        raise ValueError(f"invalid hardware {key}")
    return tuple(value)


def check_dimensions(source, encoder, decoder, first, codec, expected):
    visible = size(encoder, "visible_size")
    decoded = size(first, "visible_size")
    texture = size(first, "texture_size")
    if visible != (source.get("output_width"), source.get("output_height")):
        raise ValueError("encoder visible size disagrees with capture output")
    if decoded != size(decoder, "visible_size") or any(t < d for t, d in zip(texture, decoded)):
        raise ValueError("decoder visible size disagrees with the first hardware surface")
    # AV1 can include alignment padding (e.g. 1080 -> 1082) cropped by the presenter.
    if decoded != visible and not (
        codec == "av1" and decoded == size(encoder, "coded_size")
        and all(0 <= d - v < 64 for d, v in zip(decoded, visible))
    ):
        raise ValueError("first hardware frame dimensions disagree with the encoder")
    if expected not in (visible, decoded):
        raise ValueError(f"sample visible size {visible}; expected {expected}")
    return visible, decoded


def check_hardware(viewer, sender, codec, dimensions, sampled):
    source = read_record(sender / "capture-source.json")
    device = read_record(viewer / "decode-device.json")
    encoder = section(source, "encoder")
    decoder = section(device, "decoder")
    first = section(device, "first_hardware_frame")
    for role, record in (("capture", source), ("encoder", encoder), ("decoder", decoder)):
        # Rust serializes the debug names H264, Hevc and Av1 here, unlike sample.json.
        if record.get("codec") != codec.capitalize():
            raise ValueError(f"{role} reports {record.get('codec')!r}; expected {codec}")

    # Capture may use a different GPU from the encoder on hybrid systems.
    encoder_gpu = section(encoder, "adapter")
    decoder_gpu = section(decoder, "adapter")
    for role, gpu in (("encoder", encoder_gpu), ("decoder", decoder_gpu)):
        luid = gpu.get("luid")
        if not isinstance(luid, str) or not luid.removeprefix("-").isdecimal() or int(luid) == 0:
            raise ValueError(f"invalid {role} adapter LUID")
    vendor = encoder_gpu.get("vendor_id")
    if type(vendor) is not int or vendor not in ENCODER_BACKENDS:
        raise ValueError("unsupported hardware encoder vendor")
    backend, surface = ENCODER_BACKENDS[vendor]
    if (encoder.get("implementation") != f"{codec}_{backend}"
            or encoder.get("hardware_frame_format") != surface):
        raise ValueError(f"invalid hardware encoder or input surface for {codec}/{backend}")
    if (decoder.get("implementation") != f"{codec}/d3d11va"
            or decoder.get("hardware_frame_format") not in ("d3d11", "d3d11/nv12")
            or first.get("format") != "d3d11/nv12" or first.get("zero_copy") is not True
            or first.get("adapter_luid") != decoder_gpu["luid"]):
        raise ValueError(f"invalid D3D11 decoder or first hardware surface for {codec}")
    if type(first.get("sequence")) is not int or first["sequence"] != sampled[0]["sequence"]:
        raise ValueError("first hardware frame does not match the first sampled sequence")
    # A buffered decoder may emit the first picture on a later submit.
    if not any(row["output_pictures"] for row in sampled):
        raise ValueError("no hardware picture output during the sampled packets")

    visible, decoded = check_dimensions(source, encoder, decoder, first, codec, dimensions)
    return {
        "encoder": encoder["implementation"], "decoder": decoder["implementation"],
        "hardware_encode": True, "hardware_decode": True,
        "encoder_adapter": encoder_gpu, "decoder_adapter": decoder_gpu,
        "visible_size": visible, "decoded_size": decoded, "first_hardware_frame": first,
        "matched_packets": len(sampled),
    }


def check_sample(viewer, sender, codec, dimensions, minimum, on_first_frame=None):
    index = read_record(viewer / "sample.json")
    if type(index.get("version")) is not int or index["version"] != 1:
        raise ValueError("unsupported received sample format")
    if index.get("codec") != codec:
        raise ValueError(f"index reports {index.get('codec')!r}; expected {codec}")
    sizes = index.get("packet_lengths")
    if not isinstance(sizes, list) or not 1 <= len(sizes) <= MAX_PACKETS or not all(
        type(size) is int and 0 < size <= MAX_PACKET for size in sizes
    ):
        raise ValueError("invalid received sample packet lengths")
    sample_path = viewer / "received.es"
    with sample_path.open("rb") as sample:
        data = sample.read(MAX_SAMPLE + 1)
    if len(data) > MAX_SAMPLE or len(data) != sum(sizes):
        raise ValueError("sample bytes do not match the packet index")
    # Sample::record writes a prefix, not an arbitrary matching subsequence.
    pair = AttemptPair(viewer, sender)
    sampled = pair.receives[:len(sizes)]
    if len(sampled) != len(sizes):
        raise ValueError("decoded.json has fewer access units than sample.json")
    for length, row in zip(sizes, sampled):
        if length != row["encoded_bytes"]:
            raise ValueError(f"sample packet length disagrees with decoded frame {row['sequence']}")
        pair.match(row)
    hardware = check_hardware(viewer, sender, codec, dimensions, sampled)
    result = decode(codec, data, sizes, hardware["decoded_size"], on_first_frame)
    frames = result["decoded_frames"]
    if len(frames) < minimum:
        raise ValueError(f"decoded only {len(frames)} frames; need {minimum}")
    if frames[0]["packet"] != 0 or not frames[0]["key_frame"]:
        raise ValueError("first received packet did not produce the first decoded random-access frame")
    return {**result, "windows_hardware": hardware}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("viewer_attempt", type=Path, help="viewer directory with received sample and decode evidence")
    parser.add_argument("sender_attempt", type=Path, help="matching sender directory with capture and queue evidence")
    parser.add_argument("--codec", required=True, choices=DECODERS)
    parser.add_argument("--width", type=int, default=1920, help="expected visible width (default: 1920)")
    parser.add_argument("--height", type=int, default=1080, help="expected visible height before AV1 padding (default: 1080)")
    parser.add_argument("--min-frames", type=int, default=30)
    args = parser.parse_args()
    if not (1 <= args.width <= 8192 and 1 <= args.height <= 8192 and 1 <= args.min_frames <= MAX_PACKETS):
        parser.error("dimensions or frame count out of range")
    try:
        proof = check_sample(args.viewer_attempt, args.sender_attempt, args.codec,
                             (args.width, args.height), args.min_frames)
    except (OSError, ValueError, MemoryError) as error:
        print(f"sample check failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(proof, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
