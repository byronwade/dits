"""Fully allocated raw YUV422p, all frames distinct. Measure initial import,
the grade, the actual in-place write, a separate HTTP receiver, and undo.

Default needs at least 16 GiB free temporarily. Use --frames 32 for a small
rehearsal. Data and both repositories are disposed after verification.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time

import blake3

from common import hardware, increase, objects, run, save
from network import endpoint, receive

W, H = 2048, 1024
Y = W*H
FRAME = Y*2
LIFT = 17
LUT = bytes(min(255, x+LIFT) for x in range(256))
NAME = "picture.yuv"


def create(path, count):
    start = time.monotonic()
    source, grade = blake3.blake3(), blake3.blake3()
    digests = []
    changed = 0
    cmd = ["ffmpeg", "-nostdin", "-loglevel", "error", "-threads", "1", "-filter_threads", "1",
           "-f", "lavfi", "-i", f"testsrc2=size={W}x{H}:rate=25", "-frames:v", str(count),
           "-pix_fmt", "yuv422p", "-threads", "1", "-f", "rawvideo", "pipe:1"]
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, stdin=subprocess.DEVNULL) as ff:
        try:
            with path.open("xb") as out:
                for i in range(count):
                    data = ff.stdout.read(FRAME)
                    assert len(data) == FRAME
                    assert out.write(data) == FRAME
                    before = data[:Y]
                    after = before.translate(LUT)
                    changed += Y-before.count(255)
                    source.update(data)
                    grade.update(after)
                    grade.update(data[Y:])
                    digests.append([blake3.blake3(data).hexdigest(),
                                    blake3.blake3(after+data[Y:]).hexdigest()])
                    if (i+1) % 128 == 0:
                        print(i+1, "unique-frame candidates", flush=True)
                out.flush()
                os.fsync(out.fileno())
            assert not ff.stdout.read(1) and ff.wait() == 0
        finally:
            if ff.poll() is None:
                ff.kill()
                ff.wait()
    return {"frames": count, "source": source.hexdigest(), "target": grade.hexdigest(),
            "frame_blake3": digests, "different_bytes": changed, "frame_bytes": FRAME,
            "distinct_originals": len({x[0] for x in digests}), "distinct_graded": len({x[1] for x in digests}),
            "create_oracle_seconds": time.monotonic()-start}


def trial(binary, folder, frames, network):
    size = FRAME * frames
    folder.mkdir(parents=True)
    report = folder / "dense.json"
    result = {"machine": hardware(binary), "python_blake3": blake3.__version__,
              "size": size, "width": W, "height": H, "delta": LIFT, "network": network}
    try:
        with TemporaryDirectory(dir=folder) as td:
            tmp = Path(td)
            assert shutil.disk_usage(tmp).free >= (4 if network else 3)*size
            sender = tmp / "sender"
            sender.mkdir()
            path = sender / NAME
            run([binary, "init"], sender)
            print("Generating", size, "dense bytes", flush=True)
            oracle = result["oracle"] = create(path, frames)
            start_stat = path.stat()
            result["initial_allocation"] = start_stat.st_blocks*512
            assert result["initial_allocation"] >= size and start_stat.st_size == size
            save(report, result)
            baseline = objects(sender)

            def dits(*args):
                print("dits", *args, flush=True)
                return run([binary, *map(str, args)], sender)

            _, result["add_seconds"] = dits("add", NAME)
            _, result["commit_seconds"] = dits("commit", "-m", "uncompressed original")
            before = objects(sender)
            result["base_objects"] = increase(baseline, before)
            index = (sender / ".dits/index").read_bytes()
            master = (sender / ".dits/refs/heads/main").read_bytes()
            output, seconds = dits("cat", NAME, "--verify-only")
            assert output.decode().split() == [oracle["source"], str(size)]
            result["base_verified_seconds"] = seconds
            save(report, result)
            output, seconds = dits("edit", NAME, "-b", "light", "--brightness", LIFT, "--layout", "yuv422p",
                                   "--width", W, "--height", H)
            result.update(grade_seconds=seconds, recipe_bytes=int(re.search(rb"(\d+) recipe bytes", output)[1]),
                          grade_objects=increase(before, objects(sender)))
            assert oracle["target"] in output.decode()
            assert result["grade_objects"]["chunks"] == result["recipe_bytes"]
            assert path.stat().st_mtime_ns == start_stat.st_mtime_ns
            save(report, result)

            def update(old, new, column):
                message, duration = dits("restore", "--in-place", "--stream", "--basis", old,
                                         "--source", new, NAME)
                stats = {"seconds": duration, "bytes_written": int(re.search(rb"(\d+) bytes written", message)[1]),
                         "journal_bytes": int(re.search(rb"(\d+)-byte recovery journal", message)[1]),
                         "allocation": path.stat().st_blocks*512}
                assert stats["bytes_written"] == oracle["different_bytes"]
                actual = path.stat()
                assert (actual.st_dev, actual.st_ino, actual.st_size) == (start_stat.st_dev, start_stat.st_ino, size)
                assert (sender / ".dits/index").read_bytes() == index
                assert (sender / ".dits/refs/heads/main").read_bytes() == master
                whole = blake3.blake3()
                clock = time.monotonic()
                with path.open("rb") as f:
                    for pair in oracle["frame_blake3"]:
                        data = f.read(FRAME)
                        whole.update(data)
                        assert blake3.blake3(data).hexdigest() == pair[column]
                    assert not f.read(1)
                stats.update(verification_seconds=time.monotonic()-clock, file_blake3=whole.hexdigest(),
                             all_frames_match=True, inode_unchanged=True, index_and_branch_unchanged=True)
                assert stats["file_blake3"] == oracle[["source", "target"][column]]
                return stats

            result["apply"] = update("main", "light", 1)
            save(report, result)
            if network:
                peer = tmp / "receiver"
                peer.mkdir()
                run([binary, "init"], peer)
                with endpoint(binary, tmp) as (url, meter):
                    run([binary, "remote", "add", "origin", url], peer)
                    print("Separate HTTP receiver, original", flush=True)
                    transfer = result["http"] = {}
                    transfer["original"] = receive(binary, peer, meter, "main", "--into", "review")
                    save(report, result)
                    print("Separate HTTP receiver, grade", flush=True)
                    flags = ["--into", "review", "--incremental"]
                    transfer["grade"] = receive(binary, peer, meter, "light", *flags)
                    transfer["repeat"] = receive(binary, peer, meter, "light", *flags, "--max-bytes", "0")
                    assert transfer["grade"]["bytes"] == result["grade_objects"]["total"]
                    assert transfer["grade"]["verified_file_bytes"] == size
                    assert transfer["repeat"]["copied"] == transfer["repeat"]["bytes"] == 0
                    assert not (peer/NAME).exists()
                    for i in (0, frames//2, frames-1):
                        actual, _ = run([binary, "cat", NAME, "-s", "review",
                                         "--offset", str(i*FRAME), "--length", str(FRAME)], peer)
                        assert blake3.blake3(actual).hexdigest() == oracle["frame_blake3"][i][1]
                    transfer["frame_checks"] = 3
                    save(report, result)
            result["undo"] = update("light", "main", 0)
            result["status"] = "pass"
    except Exception as error:
        result.update(status="failed", error=str(error)[:900])
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--frames", type=int, default=1024)
    parser.add_argument("--network", action="store_true")
    args = parser.parse_args()
    if args.frames < 1:
        parser.error("expected positive frame count")
    trial(args.binary.resolve(), args.directory.resolve(), args.frames, args.network)
