"""Exact whole-file and decoded-frame checks on the full FourPeople clip.

A short rehearsal uses only the first 30 frames of a verified Xiph prefix.
No media, patches containing source samples or content URLs are published.
"""
import argparse
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np

from common import hardware, increase, objects, run, save
from fixtures import translate
from network import endpoint, receive
from public_inputs import INPUTS, verify_file
from recorded import FRAME, SAMPLES, WIDTH, HEIGHT
from simulate import inspect

NAME = "camera.y4m"


def make_reference(folder, output, short):
    source = "FourPeople.y4m" if short else "FourPeople-full.y4m"
    verify_file(folder, source)
    count = 30 if short else 601
    keys = [(0, (17, -4, 6, 12)), (count//2, (-15, 11, 8, -6)), (count-1, (3, 25, 19, 2))]
    hashes = {name: blake3.blake3() for name in ("main", "lift", "gradient")}
    digests = {name: [] for name in hashes}
    changed = {name: 0 for name in hashes}
    curve = translate(17)
    dy, dx = HEIGHT-1, WIDTH-1
    y, x = np.ogrid[:HEIGHT, :WIDTH]
    weights = [(dy-y)*(dx-x), (dy-y)*x, y*(dx-x), y*x]
    # Exact signed integer bilinear + temporal interpolation. Keep rational
    # endpoints until the final rounding. No Dits code or rendered output
    # contributes to the expected files.
    with (folder/source).open("rb") as stream, output.open("xb") as out:
        header = stream.readline(128)
        assert header.startswith(b"YUV4MPEG2 W1280 H720 F60:1 ")
        for value in hashes.values():
            value.update(header)
        out.write(header)
        for i in range(count):
            marker = stream.readline(256)
            assert marker == b"FRAME\n"
            frame = stream.read(FRAME)
            assert len(frame) == FRAME
            out.write(marker)
            out.write(frame)
            luma = frame[:SAMPLES]
            chroma = frame[SAMPLES:]
            lift = luma.translate(curve)+chroma
            (a, left), (b, right) = keys[:2] if i < count//2 else keys[1:]
            num = sum(w*((b-i)*p+(i-a)*q) for p, q, w in zip(left, right, weights))
            den = dx*dy*(b-a)
            value = np.frombuffer(luma, np.uint8).reshape(HEIGHT, WIDTH)
            after = (value+(2*num+den)//(2*den)).clip(0, 255).astype(np.uint8)
            gradient = after.tobytes()+chroma
            changed["lift"] += SAMPLES-luma.count(255)
            changed["gradient"] += int(np.count_nonzero(after != value))
            for k, data in zip(hashes, (frame, lift, gradient)):
                hashes[k].update(marker)
                hashes[k].update(data)
                digests[k].append(hashlib.sha256(data).hexdigest())
            if (i+1)%100 == 0:
                print("reference", i+1, "frames", flush=True)
        if not short:
            assert not stream.read(1)
    return {"input": source, "input_sha256": INPUTS[source]["sha256"], "frames": count,
            "size": output.stat().st_size, "width": WIDTH, "height": HEIGHT,
            "header_bytes": len(header), "chroma_bytes_per_frame": FRAME-SAMPLES,
            "lift": 17, "gradient_keys": keys, "different_positions": changed,
            "blake3": {k: h.hexdigest() for k, h in hashes.items()}, "frame_sha256": digests,
            "distinct_frames": {k: len(set(rows)) for k, rows in digests.items()}}


def decode(binary, peer, branch, expected):
    clock = time.monotonic()
    with subprocess.Popen([binary, "cat", NAME, "-s", branch], cwd=peer, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE) as cat:
        try:
            ff = subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "1",
                                 "-filter_threads", "1", "-f", "yuv4mpegpipe", "-i", "pipe:0",
                                 "-fps_mode", "passthrough", "-pix_fmt", "yuv420p", "-threads", "1",
                                 "-c:v", "rawvideo", "-f", "framehash", "-hash", "sha256", "-"],
                                stdin=cat.stdout, stdout=subprocess.PIPE, check=True)
        finally:
            cat.stdout.close()
        assert cat.wait() == 0
    actual = [row.split(",")[-1].strip() for row in ff.stdout.decode().splitlines() if row and not row.startswith("#")]
    assert actual == expected, "decoded frames differ"
    return {"seconds": time.monotonic()-clock, "all_frames_match": True, "decoded_frames": len(actual)}


def test(binary, folder, inputs, short):
    folder.mkdir(parents=True, exist_ok=False)
    result = {"machine": hardware(binary), "python_blake3": blake3.__version__, "numpy": np.__version__,
              "short": short, "steps": {}, "grades": {}, "http": {}}
    report = folder/"camera.json"
    try:
        with TemporaryDirectory() as td:
            root = Path(td)
            if shutil.disk_usage(root).free < (512 << 20 if short else 4 << 30):
                raise RuntimeError("insufficient temporary space")
            sender = root/"sender"
            peer = root/"peer"
            sender.mkdir()
            peer.mkdir()
            path = sender/NAME
            steps = result["steps"]
            start = time.monotonic()
            oracle = result["oracle"] = make_reference(inputs, path, short)
            steps["reference_seconds"] = time.monotonic()-start
            save(report, result)
            size = oracle["size"]
            initial = path.stat()
            for repo in (sender, peer):
                run([binary, "init"], repo)

            def dits(label, *args):
                print(label, *args, flush=True)
                output, steps[label+"_seconds"] = run([binary, *map(str, args)], sender)
                return output

            blank = objects(sender)
            dits("base_add", "add", NAME)
            dits("base_commit", "commit", "-m", "verified original")
            result["original_objects"] = increase(blank, objects(sender))
            assert inspect(sender, "main", NAME)[1:] == (oracle["blake3"]["main"], size)
            index = (sender/".dits/index").read_bytes()
            head = (sender/".dits/refs/heads/main").read_bytes()
            before = objects(sender)
            for label in ("lift", "gradient"):
                flags = ["--brightness", "17"] if label == "lift" else [
                    v for t, values in oracle["gradient_keys"]
                    for v in ("--key", str(t)+":"+",".join(map(str, values)))]
                msg = dits(label, "grade", NAME, "-b", label, "--format", "y4m", *flags)
                kinds, digest, length = inspect(sender, label, NAME)
                assert (digest, length) == (oracle["blake3"][label], size)
                assert digest in msg.decode()
                new = objects(sender)
                costs = increase(before, new)
                result["grades"][label] = {"strategy": kinds, "new_objects": costs,
                                           "recipe_bytes": int(re.search(rb"(\d+) recipe bytes", msg)[1])}
                assert costs["chunks"] == result["grades"][label]["recipe_bytes"] < 512
                before = new
                save(report, result)
            assert (sender/".dits/index").read_bytes() == index
            assert (sender/".dits/refs/heads/main").read_bytes() == head
            assert (path.stat().st_ino, path.stat().st_mtime_ns) == (initial.st_ino, initial.st_mtime_ns)
            result["grades_preserved_master_and_index"] = True
            with endpoint(binary, root) as (url, meter):
                run([binary, "remote", "add", "origin", url], peer)
                for label in ("main", "lift", "gradient"):
                    print("HTTP receiver", label, flush=True)
                    flags = ["--into", "review-"+label]
                    item = result["http"][label] = {}
                    stats = item["transfer"] = receive(binary, peer, meter, label, *flags)
                    item["repeat"] = receive(binary, peer, meter, label, *flags, "--max-bytes", "0")
                    assert item["repeat"]["bytes"] == item["repeat"]["copied"] == 0
                    if label != "main":
                        assert stats["bytes"] == result["grades"][label]["new_objects"]["total"]
                        assert stats["copied"] == 3
                    assert not (peer/NAME).exists()
                    item["decode"] = decode(binary, peer, "review-"+label, oracle["frame_sha256"][label])
                    save(report, result)
            # First two writes are an apply + undo on one disposable, fully
            # allocated working file. The verified corpus is never modified.
            for operation, source, target in (("apply", "main", "lift"), ("undo", "lift", "main")):
                msg = dits(operation, "restore", "--in-place", "--stream", "--basis", source, "--source", target, NAME)
                amount = int(re.search(rb"(\d+) bytes written", msg)[1])
                assert amount == oracle["different_positions"]["lift"]
                current = path.stat()
                assert (current.st_size, current.st_dev, current.st_ino) == (size, initial.st_dev, initial.st_ino)
                assert (sender/".dits/index").read_bytes() == index
                assert (sender/".dits/refs/heads/main").read_bytes() == head
                with path.open("rb") as stream:
                    assert hashlib.file_digest(stream, blake3.blake3).hexdigest() == oracle["blake3"][target]
                result[operation] = {"bytes_written": amount, "same_inode": True,
                                     "journal_bytes": int(re.search(rb"(\d+)-byte recovery journal", msg)[1])}
                save(report, result)
            # Model another editor doing the same operation. Write the
            # reference directly, under its own accounting, with no Dits
            # recipe hints given to add. The exact program already exists.
            table = translate(17)
            with path.open("r+b") as edited:
                for i in range(oracle["frames"]):
                    start = oracle["header_bytes"]+i*(FRAME+6)+6
                    edited.seek(start)
                    luma = edited.read(SAMPLES)
                    edited.seek(start)
                    edited.write(luma.translate(table))
            dits("external_add", "add", NAME)
            dits("external_commit", "commit", "-m", "editor output")
            strategy, digest, length = inspect(sender, "main", NAME)
            assert (digest, length) == (oracle["blake3"]["lift"], size)
            delta = increase(before, objects(sender))
            result["external"] = {"new_objects": delta, "strategy": strategy}
            assert delta.get("chunks", 0) == 0 and strategy == result["grades"]["lift"]["strategy"]
            result["status"] = "pass"
    except Exception as error:
        result.update(status="failed", error=f"{type(error).__name__} {str(error)[:800]}")
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--short", action="store_true")
    args = parser.parse_args()
    test(args.binary.resolve(), args.directory.resolve(), args.inputs.resolve(), args.short)
