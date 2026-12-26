"""Compare interleaved, GOP-shared and intra-only display samples.

Run public commands. Check decoded planes against independently computed
samples, validate packet identities after on-demand reordering, compare
loopback playback bytes separately from verified repository transfer.
"""
import argparse
from collections import Counter
import hashlib
import http.client
import json
from pathlib import Path
import re
import time
from tempfile import TemporaryDirectory
import traceback
from urllib.parse import urlsplit

import numpy as np

import affine
from common import hardware, increase, run, save, short
from lossless import client_check, source
from network import endpoint, receive
from prores_verify import view
from simulate import digest, inspect, inventory
from weighted import GOP, PIX, control
from weighted_trials import evaluate, plan

FILE = "display.mp4"


def packets(path, n):
    raw, _ = run(["ffprobe", "-v", "error", "-show_entries",
                  "packet=pos,size,pts,flags", "-of", "json", path])
    stream = json.loads(raw)["packets"]
    assert len(stream) == 2*n
    content = path.read_bytes()
    starts = []
    hashes = []
    previous = None
    discontinuous = 0
    for p in stream:
        start, length = int(p["pos"]), int(p["size"])
        if previous is not None and start != previous:
            discontinuous += 1
        previous = start+length
        starts.append(start)
        hashes.append((int(p["pts"]), p["flags"], length, digest(content[start:start+length])))
    return hashes, starts, discontinuous


def full(url, output):
    address = urlsplit(url)
    link = http.client.HTTPConnection(address.hostname, address.port, timeout=150)
    try:
        link.request("GET", address.path)
        response = link.getresponse()
        assert response.status == 200
        data = response.read()
        assert len(data) == int(response.getheader("Content-Length"))
        output.write_bytes(data)
    finally:
        link.close()


def playback(binary, peer, expected, row, folder, case):
    depth, n = row["dims"][2], row["dims"][4]
    for linear in (False, True):
        flags = ["--linear-hevc"] if linear else []
        with view(peer, binary, "review", FILE, *flags) as (url, meter):
            if linear:
                path = folder/"forward.mp4"
                full(url, path)
                identities, offsets, nonlocal_count = packets(path, n)
                assert identities == expected and not nonlocal_count
                case["linear_bytes"] = path.stat().st_size
                case["linear_blake3"] = digest(path.read_bytes())
            start = meter.values()
            try:
                raw, elapsed = run(["ffmpeg", "-v", "error", "-nostdin", "-xerror", "-threads", "1",
                                    "-nofind_stream_info", "-request_size", "262144", "-initial_request_size", "65536",
                                    "-i", url, "-fps_mode", "passthrough", "-threads", "1", "-pix_fmt", PIX[depth],
                                    "-f", "hash", "-hash", "sha256", "pipe:1"], timeout=600)
            except Exception as exc:
                raise RuntimeError(str(exc).replace(url, "URL")[:650]) from None
            end = meter.values()
        label = "linear" if linear else "direct"
        case[label] = dict(request_bytes=end[0]-start[0], response_bytes=end[1]-start[1],
                           seconds=elapsed, raw_sha256=raw.decode().strip().split("=")[-1])
        assert case[label]["raw_sha256"] == case["decodes"][0]["sha256"]


