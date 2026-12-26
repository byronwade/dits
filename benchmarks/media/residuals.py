"""Real FFmpeg image sequences, sample dither and controlled acquisition noise.

The "reused" group repeats a noise field but applies it to different frames.
"fresh" generates independent noise per pixel in every frame, intentionally
exceeding the writer's in-memory candidate allowance in the largest case.
"""
import numpy as np

from fixtures import Case, Group, ffmpeg


def dither(seed, count, size, scenario):
    width, height = size, size
    base = ffmpeg("-f", "lavfi", "-i", f"testsrc2=s={width}x{height}:rate=24",
                  "-frames:v", count, "-pix_fmt", "gray", "-c:v", "rawvideo",
                  "-threads", 1, "-f", "rawvideo", "-")
    original = np.frombuffer(base, np.uint8).reshape(count, height, width)
    # Scale into a safe, non-clipping interval before the test.
    pixels = (original.astype(np.uint16)*194//255+23).astype(np.uint8)
    del original,base
    rng = np.random.default_rng([seed, count, size])
    variants = []
    revised = np.empty_like(pixels)
    for i,image in enumerate(pixels):
        if scenario == "fresh":
            # Eight possible offsets. 3 independent bits per pixel.
            delta = rng.integers(13, 21, image.shape, dtype=np.uint8)
        elif scenario == "reused":
            if i == 0:
                delta = rng.integers(13, 21, image.shape, dtype=np.uint8)
        elif scenario == "quantized":
            # Compare an integer approximation with an independent grading rule.
            revised[i] = np.rint(np.power(image.astype(np.float64)/255, .87)*255
                                 +rng.uniform(-.55,.55,size=image.shape)).astype(np.uint8)
            continue
        elif scenario == "streaks":
            delta = rng.integers(9, 24, (height,1), dtype=np.uint8)
        elif scenario == "band":
            delta = 0
            if i in (0, count-1):
                delta = rng.integers(0,2,image.shape,dtype=np.uint8)
        elif scenario == "signed":
            delta = rng.integers(0,2,image.shape,dtype=np.uint8)*2+16
        else:
            raise ValueError(scenario)
        revised[i] = image+delta
    from blake3 import blake3
    total = len(set(blake3(part).digest() for part in pixels))
    assert total == count
    variants.append(Case(scenario,revised.tobytes(),metrics={"distinct_base_frames":total}))
    return Group("video",f"residual-{scenario}","sequence.gray",pixels.tobytes(),variants)


def residual_catalog(profile, seed, gpus, select):
    if "video" in select:
        for size, count in [(256, 16), (1024, 9), (2048, 13)]:
            for name in ("signed","fresh","reused","band","streaks","quantized"):
                yield "video", f"residual-{name}", (size,size,count), (
                    lambda s=size,n=count,scenario=name:dither(seed,n,s,scenario))
