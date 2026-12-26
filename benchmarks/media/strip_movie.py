"""Send an actual stream of a trillion non-sparse bytes to Dits.

Each frame is a synchronous four-panel 2000x2000, 8-bit monochrome test
pattern. Its strips have pairwise-coprime cycle lengths so that no two
composite frames repeat within the movie. There are only 92 distinct
1 MB source strips. This exercises large ingest, verification, repeated
blocks and addressing; it is not a storage estimate for camera footage.
"""
import argparse
import json
import math
from pathlib import Path
import random
import re
import subprocess
import sys
import time
import blake3

from common import hardware, run, save, objects as inventory, increase

CYCLES = [19, 21, 23, 29]
PANEL_SIZE = 1_000_000
WIDTH = 2000
HEIGHT = 2000
FRAME = WIDTH*HEIGHT
DELTA = 11
LUT = bytes(min(x+DELTA, 255) for x in range(256))


def panels():
    all_panels = []
    for cycle, filtergraph in zip(CYCLES, ["null", "hflip", "negate", "vflip"]):
        buf = run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                   "testsrc2=size=2000x500:rate=25", "-vf", filtergraph, "-frames:v", str(cycle),
                   "-pix_fmt", "gray", "-threads", "1", "-f", "rawvideo", "pipe:1"])[0]
        assert len(buf) == cycle*PANEL_SIZE
        frames = [buf[i:i+PANEL_SIZE] for i in range(0, len(buf), PANEL_SIZE)]
        assert len(set(frames)) == cycle
        all_panels.append(frames)
    assert len(set(panel for group in all_panels for panel in group)) == sum(CYCLES)
    return all_panels


def content(groups, index):
    return b"".join(g[index % len(g)] for g in groups)


def trial(folder, binary, frames):
    folder.mkdir(parents=True)
    assert 1 <= frames <= math.lcm(*CYCLES)
    sender = folder / "sender"
    sender.mkdir()
    report = folder / "strip-movie.json"
    data = {"machine": hardware(binary), "width": WIDTH, "height": HEIGHT, "frames": frames,
            "bytes": frames*FRAME, "cycles": CYCLES, "cycle_frames": math.lcm(*CYCLES),
            "panel_bytes": PANEL_SIZE, "blake3": blake3.__version__, "brightness": DELTA}
    try:
        source = panels()
        after = [[strip.translate(LUT) for strip in group] for group in source]
        for group in after:
            assert len(set(group)) == len(group)
        # Equality of two composite frames would require identical indices
        # modulo each period, hence equal indices throughout this interval.
        data["distinct_source_and_graded_frames"] = frames
        data["distinct_source_panels"] = sum(CYCLES)
        data["different_positions"] = sum(
            (PANEL_SIZE-b.count(255))*(frames//len(g)+int(i < frames % len(g)))
            for g in source for i,b in enumerate(g))
        data["source_panel_blake3"] = [[blake3.blake3(b).hexdigest() for b in g] for g in source]
        save(report, data)
        run([binary, "init"], sender)
        before = inventory(sender)
        base_id, target_id = blake3.blake3(), blake3.blake3()
        start = time.monotonic()
        cmd = [binary, "capture", "split.gray", "-b", "source", "--bytes", str(data["bytes"]),
               "--block-bytes", str(PANEL_SIZE)]
        print("Sending", data["bytes"], "bytes through stdin", flush=True)
        with subprocess.Popen(cmd, cwd=sender, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                for frame in range(frames):
                    for originals, grades in zip(source, after):
                        pos = frame % len(originals)
                        buf = originals[pos]
                        base_id.update(buf)
                        target_id.update(grades[pos])
                        assert proc.stdin.write(buf) == len(buf)
                    if (frame+1) % 12500 == 0:
                        print(frame+1, "frames", (frame+1)*FRAME, "bytes sent", flush=True)
                proc.stdin.close()
            except BrokenPipeError:
                raise RuntimeError(proc.stderr.read().decode(errors="replace")[:1200])
            assert proc.wait() == 0, proc.stderr.read().decode(errors="replace")[:1200]
            message = proc.stdout.read().decode()
        data.update(capture_and_oracles_seconds=time.monotonic()-start, base_blake3=base_id.hexdigest(),
                    grade_blake3=target_id.hexdigest(), capture=message.strip())
        assert base_id.hexdigest() in message
        base = inventory(sender)
        data["base_objects"] = increase(before, base)
        save(report, data)
        print("Capture verified, making grade", flush=True)
        output, seconds = run([binary, "edit", "split.gray", "--from", "source", "-b", "grade",
                               "--brightness", str(DELTA), "--layout", "gray8", "--width", str(WIDTH),
                               "--height", str(HEIGHT)], sender)
        data["grade_seconds"] = seconds
        data["grade_objects"] = increase(base, inventory(sender))
        data["grade"] = output.decode().strip()
        save(report, data)
        assert target_id.hexdigest() in data["grade"]
        assert data["grade_objects"]["chunks"] == int(re.search(rb"(\d+) recipe bytes", output)[1])
        assert not (sender/"split.gray").exists()
        data["flat_file_materialized"] = False
        rng = random.Random(72409)
        seeks = []
        for i in [0, 1, 19, 23, 29, 89, frames-1, *[rng.randrange(frames) for _ in range(25)]]:
            if i >= frames:
                continue
            actual, duration = run([binary, "cat", "split.gray", "-s", "grade",
                                    "--offset", str(i*FRAME), "--length", str(FRAME)], sender)
            assert actual == content(after, i), i
            seeks.append({"frame": i, "elapsed_seconds": duration})
        data["checked_frames"] = seeks
        data["status"] = "pass"
    except Exception as error:
        data.update(status="failed", error=str(error))
        raise
    finally:
        save(report, data)
    print(report, flush=True)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--frames", type=int, default=250_000)
    args = parser.parse_args()
    trial(args.directory.resolve(), args.binary.resolve(), args.frames)
