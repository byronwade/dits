"""Deterministic local re-encoding with Dits export receipts.

Each target is first produced outside Dits, using a local file rather than
a repository view. Compare its full bytes after the recipient reproduces
it. Also test changed metadata, an incorrect reference, and an optional
second FFmpeg build. Use trusted test material only. Audio is test noise.
"""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
from tempfile import TemporaryDirectory
import time
import zlib

import blake3
import numpy as np

from common import hardware, increase, run, save, short
from fixtures import ffmpeg
from looks import apply, cube_bytes, presets
from network import endpoint, receive
from simulate import diagnostics, digest, inventory, stamp

PRESETS = {
    "h264-mp4": ("mp4", "-c:v libx264 -preset medium -crf 18 -x264-params asm=0:threads=1:lookahead-threads=1 "
                       "-pix_fmt yuv420p -movflags +frag_keyframe+empty_moov+default_base_moof -f mp4"),
    "prores-mov": ("mov", "-c:v prores_ks -profile:v 2 -pix_fmt yuv422p10le "
                          "-movflags +frag_keyframe+empty_moov+default_base_moof -f mov"),
    "vp9-webm": ("webm", "-c:v libvpx-vp9 -crf 24 -b:v 0 -row-mt 0 -pix_fmt yuv420p -f webm"),
    "ffv1-mkv": ("mkv", "-c:v ffv1 -level 3 -pix_fmt bgr0 -f matroska"),
    "png": ("png", "-frames:v 1 -c:v png -pix_fmt rgb24 -f image2pipe"),
    "jpeg": ("jpg", "-frames:v 1 -c:v mjpeg -q:v 2 -pix_fmt yuvj444p -f image2pipe"),
}
STILLS = {"png", "jpeg"}


def outside(folder, source, preset, table):
    (folder / "grade.cube").write_bytes(table)
    # A known recipe for reproducible output. No commands come from media.
    command = ["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-filter_threads",
               "1", "-cpuflags", "0", "-i", source, "-map", "0:v:0", "-map_metadata", "-1", "-map_chapters",
               "-1", "-fps_mode", "passthrough", "-vf", "format=rgb24,lut1d=file=grade.cube:interp=nearest",
               "-threads:v", "1", "-flags:v", "+bitexact", "-fflags", "+bitexact"]
    if preset not in STILLS:
        command += ["-map", "0:a?", "-c:a", "copy"]
    return run([*command, *PRESETS[preset][1].split(), "pipe:1"], folder, timeout=300)


def revise(data, preset):
    # Valid length-preserving changes to the referenced export, never
    # assumed to mean an identical decoded picture. Decode again below.
    out = bytearray(data)
    if preset in ("h264-mp4", "prores-mov"):
        at = data.index(b"mvhd")+8
        out[at+3] ^= 31  # movie creation time
    elif preset == "png" and b"pHYs" in data:
        at = data.index(b"pHYs")
        assert int.from_bytes(out[at-4:at], "big") == 9
        out[at+7] ^= 2
        out[at+13:at+17] = struct.pack(">I", zlib.crc32(out[at:at+13]))
    elif preset == "jpeg" and b"JFIF\0" in data:
        at = data.index(b"JFIF\0")
        out[at+8:at+12] = b"\0\x02\0\x02"
    else:
        return None
    assert out != data and len(out) == len(data)
    return bytes(out)


def make_source(path, width, height, frames, noise):
    inputs = ["-f", "lavfi", "-i", f"testsrc2=size={width}x{height}:rate=24"]
    output = ["-frames:v", frames, "-c:v", "libx264", "-crf", 18, "-pix_fmt", "yuv420p", "-threads", 1]
    if noise:
        inputs += ["-f", "lavfi", "-i", f"anoisesrc=seed=447:sample_rate=48000:duration={frames/24:.7f}:amplitude=0.05"]
        output += ["-c:a", "aac", "-b:a", "128k", "-threads:a", 1]
    ffmpeg(*inputs, *output, path)
    return path.read_bytes()


def rgb(path):
    return ffmpeg("-xerror", "-cpuflags", "0", "-i", path, "-map", "0:v:0", "-fps_mode", "passthrough",
                  "-pix_fmt", "rgb24", "-threads", "1", "-f", "rawvideo", "-")


