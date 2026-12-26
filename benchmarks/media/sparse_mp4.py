"""Real sparse MP4 with a control in the last 256 bytes.

An offset and physical update test. Almost all bytes are in a free box.
The separate slices_large.py test fills the space with video samples.
Use Linux with SEEK_DATA/SEEK_HOLE. All inputs are controlled fixtures.
"""
import argparse
import errno
import json
import os
from pathlib import Path
import re
import subprocess
import time

import blake3

from common import hardware, increase, run, save
from simulate import inspect, inventory
from slices import W, H, FRAME, STEP, cameras, picture, digest
from slices_large import BLOCK, NAME, TB, make_header
from weighted import control


def layout(pool, size, frames):
    spec = json.loads((pool/"slices.json").read_text())
    assert spec["size"] == [W, H]
    slices = {(s["row"], s["phase"]): s for s in spec["slices"]}
    parts, sizes, changed = [], [], 0
    for i in range(frames):
        total = 0
        for row in range(4):
            s = slices[row, i]
            buf = (pool/f"{row}-{i}.bin").read_bytes()
            assert digest(buf) == s["nal_blake3"]
            parts.append(buf)
            total += len(buf)
            changed += s["changed"]
        sizes.append(total)
    display = bytes.fromhex(spec["display"][0])
    assert display[9:12] == control(0)
    assert display[:9]+control(STEP)+display[12:] == bytes.fromhex(spec["display"][1])
    start = size-sum(sizes)-len(display)
    head, hole, media = make_header((pool/"first.mp4").read_bytes(), sizes, len(display), start, sparse=True)
    assert len(head)+hole+len(media) == start
    blocks = [head, bytes(BLOCK)]
    repeats, tail = divmod(hole, BLOCK)
    order = [0]+[1]*repeats
    for b in [bytes(tail), media, *parts, display]:
        if b:
            order.append(len(blocks))
            blocks.append(b)
    assert sum(len(blocks[i]) for i in order) == size
    return head, hole, media+b"".join(parts), display, blocks, order, changed


def confirm_hole(f, first, end):
    # Some filesystems allocate extra blocks around each write. Read
    # every reported data extent in the padding and require zero bytes.
    n = 0
    while first < end:
        try:
            offset = os.lseek(f.fileno(), first, os.SEEK_DATA)
        except OSError as e:
            if e.errno == errno.ENXIO:
                break
            raise
        if offset >= end:
            break
        stop = min(end, os.lseek(f.fileno(), offset, os.SEEK_HOLE))
        assert first <= offset < stop
        n += stop-offset
        assert n <= 16 << 20
        assert os.pread(f.fileno(), stop-offset, offset) == bytes(stop-offset)
        first = stop
    return n


