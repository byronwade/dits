"""Independent bitstring oracle and decoded quality study for ProRes 422.

Numerical codebook parameters (Rice order, exponential order, switch length)
describe the SMPTE RDD 36 syntax. No Dits code, CLI-generated patch or
decoder output participates in building the expected byte stream.
"""
from dataclasses import dataclass
import json
from pathlib import Path
import struct
from tempfile import TemporaryDirectory

import numpy as np

from common import run
from fixtures import Case, Group, ffmpeg
from matrices import decoded
from recorded import footage

FIRST = (5, 6, 1)
DC = [(0, 1, 1), (1, 2, 1), (1, 2, 1), (2, 3, 2), (2, 3, 2), (3, 4, 1), (3, 4, 1)]
RUN = [(0, 1, 3)]*2 + [(0, 1, 2)]*2 + [(0, 1, 1)] + [(1, 2, 2)]*4 + [(1, 2, 1)]*6 + [(2, 3, 1)]
LEVEL = [(0, 1, 1), (0, 2, 3), (0, 1, 2), (0, 1, 3), (0, 1, 1)] + [(1, 2, 1)]*4 + [(2, 3, 1)]
BAND = 8
BITS = [format(v, "08b") for v in range(256)]


def first_bits(x):
    mapped = 2*x if x >= 0 else -2*x-1
    if mapped < 32:
        return format(mapped+32, "06b")
    value = bin(mapped+32)[2:]
    return "0"*(len(value)-6)+value


class Reader:
    def __init__(self, data):
        self.bits = "".join(BITS[byte] for byte in data)
        self.at = 0

    def get(self, code):
        r, e, switch = code
        one = self.bits.index("1", self.at)
        count = one-self.at
        self.at = one+1
        if count < switch:
            v = count << r
            if r:
                v += int(self.bits[self.at:self.at+r], 2)
                self.at += r
        else:
            self.at += e+count-switch
            v = int(self.bits[one:self.at], 2) - (1 << e) + (switch << r)
        assert self.at <= len(self.bits)
        return v


@dataclass
class Slice:
    data: bytes
    scale: int
    blocks: int
    first: int
    width: int
    payload: str
    ysize: int
    smallest: int
    largest: int

    def render(self, x):
        coded = first_bits(x)+self.payload
        coded += "0"*(-len(coded)%8)
        n = len(coded)//8
        return self.data[:2]+n.to_bytes(2, "big")+self.data[4:6]+int(coded, 2).to_bytes(n, "big")+self.data[6+self.ysize:]


