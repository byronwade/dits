"""Prepare small, single-track MP4s with an editable HEVC display picture.

Research fixture builder for a controlled x265 configuration, not a parser
for arbitrary HEVC inputs. The sample bytes are ordinary ISO BMFF / HEVC.
After preparation the coded source pictures and media offsets are invariant.
Use weighted_trials.py to verify the decoded result against a separate path.
"""
import argparse
from collections import Counter
from functools import lru_cache
import json
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory

SEPARATOR = b"\0\0\0\1"
GOP = 12
SETTINGS = (f"pools=none:frame-threads=1:wpp=0:repeat-headers=1:annexb=1:info=0:aud=0:"
            f"keyint={GOP}:min-keyint={GOP}:bframes=0:scenecut=0:open-gop=0:ref=1:weightp=1:"
            "weightb=0:sao=0:deblock=0:cutree=0:aq-mode=0:rc-lookahead=0:qp=18:"
            "log-level=error:temporal-mvp=0:strong-intra-smoothing=0:log2-max-poc-lsb=9")
PIX = {8: "yuv420p", 10: "yuv420p10le"}
CLOCK = 1_200_000


def execute(args, data=None):
    cmd = list(map(str, args))
    proc = subprocess.run(cmd, input=data, stdin=subprocess.DEVNULL if data is None else None,
                          capture_output=True, timeout=900)
    if proc.returncode or proc.stderr:
        raise ValueError(f"{cmd[0]} exited {proc.returncode} {proc.stderr.decode(errors='replace')[:400]}")
    return proc.stdout


def ffmpeg(args, data=None, exe="ffmpeg"):
    return execute([exe, "-v", "error", "-nostdin", "-xerror", "-filter_threads", 1,
                    "-threads", 1, *args], data)


def bits(data):
    return "".join(f"{x:08b}" for x in data)


