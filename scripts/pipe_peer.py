#!/usr/bin/env python3
"""Local-only ssh stand-in for benchmark_pipe.py. Never invoke a shell."""

import json
import os
import queue
import subprocess
import sys
import threading
import time


def peer_command(args, binary):
    if args == ["-T", "--", "bench-peer", "sy", "__serve"]:
        return [binary, "__serve"]
    if args[:3] == ["bench-peer", "rsync", "--server"]:
        return [binary, *args[2:]]
    raise ValueError(f"unexpected benchmark ssh arguments: {args!r}")


def relay(stream, delay, rate=0, output=None, counts=None):
    output = output or sys.stdout.buffer
    total = 0
    available = 0.0
    # Timestamp on read, not on write: adjacent chunks share the same flight.
    pending = queue.Queue(maxsize=64)

    def receive():
        while True:
            try:
                chunk = os.read(0, 65536) if stream is None else stream.read1(65536)
            except OSError as error:
                pending.put((0, error))
                return
            pending.put((time.monotonic() + delay, chunk))
            if not chunk:
                return

    reader = threading.Thread(target=receive, daemon=True)
    reader.start()
    while True:
        deadline, chunk = pending.get()
        if isinstance(chunk, OSError):
            raise chunk
        if not chunk:
            break
        if rate:
            available = max(deadline, available) + len(chunk) / rate
            deadline = available
        remaining = deadline - time.monotonic()
        if remaining > 0:
            time.sleep(remaining)
        output.write(chunk)
        output.flush()
        total += len(chunk)
        if counts is not None:
            counts["to_peer"] = total
    reader.join()
    return total


def capped(command, delay, rate):
    # Each direction has its own serialization clock. The client's stdin
    # may stay open until ssh exits, so don't wait for EOF after peer exit.
    counts = {"to_peer": 0}

    def upload():
        with peer.stdin:
            relay(None, 0, rate, peer.stdin, counts)

    os.set_blocking(0, True)
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as peer:
        threading.Thread(target=upload, daemon=True).start()
        counts["from_peer"] = relay(peer.stdout, delay, rate)
        peer.wait()
    with open(os.environ["BENCH_COUNTS"], "x") as report:
        json.dump(counts, report)
    return peer.returncode


if __name__ == "__main__":
    # rsync can launch its remote shell with nonblocking stdout.
    os.set_blocking(sys.stdout.fileno(), True)
    command = peer_command(sys.argv[1:], os.environ["BENCH_BINARY"])
    delay = int(os.environ["BENCH_DELAY_MS"]) / 1000
    rate = int(os.environ.get("BENCH_RATE", "0"))
    if rate:
        sys.exit(capped(command, delay, rate))
    if not delay:
        os.execv(command[0], command)
    with subprocess.Popen(command, stdout=subprocess.PIPE) as peer:
        relay(peer.stdout, delay)
    sys.exit(peer.returncode)
