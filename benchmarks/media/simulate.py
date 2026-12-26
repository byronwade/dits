"""Black-box cross-media trials through the release CLI and HTTP server.

Every revision starts from an independent copy of the same recorded base.
A second add of the target under a new filename estimates how many new
payload bytes the existing whole-file chunker or structural ingester needs.
No measurement includes the generated originals, which both peers own.
"""
import argparse
from collections import Counter
from functools import partial
import json
import os
from pathlib import Path
import re
import shutil
import sys
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np
import PIL
import trimesh

from common import hardware, increase, run, save
from fixtures import catalog
from network import endpoint, receive


def digest(data):
    return blake3.blake3(data).hexdigest()


def inventory(work):
    folder = work / ".dits/objects"
    result = {}
    for kind in ("manifests", "commits", "chunks", "blobs", "git/objects"):
        for path in (folder / kind).glob("??/*"):
            if path.is_file():
                result[str(path.relative_to(folder))] = path.stat().st_size
    return result


def payload(inc):
    return sum(inc.get(kind, 0) for kind in ("chunks", "blobs", "git"))


def inspect(work, branch, path):
    state = work / ".dits"

    def read(kind, oid):
        data = (state / "objects" / kind / oid[:2] / oid[2:]).read_bytes()
        if kind != "commits":
            assert digest(data) == oid, (kind, oid)
        return data

    oid = (state / "refs/heads" / branch).read_text().strip()
    commit = json.loads(read("commits", oid))
    tree = json.loads(read("manifests", bytes(commit["manifest"]).hex()))
    e = tree["entries"][path]
    label = e["storage"]
    if label == "RecipeV1":
        root = read("chunks", bytes(e["chunks"][0]["hash"]).hex())
        assert root[:8] == b"DITSRCP\x01"
        if root[8] == 1:
            label += "/blocks"
        elif root[8] == 5:
            label += "/residual"
        elif root[8] == 3:
            label += "/assembly"
        elif root[8] == 2:
            name_len = int.from_bytes(root[41:43], "little")
            tag = root[43+name_len+24]
            label += "/" + {0: "patch", 1: "brightness", 2: "tables", 3: "gain", 4: "region", 5: "word-offset", 6: "sites", 7: "samples", 8: "lighting", 9: "strided-lighting"}.get(tag, f"tag-{tag}")
        else:
            label += f"/kind-{root[8]}"
    return label, bytes(e["content_hash"]).hex(), e["size"]


def count_changes(a, b):
    overlap = min(len(a), len(b))
    window = 4 << 20
    mismatch = abs(len(b) - len(a))
    for pos in range(0, overlap, window):
        n = min(window, overlap-pos)
        mismatch += int(np.count_nonzero(np.frombuffer(a, np.uint8, n, pos) != np.frombuffer(b, np.uint8, n, pos)))
    return mismatch


def stamp(work, file):
    return [(p.stat().st_ino, p.stat().st_mtime_ns, digest(p.read_bytes()))
            for p in [work / file, work / ".dits/index", work / ".dits/HEAD"]]


def diagnostics(error, scratch):
    # No machine-specific temporary directories or view capabilities in artifacts.
    if not str(error):
        import traceback
        location = traceback.extract_tb(error.__traceback__)[-1]
        return f"{type(error).__name__} in {Path(location.filename).name}:{location.lineno} ({location.name})"
    return re.sub(r"/[^ ]*/tmp[a-z0-9_-]{8}/", "TEMP/",
                  str(error).replace(str(scratch), "RUN"))[:900]


