"""Validate native HEVC preparation against raw source samples.

The first decoder reads the MP4. dec265 independently decodes an elementary
stream remuxed without transcoding. Compare each plane at every frame.
No original or prepared media is retained. Requires FFmpeg with libx265,
ffprobe and, for an independent implementation, dec265 with -o support.
"""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import time
import traceback

import blake3
import numpy as np

import affine
from common import hardware, increase, run, save, short
from network import endpoint, receive
from public_inputs import verify_file
from simulate import digest, inspect, inventory
from weighted import apply, control, hamming, PIX
from weighted_trials import evaluate, generate, plan, runs


def source(folder, dims, inputs):
    w, h, depth, rate, n, name = dims
    size = w*h*3//2*(1 if depth == 8 else 2)
    if name == "FourPeople-full.y4m":
        verify_file(inputs, name)
        return inputs/name
    data = generate(*dims, inputs)
    path = folder/"input.y4m"
    with path.open("xb") as f:
        chroma = "420jpeg" if depth == 8 else "420p10"
        f.write(f"YUV4MPEG2 W{w} H{h} F{rate}:1 Ip A1:1 C{chroma}\n".encode())
        assert len(data) == n*size
        for i in range(n):
            f.write(b"FRAME\n")
            f.write(memoryview(data)[i*size:(i+1)*size])
    return path


def samples(path, n, size):
    with path.open("rb") as f:
        assert f.readline(256).startswith(b"YUV4MPEG2 ")
        for i in range(n):
            assert f.readline(128) == b"FRAME\n", i
            raw = f.read(size)
            assert len(raw) == size
            yield raw
        assert f.read(1) == b""


def locations(base, n, rate):
    raw, _ = run(["ffprobe", "-v", "error", "-show_entries",
                  "stream=nb_frames,duration_ts,time_base,codec_tag_string:packet=pos,size,pts,duration",
                  "-of", "json", base])
    info = json.loads(raw)
    assert len(info["streams"]) == 1
    st = info["streams"][0]
    assert st["codec_tag_string"] == "hvc1" and int(st["nb_frames"]) == n*2
    assert st["time_base"] == f"1/{rate*2}" and int(st["duration_ts"]) == 2*n
    packets = info["packets"]
    assert len(packets) == 2*n
    pos = int(packets[0]["pos"])
    for i, packet in enumerate(packets):
        assert int(packet["pos"]) == pos and packet["pts"] == i and packet["duration"] == 1
        pos += int(packet["size"])
    return [int(p["pos"])+9 for p in packets[1::2]]


def command(n, lifts):
    if len(set(lifts)) == 1:
        return ["--offset", str(lifts[0])]
    if all(lifts[i] == round((lifts[-1]*i+lifts[0]*(n-1-i))/(n-1)) for i in range(n)):
        return ["--key", f"0:{lifts[0]}", "--key", f"{n-1}:{lifts[-1]}"]
    return [x for i, v in enumerate(lifts) for x in ("--key", f"{i}:{v}")]


def client_check(decoder, independent, path, input_path, dims, steps, expected_sha, evaluator=evaluate):
    w, h, depth, rate, n, name = dims
    out = path.parent/"frames.yuv"
    if independent:
        elementary = path.with_suffix(".h265")
        run(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", path, "-c:v", "copy",
             "-bsf:v", "hevc_mp4toannexb", "-f", "hevc", elementary])
        _, seconds = run([decoder, "-q", "-t", "0", "-o", out, elementary], timeout=1800)
        elementary.unlink()
    else:
        _, seconds = run([decoder, "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-i", path,
                          "-fps_mode", "passthrough", "-pix_fmt", PIX[depth], "-threads", "1",
                          "-f", "rawvideo", out], timeout=1800)
    size = w*h*3//2*(1 if depth == 8 else 2)
    sha = hashlib.sha256()
    b3 = blake3.blake3()
    measures = []
    with out.open("rb") as f:
        for i, ref in enumerate(samples(input_path, n, size)):
            data = f.read(size)
            assert len(data) == size, (decoder, i)
            sha.update(data)
            b3.update(data)
            case = evaluator(ref, data, (w, h, depth, rate, 1, name), [steps[i]])[0]
            measures.append(case)
        assert f.read(1) == b""
    out.unlink()
    return dict(decoder=decoder, demuxed=independent, seconds=seconds, raw_blake3=b3.hexdigest(),
                sha256=sha.hexdigest(), measurements=measures,
                exact=(expected_sha is None or expected_sha == sha.hexdigest())
                and all(case["luma_wrong"] == case["chroma_wrong"] == 0 for case in measures))


