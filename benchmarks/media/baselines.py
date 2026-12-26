"""Matched, byte-exact reference encoders for the media matrix.

No Dits code or model is used by any baseline. Join these results only on
both complete BLAKE3 IDs, and compare the same byte metric (see README).
The paths, timestamps and metadata of Git's two snapshots are fixed.
"""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np

from common import hardware, save
from fixtures import catalog

COMMAND_TIMEOUT = 180


def execute(cwd, *cmd, stdin=None):
    env = dict(os.environ, LC_ALL="C", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_AUTHOR_NAME="Dits", GIT_AUTHOR_EMAIL="bench@example.invalid",
               GIT_COMMITTER_NAME="Dits", GIT_COMMITTER_EMAIL="bench@example.invalid",
               GIT_AUTHOR_DATE="2020-01-01T00:00:00Z", GIT_COMMITTER_DATE="2020-01-01T00:00:00Z")
    proc = subprocess.run(cmd, cwd=cwd, input=stdin, env=env, capture_output=True, timeout=COMMAND_TIMEOUT)
    if proc.returncode:
        raise RuntimeError(f"{cmd[0]} exited {proc.returncode}, {proc.stderr[:256].decode(errors='replace')}")
    return proc.stdout


def git_pack(folder, old, new):
    def git(store, *argv, stdin=None):
        return execute(folder, "git", "-C", store, *argv, stdin=stdin)

    def commit(data, parent=None):
        blob = git("send", "hash-object", "-w", "--stdin", stdin=data).strip()
        line = b"100644 blob " + blob + b"\tasset.bin\n"
        tree = git("send", "mktree", stdin=line).strip()
        ancestry = [] if parent is None else ["-p", parent]
        rev = git("send", "commit-tree", tree, *ancestry, "-m", "revision").strip()
        return rev, blob

    def pack(revs, thin=False):
        extra = ["--thin", "--delta-base-offset"] if thin else []
        data = git("send", "pack-objects", "--stdout", "--revs", "--threads=1", *extra, stdin=revs)
        fix = ["--fix-thin"] if thin else []
        pack_id = git("receive", "index-pack", "--stdin", *fix, stdin=data).split()[-1].decode()
        return len(data), pack_id

    for name in ("send", "receive"):
        execute(folder, "git", "init", "-q", "--bare", name)
    base, _ = commit(old)
    pack(base + b"\n")
    current, blob = commit(new, base)
    count, pack_id = pack(current + b"\n^" + base + b"\n", True)
    lines = git("receive", "verify-pack", "-v", "objects/pack/pack-"+pack_id+".idx")
    record = next(row.split() for row in lines.splitlines() if row.startswith(blob+b" "))
    assert record[1] == b"blob"
    assert git("receive", "cat-file", "blob", current+b":asset.bin") == new
    return {"payload": int(record[3]), "pack_bytes": count, "delta": len(record) >= 7}


def rsync(folder, old, new):
    (folder/"sink").write_bytes(old)
    stats = execute(folder, "rsync", "--ignore-times", "--no-whole-file", "--stats",
                    "--no-human-readable", "new", "sink").decode()
    assert (folder/"sink").read_bytes() == new

    def field(name):
        return int(re.search(name+r": ([0-9]+)", stats)[1])

    return {"literal":field("Literal data"), "matched":field("Matched data"),
            "forward":field("Total bytes sent"), "reverse":field("Total bytes received")}


def patch(folder, method, old, new):
    code = method+".patch"
    out = method+".out"
    cost = {}
    if method == "rdiff":
        execute(folder, "rdiff", "signature", "old", "signature")
        cost["signature_bytes"] = (folder/"signature").stat().st_size
        execute(folder, "rdiff", "delta", "signature", "new", code)
        execute(folder, "rdiff", "patch", "old", code, out)
    elif method == "xdelta3":
        execute(folder, "xdelta3", "-D", "-e", "-s", "old", "new", code)
        execute(folder, "xdelta3", "-R", "-d", "-s", "old", code, out)
    elif method == "bsdiff":
        execute(folder, "bsdiff", "old", "new", code)
        execute(folder, "bspatch", "old", out, code)
    elif method in ("zstd", "zstd-patch"):
        flags = [] if method == "zstd" else ["--patch-from=old"]
        execute(folder, "zstd", "-q", "-3", *flags, "new", "-o", code)
        execute(folder, "zstd", "-q", "-d", *flags, code, "-o", out)
    elif method == "zstd-residual":
        # Fully defined bytewise predictive comparator. Predict zero past EOF,
        # subtract modulo 256 and compress. Length is in the zstd frame.
        base = np.zeros(len(new), dtype=np.uint8)
        n = min(len(old),len(new))
        base[:n] = np.frombuffer(old,np.uint8,n)
        diff = np.frombuffer(new,np.uint8)-base
        (folder/"diff").write_bytes(diff.tobytes())
        execute(folder, "zstd", "-q", "-3", "diff", "-o", code)
        tmp = execute(folder, "zstd", "-q", "-dc", code)
        (folder/out).write_bytes((np.frombuffer(tmp,np.uint8)+base).tobytes())
    else:
        raise ValueError(method)
    assert (folder/out).read_bytes() == new, method
    return {"payload": (folder/code).stat().st_size, **cost}


