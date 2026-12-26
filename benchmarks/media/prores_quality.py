"""Check every variant of the 4K test chart with a full ProRes decoder.

This is a finite population, not a statistical sample of camera footage.
The encoder is fixed. Each first-DC edit affects one self-contained slice.
Check decoded values on a cover of the variant set. Aggregate by multiplicity
only after checking that repeated panels in different frames are identical.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

import blake3
import numpy as np

from common import save, short
from prores_large import CYCLES, FRAME, H, HEADER, LIFT, TB, W, envelope, parts, prepare, records, seed_movie


def digest(x):
    return blake3.blake3(x).hexdigest()


def pixels(raw):
    assert len(raw) == W*H*4
    y, u, v = np.split(np.frombuffer(raw, "<u2"), [W*H, W*H*3//2])
    # Display order -> slice order. Each slice contains eight macroblocks.
    return [p.reshape(H//16, 16, W//128, x).transpose(0, 2, 1, 3).reshape(-1, 16, x)
            for p, x in [(y, 128), (u, 64), (v, 64)]]


def split(raw, weights):
    y, u, v = pixels(raw)
    i = 0
    for n in weights:
        yield y[i:i+n], u[i:i+n], v[i:i+n]
        i += n
    assert i == len(y)


def values(panel):
    return [digest(memoryview(p).cast('B')) for p in panel]


def compare(old, new):
    a, u, v = old
    b, uu, vv = new
    err = np.abs(b.astype(np.int16)-np.clip(a+LIFT, 4, 1019))
    return dict(luma=a.size, chroma=u.size+v.size,
                luma_changed=int(np.count_nonzero(b != a)),
                luma_clipped=int(np.count_nonzero(a+LIFT > 1019)),
                chroma_changed=int(np.count_nonzero(u != uu)+np.count_nonzero(v != vv)),
                luma_absolute_error=int(err.sum()), luma_wrong=int(np.count_nonzero(err)),
                luma_max_error=int(err.max()))


def check_frame(pair, actual, t, which, weights):
    # Match arbitrary combinations against the fully decoded cover.
    assert [values(p) for p in split(actual, weights)] == [
        states[t % len(states)][which] for states in pair["panels"]]


@contextmanager
def decode(decoder, path):
    cmd = [decoder, "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-i", path,
           "-map", "0:v:0", "-fps_mode", "passthrough", "-pix_fmt", "yuv422p10le",
           "-threads", "1", "-f", "rawvideo", "pipe:1"]
    with subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as proc:
        try:
            yield proc.stdout
            assert not proc.stdout.read(1)
            assert proc.wait(timeout=30) == 0
        finally:
            if proc.poll() is None:
                proc.kill()


def cover(decoder, groups, info, root):
    n = min(info["frames"], max(CYCLES))
    head, tail = envelope(dict(records(seed_movie())), n, HEADER+n*FRAME+8)
    paths = [root / f"{i}.mov" for i in range(2)]
    files = []
    for kind, path in enumerate(paths):
        h = blake3.blake3()
        with path.open("wb") as f:
            def emit(x):
                f.write(x)
                h.update(x)
            emit(head)
            for t in range(n):
                for part in parts(groups, t, kind):
                    emit(part)
            emit(tail)
        files.append(h.hexdigest())

    panels = [[] for _ in CYCLES]
    totals, inferred = {}, {}
    frames = []

    def add(acc, stats, multiple=1):
        for k, v in stats.items():
            acc[k] = max(acc.get(k, 0), v) if k.endswith("max_error") else acc.get(k, 0)+v*multiple

    with decode(decoder, paths[0]) as src, decode(decoder, paths[1]) as dst:
        for t in range(n):
            old, new = [f.read(W*H*4) for f in (src, dst)]
            frames.append([digest(old), digest(new)])
            w = info["slices_by_panel"]
            for j, (a, b) in enumerate(zip(split(old, w), split(new, w))):
                stats = compare(a, b)
                add(totals, stats)
                state = [values(a), values(b)]
                period = CYCLES[j]
                if t >= period:
                    assert panels[j][t % period] == state
                else:
                    panels[j].append(state)
                    add(inferred, stats, info["frames"]//period+int(t < info["frames"] % period))

    assert totals["luma"] == n*W*H and totals["chroma"] == n*W*H
    assert inferred["luma"] == inferred["chroma"] == info["frames"]*W*H
    for variants in panels:
        for k in (0, 1):
            assert len(set(entry[k][0] for entry in variants)) == len(variants)
    return dict(decoder=short(decoder, "-version"), mov_blake3=files, decoded_pairs_blake3=frames,
                measured=totals, inferred_from_slice_independence=inferred, panels=panels)


def experiment(decoder, size):
    _, _, groups, info = prepare(size)
    with TemporaryDirectory() as folder:
        result = cover(decoder, groups, info, Path(folder))
    result.update(source=short("git", "rev-parse", "HEAD"), fixture=info,
                  numpy=np.__version__, blake3=blake3.__version__)
    return result


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("report", type=Path)
    parser.add_argument("--decoder", default="ffmpeg")
    parser.add_argument("--bytes", default=TB, type=int)
    args = parser.parse_args()
    data = experiment(args.decoder, args.bytes)
    save(args.report, data)
    print(json.dumps({k: data[k] for k in ("decoder", "measured", "inferred_from_slice_independence")}, indent=2))
