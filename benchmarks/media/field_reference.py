"""Two more independent full HEVC hashes for the field-index study.

Regenerate only the 36 control bytes in a mutable one-GOP buffer. Feed
*every logical byte* to Python's ordinary streaming BLAKE3 for each ID.
No Dits code or cached subtrees are used to compute the expected output.
"""
import argparse
from fractions import Fraction
import json
from pathlib import Path
import time

import blake3

from common import hardware, save
from weighted import GOP, control
from weighted_large import build


def curve(tag, frame, count):
    if tag == "ramp":
        return -101+round(Fraction(140*frame, count-1))
    return int(tag)


def positions(sizes):
    offset = 0
    for h, d in zip(sizes[::2], sizes[1::2]):
        yield offset+h+9
        offset += h+d


def full(seed, total, binary, output):
    head, (base, _), info = build(seed, total)
    n = info["frames"]
    pos = list(positions(info["samples"]))
    results = dict(machine=hardware(binary), fixture=info, blake3={}, status="running")
    save(output, results)
    started = time.monotonic()
    checks = {tag: blake3.blake3(head) for tag in ("-13", "ramp")}
    dark = bytearray(base)
    ramp = bytearray(base)
    for at in pos:
        assert base[at:at+3] == control(0)
        dark[at:at+3] = control(-13)
    for group in range(info["repetitions"]+1):
        for i, at in enumerate(pos):
            frame = group*GOP+i
            if frame < n:
                ramp[at:at+3] = control(curve("ramp", frame, n))
        limit = len(base) if group < info["repetitions"] else info["extra_bytes"]
        checks["-13"].update(memoryview(dark)[:limit])
        checks["ramp"].update(memoryview(ramp)[:limit])
        if not (group+1) % 2000:
            print("each", len(head)+(group+1)*len(base), flush=True)
    assert len(head)+info["repetitions"]*len(base)+info["extra_bytes"] == total
    results.update(status="pass", seconds=time.monotonic()-started,
                   blake3={name: h.hexdigest() for name, h in checks.items()})
    save(output, results)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    reference = json.loads((args.directory/"reference.json").read_text())
    full(args.directory/"editable.mp4", reference["fixture"]["bytes"],
         args.binary.resolve(), args.directory/"field-reference.json")