def trial(folder, binary, pool, inputs, total, count, decoders, resume):
    root = folder/"sender"
    report = folder/"sparse-mp4.json"
    target = root/NAME
    head, hole, media, display, blocks, order, changed = layout(pool, total, count)
    start = len(head)+hole
    pointer = total-len(display)+9
    zero = bytearray(display)
    known = cameras(inputs)
    if resume:
        result = json.loads(report.read_text())
        assert (total, count, hole, pointer) == tuple(result[k] for k in ("bytes", "frames", "hole", "control_at"))
        assert result["pool"] == [digest(b) for b in blocks]
        if "error" in result:
            result.setdefault("past", []).append(result.pop("error"))
        result.pop("status", None)
        result["resume_machine"] = hardware(binary)
    else:
        root.mkdir(parents=True)
        run([binary, "init"], root)
        result = dict(machine=hardware(binary), frames=count, width=W, height=H,
                      bytes=total, hole=hole, pool=[digest(b) for b in blocks],
                      control_at=pointer, changed_luma=changed, versions=[], checks={})
        save(report, result)

    def shown(tag):
        d = zero.copy()
        d[9:12] = control(tag)
        return bytes(d)

    def check(tag, action):
        begin = time.monotonic()
        st = target.stat()
        assert st.st_size == total and st.st_ino == result["inode"] and st.st_dev == result["device"]
        with target.open("rb", buffering=0) as f:
            assert os.pread(f.fileno(), len(head), 0) == head
            n = confirm_hole(f, len(head), start)
            assert f.seek(start) == start
            assert f.read(len(media)) == media
            assert f.read(len(display)+1) == shown(tag)
        expected = b"".join(picture(known, i, tag) for i in range(count))
        assert len(expected) == FRAME*count
        checks = []
        for cmd in decoders:
            output, elapsed = run([cmd, "-v", "error", "-nostdin", "-xerror", "-threads", "1", "-i", target,
                                   "-fps_mode", "passthrough", "-threads", "1", "-pix_fmt", "yuv420p",
                                   "-f", "rawvideo", "pipe:1"], timeout=300)
            checks.append(dict(decoder=cmd, seconds=elapsed, blake3=digest(output), match=expected==output))
            assert checks[-1]["match"]
        result["checks"][action] = dict(tag=tag, padding_read=n, allocated=st.st_blocks*512, same_inode=True,
                                        decoded=checks, expected=digest(expected), file=result["blake3"][str(tag)],
                                        seconds=time.monotonic()-begin)
        print(action, tag, "same inode, byte and pixel checks passed", flush=True)
        save(report, result)

    try:
        if "inode" not in result:
            with target.open("xb") as f:
                f.write(head)
                f.seek(start)
                f.write(media)
                f.write(display)
                f.flush()
                os.fsync(f.fileno())
            st = target.stat()
            assert st.st_size == total and st.st_blocks*512 < 256 << 20
            result.update(inode=st.st_ino, device=st.st_dev, allocated=st.st_blocks*512)
            save(report, result)
        if "blake3" not in result:
            print("Independent complete prefix hash", flush=True)
            began = time.monotonic()
            h = blake3.blake3()
            for i, slot in enumerate(order[:-1]):
                h.update(blocks[slot])
                if i and i % 10000 == 0:
                    print(i, "blocks", flush=True)
            result["blake3"] = {}
            for tag in (0, STEP, -13):
                version = h.copy()
                version.update(shown(tag))
                result["blake3"][str(tag)] = version.hexdigest()
            result["hash_seconds"] = time.monotonic()-began
            save(report, result)

        if "initial" not in result["checks"]:
            check(0, "initial")
        hashes = result["blake3"]
        if "capture" not in result:
            print("Capturing entire indexed file", flush=True)
            path = folder/"order.json"
            save(path, dict(lengths=list(map(len, blocks)), order=order))
            before = inventory(root)
            began = time.monotonic()
            command = [binary, "capture", NAME, "-b", "original", "--bytes", str(total),
                       "--expect", hashes["0"], "--sequence", path, "--build-index"]
            got = subprocess.run(command, cwd=root, input=b"".join(blocks), capture_output=True)
            if got.returncode:
                raise ValueError(got.stderr.decode(errors="replace")[:800])
            result["capture"] = dict(objects=increase(before, inventory(root)), seconds=time.monotonic()-began,
                                     output=got.stdout.decode().strip(), input_bytes=sum(map(len, blocks)))
            save(report, result)
        assert inspect(root, "original", NAME)[1:] == (hashes["0"], total)
        for branch, tag in (("lift", STEP), ("dark", -13)):
            if branch not in result:
                before = inventory(root)
                output, elapsed = run([binary, "relight", NAME, "--from", "original", "-b", branch,
                                       "--offset", str(tag), "--indexed", "--json"], root)
                grade = json.loads(output)
                assert grade["shared_slots"] == 1 and grade["changed_frames"] == count
                result[branch] = dict(grade=grade, seconds=elapsed, objects=increase(before, inventory(root)))
                save(report, result)
            assert inspect(root, branch, NAME)[1:] == (hashes[str(tag)], total)
            for undo in [False, True]:
                label = ("undo-" if undo else "apply-")+branch
                old, new = (branch, "original") if undo else ("original", branch)
                if not any(v["action"] == label for v in result["versions"]):
                    output, elapsed = run([binary, "restore", "--in-place", "--basis", old, "--source", new, NAME], root)
                    written = int(re.search(rb"(\d+) bytes written", output)[1])
                    assert written == sum(a != b for a, b in zip(control(tag), control(0)))
                    result["versions"].append(dict(action=label, written=written, seconds=elapsed))
                    save(report, result)
                if label not in result["checks"]:
                    check(0 if undo else tag, label)
        result["status"] = "pass"
    except Exception as exc:
        result.update(status="failed", error=repr(exc)[:1000])
        raise
    finally:
        save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions.")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory", type=Path)
    p.add_argument("--binary", required=True, type=Path)
    p.add_argument("--pool", required=True, type=Path)
    p.add_argument("--inputs", required=True, type=Path)
    p.add_argument("--decoder", action="append", default=["ffmpeg"])
    p.add_argument("--bytes", type=int, default=TB)
    p.add_argument("--frames", type=int, default=3)
    p.add_argument("--resume", action="store_true")
    args = p.parse_args()
    assert 2 <= args.frames <= 19 and 5*10**9 <= args.bytes <= TB
    trial(args.directory.resolve(), args.binary.resolve(), args.pool.resolve(),
          args.inputs.resolve(), args.bytes, args.frames, args.decoder, args.resume)
