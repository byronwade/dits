"""Build distinct HEVC pictures from a pool of lossless horizontal slices.

A controlled 3840x2048, 24 fps camera montage with deterministic added
noise. This is a scaling experiment, not a trillion bytes of unique shots.
Uses the three 30-frame Xiph prefixes from public_inputs.py. No camera
data, compressed slices, or decoded images go in the published reports.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import time

import numpy as np
import blake3

from common import hardware, save
from weighted import (Header, PIX, SEPARATOR, SETTINGS, bits, control, ffmpeg,
                      package, ue, units)


W, H, FPS = 3840, 2048, 24
PERIODS = (19, 23, 27, 29)
NAMES = ("Johnny", "KristenAndSara", "FourPeople")
SEED = 70641
STEP = 17
PLANES = (W*H, W*H//4, W*H//4)
PREFIX = (0, W*H, W*H*5//4)
FRAME = sum(PLANES)
OPTIONS = (SETTINGS.replace("qp=18", "lossless=1")
           .replace("pools=none", "pools=1").replace("wpp=0", "wpp=1"))


def digest(b):
    return blake3.blake3(b).hexdigest()


def encode(raw, slices):
    keys = ["-force_key_frames", "expr:gte(n,0)", "-forced-idr", 1] if slices > 1 else []
    return ffmpeg(["-f", "rawvideo", "-s", f"{W}x{H}", "-pix_fmt", PIX[8],
                   "-framerate", FPS, "-i", "-", "-c:v", "libx265", "-preset", "veryfast",
                   *keys, "-threads", 1, "-x265-params", OPTIONS+f":slices={slices}",
                   "-f", "hevc", "-"], raw)


def entries(header, rows):
    # Wavefront row boundaries remain unchanged: only the slice header
    # changes length. The entry-point offsets count bytes of escaped data.
    start = header.at
    count = header.ue(rows-1)
    if count:
        size = header.ue()+1
        for _ in range(count):
            header.take(size)
    return header.bits[start:header.at]


def hidden(nal, strip):
    r = Header(nal)
    r.take(16, 0x2801)
    r.take(1, int(strip == 0))
    r.take(1, 0)
    r.ue(0)
    if strip:
        blocks = W*H // 4096
        r.take((blocks-1).bit_length(), blocks*strip//4)
    r.ue(2)
    mark = r.at
    r.ue(44)
    entries(r, H//256)
    # Insert pic_output_flag = 0 before slice_qp_delta. Output is
    # suppressed for the hidden reference, not for the skip picture.
    return r.replace(r.bits[:mark]+"0"+r.bits[mark:r.at], nal)


def display(nal, value):
    r = Header(nal)
    r.take(21, 0b000000100000000111010)
    r.take(9, 1)
    r.take(8, 0b00101110)
    r.ue()
    r.ue()
    r.take(2, 0)
    r.ue(3)
    r.ue(44)
    # The multi-slice PPS turns off filtering across slices. Omit
    # slice_loop_filter_across_slices_enabled_flag on this path.
    r.take(1, 1)
    head = ("00000000"+r.bits[8:21]+"1"+f"{1:09b}"+r.bits[30:37]+"11"+
            bits(control(value))[:22]+ue(3)+ue(44))
    return r.replace(head+entries(r, H//64), nal)


def cameras(inputs):
    result = []
    for name in NAMES:
        with (inputs/f"{name}.y4m").open("rb") as f:
            assert f.readline().startswith(b"YUV4MPEG2 W1280 H720 F60:1 ")
            data = bytearray()
            for _ in range(30):
                assert f.readline() == b"FRAME\n"
                data.extend(f.read(1280*720*3//2))
            samples = np.frombuffer(data, np.uint8).reshape(30, -1)
            result.append([samples[:, a:b].reshape((30, h, w)) for a, b, h, w in
                           [(0, 921600, 720, 1280), (921600, 1152000, 360, 640),
                            (1152000, 1382400, 360, 640)]])
    return result


def strip_pixels(video, row, t):
    # Three 1280×512 crops per strip. Sensor noise is synthetic and
    # deliberate. Make the same raw crop reproducible on every replay.
    rng = np.random.Generator(np.random.PCG64([SEED, row, t]))
    result = []
    for channel in range(3):
        scale = 1 + int(channel > 0)
        y = (row*64)//scale
        fields = [video[(k+row) % 3][channel][(t+3*k+row) % 30, y:y+512//scale] for k in range(3)]
        raw = np.concatenate(fields, axis=1)
        noise = rng.integers(-8, 9, size=raw.shape, dtype=np.int16)
        result.append((noise+raw).clip(0, 255).astype(np.uint8).tobytes())
    return result


def picture(video, i, offset=0):
    strips = [strip_pixels(video, row, i % period) for row, period in enumerate(PERIODS)]
    result = [b"".join(row[c] for row in strips) for c in range(3)]
    if offset:
        result[0] = bytes(result[0]).translate(bytes(max(0, min(255, x+offset)) for x in range(256)))
    return b"".join(result)


def framed(nal):
    return len(nal).to_bytes(4, "big")+nal


def build(folder, inputs, binary, checks):
    folder.mkdir(parents=True, exist_ok=False)
    report = folder/"slices.json"
    result = dict(machine=hardware(binary), options=OPTIONS, periods=PERIODS, seed=SEED,
                  size=[W, H], fps=FPS, numpy=np.__version__, blake3=blake3.__version__,
                  cameras={n: hashlib.sha256((inputs/f"{n}.y4m").read_bytes()).hexdigest() for n in NAMES},
                  noise=[-8, 8], period=math.lcm(*PERIODS), slices=[], checks=[])
    save(report, result)
    start = time.monotonic()
    try:
        video = cameras(inputs)
        template = units(encode(bytes(FRAME*2), 1))
        assert len(template) == 5 and template[2] == bytes.fromhex("4401c171ab12")
        params = template[:2]+[bytes.fromhex("4401d171aa12")]
        displays = [display(template[4], offset) for offset in (0, STEP)]
        assert displays[0][:5] == displays[1][:5] and displays[0][8:] == displays[1][8:]
        assert sum(x != y for x, y in zip(*displays)) == 3
        result["display"] = [framed(p).hex() for p in displays]
        result["parameter_sets"] = [x.hex() for x in params]
        print("Display sample:", len(displays[0])+4, "bytes")
        by_row = [set() for _ in PERIODS]
        for i in range(max(PERIODS)):
            raw = picture(video, i)
            source = units(encode(raw, 4))
            assert len(source) == 7 and source[:2] == params[:2]
            assert source[2] == bytes.fromhex("4401c171aa12")
            slices = []
            for row, period in enumerate(PERIODS):
                block = hidden(source[3+row], row)
                key = folder/f"{row}-{i%period}.bin"
                if i < period:
                    decoded = strip_pixels(video, row, i)
                    y = decoded[0]
                    stamp = digest(y)
                    assert stamp not in by_row[row]
                    by_row[row].add(stamp)
                    key.write_bytes(framed(block))
                    result["slices"].append(dict(row=row, phase=i, nal_bytes=key.stat().st_size,
                        nal_blake3=digest(framed(block)), input_blake3=digest(b"".join(decoded)),
                        luma_blake3=stamp, chroma_blake3=digest(b"".join(decoded[1:])),
                        changed=len(y)-y.count(b"\xff")))
                # The same raw strip from another frame can have a
                # different encoding. Use the first verified version.
                slices.append(key.read_bytes()[4:])
            for offset, visible in zip([0, STEP], displays):
                data = b"".join(SEPARATOR+b for b in params+slices+[visible])
                if i == offset == 0:
                    package(data, 2*FPS, folder/"first.mp4")
                expected = raw if offset == 0 else picture(video, i, offset)
                for decoder in checks:
                    pixels = ffmpeg(["-f", "hevc", "-i", "-", "-map", "0:v:0", "-fps_mode", "passthrough",
                                     "-threads", 1, "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"], data, exe=decoder)
                    result["checks"].append(dict(frame=i, offset=offset, decoder=str(decoder),
                        blake3=digest(pixels), expected=digest(expected), bytes=len(pixels)))
                    assert pixels == expected
            save(report, result)
            print("Checked", i+1, "frames", sum(map(len, by_row)), "different strips")
        assert [len(s) for s in by_row] == list(PERIODS)
        result.update(seconds=time.monotonic()-start, status="pass")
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
    parser.add_argument("--inputs", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--also", type=Path, action="append", default=[])
    args = parser.parse_args()
    build(args.directory.resolve(), args.inputs.resolve(), args.binary.resolve(), ["ffmpeg", *args.also])
