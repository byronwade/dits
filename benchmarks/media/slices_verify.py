"""Capture a sequence, exhaust signed offsets, measure HTTP and seek HEVC.

The file digest of every version is independently known. Keep one
unindexed replay after the history to check the complete peer graph.
"""
import argparse
import json
from pathlib import Path
import random
import re
import subprocess
import time

import blake3

from common import hardware, increase, run, save
from network import endpoint, receive
from prores_verify import view
from simulate import inspect, inventory
from slices import W, H, FRAME, STEP, cameras, picture, digest
from slices_large import NAME
from weighted import control


def shifts(count):
    tail = [i for i in range(-128, 128) if i not in (0, STEP, -13, -128, 127)]
    random.Random(81963).shuffle(tail)
    return [STEP, -13, -128, 127] + tail[:count-5] + [0]


def flat_check(root, binary, reference, pair):
    path = root/NAME
    with path.open("xb") as out:
        subprocess.run([binary, "cat", NAME, "-s", "original"], cwd=root, stdout=out, check=True)
    stat = path.stat()
    result = []

    def check(tag):
        h = blake3.blake3()
        with path.open("rb") as stream:
            for b in iter(lambda: stream.read(8 << 20), b""):
                h.update(b)
        assert h.hexdigest() == reference[str(tag)]
        actual = path.stat()
        assert (actual.st_ino, actual.st_dev, actual.st_size) == (stat.st_ino, stat.st_dev, stat.st_size)
        return dict(allocated=actual.st_blocks*512, same_inode=True, blake3=h.hexdigest())

    initial = check(0)
    for a, b, tag in [(*pair, STEP), (*pair[::-1], 0)]:
        stdout, seconds = run([binary, "restore", "--in-place", "--basis", a, "--source", b,
                               "--stream", NAME], root)
        written = int(re.search(rb"(\d+) bytes written", stdout)[1])
        journal = int(re.search(rb"(\d+)-byte recovery journal", stdout)[1])
        assert written == 3
        result.append(dict(**check(tag), bytes_written=written, target=tag, seconds=seconds,
                           journal_bytes=journal))
    return dict(initial=initial, operations=result)


