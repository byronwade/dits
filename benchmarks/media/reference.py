"""Independent, byte-by-byte oracle for the decimal TB raw movie experiment."""
import argparse
import json
import pathlib
import subprocess
import time
import blake3

FRAME = 2_000_000  # 1000x1000 8-bit YUV 4:2:2, planar
FRAMES = 16
REPEAT = 31_250
BRIGHTNESS = 17
SIZE = FRAME * FRAMES * REPEAT


def fixture(folder):
    target = folder / "loop.yuv"
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                    "testsrc2=size=1000x1000:rate=25", "-frames:v", str(FRAMES),
                    "-pix_fmt", "yuv422p", "-c:v", "rawvideo", "-threads", "1",
                    "-f", "rawvideo", "-n", str(target)], check=True)
    raw = target.read_bytes()
    assert len(raw) == FRAME * FRAMES
    lut = bytes(min(i + BRIGHTNESS, 255) for i in range(256))
    graded = b"".join(raw[i:i + FRAME // 2].translate(lut) + raw[i + FRAME // 2:i + FRAME]
                      for i in range(0, len(raw), FRAME))
    return raw, graded


def reference(folder):
    raw, graded = fixture(folder)
    assert SIZE == 10**12
    assert len({raw[i:i + FRAME] for i in range(0, len(raw), FRAME)}) == FRAMES
    result = {"bytes": SIZE, "period_bytes": len(raw), "frames_per_period": FRAMES,
              "repetitions": REPEAT, "brightness": BRIGHTNESS, "blake3": blake3.__version__,
              "different_bytes": sum(a != b for a, b in zip(raw, graded)) * REPEAT}
    for key, period in [("base", raw), ("grade", graded)]:
        start = time.monotonic()
        digest = blake3.blake3()
        for i in range(REPEAT):
            digest.update(period)
            if (i + 1) % 3125 == 0:
                print(key, (i + 1) * len(period), "bytes hashed", flush=True)
        result[key] = {"blake3": digest.hexdigest(), "period_blake3": blake3.blake3(period).hexdigest(),
                       "seconds": time.monotonic() - start}
        (folder / "oracle.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=pathlib.Path)
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    print(json.dumps(reference(args.directory), indent=2))
