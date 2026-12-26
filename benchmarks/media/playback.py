"""Seek by time in a standard player without materializing the movie.

Counter directly measures request and response bytes at the TCP application
boundary. Each seek uses a new player, including probe and read-ahead traffic.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import random
import statistics
import subprocess
import threading
from urllib.parse import urlsplit

from common import hardware, run, save, short
from network import Loopback
from reference import BRIGHTNESS, FRAME, SIZE
from strip_movie import content, panels, LUT


@contextmanager
def view(work, binary, source, strips):
    name,layout,dim = ("split.gray","gray8","2000") if strips else ("loop.yuv","yuv422p","1000")
    args = [binary,"view",name,"-s",source,"--y4m",layout,"--width",dim,"--height",dim,"--fps","25:1"]
    proc = subprocess.Popen(args, cwd=work, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        parts = urlsplit(proc.stdout.readline().decode().strip())
        if not parts.netloc:
            raise RuntimeError(proc.stderr.read().decode()[:1024])
        assert parts.hostname == "127.0.0.1" and parts.path.endswith(".y4m")
        with Loopback((parts.hostname, parts.port)) as meter:
            proxy = threading.Thread(target=meter.serve_forever, daemon=True)
            proxy.start()
            try:
                yield f"http://127.0.0.1:{meter.server_address[1]}{parts.path}", meter
            finally:
                meter.shutdown()
                proxy.join()
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def trial(folder, binary, strips, client, count, label, stream_copy):
    result = {"machine":hardware(binary),"strips":strips,"client":short(client,"-version"),
              "seed":729204,"stream_copy":stream_copy,"cases":[]}
    name = folder / f"playback-{label}.json"
    if strips:
        info = json.loads((folder/"strip-movie.json").read_text())
        assert info["status"]=="pass"
        frame_size, frames = 4_000_000,info["frames"]
        groups = panels()
        expected = lambda n: content(groups, n)
        old = "source"
    else:
        raw = (folder/"loop.yuv").read_bytes()
        frame_size, frames, old = FRAME, SIZE//FRAME, "movie"
        expected = lambda n: raw[(n*FRAME)%len(raw): (n*FRAME)%len(raw)+FRAME]
    result.update(frame_bytes=frame_size, frames=frames, size=frame_size*frames)
    rng = random.Random(result["seed"])
    cases = [i for i in [0,1,1001,123456,360000,frames-2,frames-1] if 0 <= i < frames]
    cases.extend(rng.randrange(frames) for _ in range(count))
    table = bytes(min(x+BRIGHTNESS,255) for x in range(256))
    try:
        for source in [old,"grade"]:
            with view(folder/"sender",binary,source,strips) as (url, meter):
                for frame in cases:
                    a,b = meter.values()
                    t = f"{frame/25:.2f}"
                    row = {"branch":source,"frame":frame,"seconds_position":t}
                    result["cases"].append(row)
                    try:
                        # A backward Y4M seek can include a preroll packet.
                        # Decode it to let FFmpeg apply accurate timestamp
                        # selection. Keep copy mode as a negative control.
                        codec = (["-c:v","copy"] if stream_copy else
                                 ["-fps_mode","passthrough","-threads","1","-c:v","rawvideo"])
                        out, seconds = run([client,"-v","error","-nostdin","-ss",t,"-i",url,
                                            "-frames:v","1",*codec,"-f","rawvideo","pipe:1"],timeout=45)
                    finally:
                        x,y = meter.values()
                        row.update(request_bytes=x-a,response_bytes=y-b)
                    ref = expected(frame)
                    if source == "grade":
                        ref = ref.translate(LUT) if strips else ref[:FRAME//2].translate(table) + ref[FRAME//2:]
                    row.update(match=out==ref,seconds=seconds)
                    assert out==ref and len(out)==frame_size, f"incorrect frame {frame}, got {len(out)} bytes"
                    print(source,frame,seconds,"s",y-b,"response bytes",flush=True)
        result["median_seconds"]=statistics.median(row["seconds"] for row in result["cases"])
        result["median_response_bytes"]=statistics.median(row["response_bytes"] for row in result["cases"])
        result["max_response_bytes"]=max(row["response_bytes"] for row in result["cases"])
        result["status"]="pass"
    except Exception as err:
        result.update(status="failed",error=str(err).replace(locals().get("url","no URL"),"URL"))
        raise
    finally:
        save(name,result)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary",required=True,type=Path)
    parser.add_argument("--strip",action="store_true")
    parser.add_argument("--ffmpeg",default="ffmpeg")
    parser.add_argument("--count",type=int,default=25)
    parser.add_argument("--label",default="accurate")
    parser.add_argument("--stream-copy",action="store_true")
    args=parser.parse_args()
    trial(args.directory.resolve(),args.binary.resolve(),args.strip,args.ffmpeg,args.count,args.label,args.stream_copy)
