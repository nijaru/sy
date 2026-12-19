"""Generated mirror checks against an independent tree model and optionally rsync."""

import argparse
import os
import random
import subprocess
import tempfile
from pathlib import Path

STAMP = 1_700_000_000


def fixture(seed):
    rng = random.Random(seed)
    src = {"fresh": None, "fresh/item": b"new", "changed": b"after"}
    old = {
        "stale": None,
        "stale/item": b"old",
        "changed": b"before",
        "saved.keep": b"keep",
    }
    for parent in ("", "one/", "one/two/", "with space/"):
        if parent:
            src[parent[:-1]] = old[parent[:-1]] = None
        for name in ("a", "b", ".hidden", "c.keep", "d", "é", "-flag"):
            for tree in (src, old):
                if rng.randrange(3):
                    if name in ("b", "d"):
                        tree[parent + name] = rng.choice(["missing", "../changed"])
                    else:
                        tree[parent + name] = rng.choice(
                            [b"", rng.randbytes(rng.randrange(1, 4096))]
                        )
    return src, old


def populate(root, tree):
    root.mkdir()
    for name, value in tree.items():
        path = root / name
        if value is None:
            path.mkdir()
        elif isinstance(value, str):
            path.symlink_to(value)
        else:
            path.write_bytes(value)
    for name in reversed(tree):
        os.utime(root / name, (STAMP, STAMP), follow_symlinks=False)


def snapshot(root):
    values, metadata = {}, {}
    for path in [root, *root.rglob("*")]:
        name = str(path.relative_to(root))
        stat = path.lstat()
        metadata[name] = stat.st_mode, stat.st_mtime_ns, stat.st_ino
        if path != root:
            if path.is_symlink():
                values[name] = os.readlink(path)
            else:
                values[name] = None if path.is_dir() else path.read_bytes()
    return values, metadata


def check(actual, expected, label):
    if actual != expected:
        diff = sorted(
            set(actual) ^ set(expected)
            | {k for k in actual.keys() & expected.keys() if actual[k] != expected[k]}
        )
        raise AssertionError(f"{label}: differing paths {diff}")


def run(binary, options, source, dest, env, status=0):
    result = subprocess.run(
        [binary, *options, source, dest],
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    if result.returncode != status:
        raise AssertionError(
            f"{result.args}: expected {status}, got {result.returncode}: "
            f"{result.stderr!r}"
        )


def trial(base, seed, binary, rsync):
    src, old = fixture(seed)
    source = base / "source"
    populate(source, src)
    before = snapshot(source)
    expected = {k: v for k, v in src.items() if not k.endswith(".keep")}
    options = ["-a", "--delete", "--exclude", "*.keep"]
    if seed % 2:
        options.append("--delete-excluded")
    else:
        expected.update((k, v) for k, v in old.items() if k.endswith(".keep"))
    # Both trees have identical timestamps and may have same-size edits.
    forced = [*options, "-I"]
    shim = base / "ssh"
    shim.write_text('#!/bin/sh\nexec "$SY_BIN" __serve\n')
    shim.chmod(0o700)
    env = dict(os.environ, SY_BIN=str(binary), PATH=f"{base}:{os.environ['PATH']}")
    for mode in ["local", "push", "pull"] + (["rsync"] if rsync else []):
        dest = base / mode
        populate(dest, old)
        left = ("host:" if mode == "pull" else "") + str(source) + "/"
        right = ("host:" if mode == "push" else "") + str(dest)
        if mode == "rsync":
            run("rsync", forced, left, right, env)
        else:
            original = snapshot(dest)
            for extra, status in [("-n", 0), ("--max-delete=0", 1)]:
                run(binary, [*forced, extra], left, right, env, status)
                if snapshot(dest) != original or snapshot(source) != before:
                    raise AssertionError(f"{mode} {extra} mutated a tree")
            run(binary, forced, left, right, env)
        values, metadata = snapshot(dest)
        check(values, expected, mode)
        if mode != "rsync":
            run(binary, options, left, right, env)
            repeated, attrs = snapshot(dest)
            check(repeated, expected, mode + " repeat")
            check(attrs, metadata, mode + " repeat metadata")

            # Use a fresh pair so every selected leaf must transfer before removal.
            moving = base / (mode + "-moving")
            target = base / (mode + "-target")
            populate(moving, src)
            target.mkdir()
            run(
                binary,
                ["-a", "--remove-source-files", "--exclude", "*.keep"],
                left.replace(str(source), str(moving)),
                right.replace(str(dest), str(target)),
                env,
            )
            check(
                snapshot(target)[0],
                {k: v for k, v in src.items() if not k.endswith(".keep")},
                mode + " moved",
            )
            check(
                snapshot(moving)[0],
                {k: v for k, v in src.items() if v is None or k.endswith(".keep")},
                mode + " retained",
            )
        if snapshot(source) != before:
            raise AssertionError(f"{mode} modified source")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sy-binary", type=Path, default=Path("target/debug/sy"))
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--cases", type=int, default=8)
    parser.add_argument("--rsync", action="store_true")
    args = parser.parse_args()
    for index in range(args.seed, args.seed + args.cases):
        print(f"mirror seed={index}", flush=True)
        with tempfile.TemporaryDirectory(prefix="sy-mirror-") as directory:
            trial(Path(directory), index, args.sy_binary.resolve(), args.rsync)
