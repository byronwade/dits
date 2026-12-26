"""Read back transposed media with independent decoders and test exact edits."""
import io
from pathlib import Path
from tempfile import TemporaryDirectory

import numpy as np
from PIL import Image, ImageOps
import trimesh

from fixtures import Case, Group, ffmpeg, footage


def image_group(seed, fmt, width):
    im = Image.fromarray(footage(seed, width, 211, 1)[0])
    if fmt.endswith("-gray"):
        im = im.convert("L")
    kind = fmt.split("-")[0].upper()

    def encode(photo):
        buffer = io.BytesIO()
        photo.save(buffer, kind)
        data = buffer.getvalue()
        with Image.open(io.BytesIO(data)) as reader:
            assert np.array_equal(np.asarray(reader), np.asarray(photo))
        return data

    original = encode(im)
    cases = []
    for name, fn in [("horizontal", ImageOps.mirror), ("vertical", ImageOps.flip)]:
        target = encode(fn(im))
        assert len(target) == len(original)
        cases.append(Case(name, target, ("--mirror", name), command="reverse"))
    edited = ImageOps.mirror(im)
    edited.putpixel((width//2, 19), 0 if im.mode == "L" else (0, 0, 0))
    cases.append(Case("mirror-and-retouch", encode(edited)))
    return Group("photo", fmt, "image."+kind.lower(), original, cases)


def sound_group(seed, container, bits, channels):
    raw = f"s{bits}"+("be" if container == "aiff" else "le")
    fmt = f"{container}-{bits}-{channels}"
    width = bits//8*channels
    noise = np.random.default_rng(seed).integers(0, 256, size=(48137, width), dtype=np.uint8)

    def encode(parts):
        data = parts.tobytes()
        with TemporaryDirectory() as td:
            path = Path(td)/("take."+container)
            ffmpeg("-f", raw, "-ac", channels, "-ar", 48000, "-i", "-", "-c:a", "copy",
                   "-bitexact", "-y", path, data=data)
            actual = ffmpeg("-i", path, "-map", "0:a:0", "-c:a", "copy", "-f", raw, "-")
            assert actual == data
            return path.read_bytes()
    return Group("audio", fmt, "take."+container, encode(noise),
                 [Case("reverse", encode(noise[::-1]), ("--audio",), command="reverse")])


def video_group(seed, layout):
    w, h, n = 320, 192, 17
    rgb = footage(seed, w, h, n)
    def encode(pixels):
        return ffmpeg("-f", "rawvideo", "-video_size", f"{w}x{h}", "-pix_fmt", "rgb24", "-i", "-",
                      "-pix_fmt", layout, "-threads", "1", "-f", "rawvideo", "-", data=pixels.tobytes())
    original = encode(rgb)
    width = len(original)//n
    target = encode(rgb[::-1])
    assert target == b"".join(original[i*width:(i+1)*width] for i in reversed(range(n)))
    edits = [Case("reverse", target, ("--unit-bytes", width), command="reverse")]
    if layout == "rgb24":
        for tag, arr, unit, count in [("horizontal", rgb[:, :, ::-1], 3, w),
                                       ("vertical", rgb[:, ::-1], 3*w, h),
                                       ("swap-red-blue", rgb[:, :, :, ::-1], 1, 3)]:
            edits.append(Case(tag, arr.tobytes(), ("--unit-bytes",unit,"--items",count), command="reverse"))
    return Group("video", f"raw-{layout}", "footage.raw", original, edits)


def triangles(seed):
    mesh = trimesh.creation.icosphere(subdivisions=4, radius=1+(seed % 7)/10)
    base = mesh.export(file_type="stl")
    assert len(base) == 84+len(mesh.faces)*50
    meshes = mesh.copy()
    meshes.faces = meshes.faces[::-1].copy()
    target = meshes.export(file_type="stl")
    first, last = [trimesh.load(io.BytesIO(data),file_type="stl",process=False) for data in (base,target)]
    assert np.array_equal(first.triangles[::-1], last.triangles)
    return Group("3d", "stl", "shape.stl", base,
                 [Case("triangle-order", target,
                       ("--unit-bytes",50,"--within",f"84:{len(base)-84}"), command="reverse")])


def opaque(seed):
    words = np.random.default_rng(seed).integers(0, 1 << 32, size=250001, dtype="<u4")
    return Group("opaque","u32","ticks.dat",words.tobytes(),
                 [Case("endian-swap",words.astype(">u4").tobytes(),
                       ("--unit-bytes",1,"--items",4), command="reverse")])


def reverse_catalog(profile, seed, gpus, categories):
    if "photo" in categories:
        for fmt in ("bmp","ppm","ppm-gray","tiff","tiff-gray"):
            width = 319+seed%4
            yield "photo", fmt, (width,211), lambda f=fmt: image_group(seed, f, width)
    if "audio" in categories:
        for container in ["wav","aiff"]:
            for bits, channels in [(16,1), (16,2), (24,2), (32,2), (24,6)]:
                fmt = f"{container}-{bits}-{channels}"
                yield ("audio",fmt,(48137,channels,bits),
                       lambda c=container, b=bits, n=channels:sound_group(seed,c,b,n))
    if "video" in categories:
        for fmt in ["rgb24", "rgba64le", "yuv420p10le"]:
            yield "video", f"raw-{fmt}", (320,192,17), lambda f=fmt:video_group(seed, f)
    if "3d" in categories:
        yield "3d","stl",(4,),lambda:triangles(seed)
    if "opaque" in categories:
        yield "opaque","u32",(250001,),lambda:opaque(seed)