def trial(row, ctx, group, variant, authored, template, before):
    binary, scratch, meter = ctx
    target = variant.target
    path = group.filename
    sender = scratch / "sender"
    with TemporaryDirectory(dir=scratch) as local:
        tmp = Path(local)
        peer = tmp / "peer"
        shutil.copytree(template, sender)
        try:
            shutil.copytree(template, peer)
            peer_stat = (peer/path).stat()
            assert (peer/path).read_bytes() == group.base
            snapshot = stamp(sender, path)
            row["phase"] = "record"
            if authored:
                branch = "edited"
                extra = tmp / "supplement"
                if variant.payload:
                    extra.write_bytes(variant.payload)
                opts = [str(extra) if arg == "@" else str(arg) for arg in variant.edit_args]
                _, row["record_seconds"] = run([binary, variant.command, path, "-b", branch, *opts], sender)
                assert snapshot == stamp(sender, path)
                row["source_unchanged"] = True
                row["command"] = variant.command
            else:
                branch = "main"
                (sender/path).write_bytes(target)
                _, t_add = run([binary, "add", path], sender)
                _, t_commit = run([binary, "commit", "-m", "revision"], sender)
                row["record_seconds"] = t_add + t_commit
            row["phase"] = "source-verify"
            strategy, result, size = inspect(sender, branch, path)
            row["strategy"] = strategy
            assert result == row["target_blake3"] and size == len(target), (strategy, result, size)
            output, row["cat_seconds"] = run([binary, "cat", path, "-s", branch], sender)
            assert output == target, "recorded source differs"
            del output
            after = inventory(sender)
            new = increase(before, after)
            row["new_objects"] = new
            row["payload_bytes"] = payload(new)
            row["phase"] = "sync"
            stats = receive(binary, peer, meter, branch, "--into", "main")
            row["sync"] = stats
            assert stats["ref_updated"] and stats["head"] == (sender / ".dits/refs/heads" / branch).read_text().strip()
            # Git stores a compressed object on disk and sends the uncompressed text.
            assert stats["bytes"] == new["total"] - new.get("git", 0) + stats["text_bytes"], (stats, new)
            assert increase(before, inventory(peer)) == new, "receiver object sizes differ"
            row["phase"] = "peer-verify"
            assert (peer/path).read_bytes() == target, "mismatched working file"
            assert inspect(peer, "main", path) == (strategy, result, size)
            current = (peer/path).stat()
            same = (peer_stat.st_ino, peer_stat.st_dev) == (current.st_ino, current.st_dev)
            row["same_inode"] = same
            if stats["patched_files"]:
                assert same and stats["patched_files"] == 1
                assert stats["patched_bytes"] == row["different_positions"]
            row["working_file_bytes"] = stats["patched_bytes"] if stats["patched_files"] else len(target)
            row["phase"] = "repeat"
            previous = inventory(peer)
            repeated = receive(binary, peer, meter, branch, "--into", "main", "--max-bytes", "0")
            row["repeat"] = {field: repeated[field] for field in ("seconds", "bytes", "copied", "http_bytes")}
            assert repeated["bytes"] == repeated["copied"] == 0
            assert not repeated["ref_updated"] and previous == inventory(peer)
            assert (peer/path).stat().st_mtime_ns == current.st_mtime_ns
            row["status"] = "pass"
            row.pop("phase")
        finally:
            # Only the disposable copy inside this run's private temp tree.
            shutil.rmtree(sender)


def baseline(binary, scratch, template, before, filename, target):
    with TemporaryDirectory(dir=scratch) as tmp:
        root = Path(tmp) / "baseline"
        shutil.copytree(template, root)
        name = "fresh" + Path(filename).suffix
        (root/name).write_bytes(target)
        run([binary, "add", name], root)
        return payload(increase(before, inventory(root)))


