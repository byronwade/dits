"""Assemble one physical copy of the P picture, indexed from every frame.

All other pictures have four different, independently encoded slices.
Generate a compact stream of source blocks and a sequence for Dits, and
calculate independent whole-file identities for every signed byte offset.
"""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import struct
import time

import blake3
import numpy as np

from common import hardware, save
from prores_large import records, atom, u32
from slices import W, H, FPS, PERIODS, STEP, digest
from weighted import control

NAME = "color.mp4"
TB = 10**12
MAX = 1 << 20
BLOCK = 8 << 20


def make_header(seed, sizes, width, start, *, sparse=False):
    # Generate table addresses independently from the Rust writer.
    # A timescale of 48 kHz represents every half-frame exactly.
    n = len(sizes)
    samples = n*2
    boxes = dict(records(seed))
    positions = np.empty(samples, dtype=">u8")
    positions[0] = start
    positions[2::2] = np.cumsum(sizes[:-1], dtype=np.uint64)+start
    positions[1::2] = start+sum(sizes)
    counts = np.empty(samples, dtype=">u4")
    counts[::2] = sizes
    counts[1::2] = width
    seen = set()

    def rewrite(data):
        out = bytearray()
        for kind, body in records(data):
            seen.add(kind)
            if kind in (b"trak", b"mdia", b"edts", b"minf", b"stbl"):
                body = rewrite(body)
            elif kind == b"mvhd":
                assert body[0] == 0
                body = body[:12]+u32(24000)+u32(n*1000)+body[20:]
            elif kind == b"mdhd":
                assert body[0] == 0 and body[12:16] == u32(48000)
                body = body[:16]+u32(samples*1000)+body[20:]
            elif kind == b"tkhd":
                assert body[0] == 0
                body = body[:20]+u32(n*1000)+body[24:]
            elif kind == b"elst":
                assert body[0] == 0 and body[4:8] == u32(1) and body[12:16] == u32(0)
                body = body[:8]+u32(n*1000)+body[12:]
            elif kind == b"stts":
                assert body == u32(0)+u32(1)+u32(2)+u32(1000)
                body = u32(0)+u32(1)+u32(samples)+u32(1000)
            elif kind == b"stss":
                keys = np.arange(1, samples+1, 2, dtype=">u4")
                body = u32(0)+u32(n)+keys.tobytes()
            elif kind == b"stsz":
                assert body == u32(0)*2+u32(2)+u32(sizes[0])+u32(width)
                body = u32(0)*2+u32(samples)+counts.tobytes()
            elif kind == b"stsc":
                body = u32(0)+u32(1)*4
            elif kind == b"stco":
                kind = b"co64"
                body = u32(0)+u32(samples)+positions.tobytes()
            elif kind not in (b"hdlr", b"vmhd", b"dinf", b"stsd", b"udta"):
                raise ValueError(f"unknown box {kind}")
            out.extend(atom(kind, body))
        return out

    prefix = atom(b"ftyp", boxes[b"ftyp"])+atom(b"moov", rewrite(boxes[b"moov"]))
    assert {b"stsz", b"stts", b"stss", b"stco", b"stsc"} <= seen
    assert len(prefix)+24 <= start
    slack = start-16-len(prefix)
    media = struct.pack(">I4sQ", 1, b"mdat", sum(sizes)+width+16)
    if sparse:
        assert slack > 1 << 32
        return bytes(prefix)+struct.pack(">I4sQ", 1, b"free", slack), slack-16, media
    header = prefix+atom(b"free", bytes(slack-8))+media
    assert len(header) == start
    return header, slack


