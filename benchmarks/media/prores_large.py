"""A prepared, progressive ProRes 422 MOV. The working tree stays empty.

Generate the encoded 4K texture once, then vary eight independent groups
of slices over pairwise coprime cycles. The user-visible frame combinations
are distinct, although this deliberately uses very little unique media.
Keep input and graded versions separate from uncontrolled camera exports.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import random
import struct
import subprocess
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np

from common import hardware, increase, run, save
from fixtures import ffmpeg
from prores import FIRST, Reader, first_bits
from simulate import inventory

NAME = "chart.mov"
W, H = 3840, 2160
CYCLES = [3, 4, 5, 7, 11, 13, 17, 19]
LIFT = 68
SEED = 109
NOISE = 24
FRAME = 8_616_872
BLOCK = FRAME//len(CYCLES)
HEADER = BLOCK
TB = 10**12


def texture():
    rng = np.random.default_rng(SEED)

    def plane(w, center, ycoef, xcoef):
        y, x = np.ogrid[:H, :w]
        base = center+((x*xcoef//w+y*ycoef//H)%241)-120
        detail = rng.integers(-NOISE, NOISE+1, (H, w), dtype=np.int16)
        return (base+detail).astype("<u2")

    y = plane(W, 400, 181, 621)
    # Leave headroom in the first block of every slice. Here 10-bit
    # luma 320 gives the same 14-bit first code in every plane.
    for i in range(8):
        for j in range(8):
            y[i::16, j::128] = 320
    return y.tobytes()+plane(W//2, 468, 550, 440).tobytes()+plane(W//2, 512, 330, 721).tobytes()


def seed_movie():
    with TemporaryDirectory() as tmp:
        path = Path(tmp)/"seed.mov"
        ffmpeg("-f", "rawvideo", "-s", f"{W}x{H}", "-pix_fmt", "yuv422p10le", "-framerate", 24,
               "-i", "-", "-frames:v", 1, "-c:v", "prores_ks", "-profile:v", 3, "-qscale:v", 4,
               "-threads", 1, "-fflags", "+bitexact", path, data=texture())
        return path.read_bytes()


def u32(x):
    return struct.pack(">I", x)


def records(blob):
    p = 0
    while p < len(blob):
        n, kind = struct.unpack_from(">I4s", blob, p)
        assert 8 <= n <= len(blob)-p
        yield kind, blob[p+8:p+n]
        p += n


def atom(kind, payload):
    return u32(len(payload)+8)+kind+payload


def envelope(original, frames, size):
    # The FFmpeg seed has one video sample, no audio, a common stsz entry
    # and a single chunk. Update all affected counts and durations, then
    # place the movie metadata before a 64-bit mdat. A top-level free
    # atom on each side sets alignment and an exact decimal target size.
    duration = (frames*1000+23)//24

    def rewrite(blob):
        result = bytearray()
        for tag, body in records(blob):
            if tag in (b"trak", b"mdia", b"edts", b"minf", b"stbl"):
                body = rewrite(body)
            elif tag in (b"tkhd", b"mvhd", b"mdhd", b"elst", b"stts", b"stco", b"stsc", b"stsz"):
                pos, value, baseline = {
                    b"mvhd": (16, duration, 42), b"tkhd": (20, duration, 42), b"mdhd": (16, frames*512, 512),
                    b"elst": (8, duration, 42), b"stts": (8, frames, 1), b"stco": (8, HEADER, 36),
                    b"stsz": (8, frames, 1), b"stsc": (12, frames, 1)}[tag]
                assert body[pos:pos+4] == u32(baseline)
                body = body[:pos]+u32(value)+body[pos+4:]
            result.extend(atom(tag, body))
        return bytes(result)

    front = atom(b"ftyp", original[b"ftyp"])+atom(b"moov", rewrite(original[b"moov"]))
    slack = size-HEADER-frames*FRAME
    assert 8 <= slack <= FRAME+8 and len(front) <= HEADER-24
    head = (front+atom(b"free", bytes(HEADER-24-len(front)))+
            struct.pack(">I4sQ", 1, b"mdat", 16+frames*FRAME))
    assert len(head) == HEADER
    return head, atom(b"free", bytes(slack-8))


def render_piece(original, relative, delta):
    # For this fixture the matrix and slice scale give 16 dequantized
    # DC units per step. One 10-bit luma unit therefore takes two steps.
    code = first_bits(-384+2*delta)
    assert len(code) == 14
    value = int(code, 2) << 2
    part = bytearray(original)
    for at in relative:
        word = value | (original[at+1] & 3)
        part[at:at+2] = word.to_bytes(2, "big")
    return bytes(part)


def panels(frame):
    assert len(frame) == FRAME and frame[28] == 4 and frame[163] == 48
    n = int.from_bytes(frame[161:163], "big")
    assert n == (W//128)*(H//16)
    p = 164+2*n
    offsets = [[] for _ in CYCLES]
    for i in range(n):
        length = int.from_bytes(frame[164+i*2:166+i*2], "big")
        assert frame[p:p+2] == b"\x30\x04"
        r = Reader(frame[p+6:p+10])
        assert r.get(FIRST) == 767 and r.at == 14
        group, at = divmod(p+6, BLOCK)
        assert at+2 <= BLOCK
        offsets[group].append(at)
        p += length
    assert p == FRAME and all(offsets)
    groups = []
    weights = []
    for i, count in enumerate(CYCLES):
        patch = offsets[i]
        panel = frame[i*BLOCK:(i+1)*BLOCK]
        original = [render_piece(panel, patch, -2*j) for j in range(count)]
        adjusted = [render_piece(panel, patch, LIFT-2*j) for j in range(count)]
        assert original[0] == panel
        assert len(set(original)) == len(set(adjusted)) == count
        groups.append((original, adjusted))
        weights.append(len(patch))
    return groups, weights


def parts(groups, t, kind):
    return [g[kind][t % len(g[kind])] for g in groups]


def prepare(size):
    seed = seed_movie()
    source = dict(records(seed))
    frames = (size-HEADER-8)//FRAME
    assert 2 <= frames <= math.lcm(*CYCLES)
    assert size <= TB and FRAME == len(source[b"mdat"]) and BLOCK*len(CYCLES) == FRAME
    head, tail = envelope(source, frames, size)
    groups, weights = panels(source[b"mdat"])
    changes = 0
    for base, after in groups:
        for j, (a, b) in enumerate(zip(base, after)):
            changed = int(np.count_nonzero(np.frombuffer(a, np.uint8) != np.frombuffer(b, np.uint8)))
            changes += changed*(frames//len(base)+int(j < frames%len(base)))
    info = {"frames": frames, "bytes": size, "seed": SEED, "noise": NOISE,
            "ffmpeg_seed_sha256": hashlib.sha256(seed).hexdigest(), "width": W, "height": H, "fps": 24,
            "frame_bytes": FRAME, "block_bytes": BLOCK, "header_bytes": len(head), "tail_bytes": len(tail),
            "encoded_panel_bytes": BLOCK*sum(CYCLES), "cycles": CYCLES, "period": math.lcm(*CYCLES),
            "distinct_frames": frames, "unique_panels": sum(CYCLES), "slices_by_panel": weights,
            "luma_delta_10bit": LIFT, "different_positions": changes,
            "total_slices": sum(weights)*frames, "different_payload_fraction": changes/size,
            "panel_blake3": [[[blake3.blake3(x).hexdigest() for x in group] for group in item] for item in groups]}
    return head, tail, groups, info


def full_capture(binary, folder, size, binary_source=None):
    folder.mkdir(parents=True, exist_ok=False)
    sender = folder/"sender"
    sender.mkdir()
    report = folder/"capture.json"
    stats = {"machine": hardware(binary), "binary_source": binary_source,
             "numpy": np.__version__, "blake3": blake3.__version__}
    try:
        head, tail, groups, info = prepare(size)
        stats["fixture"] = info
        save(report, stats)
        run([binary, "init"], sender)
        before = inventory(sender)
        old, new = blake3.blake3(head), blake3.blake3(head)
        cmd = [binary, "capture", NAME, "-b", "source", "--bytes", str(size), "--block-bytes", str(BLOCK)]
        start = time.monotonic()
        print(info["frames"], "frames", info["different_positions"], "changed positions", flush=True)
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, cwd=sender) as proc:
            try:
                with proc.stdin as stream:
                    stream.write(head)
                    for t in range(info["frames"]):
                        for a, b in zip(parts(groups, t, 0), parts(groups, t, 1)):
                            old.update(a)
                            new.update(b)
                            assert stream.write(a) == BLOCK
                        if (t+1)%5000 == 0:
                            print("sent", t+1, "frames", len(head)+(t+1)*FRAME, "bytes", flush=True)
                    old.update(tail)
                    new.update(tail)
                    stream.write(tail)
                stats.update(source_blake3=old.hexdigest(), target_blake3=new.hexdigest(),
                             stream_and_reference_seconds=time.monotonic()-start)
                save(report, stats)
                print("Sent all bytes. Awaiting persisted verification.", flush=True)
            except BrokenPipeError:
                raise RuntimeError(proc.stderr.read().decode(errors="replace")[:900])
            assert proc.wait() == 0, proc.stderr.read().decode(errors="replace")[:900]
            message = proc.stdout.read().decode()
        assert old.hexdigest() in message and not (sender/NAME).exists()
        stats.update(capture=message.strip(), total_seconds=time.monotonic()-start,
                     base_objects=increase(before, inventory(sender)), status="pass")
    except Exception as exc:
        stats.update(status="failed", error=repr(exc)[:800])
        raise
    finally:
        save(report, stats)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--binary-source")
    parser.add_argument("--bytes", type=int, default=TB)
    args = parser.parse_args()
    full_capture(args.binary.resolve(), args.directory.resolve(), args.bytes, args.binary_source)
