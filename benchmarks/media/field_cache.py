"""Repeated scattered edits checked with independent complete-file IDs.

Run weighted_large.py and weighted_verify.py to create the original, then
field_reference.py to supply two more direct streaming hashes. Build two new
indexes from full reads. Compare the first indexed edit to the ordinary
one only for identical media. Repeat known versions to exercise reuse.
"""
import argparse
from functools import lru_cache
import json
from pathlib import Path
import random
import time

from common import hardware, increase, run, save
from field_reference import curve, positions
from network import endpoint, receive
from simulate import inspect, inventory
from weighted import control, GOP, hamming
from weighted_large import NAME


def cache(root):
    path = root/".dits"/"field-index-v1"
    return {p.name: p.stat().st_size for p in path.iterdir()}


def experiment(folder, original, binary, count, resume):
    base = json.loads((original/"reference.json").read_text())
    extra = json.loads((original/"field-reference.json").read_text())
    assert base["status"] == extra["status"] == "pass"
    info = base["fixture"]
    assert info == extra["fixture"]
    n, size = info["frames"], info["bytes"]
    expected = dict(zip(("0", "17"), base["blake3_pair"]), **extra["blake3"])
    assert len(set(expected.values())) == 4
    assert inspect(original/"sender", "movie", NAME)[1:] == (expected["0"], size)
    sender, peer = folder/"sender", folder/"peer"
    report = folder/"results.json"
    if not resume:
        folder.mkdir()
        record = dict(machine=hardware(binary), bytes=size, expected=expected, frames=n, iterations=count,
                      source=base["machine"]["source"], extra_source=extra["machine"]["source"], history=[])
        for work in (sender, peer):
            work.mkdir()
            run([binary, "init"], work)
        run([binary, "remote", "add", "origin", original/"sender"], sender)
        save(report, record)
    else:
        record = json.loads(report.read_text())
        assert record["expected"] == expected and record["iterations"] == count
        record["resumed"] = hardware(binary)
        if "error" in record:
            record.setdefault("attempts", []).append(record.pop("error"))
        record.pop("status", None)

    @lru_cache(maxsize=8)
    def expected_changes(a, b):
        return sum(hamming(control(curve(a, j, n)), control(curve(b, j, n))) for j in range(n))

    def initial(work, result):
        assert result["verified_file_bytes"] >= size
        data = cache(work)
        assert data == {expected["0"]: result["built_index_bytes"]}
        assert 0 < result["built_index_bytes"] < size//100
        return data

    try:
        if "sender_index" not in record:
            print("Preparing sender", flush=True)
            raw, seconds = run([binary, "sync", "origin", "movie", "--index-hevc", NAME, "--into", "original", "--json"], sender)
            prime = json.loads(raw)
            record["sender_index"] = dict(**prime, seconds=seconds)
            save(report, record)
        index = initial(sender, record["sender_index"])
        assert inspect(sender, "original", NAME)[1:] == (expected["0"], size)
        address = list(positions(info["samples"]))
        with endpoint(binary, folder) as (url, meter):
            action = "set-url" if resume and run([binary, "remote", "list"], peer)[0].strip() else "add"
            run([binary, "remote", action, "origin", url], peer)
            if "receiver_index" not in record:
                print("Preparing receiver", flush=True)
                record["receiver_index"] = receive(binary, peer, meter, "original", "--into", "review", "--index-hevc", NAME)
                save(report, record)
            assert index == initial(peer, record["receiver_index"])
            tags = ["17", "-13", "0", "ramp"]
            for i in range(count):
                if i < len(record["history"]):
                    continue
                tag = tags[i % len(tags)]
                a = tags[(i-1) % len(tags)] if i else "0"
                before = f"change-{i}" if i else "original"
                branch = f"change-{i+1}"
                print(i+1, before, a, "to", tag, flush=True)
                prior_sender = inventory(sender)
                prior_peer = inventory(peer)
                assert inspect(sender, before, NAME)[1:] == (expected[a], size)
                flags = ["--key", "0:-101", "--key", f"{n-1}:39"] if tag == "ramp" else ["--offset", tag]
                row = dict(step=i+1, target=tag, expected_changes=expected_changes(a, tag))
                if resume and (sender/".dits/refs/heads"/branch).exists():
                    row.update(resumed=True)
                else:
                    raw, seconds = run([binary, "relight", NAME, "--from", before, "-b", branch,
                                        "--indexed", *flags, "--json"], sender)
                    grade = json.loads(raw)
                    row.update(grade=grade, seconds=seconds)
                    assert row["expected_changes"] == grade["changed_positions"]
                    assert grade["index_bytes"] == sum(index.values())
                row["sender_objects"] = increase(prior_sender, inventory(sender))
                strategy, checksum, length = inspect(sender, branch, NAME)
                assert (checksum, length) == (expected[tag], size)
                flags = ["--indexed", "--into", "review"]
                got = receive(binary, peer, meter, branch, *flags)
                row.update(strategy=strategy, blake3=checksum, transfer=got, receiver_objects=increase(prior_peer, inventory(peer)))
                assert inspect(peer, "review", NAME)[1:] == (expected[tag], size)
                if not row.get("resumed"):
                    assert got["ref_updated"] and got["indexed_files"] == 1
                    assert got["indexed_file_bytes"] == size and got["verified_file_bytes"] == 0
                    assert got["field_index_bytes"] == sum(index.values())
                    assert got["indexed_read_bytes"] == grade["retained_bytes"]*2
                    assert got["bytes"] == row["receiver_objects"]["total"] == row["sender_objects"]["total"]
                repeat = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
                row["repeat"] = repeat
                assert not repeat["ref_updated"] and repeat["bytes"] == repeat["copied"] == 0
                f = n-1 if i % 4 == 3 else random.Random(i+33657).randrange(n)
                at = info["header_bytes"]+(f//GOP)*info["pattern_length"]+address[f % GOP]
                out, elapsed = run([binary, "cat", NAME, "-s", "review", "--offset", str(at), "--length", "3"], peer)
                row["reading"] = dict(frame=f, position=at, data=out.hex(), seconds=elapsed)
                assert out == control(curve(tag, f, n))
                for root in (peer, sender):
                    assert cache(root) == index and not (root/NAME).exists()
                record["history"].append(row)
                save(report, record)
        print("Full replay of last received version", flush=True)
        raw, secs = run([binary, "cat", NAME, "-s", "review", "--verify-only"], peer)
        record.update(final_replay_seconds=secs, last_verification=raw.decode().strip(), status="pass")
    except Exception as error:
        record.update(status="failed", error=repr(error)[:800])
        raise
    finally:
        save(report, record)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--original", required=True, type=Path)
    parser.add_argument("--count", default=16, type=int)
    parser.add_argument("--resume", action="store_true")
    args = parser.parse_args()
    assert args.count >= 4
    experiment(args.directory.resolve(), args.original.resolve(), args.binary.resolve(), args.count, args.resume)