def check(row, binary, dims, folder, inputs, clients, wire, color=False):
    w, h, depth, rate, n, name = dims
    data = source(folder, dims, inputs)
    base = "copy.mp4"
    sender, peer = folder/"sender", folder/"peer"
    for root in [sender, peer]:
        root.mkdir()
        run([binary, "init"], root)
    with data.open("rb") as stream:
        initial = hashlib.file_digest(stream, "sha256").hexdigest()
    args = [binary, "prepare-hevc", data, "--output", base, "--json"]
    if color:
        args.append("--color")
    record, seconds = run(args, sender, timeout=7200)
    report = json.loads(record)
    row.update(report=report, input_file_sha256=initial, prepare_seconds=seconds)
    with data.open("rb") as stream:
        assert hashlib.file_digest(stream, "sha256").hexdigest() == initial
    assert report["frames"] == n and report["plan"]["format"] == PIX[depth]
    assert report["plan"]["omitted_streams"] == 0 and not report["plan"]["rate_override"]
    assert report["plan"]["fps_num"] == rate and report["plan"]["fps_den"] == 1
    positions = locations(sender/base, n, rate)
    content = (sender/base).read_bytes()
    run([binary, "add", base], sender)
    run([binary, "commit", "-m", "prepared"], sender)
    row["edits"] = []
    if color:
        make, encode, cli, evaluator, cases = affine.apply, affine.word, affine.command, affine.measure, affine.runs
        identity, challenge = affine.NEUTRAL, affine.CHALLENGE
    else:
        make, encode, cli, evaluator, cases = apply, control, command, evaluate, runs
        identity, challenge = 0, 17
    parent, previous = "main", [identity]*n
    for i, (label, steps) in enumerate(cases(n)):
        branch = f"edit-{i}" if i else "main"
        case = dict(label=label, branch=branch)
        row["edits"].append(case)
        target = make(content, positions, steps)
        case["expected_blake3"] = digest(target)
        del target
        if i:
            flags = ["--from", parent, *cli(n, steps)]
            out, secs = run([binary, "relight", base, "-b", branch, *flags, "--json"], sender)
            case.update(flags=flags, author_seconds=secs, grade=json.loads(out))
        assert inspect(sender, branch, base)[1:] == (case["expected_blake3"], len(content))
        if wire:
            with endpoint(binary, folder) as (url, meter):
                run([binary, "remote", "set-url" if i else "add", "origin", url], peer)
                inv = inventory(peer)
                flags = ["--into", "review"]+(["--incremental"] if i else [])
                case["transfer"] = receive(binary, peer, meter, branch, *flags)
                case["repeat"] = receive(binary, peer, meter, branch, *flags, "--max-bytes", "0")
                assert case["repeat"]["copied"] == case["repeat"]["bytes"] == 0
                case["new_objects"] = increase(inv, inventory(peer))
                assert case["transfer"]["bytes"] == case["new_objects"]["total"]
            root = peer
        else:
            root = sender
        out, _ = run([binary, "cat", base, "-s", "review" if wire else branch], root)
        assert digest(out) == case["expected_blake3"]
        path = folder/"show.mp4"
        path.write_bytes(out)
        del out
        case["decodes"] = []
        expected = {identity: report["decoded_sha256"], challenge: report["shifted_sha256"]}.get(
            steps[0] if len(set(steps)) == 1 else None)
        for decoder, independent in clients:
            try:
                decoded = client_check(decoder, independent, path, data, dims, steps, expected, evaluator)
            except Exception as error:
                traceback.print_exc()
                decoded = dict(decoder=decoder, exact=False, error=repr(error)[:500])
                for path2 in (folder/"frames.yuv", path.with_suffix(".h265")):
                    path2.unlink(missing_ok=True)
            case["decodes"].append(decoded)
        case["exact"] = all(r["exact"] for r in case["decodes"])
        if i:
            actual = sum(hamming(encode(old), encode(new)) for old, new in zip(previous, steps))
            assert actual == case["grade"]["changed_positions"]
        parent, previous = branch, steps
        print(name, depth, label, case["exact"], flush=True)
    assert digest((sender/base).read_bytes()) == digest(content)
    assert all(t["exact"] for t in row["edits"])


def main():
    if not __debug__:
        raise SystemExit("Enable assertions.")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("report", type=Path)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--decoder", action="append", default=["ffmpeg"])
    p.add_argument("--dec265", help="path to dec265 from libde265")
    p.add_argument("--inputs", type=Path)
    p.add_argument("--color", action="store_true", help="prepare independent per-plane controls and test mixed grades")
    p.add_argument("--full", action="store_true", help="use just the 601-frame Xiph clip")
    p.add_argument("--network", action="store_true", help="receive each revision over HTTP before decoding")
    args = p.parse_args()
    clients = [(v, False) for v in args.decoder]
    versions = {v: short(v, "-version") for v in args.decoder}
    if args.dec265:
        clients.append((args.dec265, True))
        versions[args.dec265] = hashlib.sha256(Path(args.dec265).read_bytes()).hexdigest()
    inputs = args.inputs.resolve() if args.inputs else None
    plan_rows = [(1280, 720, 8, 60, 601, "FourPeople-full.y4m")] if args.full else plan(inputs, not args.color)
    report = dict(machine=hardware(args.binary), clients=versions, network=args.network, color=args.color, numpy=np.__version__, movies=[])
    counts = Counter()
    for dims in plan_rows:
        row = dict(dims=dims)
        report["movies"].append(row)
        started = time.monotonic()
        try:
            with TemporaryDirectory() as folder:
                check(row, args.binary.resolve(), dims, Path(folder), inputs, clients, args.network, args.color)
            row.update(status="pass")
        except Exception as error:
            traceback.print_exc()
            row.update(status="failed", error=repr(error)[:600])
        row["seconds"] = time.monotonic()-started
        counts[row["status"]] += 1
        print(dims, row["status"], dict(counts), flush=True)
        report["counts"] = dict(counts)
        save(args.report, report)
    if counts["failed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
