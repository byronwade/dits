"""Start with two independent object stores, prime the receiver by HTTP, and
measure local updates to the same 1 TB movie from indexed.py. No index or
verification proof is copied or sent by the sender. Both clocks include CLI
startup. A dry run is a separate request and not necessary for actual use.
"""
import argparse
import json
from pathlib import Path
import shutil
import statistics

from common import hardware, increase, objects, run, save
from network import endpoint, receive
from index_reference import adjusted
from reference import SIZE


def trial(directory, binary):
    origin = directory / "indexed"
    upstream = json.loads((directory / "indexed.json").read_text())
    oracle = upstream["oracle"]
    assert len(upstream["edits"]) == len(oracle["edits"]) == 21
    folder = directory / "indexed-http"
    folder.mkdir()
    peer = folder / "receiver"
    peer.mkdir()
    # Snapshot the old sender including all edit branches. Deliberately
    # exclude every local verification cache from the serving process.
    shutil.copytree(origin, folder / "sender", ignore=shutil.ignore_patterns("verification-v1"))
    result = {"machine": hardware(binary), "source": upstream["machine"], "size": SIZE, "edits": []}
    report = directory / "indexed-http.json"
    try:
        raw = (origin / "loop.yuv").read_bytes()
        run([binary, "init"], peer)
        with endpoint(binary, folder) as (url, meter):
            run([binary, "remote", "add", "origin", url], peer)
            old = objects(peer)
            print("Receiving the base and building an independent index", flush=True)
            first = receive(binary, peer, meter, "movie", "--into", "base", "--build-index")
            result["initial"] = first
            save(report, result)
            assert first["bytes"] == increase(old, objects(peer))["total"]
            assert first["verified_file_bytes"] == SIZE + len(raw)
            assert first["built_index_bytes"] == upstream["build"]["index_bytes"]
            cache = peer / ".dits" / "verification-v1"
            assert (cache / oracle["base"]).stat().st_size == first["built_index_bytes"]
            assert not (peer / "loop.yuv").exists()
            for row in upstream["edits"]:
                i, branch = row["index"], row["branch"]
                edit = oracle["edits"][i]
                dest = f"review-{i}"
                run([binary, "branch", dest, "base"], peer)
                flags = ["--into", dest, "--indexed"]
                old = objects(peer)
                plan = receive(binary, peer, meter, branch, *flags, "--dry-run")
                assert old == objects(peer)
                update = receive(binary, peer, meter, branch, *flags, "--max-bytes", str(plan["bytes"]))
                repeat = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
                check = {"index": i, "plan": plan, "transfer": update, "repeat": repeat}
                result["edits"].append(check)
                save(report, result)
                assert update["trusted_base"] == first["head"]
                assert update["bytes"] == plan["bytes"] == row["new_object_bytes"]["total"]
                assert increase(old, objects(peer)) == row["new_object_bytes"]
                assert update["copied"] == 3 and update["ref_updated"]
                assert repeat["copied"] == repeat["bytes"] == 0 and not repeat["ref_updated"]
                assert update["verified_file_bytes"] == repeat["verified_file_bytes"] == 0
                assert update["indexed_read_bytes"] == 2 * row["checked_bytes_per_pass"]
                assert update["indexed_file_bytes"] == SIZE and update["indexed_files"] == 1
                assert repeat["indexed_read_bytes"] == 0
                assert (cache / edit["blake3"]).stat().st_size == row["cache_bytes"]
                begin = edit["begin"]-7
                length = min(SIZE-begin, edit["length"]+16)
                actual = run([binary, "cat", "loop.yuv", "-s", dest,
                              "--offset", str(begin), "--length", str(length)], peer)[0]
                expected = bytearray((raw*2)[begin % len(raw):begin % len(raw)+length])
                expected[7:7+edit["active"]] = adjusted(raw, edit)
                assert actual == expected
                check["independent_range_bytes"] = length
                print(branch, update["seconds"], "s", update["http_bytes"], "HTTP bytes", flush=True)
        result["median_sync_seconds"] = statistics.median(r["transfer"]["seconds"] for r in result["edits"])
        result["median_repeat_seconds"] = statistics.median(r["repeat"]["seconds"] for r in result["edits"])
        assert not (peer / "loop.yuv").exists()
        result["flat_file_materialized"] = False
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
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    trial(args.directory.resolve(), args.binary.resolve())
