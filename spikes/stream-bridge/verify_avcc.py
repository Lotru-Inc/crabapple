#!/usr/bin/env python3
"""Independent check of a captured `stream.avcc` body.

Parses serve-sim envelopes the way T3 Code's viewer does
(`[u32 big-endian length][tag][payload]`, tags 1 description, 2 keyframe, 3 delta),
checks the order a decoder needs, and writes the stream back out as Annex B so
ffmpeg can prove the frames decode.

Usage: verify_avcc.py CAPTURE.avcc OUT.h264
"""
import struct
import sys

TAGS = {1: "description", 2: "keyframe", 3: "delta", 4: "seed"}
START = b"\x00\x00\x00\x01"


def parse_avcc_record(rec: bytes):
    if rec[0] != 1:
        raise ValueError(f"configurationVersion is {rec[0]}, expected 1")
    length_size = (rec[4] & 3) + 1
    pos = 6
    sps = []
    for _ in range(rec[5] & 0x1F):
        (n,) = struct.unpack_from(">H", rec, pos)
        sps.append(rec[pos + 2 : pos + 2 + n])
        pos += 2 + n
    pps = []
    count = rec[pos]
    pos += 1
    for _ in range(count):
        (n,) = struct.unpack_from(">H", rec, pos)
        pps.append(rec[pos + 2 : pos + 2 + n])
        pos += 2 + n
    if pos != len(rec):
        raise ValueError(f"{len(rec) - pos} trailing bytes in the avcC record")
    return length_size, sps, pps


def main() -> int:
    data = open(sys.argv[1], "rb").read()
    out = open(sys.argv[2], "wb")
    pos = 0
    counts = {name: 0 for name in TAGS.values()}
    order = []
    length_size = None
    codec = None
    problems = []
    seen_key_since_description = False

    while pos + 5 <= len(data):
        (n,) = struct.unpack_from(">I", data, pos)
        if n == 0:
            pos += 4
            continue
        if pos + 4 + n > len(data):
            break  # the capture was cut mid-envelope, which is expected
        tag = data[pos + 4]
        payload = data[pos + 5 : pos + 4 + n]
        pos += 4 + n
        name = TAGS.get(tag)
        if name is None:
            problems.append(f"unknown tag {tag}")
            continue
        counts[name] += 1
        if len(order) < 6:
            order.append(name)

        if name == "description":
            length_size, sps, pps = parse_avcc_record(payload)
            codec = "avc1.%02x%02x%02x" % (payload[1], payload[2], payload[3])
            for nal in sps + pps:
                out.write(START + nal)
            seen_key_since_description = False
        elif name in ("keyframe", "delta"):
            if length_size is None:
                problems.append(f"{name} before any description")
                continue
            if name == "delta" and not seen_key_since_description:
                problems.append("delta before the first keyframe after a description")
            if name == "keyframe":
                seen_key_since_description = True
            p = 0
            nal_types = []
            while p + length_size <= len(payload):
                size = int.from_bytes(payload[p : p + length_size], "big")
                nal = payload[p + length_size : p + length_size + size]
                if len(nal) != size or size == 0:
                    problems.append(f"bad NAL length in a {name}")
                    break
                nal_types.append(nal[0] & 0x1F)
                out.write(START + nal)
                p += length_size + size
            if name == "keyframe" and 5 not in nal_types:
                problems.append(f"keyframe without an IDR slice (NAL types {nal_types})")
            if name == "delta" and 5 in nal_types:
                problems.append("delta carrying an IDR slice")
            if any(t in (7, 8) for t in nal_types):
                problems.append(f"parameter sets left in-band in a {name}")

    out.close()
    print(f"bytes {len(data)}, parsed {pos}")
    print(f"envelopes {counts}")
    print(f"first envelopes {order}")
    print(f"codec {codec}, NAL length size {length_size}")
    if counts["description"] == 0 or counts["keyframe"] == 0:
        problems.append("no description or no keyframe in the capture")
    for p in problems:
        print(f"PROBLEM {p}")
    print("OK" if not problems else f"{len(problems)} problem(s)")
    return 0 if not problems else 1


if __name__ == "__main__":
    sys.exit(main())
