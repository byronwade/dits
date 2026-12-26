"""Try real read-only mounts of the TB experiment. Report unsupported hosts."""
import argparse
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile
import time

from common import hardware, ROOT, run, save
from reference import BRIGHTNESS, FRAME, SIZE


def check(folder, binary, branch):
    output = folder / f"mount-{branch}.json"
    work = folder / "sender"
    tile = (folder / "loop.yuv").read_bytes()
    result = {"machine": hardware(binary), "branch": branch, "seed": 195303, "reads": 0}
    with tempfile.TemporaryDirectory(dir=folder) as root:
        view = Path(root)
        process = subprocess.Popen([binary, "mount", view, "--commit", branch, "--cache-mb", "16"],
                                   cwd=work, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 30
            while not os.path.ismount(view):
                if process.poll() is not None:
                    raise RuntimeError("the mount command stopped before mounting")
                if time.monotonic() > deadline:
                    raise RuntimeError("the mount did not become ready")
                time.sleep(0.05)
            path = view / "loop.yuv"
            info = path.stat()
            assert info.st_size == SIZE and info.st_mode & 0o222 == 0
            result.update(logical_bytes=info.st_size, writable_bits=info.st_mode & 0o222)
            rng = random.Random(result["seed"])
            offsets = [0, FRAME // 2 - 1, FRAME - 1, len(tile) - 1, SIZE - 4096, SIZE - 1, SIZE]
            offsets.extend(rng.randrange(SIZE) for _ in range(249))
            with path.open("rb", buffering=0) as fp:
                for pos in offsets:
                    expected = bytes(min(255, tile[i % len(tile)] +
                                         (BRIGHTNESS if branch == "grade" and i % FRAME < FRAME // 2 else 0))
                                     for i in range(pos, min(pos + 4096, SIZE)))
                    start = time.perf_counter()
                    data = os.pread(fp.fileno(), 4096, pos)
                    result.setdefault("read_seconds", []).append(round(time.perf_counter()-start, 6))
                    assert data == expected, pos
                    result["reads"] += 1
            result["status"] = "pass"
        except Exception as error:
            result["status"] = "failed"
            result["error"] = str(error)
            raise
        finally:
            if os.path.ismount(view):
                try:
                    run([binary, "unmount", view], work)
                except Exception:
                    run(["fusermount3", "-u", view], work)
            if process.poll() is None and not os.path.ismount(view):
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.terminate()
            _, stderr = process.communicate(timeout=10)
            if stderr:
                result["stderr"] = stderr.decode(errors="replace").replace(root, "<mount>")[:1024]
            save(output, result)
    print(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("branch", choices=["movie", "grade"])
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/dits")
    args = parser.parse_args()
    check(args.directory.resolve(), args.binary.resolve(), args.branch)
