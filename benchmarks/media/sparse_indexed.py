"""Real 1 TB sparse working file. Prime a local index once, then discover,
verify, undo and redo 64 external edits. Use sparse_reference.py for IDs.
This measures application writes to the media, not storage device traffic.
"""
import argparse
import json
import os
from pathlib import Path
import re
import statistics

import blake3

from common import hardware, increase, objects, run, save
from sparse import sequence
from sparse_reference import changed

MEDIA = "sparse.gray"


def prime(directory, binary, source_commit):
    sender = directory / "working"
    peer = directory / "indexed"
    peer.mkdir()
    info = json.loads((directory / "sparse.json").read_text())
    oracle = json.loads((directory / "sparse-reference.json").read_text())
    assert info["source_blake3"] == oracle["before"]["blake3"]
    result = {"machine": hardware(binary), "size": info["size"], "sender": info["machine"],
              "binary_source": source_commit}
    try:
        run([binary, "init"], peer)
        run([binary, "remote", "add", "origin", sender], peer)
        print("Receiving the original block map and priming a fresh index", flush=True)
        output, seconds = run([binary, "sync", "origin", "master-copy", "--into", "base",
                               "--build-index", "--json"], peer)
        result.update(sync=json.loads(output), seconds=seconds)
        assert result["sync"]["verified_file_bytes"] == info["size"]
        index = peer / ".dits/verification-v1" / info["source_blake3"]
        assert result["sync"]["built_index_bytes"] == index.stat().st_size
        assert not (peer / MEDIA).exists()
        result.update(status="pass", source_blake3=info["source_blake3"])
        print("Prepared local index in", seconds, "seconds", flush=True)
    except Exception as error:
        result.update(status="failed", error=str(error))
        raise
    finally:
        save(directory / "sparse-prime.json", result)


def trial(directory, binary):
    result = {"machine": hardware(binary), "cases": []}
    peer = directory / "indexed"
    path = peer / MEDIA
    report = directory / "sparse-indexed.json"
    prepared = json.loads((directory / "sparse-prime.json").read_text())
    oracle = json.loads((directory / "sparse-oracle.json").read_text())
    assert prepared["status"] == "pass" and oracle["source"] == prepared["source_blake3"]
    assert len(oracle["edits"]) == 64
    size = oracle["size"]
    result.update(prime=prepared, oracle=oracle)
    frames = sequence(size)

    def restore(before, after):
        output, duration = run([binary, "restore", MEDIA, "--in-place", "--basis", before,
                                "--source", after], peer)
        count = int(re.search(rb"(\d+) bytes written to media", output)[1])
        return {"seconds": duration, "media_bytes_written": count}

    try:
        with path.open("x+b", buffering=0) as working:
            working.truncate(size)
            for offset, data in frames.items():
                assert os.pwrite(working.fileno(), data, offset) == len(data)
            os.fsync(working.fileno())
            stat = path.stat()
            result["initial_allocation"] = stat.st_blocks*512
            assert stat.st_size == size and result["initial_allocation"] < 16 << 20

            def check(pos, want):
                now = path.stat()
                assert (now.st_dev, now.st_ino, now.st_size) == (stat.st_dev, stat.st_ino, size)
                assert os.pread(working.fileno(), len(want), pos) == want

            for i, spec in enumerate(oracle["edits"]):
                row = {"index": i}
                result["cases"].append(row)
                branch = f"edit-{i}"
                pos, n = spec["offset"], spec["size"]
                old = os.pread(working.fileno(), n, pos)
                assert blake3.blake3(old).hexdigest() == spec["old_patch"]
                data = changed(old, spec)
                assert blake3.blake3(data).hexdigest() == spec["new_patch"]
                assert os.pwrite(working.fileno(), data, pos) == n
                os.fsync(working.fileno())
                before = objects(peer)
                output, duration = run([binary, "edit", MEDIA, "--from", "base", "--indexed",
                                        "--scan", "-b", branch], peer)
                check(pos, data)
                row.update(scan_and_record_seconds=duration, new_objects=increase(before, objects(peer)))
                row["recipe_bytes"] = int(re.search(rb"(\d+) recipe bytes", output)[1])
                row["compared_bytes"] = int(re.search(rb"Compared (\d+) bytes", output)[1])
                row["target"] = re.search(rb"verified BLAKE3 ([a-f0-9]{64})", output)[1].decode()
                assert row["target"] == spec["target"]
                for stage, start, end, expected in [("undo", branch, "base", old),
                                                    ("redo", "base", branch, data),
                                                    ("reset", branch, "base", old)]:
                    row[stage] = restore(start, end)
                    check(pos, expected)
                    assert row[stage]["media_bytes_written"] == spec["differing_bytes"]
                row.update(status="pass", retained_inode=True, allocation=path.stat().st_blocks*512)
                print(i, spec["kind"], duration, "s", row["recipe_bytes"], "recipe bytes",
                      spec["differing_bytes"], "written/restore", flush=True)
                save(report, result)
            for offset, value in frames.items():
                check(offset, value)
        result["medians"] = {"scan_and_record_seconds": statistics.median(
            row["scan_and_record_seconds"] for row in result["cases"]),
            "restore_seconds": statistics.median(row[key]["seconds"] for row in result["cases"]
                                                  for key in ["undo", "redo", "reset"])}
        result["status"] = "pass"
    except Exception as error:
        result.update(status="failed", error=str(error))
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("operation", choices=["prime", "trial"])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--binary-source", help="Git commit of priming binary if separate from the harness")
    args = parser.parse_args()
    if args.operation == "prime":
        prime(args.directory.resolve(), args.binary.resolve(), args.binary_source)
    else:
        trial(args.directory.resolve(), args.binary.resolve())
