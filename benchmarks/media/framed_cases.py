"""Verify grading in the original byte layout, including non-pixel bytes."""
import io
import numpy as np
from PIL import Image
from fixtures import Case, Group, decode, ffmpeg, footage


def photo(rgb, fmt):
    src = Image.fromarray(rgb)
    if fmt == "pgm":
        src = src.convert("L")
    w, h = src.size

    def encode(pixels):
        buf = io.BytesIO()
        im = Image.fromarray(pixels)
        im.save(buf, format="BMP" if fmt == "bmp" else "PPM")
        assert Image.open(io.BytesIO(buf.getvalue())).tobytes() == im.tobytes()
        return buf.getvalue()

    data = np.asarray(src).astype(np.int64)
    x, y = 7, 3
    width, height = w-13, h-11
    yy, xx = np.ogrid[:height, :width]
    dx, dy = width-1, height-1
    factors = (-19, 3, 31, -2)
    num = -19*(dx-xx)*(dy-yy)+3*xx*(dy-yy)+31*(dx-xx)*yy-2*xx*yy
    offset = (2*num+dx*dy)//(2*dx*dy)
    adjusted = data.copy()
    adjusted[y:y+height, x:x+width] += offset if data.ndim == 2 else offset[:, :, None]
    cases = [Case("constant", encode((data+17).clip(0, 255).astype(np.uint8)),
                  ("--format", fmt, "--brightness", 17), command="grade"),
             Case("rectangle-gradient", encode(adjusted.clip(0, 255).astype(np.uint8)),
                  ("--format", fmt, "--rect", f"{x}:{y}:{width}:{height}", "--key",
                   "0:"+",".join(map(str, factors))), command="grade")]
    return Group("photo", "framed-"+fmt, "image."+fmt, encode(data.astype(np.uint8)), cases)


def video(rgb, layout):
    n, h, w, _ = rgb.shape
    data = ffmpeg("-f", "rawvideo", "-video_size", f"{w}x{h}", "-framerate", 25, "-pix_fmt", "rgb24",
                  "-i", "-", "-pix_fmt", layout, "-threads", 1, "-strict", "-1",
                  "-f", "yuv4mpegpipe", "-", data=rgb.tobytes())
    head = data.index(b"\n")+1
    stride, extra = divmod(len(data)-head, n)
    assert extra == 0
    assert all(data.startswith(b"FRAME\n", head+i*stride) for i in range(n))
    bits = int(layout[-4:-2]) if layout.endswith("le") else 8
    scale = 1 << (bits-8)
    size = 1 if bits == 8 else 2

    def lift(a, b, start, stop):
        result = bytearray(data)
        luma = np.ndarray((n, w*h), dtype=np.uint8 if bits == 8 else "<u2", buffer=result,
                          offset=head+6, strides=(stride, size))
        assert luma.max() < (1 << bits)
        den = max(stop-start, 1)
        for t in range(start, stop+1):
            delta = (2*((den-t+start)*a+(t-start)*b)+den)//(2*den)
            luma[t] = (luma[t].astype(np.int32)+delta).clip(0, (1 << bits)-1)
        target = bytes(result)
        decode(target, "y4m")
        return target

    cases = [Case("constant", lift(17*scale, 17*scale, 0, n-1),
                  ("--format", "y4m", "--brightness", 17*scale), command="grade"),
             Case("shot-ramp", lift(-15*scale, 3*scale, 2, n-3), ("--format", "y4m", "--key",
                  f"2:{-15*scale}", "--key", f"{n-3}:{3*scale}"), command="grade"),
             Case("one-frame", lift(9*scale, 9*scale, n-1, n-1),
                  ("--format", "y4m", "--key", f"{n-1}:{9*scale}"), command="grade")]
    return Group("video", "y4m-"+layout, "shot.y4m", data, cases)


def framed_catalog(profile, seed, gpus, select):
    w, h, n = [(157, 93, 9), (238, 136, 15), (319, 185, 19), (408, 256, 22)][seed%4]
    data = footage(seed, w, h, n)
    if "photo" in select:
        for fmt in ("bmp", "ppm", "pgm"):
            yield "photo", "framed-"+fmt, (w, h), lambda f=fmt: photo(data[0], f)
    if "video" in select:
        for fmt in ["gray", "gray16le", *(f"yuv{c}p{suffix}" for c in [420, 422, 444] for suffix in ("", "10le", "12le", "16le"))]:
            yield "video", "y4m-"+fmt, (w, h, n), lambda f=fmt: video(data, f)
