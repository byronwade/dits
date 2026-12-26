"""A decimal TB of standard HEVC in MP4, backed by one repeated closed GOP.

The image samples repeat. A small set of known encoded frames tests seek
boundaries, offsets above 4 GiB and complete hashes. This is deliberately
a test of scaling changes. It reuses compressed media throughout.
"""
import argparse
import json
from pathlib import Path
import struct
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np

from common import hardware, save
from prores_large import records, u32, atom
from weighted import GOP, SETTINGS, apply, decode, inspect, prepare
from weighted_trials import generate, evaluate

TB = 10**12
NAME = "weight.mp4"
DELTA = 17
DIMS = (1920, 1080, 8, 24, GOP, "noise")
TICK = 1000


def digest(data):
    return blake3.blake3(data).hexdigest()


def choose(sizes, total):
    # Reserve room for the new sample and sync tables. Keep the largest
    # whole prefix that fits and use one free atom for sub-frame slack.
    loop = sum(sizes)
    minimum = 4096+(total//loop+1)*(GOP*8+4)
    assert total > minimum+loop
    copies, rest = divmod(total-minimum, loop)
    n = 0
    while n < GOP and sizes[2*n]+sizes[2*n+1] <= rest:
        rest -= sizes[2*n]+sizes[2*n+1]
        n += 1
    assert n < GOP
    count = GOP*copies+n
    head = minimum+rest
    assert count*2 <= 1 << 20 and head <= 8 << 20
    assert copies*loop+sum(sizes[:2*n])+head == total
    return count, head


def header(boxes, sizes, n, start):
    # Keep the data reference, codec descriptions and legal SPS. With
    # a 24 kHz movie clock even long durations fit a version-zero box.
    samples = n*2
    counts = sizes*(n//GOP)+sizes[:2*(n % GOP)]
    assert len(counts) == samples
    video = sum(counts)
    duration = n*TICK

    def rewrite(data):
        out = bytearray()
        for kind, body in records(data):
            if kind in (b"trak", b"mdia", b"edts", b"minf", b"stbl"):
                body = rewrite(body)
            elif kind == b"mvhd":
                assert body[0] == 0
                body = body[:12]+u32(24000)+u32(duration)+body[20:]
            elif kind == b"mdhd":
                assert body[0] == 0 and body[12:16] == u32(48000)
                body = body[:16]+u32(duration*2)+body[20:]
            elif kind == b"tkhd":
                assert body[0] == 0
                body = body[:20]+u32(duration)+body[24:]
            elif kind == b"elst":
                assert body[0] == 0 and body[4:8] == u32(1) and body[12:16] == u32(0)
                body = body[:8]+u32(duration)+body[12:]
            elif kind in (b"stts", b"stsc", b"stco"):
                # Packet contiguity was checked before rewriting. Replace
                # either a single chunk or per-packet chunks by one chunk.
                if kind != b"stco":
                    assert body[:8] == u32(0)+u32(1)
                if kind == b"stts":
                    assert body[12:] == u32(TICK)
                    body = body[:8]+u32(samples)+body[12:]
                elif kind == b"stsc":
                    assert body[8:12] == u32(1) and body[12:16] in (u32(1), u32(2*GOP))
                    body = body[:12]+u32(samples)+body[16:]
                else:
                    body = u32(0)+u32(1)+u32(start)
            elif kind == b"stss":
                keys = np.arange(1, samples+1, 2*GOP, dtype=">u4")
                body = u32(0)+u32(len(keys))+keys.tobytes()
            elif kind == b"stsz":
                assert body[:12] == u32(0)*2+u32(2*GOP)
                body = u32(0)*2+u32(samples)+np.array(counts, dtype=">u4").tobytes()
            elif kind not in (b"hdlr", b"vmhd", b"dinf", b"stsd", b"udta"):
                raise ValueError(f"unknown box {kind}")
            out.extend(atom(kind, body))
        return out

    prefix = atom(b"ftyp", boxes[b"ftyp"])+atom(b"moov", rewrite(boxes[b"moov"]))
    assert len(prefix)+24 <= start
    data = prefix+atom(b"free", bytes(start-24-len(prefix)))+struct.pack(">I4sQ", 1, b"mdat", video+16)
    assert len(data) == start
    return data


def build(seed, size):
    base = seed.read_bytes()
    atoms = dict(records(base))
    boxes = {k: atoms[k] for k in (b"ftyp", b"moov", b"mdat")}
    packets = inspect(seed, 2*GOP, 48)
    sizes = [int(p["size"]) for p in packets]
    media_at = int(packets[0]["pos"])
    assert base[media_at:] == boxes[b"mdat"]
    controls = [int(p["pos"])+9 for p in packets[1::2]]
    new = apply(base, controls, [DELTA]*GOP)
    n, start = choose(sizes, size)
    head = header(boxes, sizes, n, start)
    cycles = [base[media_at:], new[media_at:]]
    changes = int(np.count_nonzero(np.frombuffer(cycles[0], np.uint8) != np.frombuffer(cycles[1], np.uint8)))
    assert changes == 3*GOP
    return head, cycles, dict(frames=n, bytes=size, height=DIMS[1], width=DIMS[0], fps=24, delta=DELTA,
                              seed_bytes=len(base), seed_blake3=digest(base), header_bytes=len(head),
                              header_blake3=digest(head), payload_bytes=size-len(head),
                              pattern_start=media_at, pattern_length=sum(sizes), samples=sizes,
                              repetitions=n//GOP, extra_frames=n % GOP, extra_bytes=sum(sizes[:2*(n % GOP)]),
                              changed_bytes=3*n, unique_frames=GOP, rng="PCG64", rng_seed=98126,
                              decoded_luma=n*DIMS[0]*DIMS[1], settings=SETTINGS)


def verify_cycle(seed, pattern, size):
    head, cycles, info = pattern
    pixels = []
    with TemporaryDirectory() as work:
        for kind, cycle in enumerate(cycles):
            path = Path(work)/"verify.mp4"
            path.write_bytes(seed.read_bytes()[:info["pattern_start"]]+cycle)
            pixels.append(decode(path, 8))
        if size <= 1 << 30:
            # Realize the short rehearsal for a separate container check.
            with path.open("wb") as f:
                f.write(head)
                for _ in range(info["repetitions"]):
                    f.write(cycles[0])
                f.write(cycles[0][:info["extra_bytes"]])
            assert path.stat().st_size == size
            inspect(path, info["frames"]*2, 48)
    checks = evaluate(*pixels, DIMS, [DELTA]*GOP)
    assert all(s["luma_wrong"] == s["chroma_wrong"] == 0 for s in checks)
    frame = DIMS[0]*DIMS[1]*3//2
    frames = [[digest(p[i:i+frame]) for i in range(0, len(p), frame)] for p in pixels]
    assert all(len(set(f)) == GOP for f in frames)
    return dict(measured=checks, frame_blake3=frames,
                inferred_luma_changes=sum(s["changed"]*(info["repetitions"]+int(i < info["extra_frames"]))
                                          for i, s in enumerate(checks)))


def reference(folder, size, binary, existing):
    folder.mkdir(parents=True, exist_ok=False)
    report = folder/"reference.json"
    output = dict(machine=hardware(binary), numpy=np.__version__, blake3=blake3.__version__)
    try:
        seed = folder/"editable.mp4"
        if existing:
            seed.write_bytes(existing.read_bytes())
            output["existing_blake3"] = digest(seed.read_bytes())
        else:
            data = generate(*DIMS, None)
            original, source, _, details = prepare(data, *DIMS[:5], folder)
            assert source == seed and decode(original, 8) == decode(seed, 8)
            output.update(generator=details, raw_blake3=digest(data))
        header_data, cycles, info = build(seed, size)
        output.update(fixture=info, quality=verify_cycle(seed, (header_data, cycles, info), size))
        save(report, output)
        print(info["frames"], "frames", info["header_bytes"], "header bytes", flush=True)
        hashes = [blake3.blake3(header_data) for _ in cycles]
        start = time.monotonic()
        for i in range(info["repetitions"]):
            for h, buf in zip(hashes, cycles):
                h.update(buf)
            if i % 2000 == 1999:
                print((i+1)*len(cycles[0]), "bytes per movie", flush=True)
        for h, buf in zip(hashes, cycles):
            h.update(buf[:info["extra_bytes"]])
        output.update(blake3_pair=[h.hexdigest() for h in hashes],
                      seconds=time.monotonic()-start, status="pass")
    except Exception as e:
        output.update(status="failed", error=repr(e)[:600])
        raise
    finally:
        save(report, output)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--bytes", default=TB, type=int)
    parser.add_argument("--seed-file", type=Path, help="reuse the exact prepared short sample")
    args = parser.parse_args()
    reference(args.directory.resolve(), args.bytes, args.binary.resolve(), args.seed_file)
