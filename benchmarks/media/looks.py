"""Measure portable sidecars on compressed assets and on recorded TB movies.

Use a separate receiver with the original master already verified. Check
the exact source and sidecar, then independently decode the original on the
same installed FFmpeg build. Compare the integer RGB reference against
Dits render and FFmpeg's own lut1d reader on those decoded RGB samples.
No claim is made about arbitrary decoder versions or re-exported files.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time

import blake3
import numpy as np

from common import hardware, increase, run, save
from fixtures import IMAGES, VIDEO, catalog, ffmpeg
from network import endpoint, receive
from simulate import digest, inventory, stamp


def compare(a, b):
    assert len(a) == len(b) > 0
    delta = np.abs(np.frombuffer(a, np.uint8).astype(np.int16)-np.frombuffer(b, np.uint8))
    return {"size": len(b), "blake3": digest(b), "different_samples": int((delta != 0).sum()),
            "max_abs_error": int(delta.max())}


def cube_bytes(tables, source, size, mode="ceil"):
    out = (f'# Dits look 1 BLAKE3 {source} {size}\nTITLE "Dits RGB"\nLUT_1D_SIZE 256\n'
           'DOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n')
    for x in range(256):
        vals = []
        for tbl in tables:
            # Compare alternative normalization choices on a ramp.
            code = tbl[x]
            normalized = (code*1_000_000 + {"ceil": 254, "nearest": 127, "padded": 509}[mode]) // 255
            if code in (0, 255):
                normalized = code*1_000_000//255
            vals.append(f"{normalized//1_000_000}.{normalized%1_000_000:06d}")
        out += " ".join(vals) + "\n"
    return out.encode()


def apply(rgb, tables):
    assert len(rgb) % 3 == 0
    target = bytearray(len(rgb))
    for i, table in enumerate(tables):
        target[i::3] = rgb[i::3].translate(table)
    return bytes(target)


def lut1d(folder, w, h, pixels, cube, interp="linear"):
    (folder / "check.cube").write_bytes(cube)
    p = subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-threads", "1", "-filter_threads", "1",
                        "-f", "rawvideo", "-s", f"{w}x{h}", "-pix_fmt", "rgb24", "-i", "pipe:0",
                        "-vf", f"lut1d=file=check.cube:interp={interp}", "-f", "rawvideo",
                        "-threads", "1", "-pix_fmt", "rgb24", "pipe:1"],
                       cwd=folder, input=pixels, capture_output=True, timeout=240)
    if p.returncode:
        raise RuntimeError(p.stderr.decode(errors="replace")[:900])
    return p.stdout


def presets():
    for delta, contrast in [(17, 1000), (-13, 1175)]:
        t = bytes(np.clip(np.floor(((np.arange(256)-127.5)*contrast/1000.0+127.5+delta)+0.5),
                          0, 255).astype(np.uint8))
        yield f"brightness{delta:+d}-contrast{contrast}", [t]*3, ["--brightness", str(delta), "--contrast", str(contrast)]
    tables = [bytes(min(x+12, 255) for x in range(256)), bytes(range(256)),
              bytes(max(0, x-15) for x in range(256))]
    yield "channel-curves", tables, ["--curves", "tables.bin"]


def ramp(folder):
    rgb = bytes(x for x in range(256) for _ in range(3))
    result = []
    for name, tables, _ in presets():
        expected = apply(rgb, tables)
        for mode in ["nearest", "ceil", "padded"]:
            cube = cube_bytes(tables, digest(rgb), len(rgb), mode)
            for interpolation in ["nearest", "linear"]:
                actual = lut1d(folder, 16, 16, rgb, cube, interpolation)
                result.append({"grade": name, "normalized": mode, "interpolation": interpolation,
                               "expected": digest(expected), **compare(expected, actual)})
    return result


def redact(err, folder):
    text = str(err).replace(str(folder), "RUN")
    return re.sub(r"http://127\.0\.0\.1:\d+/[^ ]+", "LOOPBACK", text)[:1200]


def synchronize(row, binary, sender, peer, meter, source, path, name, tables, args):
    branch = "look-" + name
    dest = "review-" + name
    if args[0] == "--curves":
        (sender / args[1]).write_bytes(b"".join(tables))
    run([binary, "branch", dest, source], peer)
    before = inventory(sender)
    remote_before = inventory(peer)
    row["phase"] = "look"
    _, row["record_seconds"] = run([binary, "look", path, "--from", source, "-b", branch, *args], sender)
    row["objects"] = increase(before, inventory(sender))
    row["phase"] = "sync"
    flags = ["--into", dest, "--incremental"]
    row["transfer"] = transfer = receive(binary, peer, meter, branch, *flags)
    row["repeat"] = repeat = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
    assert transfer["ref_updated"] and transfer["reused_entries"] == 1 and transfer["restored_files"] == 0
    assert transfer["bytes"] == row["objects"]["total"] == increase(remote_before, inventory(peer))["total"]
    assert not repeat["ref_updated"] and repeat["bytes"] == repeat["copied"] == 0
    row["phase"] = "sidecar"
    cube = run([binary, "cat", f"{path}.dits.cube", "-s", dest], peer)[0]
    expected = cube_bytes(tables, row["source_blake3"], row["source_bytes"])
    assert cube == expected and transfer["verified_file_bytes"] == len(cube)
    row.update(sidecar_bytes=len(cube), sidecar_blake3=digest(cube))
    return dest, cube


def media(binary, seed, folder, report, result, formats):
    with TemporaryDirectory(dir=folder) as d:
        scratch = Path(d)
        result["ramp"] = ramp(scratch)
        save(report, result)
        with endpoint(binary, scratch) as (url, meter):
            groups = catalog("matrix", seed, [], ["video", "photo"])
            for category, fmt, shape, build in groups:
                if fmt not in (formats or [*VIDEO, *IMAGES]):
                    continue
                info = {"category": category, "format": fmt, "shape": shape, "seed": seed}
                w, h = shape[:2]
                try:
                    group = build()
                    name = group.filename
                    info.update(source_bytes=len(group.base), source_blake3=digest(group.base))
                    with TemporaryDirectory(dir=scratch) as t:
                        tmp = Path(t)
                        # Dits' server resolves only immediate children of scratch.
                        sender = scratch / "sender"
                        sender.mkdir()
                        try:
                            peer = tmp / "review"
                            run([binary, "init"], sender)
                            (sender / name).write_bytes(group.base)
                            run([binary, "add", name], sender)
                            run([binary, "commit", "-m", "original"], sender)
                            shutil.copytree(sender, peer)
                            run([binary, "remote", "add", "origin", url], peer)
                            identity = stamp(sender, name), stamp(peer, name)
                            decoded = ffmpeg("-i", sender / name, "-map", "0:v:0", "-an", "-sn", "-dn",
                                             "-fps_mode", "passthrough", "-pix_fmt", "rgb24", "-threads", "1",
                                             "-f", "rawvideo", "-")
                            assert len(decoded) == w*h*3*(shape[2] if category == "video" else 1)
                            info["decoded_blake3"] = digest(decoded)
                            for grade, tables, args in presets():
                                row = {**info, "look": grade, "phase": "prepare"}
                                try:
                                    dest, cube = synchronize(row, binary, sender, peer, meter, "main", name,
                                                             grade, tables, args)
                                    expected = apply(decoded, tables)
                                    row["expected_rgb_blake3"] = digest(expected)
                                    row["phase"] = "render"
                                    rendered, row["render_seconds"] = run(
                                        [binary, "render", name, "-s", dest, "--input", "decode"], peer, timeout=240)
                                    row["dits"] = compare(expected, rendered)
                                    row["phase"] = "external-lut"
                                    row["ffmpeg"] = compare(expected, lut1d(tmp, w, h, decoded, cube))
                                    row["phase"] = "source-identity"
                                    assert identity == (stamp(sender, name), stamp(peer, name))
                                    assert run([binary, "cat", name, "-s", dest], peer)[0] == group.base
                                    row["source_unchanged"] = True
                                    assert expected == rendered
                                    row["status"] = "pass" if row["ffmpeg"]["different_samples"] == 0 else "external-rounding"
                                    del row["phase"]
                                except Exception as exc:
                                    row.update(status="failed", error=redact(exc, scratch))
                                result["cases"].append(row)
                                print(fmt, grade, row["status"], row.get("error", ""), flush=True)
                                save(report, result)
                        finally:
                            shutil.rmtree(sender)
                except Exception as exc:
                    result["cases"].append({**info, "phase": "prepare", "status": "failed", "error": redact(exc, scratch)})
                    print(fmt, str(exc)[:400], flush=True)
                    save(report, result)


def movie(binary, directory, strip, folder, report, result):
    trial = json.loads((directory / ("strip-movie.json" if strip else "terabyte.json")).read_text())
    assert trial["status"] == "pass"
    result["base_machine"] = trial["machine"]
    path = "split.gray" if strip else "loop.yuv"
    branch = "source" if strip else "movie"
    if strip:
        from strip_movie import panels, content
        material = panels()
        frames = trial["frames"]
        frame = trial["width"]*trial["height"]
        source_hash = trial["base_blake3"]
    else:
        material = (directory / "loop.yuv").read_bytes()
        frames, frame = 500000, 2_000_000
        source_hash = next(r for r in trial["edits"] if r["branch"] == "movie")["blake3"]
    with TemporaryDirectory(dir=folder) as d:
        scratch = Path(d)
        sender, peer = scratch / "sender", scratch / "review"
        shutil.copytree(directory / "sender", sender)
        shutil.copytree(directory / "sender", peer)
        files = [".dits/HEAD"]
        if not strip:
            files.extend([".dits/index", path])

        def states():
            return [(p.stat().st_ino, p.stat().st_mtime_ns, digest(p.read_bytes()))
                    for root in [sender, peer] for item in files for p in [root / item]]
        initial = states()
        with endpoint(binary, scratch) as (url, meter):
            run([binary, "remote", "add", "origin", url], peer)
            for grade, tables, args in presets():
                if strip and len(set(tables)) != 1:
                    continue
                row = {"category": "movie", "format": "gray8" if strip else "yuv422p", "look": grade,
                       "source_bytes": frame * frames, "source_blake3": source_hash, "range_checks": []}
                try:
                    dest, _ = synchronize(row, binary, sender, peer, meter, branch, path, grade, tables, args)
                    row["phase"] = "render"
                    indices = sorted(set([0, 1, frames//2, frames-2, frames-1]))
                    for i in indices:
                        flags = ["--input", row["format"], "--offset", str(i*frame), "--length", str(frame)]
                        if strip:
                            expected = content(material, i).translate(tables[0])
                        else:
                            flags += ["--width", "1000", "--height", "1000"]
                            pos = i*frame % len(material)
                            rgb = ffmpeg("-f", "rawvideo", "-pix_fmt", "yuv422p", "-video_size", "1000x1000",
                                         "-i", "-", "-pix_fmt", "rgb24", "-threads", "1", "-f", "rawvideo", "-",
                                         data=material[pos:pos+frame])
                            expected = apply(rgb, tables)
                        rendered, duration = run([binary, "render", path, "-s", dest, *flags], peer, timeout=120)
                        row["range_checks"].append({"frame": i, "seconds": duration,
                                                    "expected": digest(expected), **compare(expected, rendered)})
                        assert expected == rendered
                    assert states() == initial
                    if strip:
                        assert not (peer / path).exists() and not (sender / path).exists()
                    row.update(source_unchanged=True, status="pass")
                    del row["phase"]
                except Exception as exc:
                    row.update(status="failed", error=redact(exc, scratch))
                print(grade, row["status"], row.get("error", ""), flush=True)
                result["cases"].append(row)
                save(report, result)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--seed", type=int, default=7302)
    parser.add_argument("--formats", nargs="+")
    parser.add_argument("--movie", type=Path)
    parser.add_argument("--strip", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve()
    folder = args.directory.resolve()
    folder.mkdir(parents=True)
    report = folder / "looks.json"
    result = {"machine": hardware(binary), "blake3": blake3.__version__, "numpy": np.__version__, "cases": []}
    started = time.monotonic()
    if args.movie:
        movie(binary, args.movie.resolve(), args.strip, folder, report, result)
    else:
        media(binary, args.seed, folder, report, result, args.formats)
    result["counts"] = dict(Counter(r["status"] for r in result["cases"]))
    result["seconds"] = time.monotonic()-started
    save(report, result)
    raise SystemExit(0 if result["counts"].get("pass") and not result["counts"].get("failed") else 1)