def packets(path):
    args = ["ffprobe", "-v", "error", "-select_streams", "a", "-show_packets", "-show_entries",
            "packet=data_hash", "-show_data_hash", "sha256", "-of", "json", path]
    info = json.loads(run(args)[0])
    return [p["data_hash"] for p in info["packets"]]


def check_output(peer, row, binary, name, branch, target, expected, audio, other):
    suffix = PRESETS[row["preset"]][0]
    dest = peer / f"{branch}.{suffix}"
    command = [binary, "reproduce", name, "-s", branch, "-o"]
    _, duration = run([*command, dest], peer, timeout=300)
    data = dest.read_bytes()
    assert data == target
    rendered = rgb(dest)
    assert len(rendered) == len(expected)
    err = np.abs(np.frombuffer(rendered, np.uint8).astype(np.int16)-np.frombuffer(expected, np.uint8))
    row.update(reproduce_seconds=duration, result_blake3=digest(data), decoded_blake3=digest(rendered),
               samples=len(rendered), mean_abs_error=float(err.mean()), max_abs_error=int(err.max()),
               exact_export=True)
    if row["preset"] in ["png", "ffv1-mkv"]:
        assert rendered == expected, "lossless RGB export differs"
    if audio:
        actual = packets(dest)
        row["sound_packets"] = len(actual)
        row["identical_sound_packets"] = actual == audio
        assert actual == audio and len(audio)
    if other:
        alternate = peer/f"second-{branch}.{suffix}"
        env = dict(os.environ, PATH=str(other)+os.pathsep+os.environ["PATH"])
        result = subprocess.run([*command, alternate], cwd=peer, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=300)
        if result.returncode:
            assert not alternate.exists()
            message = result.stderr.decode(errors="replace").strip()
            row["other"] = {"status": "refused", "detail": re.sub(r"http://\S+", "LOOPBACK", message)[-400:]}
        else:
            assert alternate.read_bytes() == target
            row["other"] = {"status": "exact"}
    return dest


