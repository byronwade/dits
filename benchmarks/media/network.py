"""Independent loopback HTTP wire counters for Dits v1 transfer tests.

This counts bytes at TCP's application boundary in both directions, including
HTTP headers. It does not count IP/TCP headers or physical network traffic.
The client and server run in separate processes and use separate stores.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import random
import select
import socket
from socketserver import BaseRequestHandler, ThreadingTCPServer
import subprocess
import sys
import threading
import time

from common import ROOT, hardware, increase, objects, run, save


class Meter(BaseRequestHandler):
    def handle(self):
        try:
            self.forward()
        except (BrokenPipeError, ConnectionResetError):
            # Readers can stop a stream after the desired frame.
            pass

    def forward(self):
        with socket.create_connection(self.server.backend, timeout=5) as backend:
            backend.settimeout(None)
            sockets = [self.request, backend]
            while True:
                ready, _, _ = select.select(sockets, [], [], 120)
                if not ready:
                    return
                for source in ready:
                    packet = source.recv(262144)
                    if not packet:
                        return
                    direction = int(source is backend)
                    with self.server.guard:
                        self.server.counts[direction] += len(packet)
                    sockets[1-direction].sendall(packet)


class Loopback(ThreadingTCPServer):
    daemon_threads = True

    def __init__(self, backend):
        self.backend = backend
        self.counts = [0, 0]
        self.guard = threading.Lock()
        super().__init__(("127.0.0.1", 0), Meter)

    def values(self):
        with self.guard:
            return tuple(self.counts)


@contextmanager
def endpoint(binary, folder):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        backend = reservation.getsockname()
    process = subprocess.Popen([binary, "serve", "--base-dir", folder,
                                "--bind", backend[0], "--port", str(backend[1])],
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, cwd=folder)
    try:
        deadline = time.monotonic() + 15
        while True:
            if process.poll() is not None:
                raise RuntimeError("server failed to start")
            try:
                with socket.create_connection(backend, timeout=0.5):
                    break
            except OSError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.05)
        with Loopback(backend) as proxy:
            thread = threading.Thread(target=proxy.serve_forever, daemon=True)
            thread.start()
            try:
                yield f"http://127.0.0.1:{proxy.server_address[1]}/repos/sender", proxy
            finally:
                proxy.shutdown()
                thread.join()
    finally:
        process.terminate()
        process.wait(timeout=10)


def receive(binary, peer, meter, branch, *flags):
    a, b = meter.values()
    output, elapsed = run([binary, "sync", "origin", branch, "--json", *flags], peer)
    x, y = meter.values()
    stats = json.loads(output)
    stats.update(seconds=elapsed, request_bytes=x-a, response_bytes=y-b,
                 http_bytes=x-a+y-b, response_header_bytes=y-b-stats["http_body_bytes"])
    assert stats["response_header_bytes"] > 0
    assert stats["request_bytes"] > 0
    if not stats["dry_run"]:
        # Only the branch handshake is outside the object count.
        assert 0 < stats["http_body_bytes"] - stats["bytes"] < 128
    return stats


def check_terabyte(binary, directory):
    loop = json.loads((directory / "terabyte.json").read_text())
    assert loop["status"] == "pass"
    sender = directory / "sender"
    peer = directory / "receiver"
    peer.mkdir()
    result = {"machine": hardware(binary), "checks": {}, "source_machine": loop["machine"]}
    report = directory / "terabyte-http.json"
    try:
        run([binary, "init"], peer)
        with endpoint(binary, directory) as (url, meter):
            run([binary, "remote", "add", "origin", url], peer)
            for branch in ["main", "movie", "grade"]:
                # Only the 32 MB loop goes in the receiving working tree.
                into = "main" if branch == "main" else "review"
                print("Measuring", branch, flush=True)
                before = objects(peer)
                plan = receive(binary, peer, meter, branch, "--into", into, "--dry-run")
                assert objects(peer) == before
                start = (peer / "loop.yuv").stat() if into != "main" else None
                stats = receive(binary, peer, meter, branch, "--into", into,
                                "--max-bytes", str(plan["bytes"]))
                repeated = receive(binary, peer, meter, branch, "--into", into, "--max-bytes", "0")
                result["checks"][branch] = {"plan": plan, "transfer": stats, "repeat": repeated,
                                            "new_objects": increase(before, objects(peer))}
                save(report, result)
                assert plan["bytes"] == stats["bytes"] == result["checks"][branch]["new_objects"]["total"]
                assert repeated["bytes"] == 0 and repeated["copied"] == 0
                assert stats["ref_updated"] and not repeated["ref_updated"]
                if start is not None:
                    end = (peer / "loop.yuv").stat()
                    assert (start.st_ino, start.st_mtime_ns) == (end.st_ino, end.st_mtime_ns)
                    edit = next(row for row in loop["edits"] if row["branch"] == branch)
                    assert stats["chunk_bytes"] == edit["recipe_bytes"]
                    assert stats["bytes"] == edit["new_object_bytes"]["total"]
                    assert stats["copied"] == 3
            rng = random.Random(1737)
            for i in range(128):
                pos = 10**12 - 4096 if not i else rng.randrange(10**12-4096)
                flags = ["--offset", str(pos), "--length", "4096"]
                reference = run([binary, "cat", "loop.yuv", "-s", "grade", *flags], sender)[0]
                actual = run([binary, "cat", "loop.yuv", "-s", "review", *flags], peer)[0]
                assert actual == reference and len(actual) == 4096
            result["receiver_ranges"] = 128
            assert (peer / "loop.yuv").read_bytes() == (directory / "loop.yuv").read_bytes()
        result["status"] = "pass"
    except Exception as error:
        result.update(status="failed", error=str(error))
        raise
    finally:
        save(report, result)
    print(report, flush=True)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("This experiment requires Python assertions.")
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/dits")
    args = parser.parse_args()
    check_terabyte(args.binary.resolve(), args.directory.resolve())
