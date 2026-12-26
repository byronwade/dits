"""Deterministic, redistributable media created for these experiments.

No downloaded content. Each variant is made independently of Dits. Encoded
outputs are decoded before a storage trial. Audio is synthetic test noise.
"""
from dataclasses import dataclass
import io
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import wave

import numpy as np
from PIL import Image, ImageDraw, ImageEnhance, ImageOps
import trimesh


@dataclass
class Case:
    name: str
    target: bytes
    # A case with edit_args is recorded twice, once with ordinary add
    # and once with the program explicitly supplied to the CLI.
    edit_args: tuple = ()
    payload: bytes = b""
    command: str = "edit"
    metrics: dict = None


@dataclass
class Group:
    category: str
    fmt: str
    filename: str
    base: bytes
    cases: list


def ffmpeg(*args, data=None):
    cmd = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
           "-filter_threads", "1", "-threads", "1", *map(str, args)]
    proc = subprocess.run(cmd, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=240)
    if proc.returncode:
        raise RuntimeError(f"FFmpeg exited {proc.returncode}: {proc.stderr.decode(errors='replace')[:1200]}")
    return proc.stdout


def decode(data, extension, stream="v"):
    with TemporaryDirectory() as folder:
        path = Path(folder) / f"check.{extension}"
        path.write_bytes(data)
        ffmpeg("-xerror", "-i", path, "-map", f"0:{stream}:0", "-f", "null", "-")


