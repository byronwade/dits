"""Ogg Opus playback-gain experiment. No music or downloaded audio required.

Use FFmpeg and opusdec to decode each member of a pair, and libogg to
compute the independent expected page. Measure decoded levels separately
from file equality. A float outside [-1,1] may clip on a real device.
"""
import argparse
from collections import Counter
import ctypes as ct
import ctypes.util
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time

import blake3
import numpy as np

from common import hardware, increase, run, save, short
from network import endpoint, receive
from public_inputs import checked
from simulate import inspect, inventory

NAME = "sound.opus"
SEED = 621908
WIDTH = 4 << 20
LAYOUTS = ("mono", "stereo", "3.0", "quad", "5.0", "5.1", "6.1", "7.1")
SPEECH = ("198-209-0000.ogg", "3436-172162-0000.ogg", "5703-47212-0000.ogg")
# Input decimal dB and the expected *absolute* Q8 field. The first
# three edits set it and the fourth adds a relative correction.
EDITS = [("3", False, 768), ("-6", False, -1536), ("0.125", False, 32),
         ("-1.3", True, -301), ("0", False, 0)]


def digest(buf):
    return blake3.blake3(buf).hexdigest()


class Page(ct.Structure):
    _fields_ = [("header", ct.c_void_p), ("header_len", ct.c_long),
                ("body", ct.c_void_p), ("body_len", ct.c_long)]


def checksum():
    lib = ct.CDLL(ct.util.find_library("ogg") or "libogg.so.0")
    crc = lib.ogg_page_checksum_set
    crc.restype = None
    crc.argtypes = [ct.POINTER(Page)]
    return crc


def target(data, gain, crc):
    n = 27 + data[26]
    assert n == 28 and data[28:36] == b"OpusHead"
    end = n + data[27]
    buf = bytearray(data[:end])
    struct.pack_into("<h", buf, n+16, gain)
    buf[22:26] = bytes(4)
    a = (ct.c_ubyte*len(buf)).from_buffer(buf)
    page = Page(ct.addressof(a), n, ct.addressof(a)+n, len(buf)-n)
    crc(ct.byref(page))
    return bytes(buf)+data[end:]


def generate(spec, inputs):
    source, layout, seconds, mapping = spec
    cmd = ["ffmpeg", "-v", "error", "-nostdin", "-threads", "1", "-filter_threads", "1"]
    rate = 48_000
    channels = LAYOUTS.index(layout)+1
    if source == "noise":
        rng = np.random.Generator(np.random.PCG64([SEED, channels, seconds, mapping]))
        frames = rate*seconds
        pcm = rng.integers(-8000, 8001, size=(frames, channels), dtype="<i2")
        pcm[::7919] = 30000
        raw = pcm.tobytes()
        cmd += ["-f", "s16le", "-ar", str(rate), "-channel_layout", layout, "-i", "-"]
        bitrate = 256 if seconds > 100 else 48*channels
    else:
        raw = checked(inputs, source)
        cmd += ["-i", "-", "-ac", str(channels)]
        bitrate = 32*channels
    cmd += ["-map", "0:a:0", "-map_metadata", "-1", "-c:a", "libopus", "-ar", str(rate), "-b:a",
            f"{bitrate}k", "-vbr", "off", "-mapping_family", str(mapping), "-threads", "1",
            "-flags:a", "+bitexact", "-fflags", "+bitexact", "-f", "opus", "-"]
    proc = subprocess.run(cmd, input=raw, capture_output=True, timeout=1800)
    if proc.returncode:
        raise RuntimeError(proc.stderr.decode(errors="replace")[:700])
    return proc.stdout, dict(input_blake3=digest(raw), bitrate=bitrate, channels=channels)


def decoder(name, path):
    if name == "opusdec":
        args = [name, "--quiet", "--float", path, "-"]
    else:
        args = [name, "-v", "error", "-nostdin", "-xerror", "-threads", "1", "-i", path,
                "-map", "0:a:0", "-c:a", "pcm_f32le", "-threads", "1", "-f", "f32le", "-"]
    data, seconds = run(args, timeout=1800)
    return np.frombuffer(data, dtype="<f4"), seconds


def compare(reference, observed, db):
    assert reference.size and reference.size == observed.size
    # Bound extra allocations for the long run.
    energy, received, error_power, peak, maximum, clipped = 0., 0., 0., 0., 0., 0
    for at in range(0, reference.size, 262144):
        p = reference[at:at+262144].astype(np.float64)
        q = observed[at:at+262144].astype(np.float64)
        ideal = p*10**(db/20)
        energy += float(np.sum(p*p))
        received += float(np.sum(q*q))
        error_power += float(np.sum((q-ideal)**2))
        maximum = max(maximum,float(np.max(np.abs(q-ideal))))
        peak = max(peak, float(np.max(np.abs(ideal))))
        clipped += int((np.abs(q) > 1).sum())
    measured = float(10*np.log10(received/energy))
    assert np.isfinite(measured)
    return dict(samples=int(reference.size), db=measured, db_error=measured-db,
                peak_error=maximum, relative_peak_error=maximum/peak,
                rms_error=float(np.sqrt(error_power/reference.size)), above_full_scale=clipped,
                within_001_db=abs(measured-db) <= .01, pcm_blake3=digest(observed.view(np.uint8)))


