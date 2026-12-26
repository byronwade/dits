"""Independent reference for the 16-byte HEVC color field.

A control tuple interleaves gain in 128ths and signed 8-bit intercept
in plane order Y, Cb, Cr. No FFmpeg arithmetic or Rust code is used to
calculate target file bytes or target pixels.
"""
from collections import Counter
from functools import lru_cache
from itertools import product

import numpy as np

from weighted import hamming, pack, se, ue

NEUTRAL = (128, 0, 128, 0, 128, 0)
CHALLENGE = (144, 17, 96, 32, 160, -32)


def balance(width):
    # Any legal signed value of this size in the unused entry would do.
    assert width % 2 and 1 <= width <= 21
    return 0 if width == 1 else -(1 << ((width-3)//2))


@lru_cache(maxsize=4096)
def word(values):
    y, oy, u, ou, v, ov = values
    assert all(0 <= n <= 255 for n in values[::2])
    assert all(-128 <= n <= 127 for n in values[1::2])
    if (y, u, ou, v, ov) == (128, 128, 0, 128, 0):
        d, c = 7, 6
        fields = [0, oy]
        filler = [18-len(se(oy)), 17, 17, 21, 17, 19]
        flags = "1101"
    else:
        d = c = 7
        fields = [y-128, oy, u-128, u-128+ou, v-128, v-128+ov]
        filler = [width-len(se(n)) for width, n in zip([18, 18, 18, 20, 18, 20], fields)]
        flags = "1111"
    alt = list(map(balance, filler))
    for i, n in enumerate(alt):
        bound = 512 if i in (3, 5) else 128
        assert -bound <= n < bound and len(se(n)) == filler[i]
    # num_ref_idx_l0_active_minus1=1 begins one bit earlier.
    bits = ue(1)[1:]+ue(d)+se(c-d)+flags+"".join(se(n) for n in fields+alt)
    assert len(bits) == 126
    binary = pack(bits+ue(3)+se(-22)+"11")
    assert binary[-2:] == b"\x80\xb7"
    assert all(b"\0\0"+bytes([n]) not in binary for n in range(4))
    return binary[:-2]


def apply(content, positions, settings):
    data = bytearray(content)
    assert len(positions) == len(settings)
    for pos, item in zip(positions, settings):
        assert data[pos-1:pos+18] == b"\x5e"+word(NEUTRAL)+b"\x80\xb7"
        data[pos:pos+16] = word(item)
    return bytes(data)


def measure(ref, actual, dims, settings):
    w, h, depth, _, frames, _ = dims
    assert len(settings) == frames == 1
    size = w*h
    dtype = "u1" if depth == 8 else "<u2"
    raw = np.frombuffer(ref, dtype).astype(np.int32)
    dst = np.frombuffer(actual, dtype)
    spans = [slice(0, size), slice(size, 5*size//4), slice(5*size//4, None)]
    params = settings[0]
    errors, changed, clipped = [], [], []
    for j, span in enumerate(spans):
        gain, offset = params[2*j:2*j+2]
        result = (gain*raw[span]+64)//128+(offset << (depth-8))
        want = np.clip(result, 0, (1 << depth)-1)
        errors.append(int(np.count_nonzero(want != dst[span])))
        clipped.append(int(np.count_nonzero(want != result)))
        changed.append(int(np.count_nonzero(raw[span] != dst[span])))
    return [dict(parameters=params, luma_wrong=errors[0], chroma_wrong=sum(errors[1:]),
                 errors=errors, changed=changed, clipped=clipped)]


def runs(n):
    yield "neutral", [NEUTRAL]*n
    yield "brightness", [(128, 17, 128, 0, 128, 0)]*n
    yield "darker", [(128, -13, 128, 0, 128, 0)]*n
    yield "challenge", [CHALLENGE]*n
    yield "contrast", [(160, -32, 128, 0, 128, 0)]*n
    yield "saturation", [(128, 0, 96, 32, 96, 32)]*n
    yield "bias", [(120, 17, 125, 2, 136, -4)]*n
    yield "all_low", [(0, -128)*3]*n
    yield "all_high", [(255, 127)*3]*n
    yield "mixed", [(127, 0, 1, -128, 200, 73)]*n
    yield "ramp", [(133, round((140*i-101*(n-1))/(n-1)), 192, -64, 192, -64) for i in range(n)]


def command(n, settings):
    if len(set(settings)) > 1:
        return ["--gain", "133/128", "--saturation", "1.5", "--key", "0:-101", "--key", f"{n-1}:39"]
    y, a, u, b, v, c = settings[0]
    if (y, a, u, b, v, c) == (160, -32, 128, 0, 128, 0):
        return ["--contrast", "5/4"]
    if (y, a, u, b, v, c) == (128, 0, 96, 32, 96, 32):
        return ["--saturation", "0.75"]
    if (y, u, b, v, c) == (128, 128, 0, 128, 0):
        return ["--offset", str(a)]
    return ["--gain", f"{y}/128", "--offset", str(a), "--cb-gain", f"{u}/128", "--cb-offset", str(b),
            "--cr-gain", f"{v}/128", "--cr-offset", str(c)]


def covers(seed, count):
    assert count >= 1024
    for y in range(-128, 128):
        yield 128, y, 128, 0, 128, 0
    # All extreme corners, plus mixed random simultaneous changes.
    yield from product(*([(0, 255), (-128, 127)]*3))
    rng = np.random.default_rng(seed)
    for values in rng.integers([0, -128]*3, [256, 128]*3, size=(count-320, 6)):
        yield tuple(map(int, values))


def coefficients():
    counts = Counter()
    bright = Counter()
    samples = {}
    for offset in range(-128, 128):
        value = (128, offset, *NEUTRAL[2:])
        w = word(value)
        bright[hamming(w, word(NEUTRAL))] += 1
        assert w[:2] == word(NEUTRAL)[:2] and w[5:] == word(NEUTRAL)[5:]
        for gain in range(256):
            for i in range(3):
                data = list(NEUTRAL)
                data[i*2:i*2+2] = [gain, offset]
                actual = word(tuple(data))
                counts[hamming(actual, word(NEUTRAL))] += 1
    for key, settings in runs(4):
        samples[key] = [word(item).hex() for item in settings]
    return dict(brightness=bright, single_plane_cases=counts, samples=samples)
