"""Re-run incomplete comparisons with a larger per-command time limit.

The first observation stays in the original JSONL. Refuse different input
pairs or changed tools. A later success is evidence, not an erased timeout.
"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
from tempfile import TemporaryDirectory

import blake3

import baselines
from common import hardware, save
from fixtures import catalog


def retry(folder, output, timeout):
    if output.exists():
        raise FileExistsError(output)
    meta = json.loads((folder/"summary.json").read_bytes())
    jobs = {}
    for row in map(json.loads, (folder/"baselines.jsonl").read_text().splitlines()):
        bad = [k for k, v in row["results"].items() if v["status"] == "failed"]
        if bad:
            jobs.setdefault((row["seed"], row["category"], row["format"]), {})[row["case"]] = row, bad
    machine = hardware(Path(shutil.which("git")))
    for field in ["binary_sha256", "cli"]:
        del machine[field]
    result = {"machine": machine, "compared_to": meta["machine"]["source"], "timeout": timeout,
              "tools": {}, "attempts": [], "complete": False}
    baselines.COMMAND_TIMEOUT = timeout
    for (seed, category, fmt), cases in jobs.items():
        make, = [func for _, label, _, func in catalog(meta["profile"], seed, [], [category])
                 if label == fmt]
        group = make()
        base = blake3.blake3(group.base).hexdigest()
        for case in group.cases:
            if case.name not in cases:
                continue
            row, methods = cases.pop(case.name)
            assert row["base_blake3"] == base
            assert row["target_blake3"] == blake3.blake3(case.target).hexdigest()
            for method in methods:
                for tool in (["bsdiff", "bspatch"] if method == "bsdiff" else [method.split("-")[0]]):
                    fingerprint = hashlib.sha256(Path(shutil.which(tool)).read_bytes()).hexdigest()
                    assert fingerprint == meta["tools"][tool]["sha256"], tool
                    result["tools"][tool] = meta["tools"][tool]
            with TemporaryDirectory() as work:
                print(seed, fmt, case.name, methods, flush=True)
                trial = baselines.bench(Path(work), group.base, case.target, methods, meta["bsdiff_size_limit"])
            result["attempts"].append({**row, "original": {m: row["results"][m] for m in methods},
                                       "results": trial})
            print(trial, flush=True)
            save(output, result)
        assert not cases
    result["complete"] = True
    save(output, result)
    return all(v["status"] == "pass" for a in result["attempts"] for v in a["results"].values())


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--timeout", type=int, default=1800)
    args = parser.parse_args()
    raise SystemExit(int(not retry(args.directory, args.output, args.timeout)))
