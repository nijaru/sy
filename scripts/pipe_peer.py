#!/usr/bin/env python3
"""Local-only ssh stand-in for benchmark_pipe.py. Never invoke a shell."""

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


def relay(stream, delay):
    # Timestamp on read, not on write: adjacent chunks share the same flight.
    pending = queue.Queue(maxsize=64)

    def receive():
        while True:
            try:
                chunk = stream.read1(65536)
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
        remaining = deadline - time.monotonic()
        if remaining > 0:
            time.sleep(remaining)
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
    reader.join()


if __name__ == "__main__":
    # rsync can launch its remote shell with nonblocking stdout.
    os.set_blocking(sys.stdout.fileno(), True)
    command = peer_command(sys.argv[1:], os.environ["BENCH_BINARY"])
    delay = int(os.environ["BENCH_DELAY_MS"]) / 1000
    if not delay:
        os.execv(command[0], command)
    with subprocess.Popen(command, stdout=subprocess.PIPE) as peer:
        relay(peer.stdout, delay)
    sys.exit(peer.returncode)
