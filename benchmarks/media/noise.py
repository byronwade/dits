"""Controlled conditional-entropy study. Every measured representation is decoded.

Known experiment for a uniform choice among C(n,k) * 2^k alternatives:
a brightness shift of +17 without clipping, then k distinct positions
chosen uniformly and independently signed unit perturbations. The conditional
entropy assumes the decoder knows n,k and the shift. It is an ensemble value,
not a lower bound on the description of a particular realization.
"""
import argparse
from collections import Counter
import json
import math
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time
import zlib

import blake3
import numpy as np

from common import hardware, increase, run, save, short
from simulate import digest, inspect, inventory, payload


def entropy(n, k):
    if not k:
        return 0.
    value = math.lgamma(n+1)-math.lgamma(k+1)-math.lgamma(n-k+1)
    return (k+value/math.log(2))/8


def dataset(n, seed):
    # All base values and all graded values are strictly interior.
    buf = np.random.default_rng(seed).integers(10, 215, size=n, dtype=np.uint8)
    return buf


def variants(buf, seed):
    n = len(buf)
    for divisor in (0, 4096, 512, 64, 16, 4, 2, 1):
        rng = np.random.default_rng([seed, n, divisor])
        k = n//divisor if divisor else 0
        x = buf+17
        if k:
            signs = rng.choice(np.array([1, 255], np.uint8), size=k)
            if k == n:
                x += signs
            else:
                where = rng.choice(n, size=k, replace=False)
                x[where] += signs
                del where
            del signs
        yield "uniform-subset", k, entropy(n, k), x
    # Same number of nonzero perturbations, very different spatial structure.
    k = n//4
    x = buf+17
    x[::4] += 1
    yield "one-channel", k, None, x
    x = buf+17
    x[n//4:n//4+k] -= 1
    yield "one-region", k, None, x
    rng = np.random.default_rng([seed, n, 513])
    yield "unrelated", None, float(n), rng.integers(0, 256, size=n, dtype=np.uint8)


def compare(base, new):
    delta = (new-base).tobytes()
    z = zlib.compress(delta, 6)
    decoded = zlib.decompress(z)
    assert decoded == delta and np.array_equal(base+np.frombuffer(decoded, np.uint8), new)
    result = {"deflate_delta":len(z)}
    for kind, plain in (("zstd_delta",delta), ("zstd_full",new.tobytes())):
        encoded = subprocess.run(["zstd", "-q", "-3", "-c", "-T1"], input=plain, capture_output=True,
                                 check=True, timeout=180).stdout
        decoded = subprocess.run(["zstd", "-qd", "-c"], input=encoded, capture_output=True,
                                 check=True, timeout=180).stdout
        assert decoded == plain
        result[kind] = len(encoded)
    return result


def trial(binary, work, template, original, row, name, base, target):
    if row["signed_errors"] is not None:
        delta = target-base
        assert np.count_nonzero(delta != 17) == row["signed_errors"]
        assert delta.min() >= 16 and delta.max() <= 18
        del delta
    row["comparators"] = compare(base, target)
    with TemporaryDirectory(dir=work) as tmp:
        sender = Path(tmp) / "sender"
        shutil.copytree(template, sender)
        new = target.tobytes()
        row["target_blake3"] = digest(new)
        (sender/name).write_bytes(new)
        _, t1 = run([binary, "add", name], sender)
        _, t2 = run([binary, "commit", "-m", "noise test"], sender)
        row["record_seconds"] = t1+t2
        label, h, size = inspect(sender, "main", name)
        row["strategy"] = label
        assert (h, size) == (row["target_blake3"], len(target))
        stored = increase(original, inventory(sender))
        row["objects"] = stored
        row["payload"] = payload(stored)
        out, row["replay_seconds"] = run([binary, "cat", name], sender)
        assert out == new
        for offset in (0, len(new)//2-1, len(new)-33):
            part, _ = run([binary, "cat", name, "--offset", str(offset), "--length", "33"], sender)
            assert part == new[offset:offset+33]


def experiment(args):
    binary = args.binary.resolve()
    folder = args.directory.resolve()
    folder.mkdir(parents=True, exist_ok=False)
    results, summary = folder/"noise.jsonl", folder/"summary.json"
    info = {"machine":hardware(binary), "binary_source":args.binary_source,
            "seed":args.seed, "rounds":args.rounds, "powers":args.powers,
            "numpy":np.__version__, "blake3":blake3.__version__,
            "zlib":zlib.ZLIB_RUNTIME_VERSION, "zstd":short("zstd","--version")}
    counts = Counter()
    start = time.monotonic()
    name = "light.gray"
    with results.open("x") as f:
        for power in args.powers:
            n = 1 << power
            for seed in range(args.seed,args.seed+args.rounds):
                with TemporaryDirectory(dir=folder) as tmp:
                    root = Path(tmp)
                    template = root/"master"
                    template.mkdir()
                    base = dataset(n, seed)
                    base_id = digest(base)
                    (template/name).write_bytes(base.tobytes())
                    run([binary, "init"], template)
                    run([binary, "add", name], template)
                    run([binary, "commit", "-m", "base"], template)
                    before = inventory(template)
                    for kind,k,entropy_bytes,target in variants(base, seed):
                        row = dict(seed=seed, n=n, base_blake3=base_id, model=kind, signed_errors=k,
                                   ensemble_entropy_bytes=entropy_bytes)
                        try:
                            trial(binary, root, template, before, row, name, base, target)
                            row["status"] = "pass"
                        except Exception as error:
                            row.update(status="failed",error=str(error).replace(str(root),"$RUN")[:1024])
                        counts[row["status"]] += 1
                        print(json.dumps(row, sort_keys=True), file=f, flush=True)
                        print(seed,n,kind,k,row.get("payload"),row["status"],row.get("error","")[:180],flush=True)
                    save(summary,{**info,"counts":dict(counts),"complete":False})
    save(summary,{**info,"counts":dict(counts),"elapsed_seconds":time.monotonic()-start,
                  "complete":True,"rows_blake3":digest(results.read_bytes())})
    return int(counts["failed"] != 0)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory",type=Path)
    parser.add_argument("--binary",required=True,type=Path)
    parser.add_argument("--binary-source")
    parser.add_argument("--powers",type=int,nargs="+",default=[12,16,20,22,24])
    parser.add_argument("--seed",type=int,default=9128)
    parser.add_argument("--rounds",type=int,default=3)
    args = parser.parse_args()
    if any(n<12 or n>26 for n in args.powers) or args.rounds<1:
        parser.error("expected powers 12..26 and positive rounds")
    raise SystemExit(experiment(args))
