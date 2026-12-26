"""Small helpers shared by the black-box media experiments."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]


def run(argv, cwd=None, **kwargs):
    started = time.perf_counter()
    result = subprocess.run(argv, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            stdin=subprocess.DEVNULL, **kwargs)
    if result.returncode:
        diagnostic = (result.stderr or (b"" if b"\0" in result.stdout[:1024] else result.stdout[:1024])).decode(errors="replace")
        raise RuntimeError(f"{list(map(str, argv))} exited {result.returncode}: {diagnostic[:2048]}")
    return result.stdout, round(time.perf_counter() - started, 6)


def save(path, result):
    path = Path(path)
    temp = path.with_suffix(path.suffix + ".tmp")
    temp.write_text(json.dumps(result, indent=2) + "\n")
    temp.replace(path)


def short(*args):
    try:
        return run(args, ROOT)[0].decode().splitlines()[0]
    except (OSError, RuntimeError, IndexError):
        return None


def hardware(binary):
    limits = {}
    for key in ["cpu.max", "memory.max"]:
        path = Path("/sys/fs/cgroup") / key
        if path.is_file():
            limits[key] = path.read_text().strip()
    cpu = platform.processor()
    if Path("/proc/cpuinfo").is_file():
        cpu = next((line.split(":", 1)[1].strip()
                    for line in Path("/proc/cpuinfo").read_text().splitlines()
                    if line.startswith("model name")), cpu)
    path = Path(binary)
    return {
        "source": short("git", "rev-parse", "HEAD"),
        "binary_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
        "cli": short(str(path), "--version"),
        "compiler": short("rustc", "--version"),
        "ffmpeg": short("ffmpeg", "-version"),
        "python": sys.version.split()[0],
        "platform": f"{platform.system()} {platform.release()} {platform.machine()}",
        "cpu": cpu, "limits": limits,
        "disk_capacity": shutil.disk_usage(path).total, "logical_cores": os.cpu_count(),
    }


def objects(work):
    return {str(p.relative_to(work / ".dits/objects")): p.stat().st_size
            for p in (work / ".dits/objects").glob("*/*/*") if p.is_file()}


def increase(before, after):
    extra = {}
    for name in after.keys() - before.keys():
        kind = name.split("/")[0]
        extra[kind] = extra.get(kind, 0) + after[name]
    return {**dict(sorted(extra.items())), "total": sum(extra.values())}
