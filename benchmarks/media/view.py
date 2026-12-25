"""Seek into both 1 TB revisions with a real HTTP client and FFmpeg."""
import argparse
from contextlib import contextmanager
import http.client
import json
from pathlib import Path
import random
import statistics
import subprocess
import time
import threading
from network import Loopback
from urllib.parse import urlsplit

from common import hardware, run, save
from reference import BRIGHTNESS, FRAME, SIZE


@contextmanager
def view(work, binary, source):
    proc = subprocess.Popen([binary, "view", "loop.yuv", "--source", source],
                            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        url = proc.stdout.readline().decode().strip()
        if not url:
            raise RuntimeError(proc.stderr.read().decode()[:1024])
        assert urlsplit(url).hostname == "127.0.0.1"
        yield url
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=10)


def trial(folder, binary, source, work, timestamp=False):
    method = "timestamp" if timestamp else "offset"
    name = f"view-{method}-{source}.json"
    result = {"machine": hardware(binary), "work": work, "source": source, "method": method}
    raw = (folder / "loop.yuv").read_bytes()
    expected_hash = json.loads((folder / "oracle.json").read_bytes())[
        "grade" if source == "grade" else "base"]["blake3"]
    if source == "grade":
        table = bytes(min(x + BRIGHTNESS, 255) for x in range(256))
        raw = b"".join(raw[i:i + FRAME // 2].translate(table) + raw[i + FRAME // 2:i + FRAME]
                       for i in range(0, len(raw), FRAME))
    try:
        with view(folder / work, binary, source) as url:
            parts = urlsplit(url)
            client = http.client.HTTPConnection(parts.hostname, parts.port, timeout=20)

            def request(method, status, interval=None, path=parts.path):
                client.request(method, path, headers={"Range": interval} if interval else {})
                resp = client.getresponse()
                assert resp.status == status, (resp.status, status, interval)
                return resp

            resp = request("HEAD", 200)
            assert int(resp.getheader("Content-Length")) == SIZE
            assert resp.getheader("ETag") == f'"{expected_hash}"'
            assert resp.getheader("Accept-Ranges") == "bytes"
            assert resp.read() == b""
            request("GET", 404, path="/").read()
            request("GET", 404, path="/.dits/HEAD").read()
            for invalid in ["bytes=1-0", f"bytes={SIZE}-", "bytes=0-1,5-9", "bytes=-0"]:
                resp = request("GET", 416, invalid)
                assert resp.getheader("Content-Range") == f"bytes */{SIZE}"
                assert not resp.read()
            rng = random.Random(43112)
            ranges = [(0, 1), (SIZE - 1, 1), (FRAME - 4, 7), (SIZE - 4096, 4096),
                      (0, FRAME), (SIZE - FRAME, FRAME), (len(raw) - 300, 12000)]
            ranges.extend((rng.randrange(SIZE - 65536), rng.randint(1, 65536)) for _ in range(505))
            durations = []
            loop = raw * 2
            for i, (start, n) in enumerate(ranges):
                before = time.perf_counter()
                interval = f"bytes={start}-{start+n-1}"
                if i == 1:
                    interval = "bytes=-1"
                if i == 3:
                    interval = f"bytes={start}-"
                resp = request("GET", 206, interval)
                assert int(resp.getheader("Content-Length")) == n
                assert resp.getheader("Content-Range") == f"bytes {start}-{start+n-1}/{SIZE}"
                offset = start % len(raw)
                assert resp.read() == loop[offset:offset+n], (start, n)
                durations.append(round(time.perf_counter() - before, 6))
            result["ranges"] = {"seed": 43112, "passed": len(durations),
                                "requested_bytes": sum(n for _, n in ranges),
                                "median_seconds": statistics.median(durations),
                                "raw_seconds": durations}
            client.close()
            result["ffmpeg"] = []
            with Loopback((parts.hostname, parts.port)) as meter:
                proxy = threading.Thread(target=meter.serve_forever, daemon=True)
                proxy.start()
                url = f"http://127.0.0.1:{meter.server_address[1]}{parts.path}"
                try:
                    for frame in [0, 1001, 123456, 360000, SIZE // FRAME - 1]:
                        opts = (["-ss", f"{frame / 25:.2f}"] if timestamp else
                                ["-offset", str(frame * FRAME), "-end_offset", str((frame + 1) * FRAME)])
                        a, b = meter.values()
                        row = {"frame": frame, "offset": frame * FRAME}
                        result["ffmpeg"].append(row)
                        try:
                            output, elapsed = run([
                                "ffmpeg", "-v", "error", "-nostdin", *opts, "-f", "rawvideo",
                                "-framerate", "25", "-pixel_format", "yuv422p", "-video_size", "1000x1000",
                                "-i", url, "-frames:v", "1", "-c:v", "copy", "-f", "rawvideo", "pipe:1"
                            ], timeout=45)
                        finally:
                            x, y = meter.values()
                            row.update(request_bytes=x-a, response_bytes=y-b)
                        offset = (frame * FRAME) % len(raw)
                        match = output == raw[offset:offset + FRAME]
                        row.update(match=match, seconds=elapsed, bytes=len(output))
                        assert match, ("FFmpeg frame mismatch", frame)
                        if not timestamp:
                            assert FRAME < row["response_bytes"] < FRAME + 4096, row
                finally:
                    meter.shutdown()
                    proxy.join()
        result["status"] = "pass"
    except Exception as err:
        result.update(status="failed", error=str(err).replace(locals().get("url", "no URL"), "URL"))
        raise
    finally:
        save(folder / name, result)
    print(name, len(durations), "range checks, 5 FFmpeg seeks", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Python assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--source", choices=["movie", "grade"], required=True)
    parser.add_argument("--work", default="sender")
    parser.add_argument("--timestamp", action="store_true", help="test a demuxer-dependent -ss seek")
    args = parser.parse_args()
    trial(args.directory.resolve(), args.binary.resolve(), args.source, args.work, args.timestamp)
