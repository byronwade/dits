"""Weighted-prediction experiments, including all 256 selectable offsets.

Use two independent FFmpeg installations if available. They may share
decoder code. Measure drift against the unprepared compressed stream,
not the uncompressed generator. Report actual decoded deltas per frame.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import time

import numpy as np

from common import hardware, save, short
from fixtures import Case, Group
from recorded import footage
from simulate import count_changes, digest
from weighted import apply, control, decode, ffmpeg, hamming, PIX, prepare, search, SETTINGS


def generate(w, h, depth, fps, n, name, inputs):
    if name.endswith(".y4m"):
        raw = footage(inputs, name)
        assert (w, h, n, fps) == (1280, 720, 30, 60)
        if depth == 10:
            raw = (np.frombuffer(raw, "u1").astype("<u2")*4).tobytes()
        return raw
    if name == "noise":
        rng = np.random.default_rng(98126)
        return rng.integers(0, 1 << depth, (n, w*h*3//2), dtype="u1" if depth == 8 else "<u2").tobytes()
    return ffmpeg(["-f", "lavfi", "-i", f"{name}=size={w}x{h}:rate={fps}", "-frames:v", n,
                   "-pix_fmt", PIX[depth], "-threads", 1, "-f", "rawvideo", "-"])


def plan(inputs, exhaustive=False):
    for depth in [8, 10]:
        if exhaustive:
            yield 160, 96, depth, 24, 256, "testsrc2"
            yield 320, 180, depth, 30, 256, "testsrc2"
        for name in ["testsrc2", "smptebars", "noise"]:
            yield 320, 192, depth, 24, 27, name
        if inputs:
            for name in ["FourPeople.y4m", "KristenAndSara.y4m", "Johnny.y4m"]:
                yield 1280, 720, depth, 60, 30, name
        yield 1920, 1080, depth, 24, 6, "testsrc2"
        yield 3840, 2160, depth, 24, 3, "testsrc2"


def evaluate(reference, pixels, dims, lifts):
    w, h, depth, _, n, _ = dims
    assert len(reference) == len(pixels) and len(lifts) == n
    dt = "u1" if depth == 8 else "<u2"
    original = np.frombuffer(reference, dt).reshape(n, w*h*3//2)
    output = np.frombuffer(pixels, dt).reshape(n, w*h*3//2)
    cases = []
    for src, dst, lift in zip(original, output, lifts):
        y = src[:w*h].astype(np.int16)+(lift << (depth-8))
        expected = np.clip(y, 0, (1 << depth)-1)
        err = np.abs(dst[:w*h].astype(np.int16)-expected)
        cases.append(dict(lift=lift, actual_lift=lift << (depth-8),
                          changed_bytes=hamming(control(0), control(lift)),
                          clipped=int(np.count_nonzero(y != expected)), changed=int(np.count_nonzero(dst != src)),
                          luma_wrong=int(np.count_nonzero(err)), chroma_wrong=int(np.count_nonzero(src[w*h:] != dst[w*h:])),
                          max_error=int(err.max()), sum_error=int(err.sum())))
    return cases


def runs(n):
    yield "neutral", [0]*n
    if n == 256:
        yield "every_offset", list(range(-128, 128))
        yield "permuted", [((i*59+37)%256)-128 for i in range(n)]
    else:
        for lift in (17, -13, 1, -128, 127):
            yield f"fixed{lift:+}", [lift]*n
        yield "ramp", [-64+round(i*120/(n-1)) for i in range(n)]


def crosscheck(output, dims, clients, folder, inputs):
    w, h, depth, fps, n, name = dims
    raw = generate(*dims, inputs)
    output["raw_blake3"] = digest(raw)
    original, base, positions, details = prepare(raw, w, h, depth, fps, n, folder)
    del raw
    data = base.read_bytes()
    output.update(details, base_blake3=digest(data), original_blake3=digest(original.read_bytes()),
                  offsets=positions, decodes=[])
    for decoder in clients:
        ref = decode(original, depth, decoder)
        for label, lifts in runs(n):
            target = apply(data, positions, lifts)
            path = folder/"target.mp4"
            path.write_bytes(target)
            changes = count_changes(data, target)
            start = time.monotonic()
            pixels = decode(path, depth, decoder)
            duration = time.monotonic()-start
            cases = evaluate(ref, pixels, dims, lifts)
            result = dict(decoder=decoder, case=label, target_blake3=digest(target),
                          source_pixels_blake3=digest(ref), pixels_blake3=digest(pixels),
                          decode_seconds=duration, changed_bytes=changes, frames=cases)
            output["decodes"].append(result)
            assert changes == sum(s["changed_bytes"] for s in cases)
            assert len(target) == len(data)
            result["exact"] = not any(s["luma_wrong"] or s["chroma_wrong"] for s in cases)
    assert all(s["exact"] for s in output["decodes"]), "decoded sample mismatches"


def exercise(report, binary, clients, inputs):
    stats = search()
    assert stats["controls"] == [control(n).hex() for n in range(-128, 128)]
    output = dict(machine=hardware(binary), settings=SETTINGS, search=stats, numpy=np.__version__,
                  decoders={client: short(client, "-version") for client in clients}, movies=[])
    counts = Counter()
    for dims in plan(inputs, True):
        started = time.monotonic()
        row = dict(dims=dims)
        output["movies"].append(row)
        try:
            with TemporaryDirectory() as folder:
                crosscheck(row, dims, clients, Path(folder), inputs)
            row["status"] = "pass"
        except Exception as exc:
            import traceback
            traceback.print_exc()
            row.update(status="failed", error=repr(exc)[:512])
        counts[row["status"]] += 1
        output["counts"] = dict(counts)
        row["seconds"] = time.monotonic()-started
        print(dims, row["status"], round(row["seconds"], 2), dict(counts), flush=True)
        save(report, output)
    if counts["failed"]:
        raise SystemExit(1)


def group(dims, inputs):
    w, h, depth, fps, n, name = dims
    raw = generate(*dims, inputs)
    with TemporaryDirectory() as folder:
        original, base, pos, details = prepare(raw, w, h, depth, fps, n, Path(folder))
        reference = decode(original, depth)
        data = base.read_bytes()
        cases = []
        for label, values in runs(n):
            if not any(values):
                continue
            target = apply(data, pos, values)
            path = Path(folder)/"check.mp4"
            path.write_bytes(target)
            checks = evaluate(reference, decode(path, depth), dims, values)
            assert all(not x["luma_wrong"] and not x["chroma_wrong"] for x in checks)
            command = ("--offset", values[0]) if len(set(values)) == 1 else (
                "--key", f"0:{values[0]}", "--key", f"{n-1}:{values[-1]}")
            cases.append(Case(label, target, command, command="relight",
                              metrics={**details, "luma_offsets": values, "changed": sum(x["changed"] for x in checks)}))
    return Group("video", f"hevc-weighted-{depth}/{name}", "editable.mp4", data, cases)


def weighted_catalog(profile, seed, gpus, select, *, inputs):
    if "video" in select:
        for dims in plan(inputs):
            name = f"hevc-weighted-{dims[2]}/{dims[5]}"
            yield "video", name, dims, lambda dims=dims: group(dims, inputs)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("report", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--decoder", action="append", default=["ffmpeg"])
    parser.add_argument("--inputs", type=Path)
    args = parser.parse_args()
    exercise(args.report, args.binary.resolve(), args.decoder, args.inputs)
