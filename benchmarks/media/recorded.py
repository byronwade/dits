"""Public recordings, photographs and scans in a separate opt-in cohort.

Only hashes and statistics leave the temporary directories. The files named
in public-inputs.json must have been obtained separately with public_inputs.py.
"""
from copy import deepcopy
import io
import json
from pathlib import Path
import struct
import tarfile

import numpy as np
from PIL import Image
import trimesh

from fixtures import (Case, Group, audio_variants, encoded_video, ffmpeg, mesh_variants,
                      photo_variants, translate)
from public_inputs import INPUTS, checked

WIDTH, HEIGHT, FPS, COUNT = 1280, 720, 60, 30
SAMPLES = WIDTH*HEIGHT
FRAME = SAMPLES*3//2


def footage(folder, name):
    stream = io.BytesIO(checked(folder, name))
    header = stream.readline(128)
    assert header.startswith(b"YUV4MPEG2 W1280 H720 F60:1 ") and b" C420jpeg " in header
    raw = bytearray()
    for _ in range(COUNT):
        assert stream.readline(80) == b"FRAME\n"
        raw.extend(stream.read(FRAME))
    assert len(raw) == COUNT*FRAME
    return bytes(raw)


def shot_variants(data):
    def lift(delta, start, end):
        out = bytearray(data)
        table = translate(delta)
        for frame in range(start, end):
            i = FRAME*frame
            out[i:i+SAMPLES] = out[i:i+SAMPLES].translate(table)
        return bytes(out)

    args = ("--layout", "yuv420p", "--width", WIDTH, "--height", HEIGHT)
    cases = [
        Case("brightness-+17", lift(17, 0, COUNT), (*args, "--brightness", 17)),
        Case("shot-only-brightness", lift(-23, 10, 19),
             (*args, "--brightness", -23, "--within", f"{10*FRAME}:{9*FRAME}")),
        Case("trim-head", data[FRAME:], ("--start", FRAME)),
        Case("swap-scenes", data[-10*FRAME:]+data[:-10*FRAME],
             ("--copy", f"{20*FRAME}:{10*FRAME}", "--copy", f"0:{20*FRAME}")),
    ]
    out = bytearray(data)
    for frame in range(COUNT):
        delta = (2*(31*frame-11*(COUNT-1)) + COUNT-1)//(2*(COUNT-1))
        at = frame*FRAME
        out[at:at+SAMPLES] = data[at:at+SAMPLES].translate(translate(delta))
    cases.append(Case("brightness-ramp", bytes(out), (*args, "--key", "0:-11", "--key", "29:20"), command="grade"))
    return Group("video", "raw-yuv420p", "shot.yuv420p", data, cases)