def trial(dims, root, variant, row, binary, inputs, clients):
    w, h, depth, rate, n, name = dims
    data = source(root, dims, inputs)
    sender, peer = root/"sender", root/"peer"
    for work in (sender, peer):
        work.mkdir()
        run([binary, "init"], work)
    shared = variant != "interleaved"
    intra = "intra" in variant
    color = "color" in variant
    slots = 1 if intra else min(GOP, n) if shared else n
    flags = (["--shared"] if shared else [])+(["--intra"] if intra else [])+(["--color"] if color else [])
    with data.open("rb") as f:
        original = hashlib.file_digest(f, "sha256").hexdigest()
    out, seconds = run([binary, "prepare-hevc", data, "--output", FILE, "--json", *flags], sender, timeout=7200)
    report = json.loads(out)
    row.update(prepare=report, source_sha256=original, prepare_seconds=seconds, slots=slots)
    with data.open("rb") as f:
        assert hashlib.file_digest(f, "sha256").hexdigest() == original
    assert report["frames"] == n and report["plan"]["format"] == PIX[depth]
    assert report["plan"]["shared"] == shared and report["plan"]["intra"] == intra
    path = sender/FILE
    content = path.read_bytes()
    stamp = path.stat()
    _, starts, row["nonadjacent_samples"] = packets(path, n)
    unique = sorted(set(starts[1::2]))
    assert len(unique) == slots and len(set(starts[::2])) == n
    positions = [x+9 for x in unique]
    before = inventory(sender)
    run([binary, "add", FILE], sender)
    run([binary, "commit", "-m", "prepare"], sender)
    row.update(base_objects=increase(before, inventory(sender)), prepared_blake3=digest(content), edits=[])
    if color:
        cases = [("neutral", affine.NEUTRAL), ("brightness", (128, 17, 128, 0, 128, 0)),
                 ("challenge", affine.CHALLENGE), ("contrast", (160, -32, 128, 0, 128, 0)),
                 ("saturation", (128, 0, 96, 32, 96, 32))]
        encode = affine.word
    else:
        cases = [("neutral", 0), ("brightness", 17), ("darker", -13)]
        encode = control
    if shared:
        run([binary, "relight", FILE, "--build-index"], sender)
    parent = "main"
    with endpoint(binary, root) as (url, meter):
        run([binary, "remote", "add", "origin", url], peer)
        for i, (label, value) in enumerate(cases):
            branch = f"edit-{i}" if i else "main"
            new = encode(value)
            expected = bytearray(content)
            for pos in positions:
                expected[pos:pos+len(new)] = new
            case = dict(label=label, controls=value, expected_blake3=digest(expected))
            row["edits"].append(case)
            if i:
                args = affine.command(n, [value]*n) if color else ["--offset", str(value)]
                old = encode(cases[i-1][1])
                changes = slots*sum(a != b for a, b in zip(old, new))
                index = ["--indexed"] if shared else []
                out, seconds = run([binary, "relight", FILE, "--from", parent, "-b", branch,
                                    "--json", *index, *args], sender)
                grade = json.loads(out)
                case.update(grade=grade, seconds=seconds)
                assert grade["changed_positions"] == changes and grade["changed_frames"] == n
                assert grade["shared_slots"] == (slots if shared else 0)
            assert inspect(sender, branch, FILE)[1:] == (digest(expected), len(content))
            assert path.read_bytes() == content and path.stat().st_ino == stamp.st_ino
            flags = ["--into", "review"]
            if shared:
                flags.append("--indexed" if i else "--build-index")
            elif i:
                flags.append("--incremental")
            prior = inventory(peer)
            case["transfer"] = receive(binary, peer, meter, branch, *flags)
            again = ["--into", "review"]+(["--indexed"] if shared else ["--incremental"])
            case["repeat"] = receive(binary, peer, meter, branch, *again, "--max-bytes", "0")
            assert case["repeat"]["copied"] == case["repeat"]["bytes"] == 0
            assert case["transfer"]["bytes"] == increase(prior, inventory(peer))["total"]
            actual, _ = run([binary, "cat", FILE, "-s", "review"], peer)
            assert actual == expected
            show = root/"current.mp4"
            show.write_bytes(actual)
            del actual, expected
            expected_hash = report["decoded_sha256"] if not i else (
                report["shifted_sha256"] if label == ("challenge" if color else "brightness") else None)
            case["decodes"] = []
            for decoder, independent in clients:
                decoded = client_check(decoder, independent, show, data, dims, [value]*n,
                                       expected_hash, affine.measure if color else evaluate)
                case["decodes"].append(decoded)
                assert decoded["exact"]
            if shared and label == "brightness":
                playback(binary, peer, packets(show, n)[0], row, root, case)
                changed = case["grade"]["changed_positions"]
                case["physical"] = []
                for a, b, checksum in [(parent, branch, case["expected_blake3"]),
                                       (branch, parent, row["prepared_blake3"])]:
                    out, seconds = run([binary, "restore", "--in-place", "--source", b, "--basis", a, "--stream", FILE], sender)
                    writes = int(re.search(rb"(\d+) bytes written", out)[1])
                    journal = int(re.search(rb"(\d+)-byte recovery journal", out)[1])
                    case["physical"].append(dict(bytes_written=writes, seconds=seconds, journal=journal))
                    assert writes == changed and digest(path.read_bytes()) == checksum
                    assert path.stat().st_ino == stamp.st_ino and path.stat().st_dev == stamp.st_dev
            parent = branch


def main():
    if not __debug__:
        raise SystemExit("Enable assertions")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("report", type=Path)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--inputs", type=Path)
    p.add_argument("--decoder", action="append", default=["ffmpeg"])
    p.add_argument("--dec265")
    p.add_argument("--quick", action="store_true")
    p.add_argument("--variant", action="append", choices=["interleaved", "shared", "intra", "shared-color", "intra-color"])
    args = p.parse_args()
    clients = [(v, False) for v in args.decoder]
    versions = {v: short(v, "-version") for v in args.decoder}
    if args.dec265:
        clients.append((args.dec265, True))
        versions[args.dec265] = hashlib.sha256(Path(args.dec265).read_bytes()).hexdigest()
    cases = list(plan(args.inputs))
    if args.quick:
        cases = [cases[0]]
    variants = args.variant or ["interleaved", "shared", "intra", "shared-color", "intra-color"]
    report = dict(machine=hardware(args.binary), clients=versions, numpy=np.__version__, movies=[])
    counts = Counter()
    for dims in cases:
        for variant in variants:
            row = dict(dims=dims, variant=variant)
            report["movies"].append(row)
            start = time.monotonic()
            try:
                with TemporaryDirectory() as folder:
                    trial(dims, Path(folder), variant, row, args.binary.resolve(), args.inputs, clients)
                row.update(status="pass")
            except Exception as exc:
                traceback.print_exc()
                row.update(status="failed", error=repr(exc)[:650])
            row["seconds"] = time.monotonic()-start
            counts[row["status"]] += 1
            print(dims, variant, row["status"], dict(counts), flush=True)
            report["counts"] = dict(counts)
            save(args.report, report)
    if counts["failed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
