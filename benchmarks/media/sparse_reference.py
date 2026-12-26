"""Independent full-file IDs for a 1 TB sparse working file and 64 edits.

All targets share the first SIZE-64 MiB. Python feeds the full logical
prefix once, then copies its running digest for each new suffix. The first
edit reproduces sparse.py, whose separate oracle feeds both full versions.
"""
import argparse
import json
from pathlib import Path
import random
import time
import blake3

from common import save
from sparse import FRAME, grade, sequence

SEED = 893741


def recipe(size):
    rng = random.Random(SEED)
    yield {"kind": "grade", "offset": size-3*FRAME, "size": FRAME}
    yield {"kind": "last-byte", "offset": size-1, "size": 1}
    for i in range(62):
        n = [2, 7, 226, 3071, 8192, 60001, 262144, 1000000][i % 8]
        if i % 3 == 0:
            offset = size-3*FRAME+rng.randrange(FRAME-n+1)
        elif i % 3 == 1:
            boundary = (size//(4 << 20)-rng.randrange(1, 4))*(4 << 20)
            offset = boundary-rng.randrange(1, n)
        else:
            offset = rng.randrange(size-(20 << 20), size-n)
        kind = ["shift", "replacement", "spread", "fill"][i % 4]
        yield {"kind": kind, "offset": offset, "size": n, "seed": rng.getrandbits(32)}


def changed(old, spec):
    if spec["kind"] == "grade":
        return grade(old)
    if spec["kind"] == "last-byte":
        return b"\xf1"
    rng = random.Random(spec["seed"])
    if spec["kind"] == "replacement":
        return rng.randbytes(len(old))
    if spec["kind"] == "fill":
        return bytes([rng.randrange(1, 255)])*len(old)
    if spec["kind"] == "shift":
        offset = rng.randrange(1, 80)
        return old.translate(bytes(min(255, x+offset) for x in range(256)))
    new = bytearray(old)
    for i in rng.sample(range(len(old)), min(len(old), 237)):
        new[i] ^= rng.randrange(1, 256)
    return bytes(new)


def oracle(directory):
    reference = json.loads((directory / "sparse-reference.json").read_bytes())
    size = reference["size"]
    assert size >= 256 << 20
    prefix = size - (64 << 20)
    frames = sequence(size)
    base = blake3.blake3()
    zeros = bytes(16 << 20)
    start = time.monotonic()
    at = 0

    def fill(n):
        while n >= len(zeros):
            base.update(zeros)
            n -= len(zeros)
        if n:
            base.update(zeros[:n])

    tail = bytearray(size-prefix)
    for pos, frame in frames.items():
        if pos < prefix:
            assert pos+FRAME <= prefix
            fill(pos-at)
            base.update(frame)
            at = pos + len(frame)
        else:
            tail[pos-prefix:pos-prefix+FRAME] = frame
    fill(prefix-at)
    source = base.copy().update(tail).hexdigest()
    assert source == reference["before"]["blake3"]
    result = {"size": size, "shared_prefix": prefix, "seed": SEED, "python_blake3": blake3.__version__,
              "source": source, "edits": []}
    for spec in recipe(size):
        a = spec["offset"]-prefix
        b = a+spec["size"]
        assert 0 <= a < b <= len(tail)
        old = bytes(tail[a:b])
        target = changed(old, spec)
        tail[a:b] = target
        updated = base.copy().update(tail).hexdigest()
        tail[a:b] = old
        assert len(old) == len(target) and old != target
        result["edits"].append({**spec, "old_patch": blake3.blake3(old).hexdigest(),
                                "new_patch": blake3.blake3(target).hexdigest(),
                                "differing_bytes": sum(x != y for x, y in zip(old, target)),
                                "target": updated})
    assert result["edits"][0]["target"] == reference["after"]["blake3"]
    result["seconds"] = time.monotonic()-start
    save(directory / "sparse-oracle.json", result)
    print(len(result["edits"]), "complete sparse target digests", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    oracle(parser.parse_args().directory.resolve())