def parse_slice(data, step, blocks):
    assert data[0] == 48 and 1 <= data[1] <= 224
    scale = step*(data[1] if data[1] <= 128 else 4*(data[1]-96))
    n = int.from_bytes(data[2:4], "big")
    code = Reader(data[6:6+n])
    v = code.get(FIRST)
    start = (v//2) ^ -(v % 2)
    width = code.at
    assert code.bits.startswith(first_bits(start)) and width == len(first_bits(start))
    terms = [start]
    ref, sign = 5, 1
    for _ in range(1, blocks):
        ref = code.get(DC[min(6, ref)])
        sign = (sign*(-1 if ref%2 else 1)) if ref else 1
        terms.append(terms[-1]+sign*((ref+1)//2))
    first_ac, gap, magnitude = blocks, 4, 2
    last = code.bits.rfind("1")
    while code.at <= last:
        gap = code.get(RUN[min(gap, 15)])
        first_ac += gap
        assert first_ac < 64*blocks
        magnitude = 1 + code.get(LEVEL[min(magnitude, 9)])
        code.at += 1  # sign
        first_ac += 1
    assert 0 <= len(code.bits)-code.at < 8
    assert max(map(abs, terms))*scale <= 16384
    decoded_slice = Slice(data, scale, blocks, start, width, code.bits[width:code.at], n, min(terms), max(terms))
    assert decoded_slice.render(start) == data
    return decoded_slice


def parse_frame(data):
    size, sig, hlen = struct.unpack_from(">I4sH", data)
    assert sig == b"icpf" and size == len(data) and hlen in (84, 148)
    w, h = struct.unpack_from(">HH", data, 16)
    pos = hlen+8
    head, amount, count, flags = struct.unpack_from(">BIHB", data, pos)
    assert head == 64 and pos+amount == len(data)
    cursor = pos+8+2*count
    records = []
    for _ in range((h+15)//16):
        left = (w+15)//16
        while left:
            width = min(1 << (flags//16), 1 << (left.bit_length()-1))
            length = struct.unpack_from(">H", data, pos+8+2*len(records))[0]
            records.append(parse_slice(data[cursor:cursor+length], data[28], 4*width))
            cursor += length
            left -= width
    assert cursor == len(data) and len(records) == count
    return data[:pos+8], records


def choices(s, delta):
    # Search signed intervals at each codeword width. Consider both
    # neighboring integers so the reference does not depend on CLI rounding.
    a = s.first+(32*delta)//s.scale
    b = s.first-(-32*delta)//s.scale
    lower = s.first - (24576//s.scale) - s.smallest
    upper = s.first + (24576//s.scale) - s.largest
    for prefix in range(11):
        lo = (32 << prefix)-32
        hi = (64 << prefix)-33
        for start, stop in [(-(hi+1)//2, -lo//2-1), (lo//2, hi//2)]:
            start = max(start, lower)
            stop = min(stop, upper)
            if start > stop:
                continue
            options = [start, stop, a, b]
            x = min((u for u in options if start <= u <= stop),
                    key=lambda u: (abs((u-s.first)*s.scale-32*delta), -u))
            bits = len(first_bits(x))
            assert bits == 6+2*prefix
            shift = (len(s.payload)+bits+7)//8 - s.ysize
            error = (x-s.first)*s.scale-32*delta
            yield x, bits, shift, s.blocks*error**2


def solve(slices, delta, mode):
    # Dynamic program over cumulative frame length drift. Lexicographic
    # score = block-weighted squared DC error, then an upper bound on writes.
    prev = {0: (0, 0, [])}
    for s in slices:
        options = list(choices(s, delta))
        current = {}
        for balance in sorted(prev):
            loss, writes, path = prev[balance]
            for x, bits, shift, err in options:
                future = balance+shift
                if mode == "prefix" and bits != s.width:
                    continue
                if mode in ("prefix", "plane") and shift != 0:
                    continue
                if mode == "frame" and abs(future) > BAND:
                    continue
                move = (s.ysize+6+shift if balance or bits != s.width else
                        (bits+7)//8 if x != s.first else 0)
                if future:
                    move += len(s.data)-s.ysize-6
                if shift:
                    move += 2
                key = future if mode == "frame" else 0
                score = (loss+err, writes+move)
                if key not in current or score < current[key][:2]:
                    current[key] = (*score, path+[x])
        prev = current
    return prev[0]


def render_frame(item, delta, mode):
    prefix, slices = item
    loss, _, values = solve(slices, delta, mode)
    adjusted = [s.render(x) for s, x in zip(slices, values)]
    data = bytearray(prefix)
    for segment in adjusted:
        data.extend(len(segment).to_bytes(2, "big"))
    data.extend(b"".join(adjusted))
    data[:4] = len(data).to_bytes(4, "big")
    at = len(prefix)-8
    data[at+1:at+5] = (len(data)-at).to_bytes(4, "big")
    counts = {"slices": len(slices), "shifted": sum(x != s.first for s, x in zip(slices, values)),
              "resized": sum(len(a) != len(s.data) for s, a in zip(slices, adjusted)),
              "repacked": sum(len(first_bits(x)) != s.width for s, x in zip(slices, values)),
              "dc_loss": loss}
    return bytes(data), counts


def reassemble(data, packets, frames):
    # Only for the small, trusted, 32-bit FFmpeg MOV fixtures. Derive
    # chunk membership independently from ffprobe packet positions.
    start = packets[0][0]
    assert data[start-4:start] == b"mdat"
    old_size = int.from_bytes(data[start-8:start-4], "big")
    body = b"".join(frames)
    result = bytearray(data[:start-8]+(len(body)+8).to_bytes(4, "big")+b"mdat"+body+data[start-8+old_size:])
    moov = result.index(b"moov")
    table = result.index(b"stsz", moov)+8
    common, count = struct.unpack_from(">II", result, table)
    assert count == len(frames)
    sizes = [len(f) for f in frames]
    if common:
        assert all(n == common for _, n in packets)
    compact = common and len(set(sizes)) == 1
    growth = count*4 if common and not compact else 0
    chunks = result.index(b"stco", moov)+8
    number = struct.unpack_from(">I", result, chunks)[0]
    offsets = [start+(growth if moov < start else 0)]
    for size in sizes:
        offsets.append(offsets[-1]+size)
    membership = {at: i for i, (at, _) in enumerate(packets)}
    for chunk in range(number):
        field = chunks+4+4*chunk
        old = struct.unpack_from(">I", result, field)[0]
        struct.pack_into(">I", result, field, offsets[membership[old]])
    if compact:
        struct.pack_into(">I", result, table, sizes[0])
    else:
        if growth:
            for tag in (b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsz"):
                field = result.index(tag, moov)-4
                struct.pack_into(">I", result, field, struct.unpack_from(">I", result, field)[0]+growth)
            struct.pack_into(">I", result, table, 0)
            result[table+8:table+8] = bytes(growth)
        for i, size in enumerate(sizes):
            struct.pack_into(">I", result, table+8+4*i, size)
    return bytes(result)


def quality(before, after, delta):
    y, c = before
    z, c2 = after
    residual = z.astype(np.int32)-np.clip(y.astype(np.int32)+delta, 4, 1019)
    return {"luma_samples": int(y.size), "chroma_samples": int(c.size),
            "different_chroma": int(np.count_nonzero(c != c2)),
            "different_luma": int(np.count_nonzero(y != z)),
            "mean_change": float((z.astype(np.int32)-y).mean()),
            "mae": float(np.abs(residual).mean()), "rmse": float(np.sqrt((residual**2).mean())),
            "worst": int(np.abs(residual).max()), "within_one": int(np.count_nonzero(np.abs(residual) <= 1)),
            "exact": int(np.count_nonzero(residual == 0)), "dc_shift": delta}


def prores_group(profile, shape, source, modes, deltas, fold, camera=None):
    w, h, frames = shape
    name = "sequence.mov"
    flags = ["-movflags", "+faststart"] if fold else []
    with TemporaryDirectory() as td:
        path = Path(td)/name
        if camera:
            raw = footage(camera, source+".y4m")
            inputs = ["-f", "rawvideo", "-s", "1280x720", "-pix_fmt", "yuv420p", "-i", "-", "-vf", f"scale={w}:{h}"]
        else:
            raw = None
            inputs = ["-f", "lavfi", "-i", f"testsrc2=size={w}x{h}:rate=24"]
        pix = "yuv422p10le"
        ffmpeg(*inputs, "-frames:v", frames, "-pix_fmt", pix, "-threads", 1, "-c:v", "prores_ks",
               "-profile:v", profile, "-fflags", "+bitexact", *flags, path, data=raw)
        data = path.read_bytes()
        info = json.loads(run(["ffprobe", "-v", "error", "-show_entries", "packet=pos,size",
                               "-of", "json", path])[0])
        packets = [(int(p["pos"]), int(p["size"])) for p in info["packets"]]
        assert len(packets) == frames
        parsed = [parse_frame(data[at:at+size]) for at, size in packets]
        buf = decoded(data, path, w, h, frames, pix)
        group = Group("video", f"prores-{profile}/{source}", name, data, [])
        for delta in deltas:
            for mode in modes:
                results = [render_frame(item, delta, mode) for item in parsed]
                after = reassemble(data, packets, [row[0] for row in results])
                if mode != "nearest":
                    assert len(after) == len(data)
                measures = quality(buf, decoded(after, path, w, h, frames, pix), delta)
                assert not measures["different_chroma"]
                for key in results[0][1]:
                    measures[key] = sum(item[1][key] for item in results)
                group.cases.append(Case(f"{mode}-{delta:+d}", after, ("--delta", delta, "--policy", mode),
                                        command="dc-shift", metrics=measures))
        return group


def dc_catalog(profile, seed, gpu, select, *, inputs):
    if "video" not in select:
        return
    cases = [("testsrc2", (160, 96, 6)), ("testsrc2", (320, 180, 4))]
    if inputs:
        cases += [(name, (320, 180, 3)) for name in ("Johnny", "FourPeople", "KristenAndSara")]
        cases.append(("FourPeople", (1280, 720, 2)))
    if profile == "dc-tables":
        assert inputs is not None
        cases = [("FourPeople", (1280, 720, n)) for n in (2, 12)]
    modes = ("prefix", "plane", "frame", "nearest")
    for i, (name, shape) in enumerate(cases):
        for quality_id in range(4):
            tag = f"prores-{quality_id}/{name}"
            deltas = [68, -31] if shape[0] > 320 else [1, 17, 68, -31, -128]
            policies = ("nearest",) if shape[2] == 12 else modes
            yield "video", tag, shape, lambda q=quality_id, dims=shape, src=name, rules=policies, steps=deltas, idx=i: prores_group(
                q, dims, src, rules, steps, (idx+q)%2, inputs if src != "testsrc2" else None)
