#!/usr/bin/env python3
"""Compare both remote protocols over local pipes (Unix, no SSH or encryption)."""

import argparse
import json
import os
import random
import resource
import shutil
import statistics
import subprocess
import tempfile
import time
from datetime import UTC, datetime
from pathlib import Path

import benchmark

CASES = [
    (direction, operation)
    for direction in ("push", "pull")
    for operation in (
        "fresh",
        "flat",
        "unchanged",
        "edit",
        "flat-sparse",
        "large",
        "holes",
        "delta",
    )
] + [("pull", op) for op in ("dense", "nested-edit", "flat-edit", "delete")]


def fixture(src, basis, operation):
    src.mkdir()
    basis.mkdir()
    if operation == "delete":
        (src / "keep").write_bytes(b"k")
        shutil.copy2(src / "keep", basis)
        for i in range(128):
            path = basis / f"file{i}"
            path.write_bytes(bytes([i]) * 1024)
        return
    if operation == "holes":
        path = src / "blob"
        with path.open("wb") as f:
            for offset in (0, 4 << 20):
                f.seek(offset)
                f.write(random.Random(offset).randbytes(4096))
            f.truncate(8 << 20)
            os.fsync(f.fileno())
        if allocated(path) >= path.stat().st_size // 2:
            raise ValueError("fixture filesystem did not preserve holes")
        return
    if operation in ("large", "delta"):
        path = src / "blob"
        path.write_bytes(random.Random(42).randbytes(8 << 20))
        if operation == "delta":
            shutil.copy2(path, basis)
            with path.open("r+b") as f:
                f.seek(4 << 20)
                f.write(b"z" * 65536)
            advance_time(path)
        return
    if operation in ("flat", "flat-edit", "flat-sparse"):
        for i in range(2800):
            (src / f"file{i}").write_bytes(bytes([i % 4]) * 1024)
        if operation != "flat":
            shutil.copytree(src, basis, dirs_exist_ok=True)
            stride = 40 if operation == "flat-sparse" else 1
            edit_files(src / f"file{i}" for i in range(0, 2800, stride))
        return
    parent = src
    if operation == "nested-edit":
        parent = src / "a/b/c/d/e/f/g"
        parent.mkdir(parents=True)
    for i in range(700):
        directory = parent / f"dir{i}"
        directory.mkdir()
        for j in range(4):
            (directory / str(j)).write_bytes(bytes([j]) * 1024)
        # rsync can skip restoring a new directory's mtime if it matches
        # within the same second. Keep exact ns verification independent
        # of when the first timed copy starts.
        stamp = directory.stat().st_mtime_ns - 2_000_000_000
        os.utime(directory, ns=(stamp, stamp))
    if operation != "fresh":
        shutil.copytree(src, basis, dirs_exist_ok=True)
    if operation in ("dense", "nested-edit"):
        edit_files(parent.glob("*/*"))
    elif operation == "edit":
        edit_files(src / f"dir{i}" / "0" for i in range(0, 700, 10))


def edit_files(paths):
    for path in paths:
        path.write_bytes(b"x" * 1024)
        advance_time(path)


def advance_time(path):
    # Both quick checks must notice same-size edits, even at second resolution.
    stamp = path.stat().st_mtime_ns + 2_000_000_000
    os.utime(path, ns=(stamp, stamp))


def snapshot(root):
    manifest = benchmark.tree_manifest(str(root))
    metadata = {}
    for name in manifest:
        stat = (root / name).stat()
        metadata[name] = (stat.st_mtime_ns, stat.st_mode)
    return manifest, metadata


def verify_output(tool, operation, stdout, manifest, basis):
    deleting = operation == "delete"
    if tool == "sy":
        files = {name: entry for name, entry in manifest.items() if entry is not None}
        changed = [name for name in files if files[name] != basis.get(name)]
        created = sum(name not in basis for name in changed)
        dirs = sum(
            name not in basis and entry is None for name, entry in manifest.items()
        )
        deleted = len(basis.keys() - manifest.keys()) if deleting else 0
        size = sum(files[name][0] for name in changed)
        expected = (
            f"{created} created, {len(changed) - created} updated, "
            f"{len(files) - len(changed)} skipped, {deleted} deleted, "
            f"0 backups, {dirs} dirs, {size} bytes, 0 sources removed"
        )
        if stdout.strip() != expected:
            raise ValueError(f"expected {expected!r}, got {stdout!r}")
        return
    if operation not in ("unchanged", "delete"):
        return
    if deleting:
        lines = stdout.splitlines()
        deleted = [line for line in lines if line.startswith("SYBENCH|*deleting")]
        if sorted(line.split("|", 3)[-1] for line in deleted) != sorted(
            f"file{i}" for i in range(128)
        ):
            raise ValueError("wrong rsync deletion preview")
        stdout = "\n".join(line for line in lines if line not in deleted)
    proof = benchmark.transfer_evidence(tool, stdout, manifest)
    if proof.status != "zero_file_payload":
        raise ValueError(f"{tool}: {proof}")


def allocated(path):
    return path.stat().st_blocks * 512


