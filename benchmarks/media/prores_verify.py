"""Verify the authored ProRes movie, HTTP transfer and seeking on a second store.

Call prores_large.py first. Use --resume to retry a failed playback check
without recomputing a terabyte. Optionally exercise actual on-disk writes
for small rehearsals. Never materialize a terabyte in this harness.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import random
import re
import subprocess
import threading
from urllib.parse import urlsplit

import blake3

from common import hardware, increase, run, save
from network import endpoint, Loopback, receive
from prores_large import FRAME, H, HEADER, LIFT, NAME, W, parts, prepare
from prores_quality import check_frame, digest, experiment
from simulate import inspect, inventory


@contextmanager
def view(peer, binary, source, name=NAME, *flags):
    with subprocess.Popen([binary, "view", name, "-s", source, *flags], cwd=peer, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, stdin=subprocess.DEVNULL) as proc:
        try:
            parsed = urlsplit(proc.stdout.readline().decode().strip())
            if not parsed.netloc:
                raise RuntimeError(proc.stderr.read().decode()[:1024])
            assert parsed.hostname == "127.0.0.1"
            with Loopback((parsed.hostname, parsed.port)) as meter:
                proxy = threading.Thread(target=meter.serve_forever, daemon=True)
                proxy.start()
                try:
                    yield f"http://127.0.0.1:{meter.server_address[1]}{parsed.path}", meter
                finally:
                    meter.shutdown()
                    proxy.join()
        finally:
            if proc.poll() is None:
                proc.terminate()


def seek(binary, peer, revision, tlist, fixture, quality, kind, result, bounded=False):
    head, tail, groups, info = fixture
    who = "lift" if kind else "source"
    print("Encoded and decoded seeks", who, flush=True)

    def get(offset, length):
        return run([binary, "cat", NAME, "-s", revision, "--offset", str(offset), "--length", str(length)], peer)

    assert get(0, len(head))[0] == head and get(info["bytes"]-len(tail), len(tail))[0] == tail
    opts = ["-nofind_stream_info", "-request_size", "1048576", "-initial_request_size", "32768"] if bounded else []
    result[who] = entry = {"cases": [], "revision": revision, "input_flags": opts}
    with view(peer, binary, revision) as (url, meter):
        def read(argv):
            try:
                return run(argv, timeout=120)
            except Exception as e:
                raise RuntimeError(str(e).replace(url, "URL")) from None
        metadata, _ = read(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                            "stream=codec_tag_string,width,height,nb_frames,r_frame_rate,duration_ts,time_base",
                            "-of", "json", url])
        entry["probe"] = p = json.loads(metadata)["streams"][0]
        assert (p["codec_tag_string"], p["width"], p["height"], p["r_frame_rate"]) == ("apch", W, H, "24/1")
        assert int(p["nb_frames"]) == info["frames"] and p["duration_ts"] == info["frames"]*512
        for t in tlist:
            raw, elapsed = get(HEADER + t*FRAME, FRAME)
            row = {"frame": t, "cat_seconds": elapsed, "encoded_blake3": digest(raw)}
            entry["cases"].append(row)
            assert raw == b"".join(parts(groups, t, kind)), t
            a, b = meter.values()
            # Round down to microseconds. In particular, do not accidentally
            # seek just past the PTS of the frame when 24 does not divide 10^6.
            micros = t*1_000_000//24
            stamp = f"{micros//1_000_000}.{micros%1_000_000:06d}"
            try:
                data, seconds = read(["ffmpeg", "-nostdin", "-v", "error", "-threads", "1", *opts, "-ss", stamp,
                                      "-i", url, "-frames:v", "1", "-fps_mode", "passthrough",
                                      "-pix_fmt", "yuv422p10le", "-threads", "1", "-f", "rawvideo", "pipe:1"])
            finally:
                x, y = meter.values()
                row.update(request_bytes=x-a, response_bytes=y-b)
            row.update(decoded_blake3=digest(data), ffmpeg_seconds=seconds, timestamp=stamp)
            check_frame(quality, data, t, kind, info["slices_by_panel"])
            row["match"] = True
            print(who, t, seconds, "s", y-b, "response bytes", flush=True)


def apply(binary, peer, initial, expected, info):
    assert info["bytes"] <= 1 << 30
    path = peer/NAME
    assert not path.exists()

    def whole():
        h = blake3.blake3()
        with path.open("rb") as f:
            for block in iter(lambda: f.read(4 << 20), b""):
                h.update(block)
        return h.hexdigest()

    # Materialize the initial file explicitly, even when HEAD is unborn.
    with path.open("xb") as f:
        subprocess.run([binary, "cat", NAME, "-s", initial], cwd=peer, stdout=f, check=True)
    assert whole() == expected[0]
    stamp = path.stat()
    changes = []
    for basis, target, column in [(initial, "review", 1), ("review", initial, 0)]:
        out, elapsed = run([binary, "restore", "--in-place", "--stream", "--basis", basis,
                            "--source", target, NAME], peer)
        n = int(re.search(rb"(\d+) bytes written", out)[1])
        journal = int(re.search(rb"(\d+)-byte recovery journal", out)[1])
        st = path.stat()
        assert (st.st_dev, st.st_ino, st.st_size) == (stamp.st_dev, stamp.st_ino, info["bytes"])
        actual = whole()
        assert n == info["different_positions"] and actual == expected[column]
        changes.append(dict(bytes_written=n, blake3=actual, journal_bytes=journal, seconds=elapsed, same_inode=True))
    return changes


def verify(folder, binary, quality, materialize, resume, count, bounded):
    sender, peer = folder/"sender", folder/"receiver"
    captured = json.loads((folder/"capture.json").read_text())
    assert captured["status"] == "pass"
    info = captured["fixture"]
    n = info["bytes"]
    assert not materialize or n <= 1 << 30
    report = folder/"verify.json"
    if resume:
        result = json.loads(report.read_text())
        assert result["machine"]["binary_sha256"] == hardware(binary)["binary_sha256"]
        if result.get("status") == "failed":
            result.setdefault("previous", []).append(dict(error=result.pop("error"), seeks=result.get("seeks")))
            result.pop("status")
            result.update(resumed=hardware(binary))
    else:
        assert not report.exists()
        result = dict(machine=hardware(binary), bytes=n, frames=info["frames"])
    try:
        print("Preparing independent references", flush=True)
        fixture = prepare(n)
        assert fixture[-1] == info
        if quality:
            reference = json.loads(quality.read_text())
        else:
            reference = experiment("ffmpeg", n)
        assert reference["fixture"] == info and reference["decoder"] == result["machine"]["ffmpeg"]
        result["quality"] = reference
        expected = [captured[k+"_blake3"] for k in ("source", "target")]
        result["blake3"] = expected
        assert inspect(sender, "source", NAME)[1:] == (expected[0], n)
        assert not (sender/NAME).exists()
        save(report, result)

        if "grade" not in result:
            print("Creating lift", flush=True)
            before = inventory(sender)
            out, seconds = run([binary, "dc-shift", NAME, "--from", "source", "-b", "lift", "--policy", "prefix",
                                "--delta", str(LIFT), "--max-dc-error", "0", "--json"], sender)
            result.update(grade=json.loads(out), grade_seconds=seconds,
                          new_objects=increase(before, inventory(sender)))
            save(report, result)
        grade = result["grade"]
        assert grade["frames"] == info["frames"] and grade["input_bytes"] == grade["output_bytes"] == n
        assert grade["max_dc_error"] == grade["rms_dc_error"] == grade["repacked"] == grade["resized"] == 0
        assert grade["shifted"] == grade["slices"] == info["total_slices"]
        assert grade["changed_positions"] == info["different_positions"]
        assert grade["recipe_bytes"] == result["new_objects"]["chunks"]
        assert inspect(sender, "lift", NAME) == ("RecipeV1/assembly", expected[1], n)
        assert not (sender/NAME).exists()
        print("Confirmed", grade, flush=True)

        if not peer.exists():
            peer.mkdir()
            run([binary, "init"], peer)
        with endpoint(binary, folder) as (url, meter):
            action = "set-url" if resume and run([binary, "remote", "list"], peer)[0].strip() else "add"
            run([binary, "remote", action, "origin", url], peer)
            for i, branch in enumerate(["source", "lift"]):
                if branch in result:
                    continue
                print("Transfer", branch, flush=True)
                before = inventory(peer)
                flags = ["--into", "review"]+(["--incremental"] if i else [])
                stats = receive(binary, peer, meter, branch, *flags)
                assert inspect(peer, "review", NAME)[1:] == (expected[i], n)
                repeated = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
                revision = (peer/".dits/refs/heads/review").read_text().strip()
                result[branch] = dict(transfer=stats, repeat=repeated, new_objects=increase(before, inventory(peer)),
                                      revision=revision)
                save(report, result)
        for branch in ["source", "lift"]:
            sync = result[branch]
            assert sync["transfer"]["ref_updated"] and not sync["repeat"]["ref_updated"]
            assert sync["repeat"]["bytes"] == sync["repeat"]["copied"] == 0
            assert sync["transfer"]["bytes"] == sync["new_objects"]["total"]
        assert result["lift"]["new_objects"] == result["new_objects"]
        assert result["lift"]["transfer"]["chunk_bytes"] == grade["recipe_bytes"]
        assert result["source"]["new_objects"] == captured["base_objects"]
        assert not (peer/NAME).exists() or result.get("in_place")
        result["seeks"] = {}
        frames = info["frames"]
        trial = [0, 1, frames//2, frames-2, frames-1]
        trial.extend(random.Random(7231).sample(range(frames), min(frames, count)))
        for kind, branch in enumerate(["source", "lift"]):
            seek(binary, peer, result[branch]["revision"], list(dict.fromkeys(trial)),
                 fixture, reference, kind, result["seeks"], bounded)
            save(report, result)
        if materialize and "in_place" not in result:
            result["in_place"] = apply(binary, peer, result["source"]["revision"], expected, info)
        result.update(status="pass")
    except Exception as exc:
        result.update(status="failed", error=repr(exc)[:900])
        raise
    finally:
        save(report, result)


def compare_reads(folder, binary, output):
    # Use the identical peer revisions and list of seeks as the default
    # run. Require byte-for-byte equality after decoding.
    prior = json.loads((folder/"verify.json").read_text())
    assert prior["status"] == "pass"
    work = {"machine": hardware(binary), "seeks": {}}
    assert work["machine"]["binary_sha256"] == prior["machine"]["binary_sha256"]
    fixture = prepare(prior["bytes"])
    try:
        for i, branch in enumerate(["source", "lift"]):
            cases = prior["seeks"][branch]["cases"]
            seek(binary, folder/"receiver", prior[branch]["revision"], [row["frame"] for row in cases],
                 fixture, prior["quality"], i, work["seeks"], True)
            for old, new in zip(cases, work["seeks"][branch]["cases"], strict=True):
                assert old["decoded_blake3"] == new["decoded_blake3"]
                new["default_response_bytes"] = old["response_bytes"]
        work["status"] = "pass"
    except Exception as exc:
        work.update(status="failed", error=repr(exc)[:900])
        raise
    finally:
        save(output, work)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--quality", type=Path)
    parser.add_argument("--count", type=int, default=8)
    parser.add_argument("--materialize", action="store_true")
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--bounded", action="store_true", help="bound FFmpeg HTTP read-ahead for seeks")
    parser.add_argument("--compare-reads", type=Path, help="repeat a successful trial with bounded reads")
    args = parser.parse_args()
    if args.compare_reads:
        compare_reads(args.directory.resolve(), args.binary.resolve(), args.compare_reads)
    else:
        verify(args.directory.resolve(), args.binary.resolve(), args.quality, args.materialize, args.resume,
               args.count, args.bounded)