def photo_raw(image):
    original = image.tobytes()
    curves = [bytes(max(0, min(255, ((x-128)*factor+50)//100 + 128))
                    for x in range(256)) for factor in [121, 92, 112]]
    result = image.point(list(b"".join(curves)))
    cases = [Case("brightness-+17", original.translate(translate(17)),
                  ("--brightness", 17, "--layout", "rgb24", "--width", image.width, "--height", image.height)),
             Case("contrast-curves", result.tobytes(), ("--curves", "@"), b"".join(curves))]
    return Group("photo", "raw-rgb24", "photo.rgb24", original, cases)


def textured_variants(folder, name):
    original = checked(folder, name)
    assert struct.unpack_from("<4sII", original) == (b"glTF", 2, len(original))
    n, tag = struct.unpack_from("<I4s", original, 12)
    assert tag == b"JSON" and n%4 == 0
    header = json.loads(original[20:20+n])
    suffix = original[20+n:]
    assert suffix[4:8] == b"BIN\x00" and len(header["nodes"]) == 1

    def mesh(data):
        obj = trimesh.load(io.BytesIO(data), file_type="glb", force="mesh", process=False)
        assert np.isfinite(obj.vertices).all() and len(obj.faces) > 0
        return obj

    geometry = mesh(original)
    cases = []
    for edit in ("scale-node", "translate-node", "tint-material", "rotate-node"):
        h = deepcopy(header)
        node = h["nodes"][0]
        if edit == "scale-node":
            node["scale"] = [1.2, 1.2, 1.2]
        elif edit == "translate-node":
            node["translation"] = [.7, -.1, 0]
        elif edit == "tint-material":
            h["materials"][0]["pbrMetallicRoughness"]["baseColorFactor"] = [.85, .73, .79, 1]
        else:
            node["rotation"] = [0, 0, .6, .8]
        body = json.dumps(h, separators=(",", ":")).encode()
        body += b" "*(-len(body)%4)
        data = struct.pack("<4sIII4s", b"glTF", 2, len(body)+len(suffix)+20, len(body), tag)+body+suffix
        result = mesh(data)
        assert np.array_equal(geometry.faces, result.faces)
        assert np.array_equal(geometry.vertices, result.vertices) == (edit == "tint-material")
        cases.append(Case(edit, data))
    return Group("3d", "glb", name, original, cases)


def bunny(folder, seed, fmt):
    with tarfile.open(fileobj=io.BytesIO(checked(folder, "bunny.tar.gz")), mode="r:gz") as archive:
        # No filesystem extraction.
        stream = archive.extractfile("bunny/reconstruction/bun_zipper.ply")
        shape = trimesh.load(io.BytesIO(stream.read()), file_type="ply", force="mesh", process=False)
    assert len(shape.vertices) == 35_947 and len(shape.faces) == 69_451
    # Expose positions and connectivity, dropping intensity and confidence.
    shape = trimesh.Trimesh(vertices=shape.vertices, faces=shape.faces, process=False)
    return mesh_variants(seed, fmt, shape)


def recorded_catalog(profile, seed, gpus, select, *, folder, stanford):
    def group(category, name, fmt, dims, build):
        label = f"{fmt}/{Path(name).stem}"

        def generate():
            item = build()
            assert item.fmt == fmt
            item.fmt = label
            return item
        return category, label, {"input": name, "sha256": INPUTS[name]["sha256"], **dims}, generate

    if "photo" in select:
        for name, spec in INPUTS.items():
            if "wheel_member" not in spec:
                continue
            image = Image.open(io.BytesIO(checked(folder, name))).convert("RGB")
            dims = {"width": image.width, "height": image.height}
            yield group("photo", name, "raw-rgb24", dims, lambda: photo_raw(image))
            for fmt in ["jpeg", "png", "tiff", "webp-lossless", "avif"]:
                yield group("photo", name, fmt, dims, lambda: photo_variants(seed, fmt, image))
    if "audio" in select:
        for name in INPUTS:
            if not name.endswith(".ogg"):
                continue
            # Mono speech at a common playback rate for every target format.
            raw = ffmpeg("-xerror", "-i", "pipe:0", "-map", "0:a:0", "-ac", 1, "-ar", 48000,
                         "-f", "s16le", "pipe:1", data=checked(folder, name))
            samples = np.frombuffer(raw, "<i2").reshape(-1, 1)
            dims = {"frames": len(samples), "channels": 1, "sample_rate": 48000}
            for fmt in ("wav", "aiff", "flac", "opus", "vorbis", "aac", "mp3"):
                yield group("audio", name, fmt, dims, lambda: audio_variants(seed, fmt, samples))
    if "3d" in select:
        for name in ["Avocado.glb", "WaterBottle.glb"]:
            yield group("3d", name, "glb", {}, lambda: textured_variants(folder, name))
        if stanford:
            for fmt in ("ply", "stl", "obj"):
                yield group("3d", "bunny.tar.gz", fmt, {"vertices": 35947, "faces": 69451}, lambda: bunny(folder, seed, fmt))
    if "video" in select:
        for name in ("Johnny.y4m", "FourPeople.y4m", "KristenAndSara.y4m"):
            frames = footage(folder, name)
            dims = {"width": WIDTH, "height": HEIGHT, "frames": COUNT, "fps": FPS}
            yield group("video", name, "raw-yuv420p", dims, lambda: shot_variants(frames))
            rgb = np.frombuffer(ffmpeg("-f", "rawvideo", "-video_size", f"{WIDTH}x{HEIGHT}", "-pix_fmt", "yuv420p",
                                       "-framerate", FPS, "-i", "-", "-c:v", "rawvideo", "-pix_fmt", "rgb24",
                                       "-threads", 1, "-f", "rawvideo", "pipe:1", data=frames), np.uint8)
            rgb = rgb.reshape(COUNT, HEIGHT, WIDTH, 3)
            for fmt in ("h264-mp4", "h264-intra", "hevc", "prores-422", "ffv1", "vp9", "av1", "mjpeg"):
                yield group("video", name, fmt, dims, lambda: encoded_video(seed, WIDTH, HEIGHT, COUNT, fmt, rgb, fps=FPS))
            for device in gpus:
                for fmt in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"]:
                    yield group("video", name, f"{fmt}-gpu{device}", dims,
                                lambda: encoded_video(seed, WIDTH, HEIGHT, COUNT, fmt, rgb, device, fps=FPS))
            del frames, rgb