def footage(seed, width, height, frames):
    """A seeded moving pattern with texture and smooth regions."""
    rng = np.random.default_rng(seed)
    y, x = np.mgrid[0:height, 0:width].astype(np.int32)
    pattern = rng.integers(0, 25, (height, width), dtype=np.int16)
    out = np.empty((frames, height, width, 3), dtype=np.uint8)
    for t in range(frames):
        u = (x + seed + 3*t) % width
        v = (y + 2*t) % height
        obj = ((u - width//3)**2 + (v-height//2)**2 < (height//5)**2)
        noise = np.roll(pattern, t, axis=1)
        out[t, :, :, 0] = ((u*210//width + 17 + noise + 80*obj) % 256)
        out[t, :, :, 1] = ((v*190//height + noise + 128*obj + (seed%41)) % 256)
        out[t, :, :, 2] = (((u ^ v)//3 + 6*t + 42*obj + noise) % 256)
    return out


def translate(delta):
    return bytes(max(0, min(x+delta, 255)) for x in range(256))


def raw(seed, w, h, n, layout, rgb):
    fmt = {"gray8": "gray"}.get(layout, layout)
    buf = rgb.tobytes() if fmt == "rgb24" else ffmpeg(
        "-f", "rawvideo", "-video_size", f"{w}x{h}", "-pix_fmt", "rgb24", "-i", "-",
        "-c:v", "rawvideo", "-pix_fmt", fmt, "-threads", "1", "-f", "rawvideo", "-", data=rgb.tobytes())
    frame = len(buf)//n
    assert len(buf) == frame*n
    frames = np.frombuffer(buf, np.uint8).reshape(n, frame)
    active = w*h if fmt.startswith("yuv") else frame
    name = f"shot.{layout}"

    def offset(delta, begin=0, end=n):
        a = frames.copy()
        if fmt == "rgba":
            dest = a.reshape(n, -1, 4)[begin:end, :, :3]
        else:
            dest = a[begin:end, :active]
        # Limit peak memory when the frame is 4K.
        lut = np.frombuffer(translate(delta), np.uint8)
        for chunk in dest:
            chunk[:] = lut[chunk]
        return a.tobytes()

    cases = []
    if fmt.endswith("le"):
        bits = int(fmt[-4:-2]) if fmt.startswith("yuv") else 16
        def words(delta, begin=0, end=n):
            values = np.frombuffer(buf, "<u2").reshape(n, -1).copy()
            if fmt.startswith("yuv"):
                samples = values[begin:end, :w*h]
            elif fmt == "rgba64le":
                samples = values.reshape(n, -1, 4)[begin:end, :, :3]
            else:
                samples = values[begin:end]
            for row in samples:
                row[:] = np.clip(row.astype(np.int32)+delta, 0, (1 << bits)-1)
            return values.tobytes()

        for delta in [1 << (bits-4), -(1 << (bits-3))]:
            args = ("--brightness", delta, "--layout", layout, "--width", w, "--height", h)
            label = "10bit-luma-plus-64" if fmt == "yuv420p10le" and delta == 64 else f"{bits}bit-brightness-{delta:+d}"
            cases.append(Case(label, words(delta), args))
        first, last = n//3, n//3+max(1, n//4)
        args = ("--brightness", 193, "--layout", layout, "--width", w, "--height", h,
                "--within", f"{first*frame}:{(last-first)*frame}")
        cases.append(Case(f"{bits}bit-shot-only", words(193, first, last), args))
    else:
        for delta in [17, -23]:
            args = ("--brightness", delta, "--layout", layout, "--width", w, "--height", h)
            cases.append(Case(f"brightness-{delta:+d}", offset(delta), args))
        first, last = n//3, n//3+max(1, n//4)
        args = ("--brightness", 9, "--layout", layout, "--width", w, "--height", h,
                "--within", f"{first*frame}:{(last-first)*frame}")
        cases.append(Case("shot-only-brightness", offset(9, first, last), args))
    if fmt in ("rgb24", "rgba", "gray"):
        channels = {"gray": 1, "rgb24": 3, "rgba": 4}[fmt]
        tables = [bytes(max(0, min(255, ((x-128)*factor+50)//100 + 128)) for x in range(256))
                  for factor in [121, 92, 112, 100][:channels]]
        source = frames.reshape(n, -1, channels)
        dest = np.empty_like(source)
        for i, table in enumerate(tables):
            dest[:, :, i] = np.frombuffer(table, np.uint8)[source[:, :, i]]
        cases.append(Case("contrast-curves", dest.tobytes(), ("--curves", "@"), b"".join(tables)))
        if fmt == "rgb24":
            dest[n//2, :128, :] = (40, 60, 80)
            cases.append(Case("curves-and-128-pixel-repair", dest.tobytes()))
    if fmt in ("gray", "yuv420p", "rgb24"):
        rng = np.random.default_rng(seed)
        modified = frames.copy()
        for row in modified:
            sign = rng.integers(0, 2, active, dtype=np.int16)*2-1
            row[:active] = np.clip(row[:active].astype(np.int16)+17+sign, 0, 255)
        cases.append(Case("brightness-and-dither", modified.tobytes()))
    cases.append(Case("trim-head", buf[frame:], ("--start", frame)))
    if frame <= (8 << 20):
        position = (n//2)*frame
        cases.append(Case("duplicate-middle-frame", buf[:position] + buf[position-frame:],
                          ("--at", position, "--insert", "@"), buf[position-frame:position]))
    cut = (n//2)*frame
    cases.append(Case("swap-scenes", buf[cut:] + buf[:cut],
                      ("--copy", f"{cut}:{len(buf)-cut}", "--copy", f"0:{cut}")))
    if n >= 3:
        cases.append(Case("repeat-scene", buf[:cut]+buf,
                          ("--copy", f"0:{cut}", "--copy", f"0:{len(buf)}")))
    return Group("video", f"raw-{layout}", name, buf, cases)


VIDEO = {
    "h264-mp4": ("mp4", "libx264", "yuv420p", ["-preset", "veryfast", "-crf", "18", "-g", "12"]),
    "h264-intra": ("h264", "libx264", "yuv420p", ["-preset", "fast", "-g", "1", "-qp", "18"]),
    "h264-lossless": ("mkv", "libx264rgb", "rgb24", ["-preset", "veryfast", "-qp", "0"]),
    "hevc": ("mp4", "libx265", "yuv420p", ["-preset", "ultrafast", "-crf", "22",
            "-x265-params", "log-level=error:pools=none:frame-threads=1"]),
    "av1": ("webm", "libaom-av1", "yuv420p", ["-cpu-used", "8", "-crf", "33", "-row-mt", "0"]),
    "vp9": ("webm", "libvpx-vp9", "yuv420p", ["-speed", "6", "-deadline", "realtime",
                                             "-b:v", "0", "-crf", "30"]),
    "prores-422": ("mov", "prores_ks", "yuv422p10le", ["-profile:v", "2"]),
    "prores-4444": ("mov", "prores_ks", "yuv444p10le", ["-profile:v", "4"]),
    "ffv1": ("mkv", "ffv1", "bgr0", ["-level", "3", "-g", "1"]),
    "huffyuv": ("avi", "huffyuv", "yuv422p", []),
    "mjpeg": ("avi", "mjpeg", "yuvj422p", ["-q:v", "4"]),
    "mpeg2": ("mpg", "mpeg2video", "yuv420p", ["-q:v", "4"]),
}


def encoded_video(seed, w, h, n, fmt, rgb, gpu=None, fps=25):
    if gpu is not None:
        ext, codec, pix, flags = "mp4", fmt, "yuv420p", ["-gpu", str(gpu), "-preset", "p2", "-cq", "21"]
    else:
        ext, codec, pix, flags = VIDEO[fmt]
    with TemporaryDirectory() as td:
        folder = Path(td)

        def encode(data, name):
            path = folder / f"{name}.{ext}"
            ffmpeg("-f", "rawvideo", "-video_size", f"{w}x{h}", "-pix_fmt", "rgb24",
                   "-framerate", fps, "-i", "-", "-map_metadata", "-1", "-an", "-c:v", codec,
                   "-pix_fmt", pix, *flags, "-threads", "1", "-fflags", "+bitexact", path, data=data)
            output = path.read_bytes()
            decode(output, ext)
            return output

        source = rgb.tobytes()
        buf = encode(source, "base")
        cases = [Case("brightness-export", encode(source.translate(translate(17)), "lift"))]
        changed = rgb.copy()
        changed[n//2, h//4:h//4+max(h//12, 4), w//2:w//2+max(w//10, 4)] = (251, 74, 92)
        cases.append(Case("one-frame-retouch-export", encode(changed.tobytes(), "repair")))
        if n*w*h < 10_000_000:
            curve = bytes(max(0, min(255, ((x-128)*121+50)//100 + 128)) for x in range(256))
            cases.append(Case("contrast-export", encode(source.translate(curve), "contrast")))
            cases.append(Case("trim-and-export", encode(rgb[1:].tobytes(), "trim")))
        if ext in ("mp4", "mov", "mkv", "webm", "avi"):
            dest = folder / f"title.{ext}"
            ffmpeg("-i", folder / f"base.{ext}", "-map", "0", "-c", "copy",
                   "-metadata", f"title=Edit pass {seed:06d}", "-fflags", "+bitexact", dest)
            after = dest.read_bytes()
            decode(after, ext)
            cases.append(Case("remux-title", after))
        if ext in ("mp4", "mov"):
            dest = folder / f"fast.{ext}"
            ffmpeg("-i", folder / f"base.{ext}", "-map", "0", "-c", "copy",
                   "-movflags", "+faststart", "-fflags", "+bitexact", dest)
            after = dest.read_bytes()
            decode(after, ext)
            cases.append(Case("move-moov-to-front", after))
        return Group("video", fmt if gpu is None else f"{fmt}-gpu{gpu}", f"shot.{ext}", buf, cases)


IMAGES = {
    "png": ("png", {}), "bmp": ("bmp", {}), "ppm": ("ppm", {}),
    "tiff": ("tiff", {"compression": "raw"}), "tiff-lzw": ("tiff", {"compression": "tiff_lzw"}),
    "jpeg": ("jpeg", {"quality": 92, "subsampling": 0}), "webp": ("webp", {"quality": 90}),
    "webp-lossless": ("webp", {"lossless": True}), "gif": ("gif", {}),
    "jpeg2000": ("jp2", {"irreversible": False}), "avif": ("avif", {"speed": 9, "max_threads": 1}),
}


def image_cases(seed, w, h, fmt):
    width = w*2
    height = h*2
    image = Image.fromarray(footage(seed, width, height, 1)[0])
    return photo_variants(seed, fmt, image)


def photo_variants(seed, fmt, image):
    width, height = image.size
    w, h = width//2, height//2
    ext, options = IMAGES[fmt]

    def encode(im, exif=None):
        out = io.BytesIO()
        kind = {"jpeg2000": "JPEG2000", "tiff-lzw": "TIFF", "webp-lossless": "WEBP"}.get(fmt, fmt.upper())
        kwargs = dict(options)
        if exif is not None:
            kwargs["exif"] = exif
        im.save(out, format=kind, **kwargs)
        out.seek(0)
        with Image.open(out) as verify:
            verify.load()
            assert verify.size == im.size
        return out.getvalue()

    base = encode(image)
    retouch = image.copy()
    ImageDraw.Draw(retouch).ellipse((w, h, w+11, h+9), fill=(24, 180, 40))
    focus = image.crop((0, 0, width, height-8))
    cases = [Case("brightness", encode(image.point(list(translate(17))*3))),
             Case("contrast", encode(ImageEnhance.Contrast(image).enhance(1.15))),
             Case("retouch", encode(retouch)), Case("crop", encode(focus)),
             Case("mirror", encode(ImageOps.mirror(image)))]
    if ext in ["jpeg", "tiff", "png", "webp"]:
        meta = Image.Exif()
        meta[270] = f"Inspection {seed:06d}"
        cases.append(Case("description", encode(image, meta)))
    return Group("photo", fmt, f"photo.{ext}", base, cases)

AUDIO = {
    "s16le": ("s16le", None), "wav": ("wav", None), "flac": ("flac", "flac"),
    "mp3": ("mp3", "libmp3lame"), "opus": ("opus", "libopus"),
    "aac": ("m4a", "aac"), "vorbis": ("ogg", "libvorbis"), "aiff": ("aiff", "pcm_s16be"),
}


def audio_cases(seed, fmt, seconds):
    rng = np.random.default_rng(seed)
    frames = seconds*48000
    # Correlated random noise, no song or melodic content.
    source = rng.integers(-32000, 32001, size=(frames, 2), dtype=np.int32)
    source[1:] = (source[1:]*3 + source[:-1]) // 4
    source = source.astype("<i2")
    return audio_variants(seed, fmt, source)


def audio_variants(seed, fmt, source):
    frames, channels = source.shape
    ext, codec = AUDIO[fmt]

    def encode(samples, title=None):
        if fmt == "s16le":
            return samples.tobytes()
        if fmt == "wav":
            fp = io.BytesIO()
            with wave.open(fp, "wb") as output:
                output.setnchannels(channels)
                output.setsampwidth(2)
                output.setframerate(48000)
                output.writeframes(samples.tobytes())
            data = fp.getvalue()
            with wave.open(io.BytesIO(data), "rb") as recorded:
                assert recorded.readframes(len(samples)) == samples.tobytes()
            return data
        with TemporaryDirectory() as td:
            path = Path(td)/f"audio.{ext}"
            options = ["-metadata", f"title={title}"] if title else []
            ffmpeg("-f", "s16le", "-ac", channels, "-ar", "48000", "-i", "-", "-c:a", codec,
                   "-fflags", "+bitexact", "-flags:a", "+bitexact", "-threads", "1", *options, path,
                   data=samples.tobytes())
            data = path.read_bytes()
            decode(data, ext, "a")
            return data

    base = encode(source)
    cases = []
    for q in [32768, 88474, -65536]:
        scaled = ((source.astype(np.int64)*q+32768)//65536).clip(-32768, 32767).astype("<i2")
        if fmt in ("wav", "aiff"):
            cases.append(Case(f"gain-q16-{q}", encode(scaled), ("--format", fmt, "--gain-q16", q), command="samples"))
        else:
            cases.append(Case(f"gain-q16-{q}", encode(scaled), ("--gain-q16", q) if fmt == "s16le" else ()))
    mute = source.copy()
    mute[frames//2:frames//2+2400] = 0
    cases.append(Case("mute-50ms", encode(mute)))
    cases.append(Case("trim-100ms", encode(source[4800:])))
    if codec:
        cases.append(Case("metadata-title", encode(source, f"Noise {seed:06d}")))
    return Group("audio", fmt, f"noise.{ext}", base, cases)


MESH = ("glb", "ply", "stl", "obj")


def mesh_cases(seed, fmt, subdivisions):
    original = trimesh.creation.icosphere(subdivisions=subdivisions, radius=1+seed % 23/100)
    rng = np.random.default_rng(seed)
    xyz = original.vertices.copy()
    xyz[:, 2] += 0.03*np.sin(7*xyz[:, 0]+seed)
    original.vertices = xyz
    colors = rng.integers(16, 240, size=(len(xyz), 4), dtype=np.uint8)
    colors[:, 3] = 255
    if fmt in ("glb", "ply"):
        original.visual.vertex_colors = colors

    return mesh_variants(seed, fmt, original, .85)


def mesh_variants(seed, fmt, original, sculpt=0.0):
    faces = len(original.faces)
    xyz = original.vertices.copy()
    def encode(mesh, transform=None):
        obj = mesh
        if fmt == "glb":
            obj = trimesh.Scene()
            obj.add_geometry(mesh, node_name="Shape", geom_name="Sphere", transform=transform)
        data = obj.export(file_type=fmt)
        if isinstance(data, str):
            data = data.encode()
        parsed = trimesh.load(io.BytesIO(data), file_type=fmt, force="mesh", process=False)
        assert len(parsed.faces) == faces and np.isfinite(parsed.vertices).all()
        return data

    base = encode(original)
    cases = []
    for name in ["one-vertex", "sculpt-region", "scale-geometry", "reorder-faces"]:
        variant = original.copy()
        if name == "one-vertex":
            variant.vertices[seed % len(xyz), 2] += .125
        elif name == "sculpt-region":
            variant.vertices[xyz[:, 0] > sculpt, 2] -= .092
        elif name == "scale-geometry":
            variant.vertices *= 1.025
        else:
            variant.faces = np.roll(original.faces, faces//3, axis=0)
        cases.append(Case(name, encode(variant)))
    if fmt in ("glb", "ply") and original.visual.kind == "vertex":
        colors = original.visual.vertex_colors
        recolored = original.copy()
        recolored.visual.vertex_colors[:, 0] = np.minimum(colors[:, 0].astype(int)+13, 255)
        cases.append(Case("recolor", encode(recolored),
                          ("--format", "ply", "--shift", 13) if fmt == "ply" else (), command="samples"))
    if fmt in ("ply", "stl"):
        if fmt == "ply":
            at = base.index(b"end_header\n")+11
            stride, count, columns = (16 if b"property uchar red" in base[:at] else 12), len(xyz), 3
        else:
            at, stride, count, columns = 96, 50, faces, 9
        for ppm in [1025000, 500000]:
            scaled = bytearray(base)
            values = np.ndarray((count, columns), "<f4", buffer=scaled, offset=at, strides=(stride, 4))
            values[:] = (values.astype(np.float64)*ppm)/1000000
            parsed = trimesh.load(io.BytesIO(scaled), file_type=fmt, force="mesh", process=False)
            assert len(parsed.faces) == faces and np.isfinite(parsed.vertices).all()
            cases.append(Case(f"stored-coordinate-scale-{ppm}", bytes(scaled),
                              ("--format", fmt, "--scale-ppm", ppm), command="samples"))
    if fmt == "glb":
        moved = np.eye(4)
        moved[:3, 3] = [.5, 0, 0]
        cases.append(Case("move-node", encode(original, moved)))
    return Group("3d", fmt, f"sphere.{fmt}", base, cases)


def opaque(seed, size):
    rng = np.random.default_rng(seed)
    raw = rng.bytes(size)
    cases = []
    for length in (1, 512, 65536):
        pos = size//2
        data = rng.bytes(length)
        cases.append(Case(f"replace-{length}", raw[:pos]+data+raw[pos+length:],
                          ("--at", pos, "--remove", length, "--insert", "@"), data))
    scattered = bytearray(raw)
    for position in rng.choice(size, size=800, replace=False):
        scattered[position] ^= 0x40
    cases.append(Case("800-scattered", bytes(scattered)))
    cases.append(Case("pad-start", bytes(4096)+raw))
    cases.append(Case("insert-delete", raw[:321]+rng.bytes(4096)+raw[321:-4096]))
    cases.append(Case("unrelated", rng.bytes(size)))
    return Group("opaque", "binary", "unknown.dat", raw, cases)


def catalog(profile, seed, gpus, select):
    """Yield one callable at a time, keeping only one group in memory."""
    shape = {
        "smoke": (160, 96, 14), "matrix": [(160, 96, 16), (320, 180, 18), (480, 270, 24)][seed % 3],
        "hd": (1920, 1080, 12), "uhd": (3840, 2160, 4),
    }[profile]
    w, h, n = shape
    small = profile in ("smoke", "matrix")
    if "video" in select:
        rgb = footage(seed, w, h, n)
        for layout in ["gray8", "rgb24", "rgba", "yuv420p", "yuv422p", "yuv444p",
                       "gray16le", "rgb48le", "rgba64le",
                       *(f"yuv{c}p{bits}le" for bits in (10, 12, 16) for c in (420, 422, 444))]:
            yield "video", f"raw-{layout}", shape, lambda kind=layout: raw(seed, w, h, n, kind, rgb)
        for fmt in VIDEO:
            yield "video", fmt, shape, lambda kind=fmt: encoded_video(seed, w, h, n, kind, rgb)
        for device in gpus:
            for fmt in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"]:
                yield ("video", f"{fmt}-gpu{device}", shape,
                       lambda kind=fmt, gpu=device: encoded_video(seed, w, h, n, kind, rgb, gpu))
        del rgb
    if "photo" in select:
        iw, ih = (w, h) if small else (w//2, h//2)
        for fmt in IMAGES:
            yield "photo", fmt, (iw*2, ih*2), lambda kind=fmt: image_cases(seed, iw, ih, kind)
    if "audio" in select:
        seconds = 1+seed % 4 if small else 20
        for fmt in AUDIO:
            yield "audio", fmt, (seconds, 48000, 2), lambda kind=fmt: audio_cases(seed, kind, seconds)
        for fmt in ["wav-s24le", "wav-s32le", "wav-f32le", "aiff-s24be", "aiff-s32be"]:
            yield "audio", fmt, (seconds, 48000, 2), lambda kind=fmt: linear_audio(seed, kind, seconds)
    if "3d" in select:
        depth = 3+seed % 2 if small else 5
        for fmt in MESH:
            yield "3d", fmt, (depth,), lambda kind=fmt: mesh_cases(seed, kind, depth)
    if "opaque" in select:
        size = ((1+(seed%3)) << 20)+123 if small else (16 << 20)+5
        yield "opaque", "binary", (size,), lambda: opaque(seed, size)


def linear_audio(seed, fmt, seconds):
    """Signed or float PCM, with headers written and decoded by FFmpeg."""
    container, raw = fmt.split("-")
    bits = int(raw[1:3])
    is_float = raw.startswith("f")
    big = raw.endswith("be")
    rng = np.random.default_rng(seed)
    bound = 1 << (bits-1)
    count = seconds*48000*2
    if is_float:
        source = rng.uniform(-.8, .8, size=count).astype("<f4")
    else:
        source = rng.integers(-bound, bound, size=count, dtype=np.int64)

    def encode(signal):
        if is_float:
            samples = signal.astype("<f4").tobytes()
        else:
            words = signal.astype(">i4" if big else "<i4")
            if bits == 24:
                packed = np.frombuffer(words.tobytes(), np.uint8).reshape(-1, 4)
                samples = (packed[:, 1:] if big else packed[:, :3]).tobytes()
            else:
                samples = words.tobytes()
        with TemporaryDirectory() as td:
            path = Path(td)/f"noise.{container}"
            ffmpeg("-f", raw, "-ac", 2, "-ar", 48000, "-i", "-", "-c:a", "copy",
                   "-fflags", "+bitexact", path, data=samples)
            back = ffmpeg("-i", path, "-c:a", f"pcm_{raw}", "-f", raw, "-")
            assert samples == back
            return path.read_bytes()

    cases = []
    base = encode(source)
    for amount in ([500000, 1025000, -1000000] if is_float else [32768, 88474, -65536]):
        if is_float:
            scaled = (source.astype(np.float64)*amount/1000000).astype("<f4")
            flag = "--scale-ppm"
        else:
            scaled = ((source*amount+32768)//65536).clip(-bound, bound-1)
            flag = "--gain-q16"
        target = encode(scaled)
        cases.append(Case(flag[2:] + f"-{amount}", target, ("--format", container, flag, amount),
                          command="samples"))
    # Small secondary edit after the gain. Every exception must survive.
    scaled[count//3::13171] = 0
    cases.append(Case("gain-and-dropouts", encode(scaled)))
    return Group("audio", fmt, f"noise.{container}", base, cases)
