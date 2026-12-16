#!/usr/bin/env python3
"""Exercise real Linux ENOSPC in a private, size-limited tmpfs, never on the host volume."""

import argparse
import os
import subprocess
import tempfile
from pathlib import Path


def check(binary, root, mode, case):
    spill = case == "spill"
    src = root / "src"
    dst = root / ("dest" if spill else "tiny/dest")
    src.mkdir()
    dst.mkdir()
    payload = b"new" if spill else os.urandom(2 << 20)
    (src / "a").write_bytes(payload)
    (dst / "a").write_bytes(b"previous")
    extras = ["extra"]
    if spill:
        # Enough deferred deletions to spill, but no wide individual listings.
        extras = [f"{i // 100}/{i}-{'x' * 200}" for i in range(6000)]
    for name in extras:
        (dst / name).parent.mkdir(exist_ok=True)
        (dst / name).touch()
    shim = root / "ssh"
    shim.write_text('#!/bin/sh\nexec "$SY_BIN" __serve\n')
    shim.chmod(0o755)
    env = dict(
        os.environ,
        LC_ALL="C",
        PATH=f"{root}:{os.environ['PATH']}",
        SY_BIN=str(binary),
        TMPDIR=str(root / "tiny"),
    )
    args = [
        binary,
        "-a",
        *(["--no-delta"] if case == "whole" else []),
        "--delete",
        "--remove-source-files",
        ("peer:" if mode == "pull" else "") + str(src) + "/",
        ("peer:" if mode == "push" else "") + str(dst),
    ]
    result = subprocess.run(
        args, check=False, env=env, capture_output=True, text=True, timeout=30
    )
    operation = {
        "spill": "deferred sync plan",
        "whole": "cannot write staging file",
        "delta": "delta write failed",
    }[case]
    if (
        result.returncode <= 0
        or operation not in result.stderr
        or "os error 28" not in result.stderr
    ):
        raise RuntimeError(f"expected {operation} ENOSPC, got {result}")
    if not spill and (dst / "a").read_bytes() != b"previous":
        raise RuntimeError("failed staging replaced the old file")
    if (src / "a").read_bytes() != payload or not all(
        (dst / n).exists() for n in extras
    ):
        raise RuntimeError("destructive work ran after ENOSPC")
    if any(dst.rglob(".sy-stage-*")):
        raise RuntimeError("staging file left behind")
    print(f"{mode} {case}: ENOSPC, pending removals preserved")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sy-binary", required=True, type=Path)
    args = parser.parse_args()
    binary = args.sy_binary.resolve(strict=True)
    for mode in ("local", "push", "pull"):
        for case in ("whole", "spill", "delta"):
            if case == "delta" and mode == "local":
                continue
            with tempfile.TemporaryDirectory(prefix="sy-full-") as tmp:
                root = Path(tmp).resolve()
                tiny = root / "tiny"
                tiny.mkdir()
                subprocess.run(
                    ["mount", "-t", "tmpfs", "-o", "size=768k", "tmpfs", tiny],
                    check=True,
                )
                try:
                    check(binary, root, mode, case)
                finally:
                    subprocess.run(["umount", tiny], check=True)


if __name__ == "__main__":
    # Re-exec before mounting anything. The private mount namespace is
    # discarded even if a test times out or the driver is interrupted.
    import sys

    os.execvp(
        "unshare",
        [
            "unshare",
            "--user",
            "--map-root-user",
            "--mount",
            sys.executable,
            "-c",
            "import runpy,sys; runpy.run_path(sys.argv.pop(1))['main']()",
            __file__,
            *sys.argv[1:],
        ],
    )