def pack(bitstring):
    assert len(bitstring) % 8 == 0
    return int(bitstring, 2).to_bytes(len(bitstring)//8, "big")


def ue(n):
    b = bin(n+1)[2:]
    return "0"*(len(b)-1)+b


def se(n):
    return ue(-2*n if n <= 0 else 2*n-1)


@lru_cache(maxsize=256)
def candidates(lift):
    # The weight equals 1 << denominator. Both weight deltas and both
    # chroma offsets are zero. These degrees of freedom compensate the
    # variable-length signed luma offset. Retain exactly 22 table bits.
    assert -128 <= lift <= 127
    choices = set()
    for d in range(8):
        for c in range(8):
            for chroma in ("0", "1"):
                w = ue(d)+se(c-d)+"1"+chroma+se(0)+se(lift)+("1111" if chroma == "1" else "")
                if len(w) == 22:
                    # The next two bits are the leading zeros of ue(3),
                    # independent of the offset.
                    choices.add(pack(w+"00"))
    assert choices
    return sorted(choices)


def hamming(a, b):
    assert len(a) == len(b)
    return sum(x != y for x, y in zip(a, b))


def search():
    # Exhaustively minimize (worst writes, mean writes, neutral bytes)
    # over this fixed parameterization and a uniform offset distribution.
    tables = {n: candidates(n) for n in range(-128, 128)}
    options = []
    for neutral in tables[0]:
        best = {n: min(t, key=lambda w: (hamming(w, neutral), w)) for n, t in tables.items()}
        changes = [hamming(w, neutral) for w in best.values()]
        options.append((max(changes), sum(changes), neutral.hex(), best))
    worst, total, selected, winners = min(options)
    return {"worst": worst, "sum": total, "mean": total/256, "identity": selected,
            "candidate_counts": [len(t) for t in tables.values()],
            "controls": [winners[n].hex() for n in range(-128, 128)],
            "changes": dict(Counter(hamming(w, winners[0]) for w in winners.values()))}


@lru_cache(maxsize=256)
def control(lift):
    neutral = bytes.fromhex("1027fc")
    return min(candidates(lift), key=lambda w: (hamming(w, neutral), w))


def units(data):
    # Keep entropy-coded bytes in escaped form. Replace only a byte-aligned
    # prefix ending in a nonzero byte. x265 emits canonical separators.
    return [x for x in re.split(b"\x00{2,3}\x01", data) if x]


class Header:
    def __init__(self, nal):
        self.bits = bits(nal[:128])
        self.at = 0

    def take(self, n=1, want=None):
        start = self.at
        self.at += n
        assert self.at <= len(self.bits)
        value = int(self.bits[start:self.at], 2) if n else 0
        assert want is None or value == want, (start, n, want, value)
        return value

    def ue(self, want=None):
        n = 0
        while self.take() == 0:
            n += 1
        value = (1 << n)+self.take(n)-1
        assert want is None or value == want
        return value

    def replace(self, prefix, nal):
        self.take(1, 1)
        while self.at % 8:
            self.take(1, 0)
        start = self.at//8
        assert b"\x00\x00" not in nal[:start]
        new = prefix+"1"
        head = pack(new.ljust((len(new)+7)//8*8, "0"))
        assert b"\x00\x00" not in head and head[-1] != 0
        return head+nal[start:]


def hidden(nal, t):
    # Private source chain. Since only the immediately preceding source
    # is active, remove extra inactive references and double POC distance.
    r = Header(nal)
    if t == 0:
        r.take(22, 0b0010100000000001101011)
        r.ue()
        r.take()
        return r.replace(r.bits[:22]+"0"+r.bits[22:r.at], nal)
    r.take(21, 0b000000100000000111010)
    r.take(9, t)
    r.take(1, 0)
    n = r.ue()
    assert n in (1, 2)
    r.ue(0)
    for _ in range(n):
        r.ue(0)
        r.take(1, 1)
    r.take(1, 0)
    mark = r.at
    r.ue()
    r.ue()
    luma, chroma = r.take(), r.take()
    for _ in range(2*luma+4*chroma):
        r.ue()
    r.ue(3)
    r.ue()
    r.take()
    rps = "0"+ue(1)+ue(0)+ue(1)+"10"
    return r.replace(r.bits[:21]+"0"+f"{2*t:09b}"+rps+r.bits[mark:r.at], nal)


def visible(blank, t, lift, lossless=False):
    # A P skip picture with zero motion, generated by x265 on an
    # unchanged flat reference. Output it, then discard it as TRAIL_N.
    # Every prediction references the immediately preceding hidden picture.
    r = Header(blank)
    r.take(21, 0b000000100000000111010)
    r.take(9, 1)
    r.take(8, 0b00101110)
    r.ue()
    r.ue()
    r.take(2, 0)
    r.ue(3)
    qp = 44 if lossless else 16
    r.ue(qp)
    r.take(1, 1)
    prefix = ("00000000"+r.bits[8:21]+"1"+f"{2*t+1:09b}"+
              r.bits[30:37]+"11"+bits(control(lift))[:22]+ue(3)+ue(qp)+"1")
    assert len(prefix) == (79 if lossless else 77)
    result = r.replace(prefix, blank)
    assert result[5:8] == control(lift)
    return result


def build(source, shadow, lifts, lossless=False):
    template = units(shadow)
    assert len(template) == 5 and [x[0] >> 1 for x in template] == [32, 33, 34, 20, 1]
    # Same VPS, SPS, PPS and encoder options are required on both paths.
    src = units(source)
    pos = 0
    out = bytearray()
    count = 0
    for frame, lift in enumerate(lifts):
        t = frame % GOP
        if not t:
            assert src[pos:pos+3] == template[:3]
            for unit in template[:3]:
                if unit[0] >> 1 == 34:
                    assert unit[2] & 0xfc == 0xc0
                    unit = unit[:2]+bytes([unit[2] | 0x10])+unit[3:]
                out.extend(SEPARATOR+unit)
            pos += 3
        out.extend(SEPARATOR+hidden(src[pos], t))
        out.extend(SEPARATOR+visible(template[4], t, lift, lossless))
        pos += 1
        count += 1
    assert count and pos == len(src)
    return bytes(out)


def encode(raw, w, h, depth, fps, lossless=False):
    settings = SETTINGS.replace("qp=18", "lossless=1") if lossless else SETTINGS
    return ffmpeg(["-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt", PIX[depth],
                   "-framerate", fps, "-i", "-", "-an", "-c:v", "libx265", "-preset", "veryfast",
                   "-threads", 1, "-x265-params", settings, "-f", "hevc", "-"], raw)


def package(data, rate, path):
    # Each displayed picture has one hidden predecessor. Signal the
    # *coded* rate here. Decoding with passthrough yields half that rate.
    assert CLOCK % rate == 0
    delta = CLOCK//rate
    bsf = (f"hevc_metadata=tick_rate={rate},extract_extradata=remove=1,"
           f"setts=pts=N*{delta}:dts=N*{delta}:duration={delta}")
    ffmpeg(["-f", "hevc", "-i", "-", "-map", "0:v:0", "-c:v", "copy", "-tag:v", "hvc1",
            "-bsf:v", bsf, "-video_track_timescale", 48000, "-fflags", "+bitexact",
            "-movflags", "+faststart", "-f", "mp4", path], data)


def inspect(path, n, rate):
    result = json.loads(execute(["ffprobe", "-v", "error", "-show_entries",
                                 "stream=codec_tag_string,nb_frames,width,height,pix_fmt,duration_ts,time_base:"
                                 "packet=pos,size,pts,flags", "-of", "json", path]))
    st = result["streams"][0]
    assert st["codec_tag_string"] == "hvc1" and int(st["nb_frames"]) == n
    assert st["time_base"] == "1/48000" and st["duration_ts"] == n*48000//rate
    packets = result["packets"]
    assert len(packets) == n
    pos = int(packets[0]["pos"])
    for i, packet in enumerate(packets):
        assert int(packet["pos"]) == pos and packet["pts"] == i*48000//rate
        pos += int(packet["size"])
    return packets


def prepare(raw, w, h, depth, fps, n, folder, lossless=False):
    frame = w*h*3//2*(1 if depth == 8 else 2)
    assert len(raw) == n*frame
    original = encode(raw, w, h, depth, fps, lossless)
    template = encode(bytes(2*frame), w, h, depth, fps, lossless)
    # The zero image must produce skip syntax, not PCM or a residual.
    twin = build(original, template, [0]*n, lossless)
    master, base = folder/"video.mp4", folder/"editable.mp4"
    package(original, fps, master)
    package(twin, 2*fps, base)
    inspect(master, n, fps)
    packets = inspect(base, 2*n, 2*fps)
    data = base.read_bytes()
    positions = []
    for i, item in enumerate(packets[1::2]):
        pos = int(item["pos"])
        expected = visible(units(template)[4], i % GOP, 0, lossless)
        assert len(expected)+4 == int(item["size"])
        assert data[pos:pos+4] == len(expected).to_bytes(4, "big")
        assert data[pos+4:pos+4+len(expected)] == expected
        positions.append(pos+9)
    return master, base, positions, dict(source_bytes=len(original), prepared_bytes=len(twin),
                                         p_bytes=int(packets[1]["size"]), unprepared_mp4=master.stat().st_size,
                                         prepared_mp4=len(data), depth=depth, fps=fps, frames=n)


def apply(base, positions, lifts):
    assert len(lifts) == len(positions)
    data = bytearray(base)
    for pos, n in zip(positions, lifts):
        assert data[pos:pos+3] == control(0)
        data[pos:pos+3] = control(n)
    return bytes(data)


def decode(path, depth, decoder="ffmpeg"):
    return ffmpeg(["-i", path, "-map", "0:v:0", "-fps_mode", "passthrough", "-pix_fmt", PIX[depth],
                   "-threads", 1, "-f", "rawvideo", "-"], exe=decoder)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path, help="trusted short clip, prepare an 8-bit 24 fps video-only copy")
    parser.add_argument("output", type=Path)
    parser.add_argument("--width", type=int, default=640)
    parser.add_argument("--height", type=int, default=360)
    parser.add_argument("--frames", type=int, default=48)
    args = parser.parse_args()
    w, h = args.width, args.height
    assert 64 <= w <= 4096 and 64 <= h <= 2160 and w % 2 == h % 2 == 0
    assert 1 <= args.frames <= 300 and w*h*args.frames <= 128_000_000
    raw = ffmpeg(["-i", args.input.resolve(), "-map", "0:v:0", "-an", "-vf", f"fps=24,scale={w}:{h}",
                  "-frames:v", args.frames, "-pix_fmt", "yuv420p", "-threads", 1, "-f", "rawvideo", "-"])
    with TemporaryDirectory() as tmp:
        original, editable, _, details = prepare(raw, w, h, 8, 24, len(raw)//(w*h*3//2), Path(tmp))
        reference = decode(original, 8)
        assert len(reference) == len(raw) and decode(editable, 8) == reference
        with args.output.open("xb") as stream:
            stream.write(editable.read_bytes())
        print(json.dumps(details))
