"""Use the release CLI on a real 32 MB film loop, virtually repeated to 1 TB.

Run reference.py FIRST, in the same scratch directory. No 1 TB output is
materialized. Dits computes a full logical digest twice per new version.
"""
import argparse
import json
from pathlib import Path
import random
import re
import shutil
import statistics
import sys

import blake3
from common import ROOT, hardware, increase, objects, run, save
from reference import FRAME, REPEAT, SIZE, BRIGHTNESS


def trial(directory, binary):
    work = directory / "sender"
    work.mkdir()
    result = {"machine": hardware(binary), "workload": "looped raw YUV422p", "edits": []}
    report = directory / "terabyte.json"

    def dits(*args):
        return run([binary, *map(str, args)], work)

    def fingerprint():
        stat = path.stat()
        return (stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns,
                blake3.blake3(path.read_bytes()).hexdigest(),
                (work / ".dits/index").read_bytes(), (work / ".dits/HEAD").read_bytes())

    try:
        path = work / "loop.yuv"
        shutil.copyfile(directory / path.name, path)
        raw = path.read_bytes()
        assert len(raw) * REPEAT == SIZE
        dits("init")
        result["add_seconds"] = dits("add", path.name)[1]
        result["commit_seconds"] = dits("commit", "-m", "source")[1]
        contents = objects(work)
        result["source_objects_bytes"] = increase({}, contents)
        state = fingerprint()
        save(report, result)
        for branch, args in [
            ("movie", ["--repeat", REPEAT]),
            ("grade", ["--from", "movie", "--brightness", BRIGHTNESS, "--layout",
                       "yuv422p", "--width", 1000, "--height", 1000]),
        ]:
            print(f"Creating {branch}, streaming two full digest passes", flush=True)
            text, duration = dits("edit", path.name, "-b", branch, *args)
            print(text.decode(), flush=True)
            match = re.search(rb"(\d+) logical bytes, (\d+) recipe bytes, verified BLAKE3 ([a-f0-9]{64})", text)
            assert match and int(match[1]) == SIZE, text
            new = objects(work)
            row = {"branch": branch, "seconds": duration, "logical_bytes": SIZE,
                   "recipe_bytes": int(match[2]), "blake3": match[3].decode(),
                   "new_object_bytes": increase(contents, new),
                   "master_index_and_head_unchanged": state == fingerprint()}
            result["edits"].append(row)
            save(report, result)
            assert row["master_index_and_head_unchanged"]
            contents = new

        oracle = json.loads((directory / "oracle.json").read_text())
        result["oracle"] = oracle
        for record, key in zip(result["edits"], ["base", "grade"]):
            record["independent_match"] = record["blake3"] == oracle[key]["blake3"]
            assert record["independent_match"], record
        result["verified_logical_bytes_in_dits"] = 4 * SIZE
        rng = random.Random(942441)
        offsets = [0, 1, FRAME // 2 - 1, FRAME - 1, len(raw) - 1, SIZE - 4096, SIZE - 1, SIZE]
        offsets.extend(rng.randrange(SIZE) for _ in range(248))
        reads = []
        for index, start in enumerate(offsets):
            n = min(SIZE - start, 4096)
            output, elapsed = dits("cat", path.name, "-s", "grade", "--offset", start, "--length", n)
            expected = bytes(min(255, raw[i % len(raw)] + (BRIGHTNESS if i % FRAME < FRAME // 2 else 0))
                             for i in range(start, start + n))
            assert output == expected, (index, start)
            reads.append(elapsed)
        result["ranges"] = {"seed": 942441, "passed": len(reads), "size": "4096 or through EOF",
                            "median_seconds_including_cli": statistics.median(reads),
                            "raw_seconds": reads}
        result["status"] = "pass"
    except Exception as error:
        result["status"] = "failed"
        result["error"] = str(error)
        raise
    finally:
        save(report, result)
    print(report, flush=True)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("This experiment requires Python assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/dits")
    flags = parser.parse_args()
    trial(flags.directory.resolve(), flags.binary.resolve())