def bench(folder, old, new, methods, cap):
    (folder/"old").write_bytes(old)
    (folder/"new").write_bytes(new)
    answers = {}
    for method in methods:
        if method == "bsdiff" and max(len(old),len(new)) > cap:
            answers[method] = {"status":"size-limit"}
            continue
        start = time.monotonic()
        try:
            if method == "git":
                row = git_pack(folder, old, new)
            elif method == "rsync":
                row = rsync(folder, old, new)
            else:
                row = patch(folder, method, old, new)
            row.update(status="pass")
        except Exception as e:
            row = {"status":"failed", "error":f"{type(e).__name__} {e}"[:512]}
        answers[method] = {**row, "seconds":round(time.monotonic()-start,6)}
    return answers


METHODS = ["git", "rsync", "rdiff", "xdelta3", "bsdiff", "zstd", "zstd-patch", "zstd-residual"]


def main(args):
    folder = args.directory.resolve()
    folder.mkdir(parents=True)
    binaries = {}
    for name in ["git", "rsync", "xdelta3", "rdiff", "bsdiff", "bspatch", "zstd"]:
        path = Path(shutil.which(name))
        cmd = "-V" if name in ("xdelta3", "rdiff") else "--version"
        version = subprocess.run([name,cmd], capture_output=True)
        lines = (version.stdout+version.stderr).decode().splitlines()
        binaries[name] = {"sha256":hashlib.sha256(path.read_bytes()).hexdigest(),
                          "version":lines[0] if lines else None}
    result = {"machine": hardware(Path(shutil.which("git"))), "tools":binaries, "profile":args.profile,
              "bsdiff_size_limit":args.limit, "seed":args.seed, "rounds":args.rounds,
              "blake3":blake3.__version__, "numpy":np.__version__, "methods":METHODS}
    # The machine record describes the environment. Dits is never invoked.
    for key in ("binary_sha256","cli"):
        del result["machine"][key]
    total = Counter()
    count = 0
    with (folder/"baselines.jsonl").open("x") as stream:
        for seed in range(args.seed,args.seed+args.rounds):
            for category, fmt, shape, make in catalog(args.profile, seed, [], ["video","photo","audio","3d","opaque"]):
                if args.formats and fmt not in args.formats:
                    continue
                group = make()
                base = blake3.blake3(group.base).hexdigest()
                for case in group.cases:
                    if group.base == case.target:
                        continue
                    with TemporaryDirectory(dir=folder) as work:
                        trial = bench(Path(work),group.base,case.target,METHODS,args.limit)
                    for label, data in trial.items():
                        total[data["status"]] += 1
                        if data["status"] == "failed":
                            print(seed,fmt,case.name,label,data["error"],flush=True)
                    row = {"seed":seed,"category":category,"format":fmt,"shape":shape,"case":case.name,
                           "base_bytes":len(group.base),"base_blake3":base,"target_bytes":len(case.target),
                           "target_blake3":blake3.blake3(case.target).hexdigest(),"results":trial}
                    print(json.dumps(row,separators=(",",":")),file=stream,flush=True)
                    count += 1
                result.update(counts=dict(total),pairs=count)
                save(folder/"summary.json",result)
                print(seed,fmt,count,dict(total),flush=True)
    raise SystemExit(int(bool(total["failed"])))


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--profile", choices=["matrix","smoke","hd","uhd"], default="matrix")
    parser.add_argument("--seed", type=int, default=7302)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--limit", type=int, default=2<<20)
    parser.add_argument("--formats", nargs="+")
    main(parser.parse_args())
