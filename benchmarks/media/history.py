"""A long chain of 1 TB edits. Run after indexed_http and history_reference.

Two *separately* primed stores are cloned for isolation. Compare every new
whole-file ID to Python's reference and repeat the sync at zero object budget.
The receiver verifies the final movie once more by full unindexed replay.
"""
import argparse
import json
from pathlib import Path
import re
import shutil
import statistics

from common import hardware, increase, objects, run, save
from history_reference import mutate
from network import endpoint, receive
from reference import FRAME, SIZE

WIDTH = 4 << 20


def trial(directory, binary, output):
    server = directory / "indexed"
    peer = directory / "indexed-http/receiver"
    oracle = json.loads((directory / "history-reference.json").read_text())
    source = json.loads((directory / "indexed.json").read_text())
    receiver = json.loads((directory / "indexed-http.json").read_text())
    assert source["status"] == receiver["status"] == "pass"
    assert oracle["base"] == source["build"]["blake3"]
    output.mkdir(parents=True)
    sender = output / "sender"
    dest = output / "peer"
    shutil.copytree(server, sender)
    shutil.copytree(peer, dest)
    report = output / "history.json"
    result = {"machine": hardware(binary), "size": SIZE, "oracle": oracle,
              "primes": [source["machine"]["source"], receiver["machine"]["source"]], "edits": []}

    def cache(folder, digest):
        return (folder/".dits/verification-v1"/digest).stat().st_size

    def unchanged():
        return [(p.stat().st_ino,p.stat().st_mtime_ns,p.stat().st_size)
                for p in [sender/"loop.yuv",sender/".dits/index", sender/".dits/HEAD",
                          dest/".dits/index", dest/".dits/HEAD"]]

    try:
        raw = bytearray((sender/"loop.yuv").read_bytes())
        assert not (dest/"loop.yuv").exists() and len(raw) == SIZE-oracle["shared_prefix"]
        assert FRAME == 2000000
        state = unchanged()
        with endpoint(binary, output) as (url, meter):
            run([binary, "remote", "set-url", "origin", url], dest)
            run([binary, "branch", "track", "base"], dest)
            sent_before = objects(sender)
            got_before = objects(dest)
            prev = "movie"
            head = receiver["initial"]["head"]
            for i, spec in enumerate(oracle["edits"]):
                branch = f"rev-{i+1:04d}"
                start, length, digest = spec["begin"], spec["length"], spec["blake3"]
                command = [binary, "edit", "loop.yuv", "--indexed", "--from", prev, "-b", branch,
                           "--brightness", str(spec["delta"]), "--layout", spec["layout"],
                           "--within", f"{start}:{length}"]
                if spec["layout"] == "yuv422p":
                    command.extend(["--width", "1000", "--height", "1000"])
                response, edit_seconds = run(command, sender)
                actual = re.search(rb"verified BLAKE3 ([0-9a-f]{64})", response)[1].decode()
                row = {"revision": i+1, "branch": branch, "edit_seconds": edit_seconds,
                       "blake3": actual}
                result["edits"].append(row)
                assert actual == digest
                assert mutate(raw, spec) == spec["different_bytes"]
                flags = ["--into", "track", "--indexed"]
                stats = receive(binary, dest, meter, branch, *flags)
                repeat = receive(binary, dest, meter, branch, *flags, "--max-bytes", "0")
                sent, got = objects(sender), objects(dest)
                new = increase(sent_before, sent)
                row.update(transfer=stats, repeat=repeat, new=new, sender_cache=cache(sender, digest),
                           receiver_cache=cache(dest, digest))
                assert stats["trusted_base"] == head
                assert new == increase(got_before, got) and stats["bytes"] == new["total"]
                assert stats["ref_updated"] and stats["copied"] == 3
                assert stats["chunk_bytes"] == new["chunks"] == 114
                assert stats["indexed_file_bytes"] == SIZE and stats["verified_file_bytes"] == 0
                assert stats["indexed_read_bytes"] == 2 * (
                    min(SIZE, ((start+length-1)//WIDTH+1)*WIDTH)-start//WIDTH*WIDTH)
                assert repeat["bytes"] == repeat["copied"] == repeat["indexed_read_bytes"] == 0
                assert not repeat["ref_updated"]
                begin = max(start-7, SIZE-len(raw))
                end = min(SIZE,start+length+7)
                output_bytes = run([binary, "cat", "loop.yuv", "-s", "track", "--offset", str(begin),
                                    "--length", str(end-begin)], dest)[0]
                assert output_bytes == raw[begin-(SIZE-len(raw)):end-(SIZE-len(raw))]
                row.update(checked_range=end-begin, status="pass")
                prev, head, sent_before, got_before = branch, stats["head"], sent, got
                if i % 8 == 0 or i+1 == len(oracle["edits"]):
                    save(report, result)
                    print(i+1, "revisions", edit_seconds, "edit,", stats["seconds"], "sync seconds", flush=True)
        edits = result["edits"]
        result["medians"] = {
            "edit_seconds": statistics.median(r["edit_seconds"] for r in edits),
            "sync_seconds": statistics.median(r["transfer"]["seconds"] for r in edits)}
        result["totals"] = {key:sum(r["transfer"][key] for r in edits) for key in
                            ("bytes","http_bytes","chunk_bytes","indexed_read_bytes")}
        assert unchanged() == state and not (dest/"loop.yuv").exists()
        result["working_files_unchanged"] = True
        print("Independent final replay on peer", flush=True)
        save(report, result)
        out, elapsed = run([binary, "cat", "loop.yuv", "-s", "track", "--verify-only"], dest)
        assert out.decode().split() == [oracle["edits"][-1]["blake3"], str(SIZE)]
        result.update(full_replay_seconds=elapsed, status="pass")
    except Exception as error:
        result.update(status="failed", error=f"{type(error).__name__} {error}")
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    trial(args.directory.resolve(), args.binary.resolve(), args.output.resolve())