def test(root, binary, inputs, spec, row, crc):
    data, known = generate(spec, inputs)
    row.update(known, bytes=len(data), base_blake3=digest(data), steps=[])
    assert target(data, 0, crc) == data
    src, peer = root/"sender", root/"peer"
    for work in (src, peer):
        work.mkdir()
        run([binary, "init"], work)
    path = src/NAME
    path.write_bytes(data)
    stamp = path.stat()
    run([binary, "add", NAME], src)
    run([binary, "commit", "-m", "audio"], src)
    tools = ["ffmpeg", "opusdec"]
    decoded = {name: decoder(name,path)[0] for name in tools}
    row["decoded_frames"] = {k: int(a.size//known["channels"]) for k,a in decoded.items()}
    assert len(set(row["decoded_frames"].values())) == 1
    parent, previous = "main", data
    indexed = len(data) > WIDTH
    if indexed:
        _, row["index_seconds"] = run([binary, "cat", NAME, "--verify-only", "--build-index"], src)
    with endpoint(binary, root) as (url, meter):
        run([binary, "remote", "add", "origin", url], peer)
        dest = ["--into", "review"]
        row["base"] = receive(binary,peer,meter,parent,*dest,*(["--build-index"] if indexed else []))
        for i, (value, relative, expected) in enumerate(EDITS):
            name = f"gain-{i}"
            item = dict(request=value, relative=relative, q8=expected)
            row["steps"].append(item)
            reference = target(data, expected, crc)
            changed = int(np.count_nonzero(np.frombuffer(previous, np.uint8) != np.frombuffer(reference, np.uint8)))
            assert 1 <= changed <= 6
            command = [binary, "opus-gain", NAME, "--from", parent, "--db", value, "-b", name, "--json"]
            if relative:
                command.append("--relative")
            if indexed:
                command.append("--indexed")
            before = inventory(src)
            out, item["edit_seconds"] = run(command, src)
            grade = item["edit"] = json.loads(out)
            assert grade["indexed"] == indexed and grade["to_q8"] == expected
            assert grade["changed_positions"] == changed and grade["channels"] == known["channels"]
            assert grade["blake3"] == digest(reference)
            assert inspect(src,name,NAME)[1:] == (grade["blake3"], len(data))
            item["objects"] = increase(before, inventory(src))
            flags = dest+["--indexed" if indexed else "--incremental"]
            got = item["transfer"] = receive(binary, peer, meter, name, *flags)
            assert got["bytes"] == item["objects"]["total"]
            again = item["repeat"] = receive(binary,peer,meter,name,*flags,"--max-bytes","0")
            assert again["bytes"] == again["copied"] == 0
            actual, _ = run([binary, "cat", NAME, "-s", "review"], peer)
            assert actual == reference
            out, seconds = run([binary, "restore", "--in-place", "--source", name, "--basis", parent,
                                "--stream", NAME], src)
            writes = int(re.search(rb"(\d+) bytes written", out)[1])
            item.update(bytes_written=writes, restore_seconds=seconds, same_inode=path.stat().st_ino == stamp.st_ino)
            assert writes == changed and item["same_inode"] and path.read_bytes() == reference
            item["players"] = {}
            for exe in tools:
                samples, elapsed = decoder(exe, path)
                measures = compare(decoded[exe], samples, expected/256)
                measures.update(seconds=elapsed)
                item["players"][exe] = measures
                assert measures["within_001_db"], f"{exe} gain mismatch {measures}"
                del samples
            item["status"] = "pass"
            parent, previous = name, reference
    assert previous == data and path.read_bytes() == data


def main():
    if not __debug__:
        raise SystemExit("Assertions required")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("report", type=Path)
    p.add_argument("--binary", required=True, type=Path)
    p.add_argument("--inputs", type=Path)
    p.add_argument("--quick", action="store_true")
    p.add_argument("--long", action="store_true")
    args = p.parse_args()
    binary = args.binary.resolve()
    assert not args.report.exists()
    crc = checksum()
    specs = [("noise",layout,seconds,m) for layout in LAYOUTS for seconds in (1,4,23)
             for m in ((0,1) if layout in LAYOUTS[:2] else (1,))]
    if args.inputs:
        specs += [(s,layout,None,0) for s in SPEECH for layout in LAYOUTS[:2]]
    if args.quick:
        specs = [specs[0], specs[6], specs[17], specs[-1]]
    if args.long:
        specs.append(("noise","stereo",160,0))
    counts = Counter()
    result = dict(machine=hardware(binary), opusdec=short("opusdec","--version"),
                  libogg=ct.util.find_library("ogg"), numpy=np.__version__, blake3=blake3.__version__,
                  seed=SEED, recordings=[])
    for spec in specs:
        row = dict(spec=spec)
        result["recordings"].append(row)
        t = time.monotonic()
        with tempfile.TemporaryDirectory() as temp:
            try:
                test(Path(temp), binary, args.inputs, spec, row, crc)
                row.update(status="pass")
            except Exception as e:
                row.update(status="failed", error=repr(e).replace(temp,"<temporary>")[:780])
                print(row["error"], flush=True)
        row["seconds"] = time.monotonic()-t
        counts[row["status"]] += 1
        result.update(counts=dict(counts))
        save(args.report,result)
        print(spec, row["status"], counts, flush=True)
    if counts["failed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
