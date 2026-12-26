"""Change the HEVC MP4 from weighted_large.py and test the receiving store.

Measure HTTP at the application boundary. The link is loopback. Measure
playback separately. Optionally apply and reverse both physical changes
in one small, fully allocated working file.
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
from weighted import GOP
from weighted_large import build, NAME, digest, DELTA


def physical(binary, peer, before, after, info, pair):
    assert info["bytes"] <= 2 << 30
    path = peer/NAME
    assert not path.exists()
    with path.open("xb") as stream:
        subprocess.run([binary, "cat", NAME, "-s", before], cwd=peer, stdout=stream, check=True)
    stamp = path.stat()

    def verify(index):
        whole = blake3.blake3()
        with path.open("rb") as f:
            for block in iter(lambda: f.read(4 << 20), b""):
                whole.update(block)
        assert whole.hexdigest() == pair[index]
        st = path.stat()
        assert (st.st_dev, st.st_ino, st.st_size) == (stamp.st_dev, stamp.st_ino, info["bytes"])
        return st.st_blocks * 512

    result = dict(initial_allocation=verify(0), writes=[])
    for a, b, target in [(before, after, 1), (after, before, 0)]:
        raw, seconds = run([binary, "restore", "--in-place", "--stream", "--basis", a,
                            "--source", b, NAME], peer)
        count = int(re.search(rb"(\d+) bytes written", raw)[1])
        journal = int(re.search(rb"(\d+)-byte recovery journal", raw)[1])
        assert count == info["changed_bytes"]
        result["writes"].append(dict(bytes_written=count, same_inode=True, journal_bytes=journal, seconds=seconds,
                                     verified_blake3=pair[target], allocated=verify(target)))
    return result


def playback(peer, binary, rev, info, ref, cycle, cases, rows):
    sizes = info["samples"]
    with view(peer, binary, rev, NAME) as (url, meter):
        def get(args):
            try:
                return run(args, timeout=180)
            except Exception as e:
                raise RuntimeError(str(e).replace(url, "URL")) from None

        raw, _ = get(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                      "stream=width,height,nb_frames,codec_tag_string,time_base,duration_ts", "-of", "json", url])
        probe = json.loads(raw)["streams"][0]
        assert int(probe["nb_frames"]) == 2*info["frames"] and int(probe["duration_ts"]) == info["frames"]*2000
        assert probe["codec_tag_string"] == "hvc1" and probe["time_base"] == "1/48000"
        for frame in cases:
            group, i = divmod(frame, GOP)
            length = sum(sizes[2*i:2*i+2])
            pos = sum(sizes[:2*i])
            start = info["header_bytes"]+group*len(cycle)+pos
            expected = cycle[pos:pos+length]
            actual, elapsed = run([binary, "cat", NAME, "-s", rev, "--offset", str(start), "--length", str(length)], peer)
            assert actual == expected
            a, b = meter.values()
            micros = frame*1_000_000//info["fps"]
            stamp = f"{micros//1_000_000}.{micros%1_000_000:06d}"
            row = dict(frame=frame, timestamp=stamp, at=start, encoded_bytes=length,
                       encoded_blake3=digest(actual), cat_seconds=elapsed)
            rows.append(row)
            try:
                pixels, elapsed = get(["ffmpeg", "-v", "error", "-nostdin", "-threads", "1",
                                       "-nofind_stream_info", "-request_size", "1048576",
                                       "-initial_request_size", "65536", "-ss", stamp, "-i", url, "-frames:v", "1",
                                       "-fps_mode", "passthrough", "-pix_fmt", "yuv420p",
                                       "-threads", "1", "-f", "rawvideo", "pipe:1"])
            finally:
                x, y = meter.values()
                row.update(request_bytes=x-a, response_bytes=y-b)
            row.update(decoded_blake3=digest(pixels), ffmpeg_seconds=elapsed, match=digest(pixels)==ref[i])
            print(frame, "at", start, "matches", row["match"], "HTTP response", y-b, flush=True)
            assert row["match"], f"decoded seek failed at {frame}"


def trial(folder, binary, count, materialize, resume):
    oracle = json.loads((folder/"reference.json").read_text())
    assert oracle["status"] == "pass"
    size = oracle["fixture"]["bytes"]
    seed = folder/"editable.mp4"
    head, cycles, info = build(seed, size)
    assert info == oracle["fixture"]
    expected = oracle["blake3_pair"]
    work = folder/"sender"
    peer = folder/"receiver"
    report = folder/"proof.json"
    if resume:
        result = json.loads(report.read_text())
        assert result["machine"]["binary_sha256"] == hardware(binary)["binary_sha256"]
        if result.get("status") == "failed":
            result.setdefault("previous", []).append(dict(error=result.pop("error"), seeks=result.get("seeks")))
            result.pop("status")
            result.update(resumed=hardware(binary))
    else:
        assert not report.exists()
        work.mkdir()
        peer.mkdir()
        result = dict(machine=hardware(binary), bytes=size, frames=info["frames"], hashes=expected)
        run([binary, "init"], work)
        run([binary, "init"], peer)
        (folder/"front.bin").write_bytes(head)
    try:
        def stage(branch, cmd, want, nbytes, pipe=None):
            if branch not in result:
                before = inventory(work)
                started = time.monotonic()
                print("Creating", branch, flush=True)
                proc = subprocess.run([binary, *cmd], cwd=work, input=pipe, capture_output=True)
                if proc.returncode:
                    raise RuntimeError(proc.stderr.decode(errors="replace")[:900])
                result[branch] = dict(seconds=time.monotonic()-started,
                                      objects=increase(before, inventory(work)),
                                      output=proc.stdout.decode().strip())
                save(report, result)
            label, checksum, measured = inspect(work, branch, NAME)
            assert (checksum, measured) == (want, nbytes), (branch, want, checksum, nbytes, measured)
            result[branch].update(strategy=label, blake3=checksum)
            assert not (work/NAME).exists()
            print("Matched", branch, want, flush=True)

        # Rotate at the boundary of the last incomplete GOP. Repeating
        # this rotation and replacing its leading suffix by the MP4 header
        # yields K whole GOPs followed by the intended whole-frame prefix.
        stage("seed", ["capture", NAME, "-b", "seed", "--bytes", str(info["seed_bytes"])],
              info["seed_blake3"], info["seed_bytes"], seed.read_bytes())
        p = info["extra_bytes"]
        start = info["pattern_start"]
        gap = info["pattern_length"]-p
        cmd = ["edit", NAME, "--from", "seed", "-b", "rotated", "--copy", f"{start+p}:{gap}"]
        if p:
            cmd.extend(["--copy", f"{start}:{p}"])
        stage("rotated", cmd, digest(cycles[0][p:]+cycles[0][:p]), len(cycles[0]))
        stage("movie", ["edit", NAME, "--from", "rotated", "-b", "movie",
                        "--repeat", str(info["repetitions"]+1), "--at", "0", "--remove", str(gap),
                        "--insert", folder/"front.bin"], expected[0], size)
        stage("lift", ["relight", NAME, "--from", "movie", "-b", "lift", "--offset", str(DELTA), "--json"],
              expected[1], size)
        grade = json.loads(result["lift"]["output"])
        assert grade["changed_positions"] == info["changed_bytes"]
        assert grade["changed_frames"] == info["frames"]
        assert grade["recipe_bytes"] == result["lift"]["objects"]["chunks"]
        result["grade"] = grade
        checks = result.setdefault("wire", {})
        with endpoint(binary, folder) as (url, meter):
            action = "set-url" if resume and run([binary, "remote", "list"], peer)[0].strip() else "add"
            run([binary, "remote", action, "origin", url], peer)
            for i, name in enumerate(["movie", "lift"]):
                if name in checks:
                    continue
                print("Receiving", name, flush=True)
                before = inventory(peer)
                flags = ["--into", "review"]+(["--incremental"] if i else [])
                got = receive(binary, peer, meter, name, *flags)
                assert inspect(peer, "review", NAME)[1:] == (expected[i], size)
                repeat = receive(binary, peer, meter, name, *flags, "--max-bytes", "0")
                checks[name] = dict(transfer=got, repeat=repeat, new_objects=increase(before, inventory(peer)),
                                    revision=(peer/".dits/refs/heads/review").read_text().strip())
                save(report, result)
        for name, row in checks.items():
            got = row["transfer"]
            assert got["ref_updated"] and got["bytes"] == row["new_objects"]["total"]
            assert row["repeat"]["bytes"] == row["repeat"]["copied"] == 0
            if name == "lift":
                assert row["new_objects"] == result["lift"]["objects"]
                assert got["verified_file_bytes"] == size
        assert not (peer/NAME).exists() or result.get("in_place")
        frames = info["frames"]
        cases = list(dict.fromkeys([0, 1, GOP-1, GOP, frames//2, frames-1] +
                                   random.Random(64231).sample(range(frames), min(frames, count))))
        result["seeks"] = {}
        for k, name in enumerate(["movie", "lift"]):
            rows = []
            result["seeks"][name] = rows
            playback(peer, binary, checks[name]["revision"], info, oracle["quality"]["frame_blake3"][k],
                     cycles[k], cases, rows)
            save(report, result)
        if materialize and "in_place" not in result:
            result["in_place"] = physical(binary, peer, checks["movie"]["revision"],
                                          checks["lift"]["revision"], info, expected)
        assert not (work/NAME).exists()
        result.update(status="pass")
    except Exception as error:
        result.update(status="failed", error=repr(error)[:900])
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--count", type=int, default=6)
    parser.add_argument("--materialize", action="store_true")
    parser.add_argument("--resume", action="store_true")
    args = parser.parse_args()
    trial(args.directory.resolve(), args.binary.resolve(), args.count, args.materialize, args.resume)
