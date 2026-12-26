"""Unknown plane widths, clipped edges, and edits outside every sample."""
import numpy as np

from fixtures import Case, Group


def interval_group(seed, kind, bits, width, height, frames):
    w = width if kind == 444 else (width+1)//2
    h = (height+1)//2 if kind == 420 else height
    y = width*height
    stride = y + 2*w*h
    peak = (1 << bits)-1
    rng = np.random.default_rng(seed)
    dtype = "u1" if bits == 8 else "<u2"
    base = rng.integers(0, peak+1, (frames, stride), dtype=dtype)
    suffix = "" if bits == 8 else f"{bits}le"
    layout = f"yuv{kind}p{suffix}"
    # Complete clipped borders hide both endpoints of a selected row.
    # Even the first and last values in each chroma plane may be clipped.
    for f in range(frames):
        edge = 0 if f < frames//2 else peak
        base[f, :width+(f*31)%width] = edge
        base[f, y-73:y+15] = edge
        base[f, -19:] = edge
    frame = base.strides[0]
    cases = []
    for label, first, count, factor in (("earlier", 3, 5, -11), ("later", frames-9, 6, 13)):
        target = base.copy()
        samples = target[first:first+count, :y]
        delta = factor << (bits-8)
        samples[:] = np.clip(samples.astype(np.int32) + delta, 0, peak)
        for offset in (0, (base.nbytes-49152)//2, base.nbytes-49152):
            where = offset - offset % 12
            assert target.tobytes()[where:where+49152] == base.tobytes()[where:where+49152]
        args = ("--brightness", delta, "--layout", layout, "--width", width, "--height", height,
                "--within", f"{frame*first}:{frame*count}")
        cases.append(Case(label, target.tobytes(), args))
        # A second change must survive fallback even when it invalidates
        # the original model at the very end of the stream.
        if label == "later":
            target[-1, -1] ^= 1
            cases.append(Case("extra-tail-bit", target.tobytes()))
    return Group("video", f"odd-{layout}", "clip.raw", base.tobytes(), cases)


def interval_catalog(profile, seed, gpus, categories):
    if "video" not in categories:
        return
    shape = (257, 137, 32)
    for kind in (420, 422, 444):
        for bits in (8, 10, 12, 16):
            suffix = "" if bits == 8 else f"{bits}le"
            yield ("video", f"odd-yuv{kind}p{suffix}", shape,
                   lambda k=kind, b=bits: interval_group(seed, k, b, *shape))
