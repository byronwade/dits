"""Full 1 TB BLAKE3 oracle with a shared prefix for independent local grades."""
import argparse
import json
from pathlib import Path
import time
import blake3

from common import save
from reference import FRAME, FRAMES, REPEAT, SIZE


def edits():
    # Deliberately include a short final index leaf, straddling edits and
    # edits on both sides of an exact 4 MiB boundary.
    for i in range(FRAMES):
        yield {"begin": SIZE - (FRAMES-i)*FRAME, "length": FRAME, "delta": 11+i,
               "layout": "yuv422p", "active": FRAME//2}
    boundary = SIZE // (4 << 20) * (4 << 20)
    for index, shift in enumerate([-1_000_000, -999999, -500_000, -1, 0]):
        yield {"begin": boundary+shift, "length": min(10**6, SIZE-boundary-shift),
               "delta": -(7+index), "layout": "gray8", "active": min(10**6, SIZE-boundary-shift)}


def adjusted(raw, edit):
    pos = edit["begin"] % len(raw)
    width = edit["active"]
    table = bytes(max(0, min(i+edit["delta"], 255)) for i in range(256))
    return raw[pos:pos+width].translate(table)


def oracle(directory):
    raw = (directory / "loop.yuv").read_bytes()
    assert len(raw)*REPEAT == SIZE
    digest = blake3.blake3()
    start = time.monotonic()
    for _ in range(REPEAT-1):
        digest.update(raw)
    base = digest.copy().update(raw).hexdigest()
    assert base == json.loads((directory / "oracle.json").read_bytes())["base"]["blake3"]
    result = {"size": SIZE, "base": base, "python_blake3": blake3.__version__,
              "shared_prefix": SIZE-len(raw), "edits": []}
    for edit in edits():
        at = edit["begin"] - (SIZE - len(raw))
        assert 0 <= at <= len(raw)-edit["length"]
        after = adjusted(raw, edit)
        assert len(after) == edit["active"]
        new = raw[:at] + after + raw[at+len(after):]
        assert len(new) == len(raw)
        result["edits"].append({**edit, "blake3": digest.copy().update(new).hexdigest(),
                                "different_bytes": sum(x != y for x,y in zip(raw[at:], after))})
    result["seconds"] = time.monotonic()-start
    save(directory / "index-reference.json", result)
    print("Validated base and computed", len(result["edits"]), "independent target digests", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    oracle(parser.parse_args().directory)
