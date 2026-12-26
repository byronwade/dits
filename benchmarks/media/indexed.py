"""Time local edits on the 1 TB source, including CLI and branch publication.

Use after terabyte.py and index_reference.py. The initial construction cost,
local-only cache, immutable objects and ordinary replay are separate metrics.
"""
import argparse
import json
from pathlib import Path
import re
import shutil
import statistics
import blake3

from common import hardware, increase, objects, run, save
from index_reference import adjusted
from reference import SIZE

WIDTH = 4 << 20


def bench(directory, binary):
    work = directory / "indexed"
    shutil.copytree(directory / "sender", work)
    assert json.loads((directory / "terabyte.json").read_bytes())["status"] == "pass"
    result = {"machine": hardware(binary), "size": SIZE, "edits": []}
    report = directory / "indexed.json"

    def dits(*argv):
        return run([binary, *map(str, argv)], work)

    try:
        raw = (work / "loop.yuv").read_bytes()
        state = {p: ((work / p).stat().st_ino, (work / p).stat().st_mtime_ns,
                     blake3.blake3((work / p).read_bytes()).hexdigest())
                 for p in ["loop.yuv", ".dits/index", ".dits/HEAD"]}
        print("Computing a full local verification index", flush=True)
        output, elapsed = dits("cat", "loop.yuv", "-s", "movie", "--verify-only", "--build-index")
        digest, length = output.decode().split()
        assert int(length) == SIZE
        cache = work / ".dits" / "verification-v1"
        stored = (cache / digest).stat().st_size
        assert stored == 16 + 64 * ((SIZE-1) // WIDTH)
        result["build"] = {"seconds": elapsed, "blake3": digest, "index_bytes": stored}
        save(report, result)
        oracle = json.loads((directory / "index-reference.json").read_bytes())
        assert digest == oracle["base"]
        result["oracle"] = oracle
        prev = objects(work)
        for i, edit in enumerate(oracle["edits"]):
            branch = f"local-{i}"
            begin, length = edit["begin"], edit["length"]
            args = ["edit", "loop.yuv", "--indexed", "--from", "movie", "-b", branch,
                    "--brightness", edit["delta"], "--layout", edit["layout"],
                    "--within", f"{begin}:{length}"]
            if edit["layout"] == "yuv422p":
                args.extend(["--width", 1000, "--height", 1000])
            output, elapsed = dits(*args)
            text = output.decode()
            count = int(re.search(r"Authenticated (\d+) affected", text)[1])
            assert count == (begin+length-1)//WIDTH - begin//WIDTH + 1
            digest = re.search(r"verified BLAKE3 ([0-9a-f]{64})", text)[1]
            assert digest == edit["blake3"], (i, digest, edit)
            cache_bytes = (cache / digest).stat().st_size
            current = objects(work)
            start = begin-7
            end = min(SIZE, begin+length+9)
            actual, _ = dits("cat", "loop.yuv", "-s", branch, "--offset", start, "--length", end-start)
            expected = bytearray((raw*2)[start % len(raw):start % len(raw) + end-start])
            expected[7:7+edit["active"]] = adjusted(raw, edit)
            assert actual == expected
            row = {"index": i, "branch": branch, "blake3": digest, "elapsed_seconds": elapsed,
                   "affected_blocks": count, "new_object_bytes": increase(prev, current),
                   "checked_bytes_per_pass": min(SIZE, ((begin+length-1)//WIDTH+1)*WIDTH)-begin//WIDTH*WIDTH,
                   "cache_bytes": cache_bytes, "independent_match": True}
            print(branch, elapsed, "s", count, "blocks", flush=True)
            result["edits"].append(row)
            save(report, result)
            prev = current
        result["median_seconds"] = statistics.median(r["elapsed_seconds"] for r in result["edits"])
        # A regular, independent full replay with no verification index.
        print("Full 1 TB replay for the final indexed revision", flush=True)
        output, elapsed = dits("cat", "loop.yuv", "-s", branch, "--verify-only")
        assert output.decode().split() == [digest, str(SIZE)]
        result["final_full_replay"] = {"branch": branch, "blake3": digest, "seconds": elapsed}
        assert all(((work / p).stat().st_ino, (work / p).stat().st_mtime_ns,
                    blake3.blake3((work / p).read_bytes()).hexdigest()) == state[p] for p in state)
        result["master_index_and_head_unchanged"] = True
        result["status"] = "pass"
    except Exception as exception:
        result.update(status="failed", error=str(exception))
        raise
    finally:
        save(report, result)
    print(report, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    bench(args.directory.resolve(), args.binary.resolve())