def simulate(args):
    binary = args.binary.resolve()
    folder = args.directory.resolve()
    folder.mkdir(parents=True, exist_ok=False)
    results = folder / "cases.jsonl"
    summary = folder / "summary.json"
    options = {"profile": args.profile, "seed": args.seed, "rounds": args.rounds, "categories": args.categories,
               "formats": args.formats, "gpu": args.gpu, "cases_per_group": args.limit,
               "cases": args.cases, "mode": args.mode}
    if args.profile in ("dc", "dc-tables", "weighted"):
        options["public_camera_inputs"] = args.inputs is not None
    if args.profile == "recorded":
        options["stanford_research"] = args.stanford_research
    report = {"machine": hardware(binary), "options": options,
              "binary_source": args.binary_source,
              "dependencies": {"numpy": np.__version__, "pillow": PIL.__version__, "blake3": blake3.__version__,
                               "trimesh": trimesh.__version__},
              "start_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    started = time.monotonic()
    counts = Counter()
    save(summary, report)
    with TemporaryDirectory() as name, results.open("x", buffering=1) as stream:
        scratch = Path(name)

        def emit(row):
            stream.write(json.dumps(row, separators=(",", ":")) + "\n")
            counts[row["status"]] += 1
            if row["status"] == "failed":
                print("FAILED", row["format"], row.get("case"), row["phase"], row["error"], flush=True)

        with endpoint(binary, scratch) as (url, meter):
            if args.profile == "reverse":
                from reversals import reverse_catalog
                groups = reverse_catalog
            elif args.profile == "intervals":
                from intervals import interval_catalog
                groups = interval_catalog
            elif args.profile == "matrices":
                from matrices import matrix_catalog
                groups = matrix_catalog
            elif args.profile == "residuals":
                from residuals import residual_catalog
                groups = residual_catalog
            elif args.profile == "weighted":
                from weighted_trials import weighted_catalog
                groups = partial(weighted_catalog, inputs=args.inputs.resolve() if args.inputs else None)
            elif args.profile in ("dc", "dc-tables"):
                from prores import dc_catalog
                groups = partial(dc_catalog, inputs=args.inputs.resolve() if args.inputs else None)
            elif args.profile == "framed":
                from framed_cases import framed_catalog
                groups = framed_catalog
            elif args.profile == "recorded":
                from recorded import recorded_catalog
                groups = partial(recorded_catalog, folder=args.inputs.resolve(), stanford=args.stanford_research)
            elif args.profile == "lighting":
                from lighting import lighting_catalog
                groups = lighting_catalog
            else:
                groups = catalog
            for seed in range(args.seed, args.seed+args.rounds):
                for category, fmt, dims, build in groups(args.profile, seed, args.gpu, args.categories):
                    if args.formats and fmt not in args.formats:
                        continue
                    base_row = {"seed": seed, "category": category, "format": fmt, "shape": dims}
                    start = time.monotonic()
                    try:
                        group = build()
                        assert group.fmt == fmt and group.category == category
                        base_row.update(base_bytes=len(group.base), base_blake3=digest(group.base))
                    except Exception as error:
                        emit({**base_row, "status": "failed", "phase": "generate", "error": diagnostics(error, scratch)})
                        continue
                    with TemporaryDirectory(dir=scratch) as subdir:
                        template = Path(subdir)
                        try:
                            run([binary, "init"], template)
                            run([binary, "remote", "add", "origin", url], template)
                            (template/group.filename).write_bytes(group.base)
                            run([binary, "add", group.filename], template)
                            run([binary, "commit", "-m", "base"], template)
                            before = inventory(template)
                            base_row["base_strategy"], recorded, recorded_size = inspect(template, "main", group.filename)
                            assert recorded == digest(group.base) and recorded_size == len(group.base)
                        except Exception as error:
                            emit({**base_row, "status": "failed", "phase": "setup", "error": diagnostics(error, scratch)})
                            continue
                        for case in group.cases[:args.limit]:
                            if args.cases and case.name not in args.cases:
                                continue
                            row = {**base_row, "case": case.name, "target_bytes": len(case.target),
                                   "target_blake3": digest(case.target),
                                   "different_positions": count_changes(group.base, case.target)}
                            if case.metrics:
                                row["quality"] = case.metrics
                            if group.base == case.target:
                                emit({**row, "status": "unchanged"})
                                continue
                            try:
                                row["baseline_payload_bytes"] = baseline(
                                    binary, scratch, template, before, group.filename, case.target)
                            except Exception as error:
                                emit({**row, "status": "failed", "phase": "baseline", "error": diagnostics(error, scratch)})
                                continue
                            for authored in ([False, True] if case.edit_args else [False]):
                                if (authored and args.mode == "add") or (not authored and args.mode == "authored"):
                                    continue
                                current = {**row, "mode": "authored" if authored else "add", "phase": "prepare"}
                                try:
                                    trial(current, (binary, scratch, meter), group, case, authored, template, before)
                                except Exception as error:
                                    current.update(status="failed", error=diagnostics(error, scratch))
                                emit(current)
                    report.update(counts=dict(counts), elapsed_seconds=round(time.monotonic()-started, 3))
                    save(summary, report)
                    print(seed, fmt, round(time.monotonic()-start, 2), "s", dict(counts), flush=True)
                    del group
    report.update(counts=dict(counts), elapsed_seconds=round(time.monotonic()-started, 3),
                  complete=True, cases_blake3=digest(results.read_bytes()))
    save(summary, report)
    return 1 if counts["failed"] or not counts["pass"] else 0


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions for correctness checks.")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path, help="new directory for JSON results only")
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--binary-source", help="Git commit of the tested binary when different from the harness")
    parser.add_argument("--profile", choices=["smoke", "matrix", "hd", "uhd", "matrices", "residuals", "lighting", "recorded", "framed", "dc", "dc-tables", "weighted", "intervals", "reverse"], default="smoke")
    parser.add_argument("--categories", nargs="+", default=["video", "photo", "audio", "3d", "opaque"])
    parser.add_argument("--inputs", type=Path, help="verified public input directory for recorded, dc or weighted")
    parser.add_argument("--stanford-research", action="store_true", help="include Stanford Bunny in noncommercial research")
    parser.add_argument("--formats", nargs="+")
    parser.add_argument("--cases", nargs="+", help="only these exact case names")
    parser.add_argument("--mode", choices=["all", "add", "authored"], default="all")
    parser.add_argument("--gpu", action="append", type=int, default=[], help="add NVENC trials for a local GPU index")
    parser.add_argument("--seed", type=int, default=7302)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--limit", type=int, help="maximum number of variants per group")
    args = parser.parse_args()
    if args.profile in ("recorded", "dc-tables") and (args.inputs is None or args.rounds != 1):
        parser.error("This profile requires --inputs and one round per input")
    if args.profile in ("dc", "dc-tables", "weighted") and args.rounds != 1:
        parser.error("This profile uses one round per input")
    if args.rounds < 1 or (args.limit is not None and args.limit < 1):
        parser.error("rounds and limit must be positive")
    os.environ.setdefault("RAYON_NUM_THREADS", "2")
    sys.exit(simulate(args))
