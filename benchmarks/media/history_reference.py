"""Independent oracle for a *sequence* of overlapping edits to a 1 TB movie.

Only the prefix unchanged across every revision is hashed once. Each suffix is
mutated in order and hashed from scratch. No Dits index or ID is used as input.
"""
import argparse
import json
from pathlib import Path
import random
import time

import blake3
import numpy as np

from common import save
from reference import FRAME, FRAMES, REPEAT, SIZE


def mutate(tail, edit):
    at = edit["begin"] - (SIZE - len(tail))
    end = at + edit["active"]
    assert 0 <= at < end <= len(tail)
    view = np.frombuffer(tail, np.uint8)[at:end]
    updated = np.clip(view.astype(np.int16) + edit["delta"], 0, 255).astype(np.uint8)
    changed = np.count_nonzero(view != updated)
    view[:] = updated
    return int(changed)


def sequence(tail, count, seed):
    rng = random.Random(seed)
    # Alternate frame-level luma changes with short masks (including leaf
    # boundaries and the very last byte) and corrections of earlier edits.
    first = SIZE - len(tail)
    for i in range(count):
        delta = rng.choice([-27, -19, -13, -11, -1, 3, 7, 17, 23, 29])
        if i % 5 in (0, 1):
            start = first + rng.randrange(FRAMES)*FRAME
            length, active, layout = FRAME, FRAME//2, "yuv422p"
        else:
            if i % 5 == 2:
                start = SIZE//4194304 * 4194304 - rng.randrange(1, 50000)
                length = min(97001, SIZE - start)
            elif i % 5 == 3:
                length = rng.choice([1, 3, 255, 4097, 65537])
                start = SIZE-length
                delta = -abs(delta) if tail[-1] >= 128 else abs(delta)
            else:
                length = rng.randrange(1, 500001)
                start = rng.randrange(first, SIZE-length+1)
            active, layout = length, "gray8"
        edit = dict(begin=start, length=length, active=active, layout=layout, delta=delta)
        changed = mutate(tail, edit)
        if not changed:
            edit["delta"] = -delta
            changed = mutate(tail, edit)
        assert changed
        yield {**edit, "different_bytes": changed}


def oracle(directory, count, seed):
    raw = (directory / "loop.yuv").read_bytes()
    assert len(raw)*REPEAT == SIZE
    prefix = blake3.blake3()
    t = time.monotonic()
    for i in range(REPEAT-1):
        prefix.update(raw)
        if i % 6250 == 0:
            print(i * len(raw), "prefix bytes", flush=True)
    base = prefix.copy().update(raw).hexdigest()
    assert base == json.loads((directory / "oracle.json").read_bytes())["base"]["blake3"]
    result = {"size": SIZE, "base": base, "python_blake3": blake3.__version__,
              "shared_prefix": SIZE-len(raw), "seed": seed, "edits": []}
    tail = bytearray(raw)
    for edit in sequence(tail, count, seed):
        result["edits"].append({**edit, "blake3": prefix.copy().update(tail).hexdigest()})
    result["seconds"] = time.monotonic()-t
    save(directory / "history-reference.json", result)
    print("Validated base and computed", len(result["edits"]), "sequential targets", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--count", type=int, default=256)
    parser.add_argument("--seed", type=int, default=7311)
    args = parser.parse_args()
    oracle(args.directory, args.count, args.seed)
