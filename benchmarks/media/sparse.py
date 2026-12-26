"""Real sparse, decimal TB file. Store, commit and undo a 1 MB frame change.

Use a new directory on a filesystem supporting sparse files. The two modes
can run separately. Oracle streams the expected bytes independently. Trial
uses only ordinary CLI commands and file operations, then compares digests.
"""
import argparse
import json
import os
from pathlib import Path
import re
import sys
import time

import blake3
from common import ROOT, hardware, increase, objects, run, save

FRAME = 10**6
BLOCK = bytes(32 << 20)


def sequence(size):
    assert size >= 16 * FRAME and size % (2 * FRAME) == 0
    source = run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                  "testsrc2=size=1000x1000:rate=10", "-frames:v", "3",
                  "-pix_fmt", "gray", "-threads", "1", "-f", "rawvideo", "pipe:1"])[0]
    assert len(source) == 3 * FRAME
    # Leave enough headroom that all one million pixels change by exactly +17.
    source = source.translate(bytes(min(i, 230) for i in range(256)))
    return {0: source[:FRAME], size // 2: source[FRAME:2*FRAME], size - 3*FRAME: source[2*FRAME:]}


def grade(frame):
    return bytes(i + 17 for i in frame)


def oracle(folder, size):
    frames = sequence(size)
    output = {"size": size, "blake3": blake3.__version__}
    for key in ["before", "after"]:
        start = time.monotonic()
        digest = blake3.blake3()
        position = 0
        for offset, data in [*frames.items(), (size, b"")]:
            while position < offset:
                n = min(len(BLOCK), offset - position)
                digest.update(memoryview(BLOCK)[:n])
                position += n
            if key == "after" and offset == max(frames):
                data = grade(data)
            digest.update(data)
            position += len(data)
        assert position == size
        output[key] = {"blake3": digest.hexdigest(), "seconds": time.monotonic() - start}
        print(key, output[key], flush=True)
        save(folder / "sparse-reference.json", output)


def trial(folder, size, binary):
    work = folder / "working"
    work.mkdir()
    path = work / "sparse.gray"
    report = folder / "sparse.json"
    frames = sequence(size)
    at = max(frames)
    data = grade(frames[at])
    metrics = {"machine": hardware(binary), "size": size, "offset": at, "frame_size": FRAME,
               "nonempty_frames": list(frames), "timings_seconds": {}}

    def dits(*args):
        print("dits", *args, flush=True)
        stdout, elapsed = run([binary, *args], work)
        command = " ".join(args)
        metrics["timings_seconds"].setdefault(command, []).append(elapsed)
        save(report, metrics)
        return stdout

    def stored(kind, oid):
        raw = (work / ".dits/objects" / kind / oid[:2] / oid[2:]).read_bytes()
        if kind != "commits":
            assert blake3.blake3(raw).hexdigest() == oid
        return json.loads(raw)

    def inspect():
        head = (work / ".dits/refs/heads/main").read_text().strip()
        commit = stored("commits", head)
        tree = stored("manifests", bytes(commit["manifest"]).hex())
        entry = tree["entries"][path.name]
        assert entry["size"] == size and entry["storage"] == "RecipeV1"
        return bytes(entry["content_hash"]).hex()

    try:
        with path.open("xb") as fp:
            fp.truncate(size)
            assert path.stat().st_blocks * 512 < 16 << 20
            for offset, frame in frames.items():
                fp.seek(offset)
                fp.write(frame)
            fp.flush()
            os.fsync(fp.fileno())
        original = path.stat()
        metrics["initial_allocation_bytes"] = original.st_blocks * 512
        dits("init")
        baseline = objects(work)
        dits("add", path.name)
        dits("commit", "-m", "master")
        metrics["source_blake3"] = inspect()
        dits("branch", "master-copy")
        master = objects(work)
        metrics["original_object_bytes"] = increase(baseline, master)
        with path.open("r+b") as fp:
            fp.seek(at)
            fp.write(data)
            fp.flush()
            os.fsync(fp.fileno())
        metrics["stage"] = dits("add", path.name).decode().strip()
        dits("commit", "-m", "single-frame")
        metrics["target_blake3"] = inspect()
        metrics["edit_object_bytes"] = increase(master, objects(work))
        for branch, expected in [("master-copy", frames[at]), ("main", data)]:
            output = dits("restore", "--in-place", "--source", branch, path.name)
            changed = int(re.search(rb"(\d+) bytes written to media", output)[1])
            assert changed == FRAME
            current = path.stat()
            assert (current.st_ino, current.st_dev, current.st_size) == (original.st_ino, original.st_dev, size)
            assert current.st_blocks * 512 < 16 << 20
            with path.open("rb") as fp:
                for offset, frame in frames.items():
                    fp.seek(offset)
                    assert fp.read(FRAME) == (expected if offset == at else frame)
                for offset in [FRAME, at - FRAME, at + FRAME, size - FRAME]:
                    fp.seek(offset)
                    assert fp.read(FRAME) == bytes(FRAME)
            metrics[branch] = {"application_media_bytes_written": changed, "inode_unchanged": True,
                               "allocation_bytes": current.st_blocks * 512}
        reference = json.loads((folder / "sparse-reference.json").read_text())
        metrics["reference"] = reference
        assert reference["size"] == size
        assert reference["before"]["blake3"] == metrics["source_blake3"]
        assert reference["after"]["blake3"] == metrics["target_blake3"]
        metrics["status"] = "pass"
    except Exception as error:
        metrics["status"] = "failed"
        metrics["error"] = str(error)
        raise
    finally:
        save(report, metrics)
    print(report, flush=True)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("This experiment requires Python assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["oracle", "trial"])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--size", type=int, default=10**12)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/dits")
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    if args.mode == "oracle":
        oracle(args.directory.resolve(), args.size)
    else:
        trial(args.directory.resolve(), args.size, args.binary.resolve())
