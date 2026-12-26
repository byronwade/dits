"""Measure JPEG DC edits on issued photographs and generated variants.

For every accepted shift, the C checker uses libjpeg's public coefficient
interface on both files. A separate pixel test looks at clipping and IDCT
rounding. Unrepresentable edits and guardrail refusals stay in the output.
"""
import argparse
from collections import Counter
from contextlib import nullcontext
import io
import itertools
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time

import blake3
import numpy as np
import PIL
from PIL import Image, ImageFile, features

from common import hardware, increase, run, save, short
from network import endpoint, receive
from public_inputs import checked
from simulate import inspect, inventory

SEED = 174066
ORIGINAL = "photo.jpg"
PREPARED = "prepared.jpg"


def digest(data):
    return blake3.blake3(data).hexdigest()


def samples(folder, quick, full):
    rng = np.random.Generator(np.random.PCG64(SEED))
    source = Image.fromarray(rng.integers(0, 256, size=(253, 319, 3), dtype=np.uint8))
    flat = Image.new("RGB", (320, 243), (71, 130, 57))
    sources = [("noise", source), ("flat", flat)]
    if folder:
        for name in ("rocket.jpg", "hubble_deep_field.jpg", "coffee.png", "camera.png", "brick.png", "gravel.png"):
            data = checked(folder, name)
            if name.endswith(".jpg"):
                yield dict(name=name, issued=True), data
            src = Image.open(io.BytesIO(data)).convert("RGB")
            sources.append((name, src))
    # Rotate compression settings across the same sources. An explicit
    # full run crosses every parameter. The standard set includes all
    # combinations of quality and sampling for each photo.
    for j, (name, src) in enumerate(sources):
        if quick and j > 2:
            continue
        settings = itertools.product([35, 50, 77, 91, 96, 100], [0, 1, 2, "gray"])
        if quick:
            settings = [(77, 2), (91, 0), (100, "gray")]
        for i, (q, sampling) in enumerate(settings):
            image = src.convert("L") if sampling == "gray" else src
            extras = [((i+j) % 2, [0, 0, 19, 97][(j+i//2) % 4])]
            if full:
                extras = list(itertools.product(range(2), [0, 19, 97]))
            for optimize, restart in extras:
                buf = io.BytesIO()
                # Optimized JPEG has to fit the entire output in a single
                # write buffer. High-quality 4:4:4 noise can exceed Pillow's
                # estimate of one or two bytes per pixel.
                prior = ImageFile.MAXBLOCK
                ImageFile.MAXBLOCK = max(prior, 4*image.width*image.height+65536)
                try:
                    image.save(buf, format="JPEG", quality=q, optimize=bool(optimize),
                               subsampling=0 if sampling == "gray" else sampling,
                               restart_marker_blocks=restart)
                finally:
                    ImageFile.MAXBLOCK = prior
                yield dict(name=name, issued=False, quality=q, sampling=sampling,
                           optimized=bool(optimize), restart=restart), buf.getvalue()


def luma(path, ff):
    with Image.open(path) as im:
        im.draft("L", im.size)
        assert im.mode == "L"
        y = np.asarray(im).copy()
    out = {"pillow": y}
    if ff:
        raw, _ = run(["ffmpeg", "-v", "error", "-nostdin", "-xerror", "-threads", "1", "-i", path,
                      "-frames:v", "1", "-vf", "extractplanes=y", "-threads", "1", "-f", "rawvideo", "-"])
        out["ffmpeg"] = np.frombuffer(raw, dtype=np.uint8).reshape(y.shape)
    return out


def errors(before, after, delta, eighths):
    assert after.shape == before.shape
    x = before.astype(np.int32)
    y = after.astype(np.int32)
    nominal = (x+delta).clip(0, 255)
    ideal = 8*x+eighths
    requested = np.abs(y-nominal)
    actual = np.abs(8*y-ideal.clip(0, 255*8))
    return dict(samples=y.size, changed=int((y != x).sum()), out_of_range=int(((ideal < 0) | (ideal > 2040)).sum()),
                requested_mismatches=int((y != nominal).sum()), requested_max=int(requested.max()),
                requested_mae=float(requested.mean()), effective_max=float(actual.max())/8,
                effective_mae=float(actual.mean())/8, outside_half=int((actual > 4).sum()),
                blake3=digest(after.tobytes()))


def difference(a, b):
    if len(a) != len(b):
        return None
    x, y = np.frombuffer(a, np.uint8), np.frombuffer(b, np.uint8)
    return np.flatnonzero(x != y)


def physical(binary, sender, file, branch, original, expected, n):
    stamp = (sender/file).stat()
    writes = []
    for a, b, target in [("main", branch, expected), (branch, "main", original)]:
        stdout, elapsed = run([binary, "restore", "--in-place", "--source", b, "--basis", a,
                               "--stream", file], sender)
        count = int(re.search(rb"(\d+) bytes written", stdout)[1])
        inode = (sender/file).stat().st_ino
        writes.append(dict(bytes_written=count, seconds=elapsed, same_inode=inode == stamp.st_ino))
        assert count == n and inode == stamp.st_ino and (sender/file).read_bytes() == target
    return writes


def sync(binary, root, proxy, branch, file, target, row):
    url, meter = proxy
    peer = root/("peer-"+branch)
    peer.mkdir()
    run([binary, "init"], peer)
    run([binary, "remote", "add", "origin", url], peer)
    row["bootstrap"] = receive(binary, peer, meter, "main", "--into", "review")
    flags = ["--into", "review", "--incremental"]
    before = inventory(peer)
    got = row["transfer"] = receive(binary, peer, meter, branch, *flags)
    again = row["repeat"] = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
    assert got["bytes"] == increase(before, inventory(peer))["total"]
    assert again["copied"] == again["bytes"] == 0
    assert run([binary, "cat", file, "-s", "review"], peer)[0] == target


def one(root, binary, oracle, row, data, shifts, network, ff):
    sender = root/"sender"
    sender.mkdir()
    run([binary, "init"], sender)
    source = sender/ORIGINAL
    source.write_bytes(data)
    path = sender/PREPARED
    result, elapsed = run([binary, "prepare-jpeg", ORIGINAL, PREPARED, "--json"], sender)
    prep = row["prepare"] = json.loads(result)
    row["prepare_seconds"] = elapsed
    edited = path.read_bytes()
    row["control"] = json.loads(run([oracle, source, path, "0"])[0])
    coeff = row["control"]
    assert digest(data) == prep["source_blake3"] and digest(edited) == prep["prepared_blake3"]
    assert coeff["q"] == prep["quantizer"]
    before = luma(source, ff)
    row["shape"] = list(before["pillow"].shape)
    other = luma(path, ff)
    row["decoded_base"] = {k: digest(y.tobytes()) for k, y in before.items()}
    assert all(np.array_equal(other[k], y) for k, y in before.items())
    for name in (ORIGINAL, PREPARED):
        run([binary, "add", name], sender)
    run([binary, "commit", "-m", "pair"], sender)
    head = (sender/".dits/HEAD").read_bytes()
    index = (sender/".dits/index").read_bytes()
    successes = 0
    with endpoint(binary, root) if network else nullcontext(None) as proxy:
        for delta in shifts:
            compare = {}
            for file, base, mode in ((ORIGINAL, data, "original"), (PREPARED, edited, "prepared")):
                item = dict(delta=delta, mode=mode, input_bytes=len(base))
                row["trials"].append(item)
                branch = f"{mode}-{abs(delta)}-{'p' if delta>0 else 'n'}"
                command = [binary, "jpeg-shift", file, "--delta", str(delta), "-b", branch, "--json"]
                if mode == "prepared":
                    command.append("--fixed")
                prior = inventory(sender)
                t = time.monotonic()
                proc = subprocess.run(command, cwd=sender, capture_output=True)
                item["seconds"] = time.monotonic()-t
                q = coeff["q"]
                dc = (1 if delta > 0 else -1)*((8*abs(delta)+q//2)//q)
                if proc.returncode:
                    error = proc.stderr.decode(errors="replace").strip()
                    if dc == 0 and "rounds to zero" in error:
                        reason = "rounds-to-zero"
                    elif (coeff["source_min"]+dc < -1024 or coeff["source_max"]+dc > 1023) and "coefficient range" in error:
                        reason = "coefficient-range"
                    elif mode == "original" and "no spare JPEG Huffman code" in error:
                        reason = "no-code"
                    else:
                        raise RuntimeError(error[:640])
                    assert not (sender/".dits/refs/heads"/branch).exists()
                    item.update(status="refused", reason=reason)
                    compare[mode] = None
                    continue
                grade = item["grade"] = json.loads(proc.stdout)
                item["objects"] = increase(prior, inventory(sender))
                assert grade["quantized_dc"] == dc and grade["effective_dc_shift"] == dc*q/8
                assert grade["quantizer"] == q
                assert inspect(sender, branch, file)[1:] == (grade["expected_blake3"], grade["output_bytes"])
                actual, item["replay_seconds"] = run([binary, "cat", file, "-s", branch], sender)
                assert digest(actual) == grade["expected_blake3"]
                diff = difference(base, actual)
                assert grade["changed_positions"] == (None if diff is None else len(diff))
                if mode == "prepared":
                    assert grade["fixed"] and 1 <= len(diff) <= 2 and grade["intervals"] == 1
                    assert set(diff) <= {prep["control_at"], prep["control_at"]+1}
                tested = root/"current.jpg"
                tested.write_bytes(actual)
                item["coefficients"] = json.loads(run([oracle, source, tested, str(dc)])[0])
                assert item["coefficients"]["exact"]
                pixels = luma(tested, ff)
                item["pixels"] = {k: errors(before[k], p, delta, dc*q) for k, p in pixels.items()}
                compare[mode] = {k:m["blake3"] for k,m in item["pixels"].items()}
                if proxy and delta == shifts[0]:
                    sync(binary, root, proxy, branch, file, actual, item)
                    if grade["fixed"]:
                        item["physical"] = physical(binary, sender, file, branch, base, actual, len(diff))
                item["status"] = "pass"
                successes += 1
            if all(compare.values()):
                assert compare["prepared"] == compare["original"]
        assert source.read_bytes() == data and path.read_bytes() == edited
        assert (sender/".dits/HEAD").read_bytes() == head and (sender/".dits/index").read_bytes() == index
        row.update(working_files_unchanged=True, successful=successes)


def main():
    if not __debug__:
        raise SystemExit("Assertions required")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("report", type=Path)
    p.add_argument("--binary", required=True, type=Path)
    p.add_argument("--oracle", required=True, type=Path)
    p.add_argument("--inputs", type=Path)
    p.add_argument("--quick", action="store_true")
    p.add_argument("--full", action="store_true")
    p.add_argument("--ffmpeg-all", action="store_true")
    p.add_argument("--network-every", type=int, default=12)
    args = p.parse_args()
    assert not args.report.exists()
    binary, oracle = args.binary.resolve(), args.oracle.resolve()
    result = dict(machine=hardware(binary), jpeg_check_blake3=digest(oracle.read_bytes()), pillow=PIL.__version__,
                  libjpeg_turbo=features.version("libjpeg_turbo"), numpy=np.__version__, seed=SEED,
                  blake3=blake3.__version__, compiler=short("cc", "--version"),
                  quick=args.quick, full=args.full, images=[])
    shifts = [17, -13] if args.quick else [17, -13, 1, -1, 64, -64]
    result["shifts"] = shifts
    total = Counter()
    for i, (spec, data) in enumerate(samples(args.inputs, args.quick, args.full)):
        row = dict(source=spec, blake3=digest(data), trials=[])
        result["images"].append(row)
        with tempfile.TemporaryDirectory() as root:
            try:
                one(Path(root), binary, oracle, row, data, shifts,
                    args.network_every > 0 and i % args.network_every == 0,
                    args.ffmpeg_all or args.quick or i % 4 == 0 or spec["issued"])
                row["status"] = "pass"
                for t in row["trials"]:
                    total[t["status"]] += 1
            except Exception as exc:
                row.update(status="failed", error=repr(exc).replace(root, "<temporary>")[:900])
                print(row["error"], flush=True)
                total["failed_images"] += 1
        result["counts"] = dict(total)
        save(args.report, result)
        print(i+1, spec["name"], total, flush=True)
    if total["failed_images"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