def measure(tool, binary, direction, operation, delay, src, dest, shim, rate=0):
    args = [binary, "-a"]
    if tool == "rsync":
        args.extend(["-e", "ssh"])
        if operation in ("unchanged", "delete"):
            args.extend(["-ii", f"--out-format={benchmark.RSYNC_FORMAT}"])
    if operation == "delete":
        args.extend(["--dry-run", "--delete"])
    remote = "bench-peer:"
    args.extend(
        [
            f"{remote if direction == 'pull' else ''}{src}/",
            f"{remote if direction == 'push' else ''}{dest}",
        ]
    )
    env = dict(
        os.environ,
        PATH=f"{shim}:{os.environ['PATH']}",
        BENCH_BINARY=binary,
        BENCH_DELAY_MS=str(delay),
        BENCH_RATE=str(rate),
        BENCH_COUNTS=str(shim / "counts.json"),
    )
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    result = subprocess.run(
        args, env=env, capture_output=True, text=True, timeout=180, check=False
    )
    ms = (time.perf_counter() - start) * 1000
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if result.returncode:
        raise RuntimeError(f"{args}: {result.stderr} {result.stdout[-500:]}")
    cpu = after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
    sample = {"tool": tool, "ms": ms, "cpu_ms": cpu * 1000}
    if rate:
        report = Path(env["BENCH_COUNTS"])
        sample["wire_bytes"] = json.loads(report.read_text())
        report.unlink()
    if operation == "holes":
        with (dest / "blob").open("rb") as f:
            os.fsync(f.fileno())
        sample["source_allocated"] = allocated(src / "blob")
        sample["dest_allocated"] = allocated(dest / "blob")
    return sample, result.stdout


def run_case(root, binaries, direction, operation, delays, iterations, rate=0):
    src, basis, dest = (root / name for name in ("src", "basis", "dest"))
    fixture(src, basis, operation)
    source = snapshot(src)
    original = snapshot(basis)
    expected = original if operation == "delete" else source
    for delay in delays:
        samples = []
        for i in range(iterations):
            for tool in reversed(binaries) if i % 2 else binaries:
                shutil.copytree(basis, dest)
                if snapshot(dest) != original:
                    raise ValueError("basis reset failed")
                unchanged = expected == original
                before = benchmark.file_observations(str(dest)) if unchanged else None
                sample, stdout = measure(
                    tool,
                    binaries[tool],
                    direction,
                    operation,
                    delay,
                    src,
                    dest,
                    root,
                    rate,
                )
                verify_output(tool, operation, stdout, source[0], original[0])
                if snapshot(dest) != expected or snapshot(src) != source:
                    raise ValueError(
                        f"{tool}/{operation}: tree, mode or mtime mismatch"
                    )
                if unchanged and benchmark.file_observations(str(dest)) != before:
                    raise ValueError(f"{tool}/{operation}: files changed")
                samples.append(sample)
                shutil.rmtree(dest)
        medians = {
            tool: statistics.median(s["ms"] for s in samples if s["tool"] == tool)
            for tool in binaries
        }
        print(
            f"{direction} {operation} +{delay} ms: sy {medians['sy']:.1f}, rsync {medians['rsync']:.1f} ms",
            flush=True,
        )
        yield {
            "direction": direction,
            "operation": operation,
            "delay_ms": delay,
            "samples": samples,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sy-binary", type=Path, default=benchmark.DEFAULT_SY_BINARY)
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument(
        "--bytes-per-second",
        type=int,
        default=0,
        help="per-direction pipe cap; 0 disables pacing and byte counts",
    )
    parser.add_argument("--delay-ms", type=int, nargs="+", default=[0, 30])
    parser.add_argument(
        "--case", choices=[f"{d}-{op}" for d, op in CASES], action="append"
    )
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.bytes_per_second < 0:
        parser.error("rate must be nonnegative")
    if args.iterations < 1 or min(args.delay_ms) < 0:
        parser.error("iterations must be positive and delays nonnegative")
    if args.output.exists() or not args.output.parent.is_dir():
        parser.error("choose a new output file in an existing directory")
    versions = benchmark.get_version_info(benchmark.resolve_sy_binary(args.sy_binary))
    if "rsync_binary" not in versions:
        parser.error("rsync required")
    binaries = {tool: versions[f"{tool}_binary"]["path"] for tool in ("sy", "rsync")}
    rows = []
    for direction, operation in CASES:
        if args.case and f"{direction}-{operation}" not in args.case:
            continue
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            shim = root / "ssh"
            shim.symlink_to(Path(__file__).resolve().with_name("pipe_peer.py"))
            if os.pathsep in str(root) or not os.access(shim, os.X_OK):
                raise ValueError(f"cannot launch local ssh stand-in: {shim}")
            rows.extend(
                run_case(
                    root,
                    binaries,
                    direction,
                    operation,
                    args.delay_ms,
                    args.iterations,
                    args.bytes_per_second,
                )
            )
    for tool, binary in binaries.items():
        if benchmark.sha256_file(Path(binary)) != versions[f"{tool}_binary"]["sha256"]:
            raise RuntimeError(f"{tool} changed during run")
    report = {
        "timestamp": datetime.now(UTC).isoformat(),
        "transport": "pipe-reply-delay",
        "bytes_per_second_per_direction": args.bytes_per_second,
        "system": benchmark.get_system_info(),
        "versions": versions,
        "results": rows,
    }
    with args.output.open("x") as output:
        json.dump(report, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
