"""Independent luma table references and decoded measurements.

Run via simulate.py --profile matrices. Only generate known baseline JPEGs
with Pillow and single-track 422 MOVs with FFmpeg. FFprobe's sample positions
are independent of the Rust parser. Compare decoded chroma exactly, and
report errors against an ideal linear luma scale (which this is not).
"""
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory

import numpy as np
from PIL import Image

from common import run
from fixtures import Case, Group, ffmpeg, footage

SCALES = [800, 925, 1050, 1100, 1200, 1500]


def decoded(encoded, path, w, h, count, kind):
    path.write_bytes(encoded)
    dtype = "<u2" if kind == "yuv422p10le" else "u1"
    array = np.frombuffer(ffmpeg("-xerror", "-i", path, "-fps_mode", "passthrough", "-pix_fmt", kind,
                                 "-threads", "1", "-f", "rawvideo", "-"), dtype=dtype)
    n = w*h
    factor = {"yuv422p10le": 2, "gray": 1, "yuvj444p": 3, "yuvj420p": 1.5}[kind]
    assert array.size == count*n*factor, (kind, array.size, count*n*factor)
    planes = array.reshape(count, -1)
    return planes[:, :n], planes[:, n:]


def metrics(base, target, factor, midpoint):
    y, chroma = base
    z, other = target
    # Process each frame independently. No movie-sized float buffer.
    worst = 0
    changed = clipped = 0
    absolute = summed = squares = new_sum = new_sq = 0.0
    lo = 4 if midpoint == 512 else 0
    hi = 1019 if midpoint == 512 else 255
    for a, b in zip(y, z):
        x, u = a.astype(np.float64), b.astype(np.float64)
        ideal = np.clip(np.rint((x-midpoint) * (factor/1000) + midpoint), lo, hi)
        diff = np.abs(u-ideal)
        absolute += float(diff.sum())
        worst = max(worst, int(diff.max()))
        changed += int(np.count_nonzero(a != b))
        clipped += int(np.count_nonzero((b <= lo) | (b >= hi)))
        summed += float(x.sum())
        squares += float(np.dot(x, x))
        new_sum += float(u.sum())
        new_sq += float(np.dot(u, u))
    n = int(y.size)
    return {"luma_samples": n, "changed_luma_samples": changed, "chroma_samples": int(chroma.size),
            "different_chroma": int(np.count_nonzero(chroma != other)), "at_luma_limits": clipped,
            "base_sd": float(np.sqrt(max(0, squares/n-(summed/n)**2))),
            "edited_sd": float(np.sqrt(max(0, new_sq/n-(new_sum/n)**2))),
            "ideal_midpoint": midpoint, "ideal_mae": absolute/n, "ideal_max_error": worst}


def matrix_group(seed, shape, fmt, profile):
    w, h, n = shape
    video = fmt.startswith("prores")
    kind = "prores-mov" if video else "jpeg"
    name = "sequence.mov" if video else "image.jpg"
    with TemporaryDirectory() as temp:
        path = Path(temp) / name
        if video:
            pix = "yuv422p10le"
            ffmpeg("-f", "lavfi", "-i", f"testsrc2=size={w}x{h}:rate=24",
                   "-vf", f"hue=h={seed%360}", "-frames:v", n, "-pix_fmt", pix, "-threads", "1",
                   "-c:v", "prores_ks", "-profile:v", profile, "-movflags", "+faststart", path)
            buf = path.read_bytes()
            probe = json.loads(run(["ffprobe", "-v", "error", "-select_streams", "v:0",
                                    "-show_entries", "packet=pos,size", "-of", "json", path])[0])
            offsets = []
            for packet in probe["packets"]:
                at, size = int(packet["pos"]), int(packet["size"])
                assert buf[at+4:at+8] == b"icpf" and int.from_bytes(buf[at:at+4], "big") == size
                assert buf[at+27] & 2
                offsets.append(at+28)
            assert len(offsets) == n
        else:
            pix = {"gray": "gray", "444": "yuvj444p", "420": "yuvj420p"}[profile]
            img = Image.fromarray(footage(seed, w, h, 1)[0])
            if profile == "gray":
                img = img.convert("L")
            mem = io.BytesIO()
            img.save(mem, format="JPEG", quality=87, optimize=True,
                     subsampling=2 if profile == "420" else 0)
            buf = mem.getvalue()
            offsets = [buf.index(b"\xff\xdb\x00\x43\x00") + 5]
        group = Group("video" if video else "photo", fmt, name, buf, [])
        before = decoded(buf, path, w, h, n, pix)
        for scale in SCALES:
            # Python integer reference, including saturation and ties.
            target = bytearray(buf)
            for at in offsets:
                target[at:at+64] = bytes(min(255, max(1, (q*scale+500)//1000)) for q in buf[at:at+64])
            target = bytes(target)
            after = decoded(target, path, w, h, n, pix)
            report = metrics(before, after, scale, 512 if video else 128)
            del after
            report.update(factor=scale, luma_tables=len(offsets), decoder_format=pix)
            group.cases.append(Case(f"scale-{scale}", target, ("--format", kind, "--scale", str(scale)),
                                    command="matrix-scale", metrics=report))
    return group


def matrix_catalog(profile, seed, gpu, select):
    if "video" in select:
        for shape in [(160, 96, 12), (320, 180, 48), (1920, 1080, 6), (160, 96, 300), (160, 96, 1000)]:
            for i, label in enumerate(["proxy", "lt", "standard", "hq"]):
                fmt = f"prores-{label}"
                yield "video", fmt, shape, lambda tag=fmt, q=i, s=shape: matrix_group(seed, s, tag, q)
    if "photo" in select:
        for shape in [(160, 96, 1), (640, 480, 1), (1920, 1080, 1), (3840, 2160, 1)]:
            for kind in ["gray", "444", "420"]:
                fmt = f"jpeg-{kind}"
                yield "photo", fmt, shape, lambda tag=fmt, q=kind, s=shape: matrix_group(seed, s, tag, q)
