"""Full stream decoder sweeps without one subprocess per control.

Each picture receives a different table. Insert the independent Python
bit pattern directly, then compare with integer arithmetic on raw inputs.
These rows exercise decoder semantics. Use lossless.py --color for the
separate CLI and network experiment.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time
import traceback

import numpy as np

from affine import apply, coefficients, covers, measure
from common import hardware, run, save, short
from lossless import client_check, locations, source
from simulate import count_changes, digest


def inspect(binary, decoders, dims, steps, row, folder):
    w, h, depth, rate, n, _ = dims
    master = source(folder, dims, None)
    base = folder/"neutral.mp4"
    raw, elapsed = run([binary, "prepare-hevc", master, "-o", base, "--color", "--json"], timeout=7200)
    row.update(prepare=json.loads(raw), prepare_seconds=elapsed)
    positions = locations(base, n, rate)
    neutral = base.read_bytes()
    target = apply(neutral, positions, steps)
    row.update(base_blake3=digest(neutral), edited_blake3=digest(target),
               differences=count_changes(neutral, target), decodes=[])
    show = folder/"edit.mp4"
    show.write_bytes(target)
    for exe, independent in decoders:
        started = time.monotonic()
        try:
            outcome = client_check(exe, independent, show, master, dims, steps, None, measure)
        except Exception as error:
            traceback.print_exc()
            outcome = dict(decoder=exe, exact=False, error=repr(error)[:512])
            for p in (folder/"frames.yuv", show.with_suffix(".h265")):
                p.unlink(missing_ok=True)
        outcome["total_seconds"] = time.monotonic()-started
        row["decodes"].append(outcome)
        print(depth, exe, outcome["exact"], flush=True)
    assert all(r["exact"] for r in row["decodes"])


def main():
    if not __debug__:
        raise SystemExit("Enable assertions.")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("report", type=Path)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--decoder", action="append", default=["ffmpeg"])
    p.add_argument("--dec265", type=Path, required=True)
    p.add_argument("--seed", type=int, default=37299)
    p.add_argument("--count", type=int, default=1024)
    args = p.parse_args()
    assert 1024 <= args.count <= 8192
    dec = args.dec265.resolve()
    clients = [(exe, False) for exe in args.decoder]+[(str(dec), True)]
    versions = {exe: short(exe, "-version") for exe in args.decoder}
    help_text = subprocess.run([dec, "--help"], capture_output=True)
    versions[str(dec)] = ((help_text.stdout+help_text.stderr).decode().strip().splitlines()[0],
                           hashlib.sha256(dec.read_bytes()).hexdigest())
    report = dict(machine=hardware(args.binary), seed=args.seed, clients=versions, numpy=np.__version__,
                  coefficients=coefficients(), movies=[])
    save(args.report, report)
    for depth in (8, 10):
        row = dict(dims=(160, 96, depth, 24, args.count, "noise"))
        report["movies"].append(row)
        try:
            with TemporaryDirectory() as folder:
                inspect(args.binary.resolve(), clients, row["dims"], list(covers(args.seed, args.count)), row, Path(folder))
            row["status"] = "pass"
        except Exception as error:
            traceback.print_exc()
            row.update(status="failed", error=repr(error)[:512])
        save(args.report, report)
    if any(row["status"] != "pass" for row in report["movies"]):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