def seek_frames(binary, work, revision, video, info, tag, frames, rows, linear=False):
    flags = ["--linear-hevc"] if linear else []
    with view(work, binary, revision, NAME, *flags) as (url, meter):
        for i in frames:
            start = meter.values()
            try:
                when = f"{i / info['fps']:.6f}"
                cmd = ["ffmpeg", "-v", "error", "-nostdin", "-xerror", "-threads", "1",
                       "-nofind_stream_info", "-request_size", "1048576", "-initial_request_size", "65536",
                       "-ss", when, "-i", url, "-frames:v", "1", "-fps_mode", "passthrough",
                       "-threads", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"]
                data, elapsed = run(cmd, timeout=300)
            except Exception as exc:
                raise RuntimeError(str(exc).replace(url, "URL")[:650]) from None
            end = meter.values()
            expected = picture(video, i, tag)
            rows.append(dict(revision=revision, linear=linear, frame=i, offset=tag, blake3=digest(data),
                             expected=digest(expected), request_bytes=end[0]-start[0],
                             response_bytes=end[1]-start[1], seconds=elapsed, output_bytes=len(data)))
            assert len(data) == len(expected) == FRAME and data == expected


def verify(folder, binary, inputs, count, seeks, materialize, resume, linear):
    independent = json.loads((folder/"reference.json").read_text())
    assert independent["status"] == "pass"
    info = independent["fixture"]
    assert info["width"] == W and info["height"] == H
    size, n = info["bytes"], info["frames"]
    reference = independent["blake3_by_offset"]
    sender, peer = folder/"sender", folder/"peer"
    report = folder/"proof.json"
    trials = shifts(count)
    if resume:
        result = json.loads(report.read_text())
        assert result["fixture"] == info and result["count"] == count
        if "error" in result:
            result.setdefault("attempts", []).append(result.pop("error"))
        result["resume_machine"] = hardware(binary)
        result.pop("status", None)
    else:
        result = dict(machine=hardware(binary), reference_source=independent["machine"]["source"],
                      fixture=info, count=count, history=[], views=[])
        for root in (sender, peer):
            root.mkdir()
            run([binary, "init"], root)
        save(report, result)

    def check_tip(root, branch, tag):
        storage, actual, length = inspect(root, branch, NAME)
        assert (actual, length) == (reference[str(tag)], size)
        return storage

    try:
        if "original" not in result:
            before = inventory(sender)
            started = time.monotonic()
            print("Verifying captured sequence", flush=True)
            with (folder/"pool.bin").open("rb") as f:
                p = subprocess.run([binary, "capture", NAME, "--bytes", str(size), "--sequence", folder/"sequence.json",
                                    "-b", "original", "--expect", reference["0"], "--build-index"],
                                   stdin=f, capture_output=True, cwd=sender)
                if p.returncode:
                    raise ValueError(p.stderr.decode(errors="replace")[:900])
            result["original"] = dict(strategy=check_tip(sender, "original", 0), seconds=time.monotonic()-started,
                                      objects=increase(before, inventory(sender)), output=p.stdout.decode().strip())
            save(report, result)
        assert check_tip(sender, "original", 0) == "RecipeV1/blocks"
        assert (not (sender/NAME).exists() or result.get("physical")) and not (peer/NAME).exists()
        with endpoint(binary, folder) as (url, meter):
            action = "set-url" if resume and run([binary, "remote", "list"], peer)[0].strip() else "add"
            run([binary, "remote", action, "origin", url], peer)
            if "bootstrap" not in result:
                print("Verifying baseline at peer", flush=True)
                result["bootstrap"] = receive(binary, peer, meter, "original", "--build-index", "--into", "review")
                save(report, result)
            assert result["bootstrap"]["verified_file_bytes"] == size
            # A full binary tree with n leaves has 2n-1 nodes. The
            # manifest holds the root, the index all remaining nodes.
            leaves = (size+(4 << 20)-1)//(4 << 20)
            assert result["bootstrap"]["built_index_bytes"] == 16 + (2*leaves-2)*32
            for step, tag in enumerate(trials, 1):
                if step <= len(result["history"]):
                    continue
                before = f"set-{step-1}" if step > 1 else "original"
                after = f"set-{step}"
                old = trials[step-2] if step > 1 else 0
                check_tip(sender, before, old)
                source_before = inventory(sender)
                dest_before = inventory(peer)
                row = dict(step=step, old=old, target=tag, changed=sum(a != b for a, b in zip(control(old), control(tag))))
                print(step, "assigning", tag, "positions", row["changed"], flush=True)
                if resume and (sender/".dits/refs/heads"/after).is_file():
                    row["resumed"] = True
                else:
                    output, elapsed = run([binary, "relight", NAME, "--from", before, "--offset", str(tag), "-b",
                                           after, "--indexed", "--json"], sender)
                    grade = json.loads(output)
                    row.update(grade=grade, seconds=elapsed)
                    assert grade["changed_positions"] == row["changed"] and grade["changed_frames"] == n
                    assert grade["shared_slots"] == 1
                row["strategy"] = check_tip(sender, after, tag)
                row["blake3"] = reference[str(tag)]
                row["objects"] = increase(source_before, inventory(sender))
                flags = ["--into", "review", "--indexed"]
                got = row["transfer"] = receive(binary, peer, meter, after, *flags)
                row["receiver_objects"] = increase(dest_before, inventory(peer))
                assert check_tip(peer, "review", tag) == row["strategy"]
                if not row.get("resumed"):
                    assert got["ref_updated"] and got["indexed_files"] == 1 and got["verified_file_bytes"] == 0
                    assert got["indexed_file_bytes"] == size and got["indexed_read_bytes"] <= 16 << 20
                    assert got["bytes"] == row["objects"]["total"] == row["receiver_objects"]["total"]
                    assert got["bytes"] < 4096
                repeat = row["repeat"] = receive(binary, peer, meter, after, *flags, "--max-bytes", "0")
                assert repeat["bytes"] == repeat["copied"] == 0 and not repeat["ref_updated"]
                literal, seconds = run([binary, "cat", NAME, "-s", "review", "--offset", str(info["control_at"]),
                                        "--length", "3"], peer)
                assert literal == control(tag)
                row.update(field_hex=literal.hex(), field_read_seconds=seconds)
                result["history"].append(row)
                if step == 1 and "preview" not in result:
                    # Retain an immutable peer address for the +17 playback test.
                    result["preview"] = grade["commit"] if "grade" in row else (sender/".dits/refs/heads"/after).read_text().strip()
                save(report, result)
        assert (not (sender/NAME).exists() or result.get("physical")) and not (peer/NAME).exists()
        if "replay" not in result:
            print("Full replay from the receiver", flush=True)
            out, elapsed = run([binary, "cat", NAME, "-s", "review", "--verify-only"], peer)
            assert reference["0"] in out.decode()
            result["replay"] = dict(seconds=elapsed, blake3=reference["0"], bytes=size)
            save(report, result)
        if "preview" not in result:
            result["preview"] = (sender/".dits/refs/heads/set-1").read_text().strip()
        if "edited_replay" not in result:
            print("Full +17 replay from the receiver", flush=True)
            out, elapsed = run([binary, "cat", NAME, "-s", result["preview"], "--verify-only"], peer)
            assert reference[str(STEP)] in out.decode()
            result["edited_replay"] = dict(seconds=elapsed, blake3=reference[str(STEP)], bytes=size)
            save(report, result)
        if materialize and "physical" not in result:
            assert size <= 2 << 30
            result["physical"] = flat_check(sender, binary, reference, ("original", "set-1"))
            save(report, result)
        rng = random.Random(85302)
        positions = sorted(set([0, 1, n//2, n-2, n-1]+[rng.randrange(n) for _ in range(seeks-5)]))
        video = cameras(inputs)
        if len(result["views"]) < (4 if linear else 2)*len(positions):
            if result["views"]:
                result.setdefault("earlier_views", []).append(result["views"])
                result["views"] = []
            for revision, tag in (("review", 0), (result["preview"], STEP)):
                print("Player seeks at", tag, flush=True)
                seek_frames(binary, peer, revision, video, info, tag, positions, result["views"])
                if linear:
                    seek_frames(binary, peer, revision, video, info, tag, positions, result["views"], linear=True)
                save(report, result)
        result["status"] = "pass"
    except Exception as exc:
        result.update(status="failed", error=repr(exc)[:950])
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--inputs", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--count", type=int, default=256)
    parser.add_argument("--seeks", type=int, default=16)
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--materialize", action="store_true")
    parser.add_argument("--linear", action="store_true", help="Also check monotonically ordered virtual MP4")
    args = parser.parse_args()
    assert 5 <= args.count <= 256 and 5 <= args.seeks <= 128
    verify(args.directory.resolve(), args.binary.resolve(), args.inputs.resolve(), args.count,
           args.seeks, args.materialize, args.resume, args.linear)