def scenario(binary, folder, report, result, shape, noise, other):
    w, h, frames = shape
    name = "original.mp4"
    with TemporaryDirectory(dir=folder) as td:
        tmp = Path(td)
        sender = tmp/"sender"
        sender.mkdir()
        peer = tmp/"review"
        run([binary, "init"], sender)
        master = make_source(sender/name, w, h, frames, noise)
        audio = packets(sender/name) if noise else []
        if noise:
            assert audio
        raw = rgb(sender/name)
        assert len(raw) == w*h*frames*3
        run([binary, "add", name], sender)
        run([binary, "commit", "-m", "source"], sender)
        shutil.copytree(sender, peer)
        original = stamp(sender, name), stamp(peer, name)
        with endpoint(binary, tmp) as (url, meter):
            run([binary, "remote", "add", "origin", url], peer)
            for gi, (description, tables, flags) in enumerate(presets()):
                grade = f"grade{gi}"
                if flags[0] == "--curves":
                    (sender/flags[1]).write_bytes(b"".join(tables))
                run([binary, "look", name, "-b", grade, *flags], sender)
                cube = cube_bytes(tables, digest(master), len(master))
                full = apply(raw, tables)
                run([binary, "branch", grade, "main"], peer)
                stats = receive(binary, peer, meter, grade, "--into", grade, "--incremental")
                assert run([binary, "cat", name+".dits.cube", "-s", grade], peer)[0] == cube
                result["grades"].append({"shape": shape, "sound": noise, "grade": description,
                                         "sync": stats, "look_blake3": digest(cube)})
                for preset in PRESETS:
                    if noise and preset in STILLS | {"vp9-webm"}:
                        # AAC copy is not a valid WebM soundtrack.
                        continue
                    expected = full[:w*h*3] if preset in STILLS else full
                    info = {"shape": shape, "grade": description, "preset": preset, "sound": noise,
                            "source_bytes": len(master), "source_blake3": digest(master),
                            "reference_rgb": digest(expected)}
                    try:
                        encoded, duration = outside(tmp, sender/name, preset, cube)
                        info.update(encoder_blake3=digest(encoded), outside_seconds=duration)
                        variants = [("exact", encoded)]
                        adjusted = revise(encoded, preset)
                        if adjusted:
                            variants.append(("metadata", adjusted))
                    except Exception as error:
                        result["cases"].append({**info, "status": "failed", "phase": "reference",
                                                "error": diagnostics(error, tmp)})
                        continue
                    for mode, target in variants:
                        branch = f"delivery{gi}-{preset}-{mode}"
                        row = {**info, "mode": mode, "target_blake3": digest(target), "size": len(target),
                               "phase": "record"}
                        try:
                            export = tmp/"external"
                            export.write_bytes(target)
                            before = inventory(sender)
                            _, row["record_seconds"] = run([binary, "derive", name, "--from", grade, "-b", branch,
                                "--preset", preset, "--match", export], sender, timeout=600)
                            row["objects"] = increase(before, inventory(sender))
                            row["phase"] = "verification"
                            receipt = run([binary, "cat", name+".dits.export", "-s", branch], sender)[0]
                            assert receipt.startswith(b"DITSOUT\x01")
                            row["receipt_bytes"] = len(receipt)
                            assert receipt[25:57].hex() == digest(master) and receipt[57:89].hex() == digest(cube)
                            assert receipt[89:121].hex() == digest(encoded) and receipt[121:153].hex() == digest(target)
                            assert (len(receipt)==157) == (mode == "exact")
                            assert row["objects"]["chunks"] == 53+len(receipt)
                            row["phase"] = "sync"
                            run([binary, "branch", branch, grade], peer)
                            opts = ["--into", branch, "--incremental"]
                            row["sync"] = transfer = receive(binary, peer, meter, branch, *opts)
                            row["repeat"] = again = receive(binary, peer, meter, branch, *opts, "--max-bytes", "0")
                            assert transfer["bytes"] == row["objects"]["total"]
                            assert transfer["verified_file_bytes"] == len(receipt) and transfer["reused_entries"] == 2
                            assert again["copied"] == again["bytes"] == 0
                            row["phase"] = "reproduce"
                            check_output(peer, row, binary, name, branch, target, expected, audio, other)
                            assert original == (stamp(sender, name), stamp(peer, name))
                            assert export.read_bytes() == target and not (peer/(name+".dits.export")).exists()
                            row.update(status="pass", original_unchanged=True)
                            del row["phase"]
                        except Exception as error:
                            row.update(error=diagnostics(error, tmp), status="failed")
                        result["cases"].append(row)
                        save(report, result)
                        print(shape, description, preset, mode, row["status"], row.get("error",""), flush=True)
                    if gi == 0:
                        # Same length, deliberately unrelated output. Must leave no ref.
                        export.write_bytes(bytes([67])*len(encoded))
                        rejection = subprocess.run([binary, "derive", name, "--from", grade, "-b", "reject",
                                                   "--preset", preset, "--match", export],
                                                  cwd=sender, capture_output=True, timeout=300)
                        assert rejection.returncode != 0 and not (sender/".dits/refs/heads/reject").exists()
                        result["refusals"].append({**info, "reason": rejection.stderr.decode(errors="replace")[-300:]})


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--other-ffmpeg-dir", type=Path)
    parser.add_argument("--small", action="store_true")
    args = parser.parse_args()
    binary, folder = args.binary.resolve(), args.directory.resolve()
    folder.mkdir(parents=True)
    report = folder/"exports.json"
    other = args.other_ffmpeg_dir.resolve() if args.other_ffmpeg_dir else None
    if other and not (other/"ffmpeg").is_file():
        parser.error("second ffmpeg not found")
    result = {"machine": hardware(binary), "other": short(str(other/"ffmpeg"),"-version") if other else None,
              "ffprobe": short("ffprobe","-version"), "numpy": np.__version__, "blake3": blake3.__version__,
              "cases": [], "grades": [], "refusals": []}
    start = time.monotonic()
    for shape, sound in ([((160,96,8),False)] if args.small else
                         [((160,96,16),False), ((320,180,24),False), ((480,270,45),True), ((1280,720,6),False)]):
        scenario(binary, folder, report, result, shape, sound, other)
    result["seconds"] = time.monotonic()-start
    result["counts"] = dict(Counter(row["status"] for row in result["cases"]))
    save(report, result)
    raise SystemExit(1 if result["counts"].get("failed") else 0)