def choose(data, display, size, prefix=None):
    sizes = []
    pos = 0
    for i in range(prefix or min(math.lcm(*PERIODS), (MAX-8)//4)):
        n = sum(len(data[row, i % p]) for row, p in enumerate(PERIODS))
        if pos+n+len(display)+4096+28*(i+1) > size:
            break
        sizes.append(n)
        pos += n
    # All selected frame indices map to distinct tuples. A difference
    # in any row changes its decoded pixels (checked by slices.py).
    assert 1 < len(sizes) <= math.lcm(*PERIODS)
    head = size-pos-len(display)
    assert 0 < head <= 32 << 20
    return sizes, head


def load_pool(folder, source, prefix=None):
    if prefix:
        assert 2 <= prefix <= min(PERIODS)
        passed = {(c["frame"], c["offset"]) for c in source["checks"] if c["blake3"] == c["expected"]}
        assert all((i, tag) in passed for i in range(prefix) for tag in (0, STEP))
    else:
        assert source["status"] == "pass"
    assert source["size"] == [W, H] and source["periods"] == list(PERIODS)
    by_row = defaultdict(set)
    blocks = {}
    different = {}
    for row in source["slices"]:
        if prefix and row["phase"] >= prefix:
            continue
        key = row["row"], row["phase"]
        block = (folder/f"{key[0]}-{key[1]}.bin").read_bytes()
        assert digest(block) == row["nal_blake3"]
        assert key not in blocks and len(block) <= 16 << 20
        blocks[key] = block
        different[key] = row["changed"]
        by_row[key[0]].add(row["luma_blake3"])
    assert [len(by_row[i]) for i in range(4)] == ([prefix]*4 if prefix else list(PERIODS))
    display = bytes.fromhex(source["display"][0])
    assert display[9:12] == control(0)
    assert display[:9]+control(STEP)+display[12:] == bytes.fromhex(source["display"][1])
    return blocks, different, display


def prepare(folder, pool, size, binary, prefix=None):
    folder.mkdir(parents=True, exist_ok=False)
    report = folder/"reference.json"
    description = (pool/"slices.json").read_bytes()
    if prefix:
        (folder/"partial-pool.json").write_bytes(description)
    result = dict(machine=hardware(binary), numpy=np.__version__, blake3=blake3.__version__,
                  slices_report=digest(description), prefix=prefix)
    try:
        data, changed, display = load_pool(pool, json.loads(description), prefix)
        sizes, start = choose(data, display, size, prefix)
        n = len(sizes)
        head, slack = make_header((pool/"first.mp4").read_bytes(), sizes, len(display), start)
        blocks = [head[i:i+BLOCK] for i in range(0, len(head), BLOCK)]
        order = list(range(len(blocks)))
        slots = {}
        differing = 0
        for frame in range(n):
            for row, period in enumerate(PERIODS):
                key = row, frame % period
                if key not in slots:
                    slots[key] = len(blocks)
                    blocks.append(data[key])
                order.append(slots[key])
                differing += changed[key]
        order.append(len(blocks))
        blocks.append(display)
        lengths = list(map(len, blocks))
        assert sum(lengths[j] for j in order) == size
        result["fixture"] = dict(bytes=size, frames=n, unique_frames=n, coded_samples=n*2,
            periods=PERIODS, lcm=math.lcm(*PERIODS), width=W, height=H, fps=FPS,
            header_bytes=start, header_blake3=digest(head), free_atom=slack,
            control_at=size-len(display)+9, display_bytes=len(display),
            display_copies=1, data_blocks=len(order), distinct_slots=len(blocks),
            pool_bytes=sum(lengths), step=STEP, inferred_luma_changes=differing,
            inferred_luma_samples=W*H*n, inferred_chroma_samples=W*H*n//2)
        transmission = folder/"pool.bin"
        with transmission.open("xb") as f:
            for b in blocks:
                f.write(b)
        (folder/"sequence.json").write_text(json.dumps(dict(lengths=lengths, order=order), separators=(",", ":")))
        save(report, result)
        print(n, "frames", len(order), "blocks", start, "header bytes", flush=True)
        # All candidate files have the same first size-len(display)
        # bytes. Hash that entire prefix once and branch before the
        # display. Each offset gets the ordinary BLAKE3 of its whole file.
        start = time.monotonic()
        hasher = blake3.blake3()
        offset = 0
        for i, slot in enumerate(order[:-1]):
            hasher.update(blocks[slot])
            offset += lengths[slot]
            if i % 20000 == 19999:
                print(offset, "bytes hashed", flush=True)
        assert offset == size-len(display)
        identities = {}
        for d in range(-128, 128):
            h = hasher.copy()
            h.update(display[:9]+control(d)+display[12:])
            identities[d] = h.hexdigest()
        assert len(set(identities.values())) == 256
        result.update(blake3_by_offset=identities, status="pass", seconds=time.monotonic()-start)
    except Exception as exc:
        result.update(status="failed", error=repr(exc)[:600])
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--pool", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--bytes", type=int, default=TB)
    parser.add_argument("--prefix", type=int, help="Use just the first N checked source frames for a pilot")
    args = parser.parse_args()
    prepare(args.directory.resolve(), args.pool.resolve(), args.bytes, args.binary.resolve(), args.prefix)
