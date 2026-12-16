#!/usr/bin/env python3
"""Opt-in Linux release check with real cgroup v2 limits (no sudo or network)."""

import argparse
import hashlib
import os
import random
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

MIB = 1024 * 1024
FILE_SIZE = 16 * MIB
EDIT_SIZE = 64 * 1024
DELTA_FILES = 8
DEFERRED_DIRS = 6000
MTIME = 1_700_000_000_000_000_000

# Run inside the transient service. Refuse to execute unless the kernel reports
# the requested caps. Use shell builtins so diagnostics also work at low pids.max.
RUNNER = r'''set -eu
memory=$1 tasks=$2 fds=$3 metrics=$4
shift 4
cgroup=
while IFS=: read -r id controllers path; do
    if [ "$id" = 0 ]; then cgroup=/sys/fs/cgroup$path; break; fi
done < /proc/self/cgroup
[ -n "$cgroup" ] || { echo "no cgroup v2 membership" >&2; exit 90; }
read -r applied_memory < "$cgroup/memory.max"
read -r applied_swap < "$cgroup/memory.swap.max"
read -r applied_tasks < "$cgroup/pids.max"
if [ "$applied_memory" != "$memory" ] || [ "$applied_swap" != 0 ] ||
   [ "$applied_tasks" != "$tasks" ] || [ "$(ulimit -n)" != "$fds" ]; then
    echo "requested resource limits were not applied" >&2
    exit 90
fi
status=0
"$@" || status=$?
{
    read -r bytes < "$cgroup/memory.peak"
    printf 'peak_bytes %s\n' "$bytes"
    while read -r event count; do printf 'memory_%s %s\n' "$event" "$count"; done < "$cgroup/memory.events"
    while read -r event count; do printf 'pids_%s %s\n' "$event" "$count"; done < "$cgroup/pids.events"
} > "$metrics"
exit "$status"
'''

SSH = r'''#!/bin/bash
set -o pipefail
# Only this fixture alias is allowed; never fall through to real ssh.
[ "$#" = 5 ] && [ "$1" = -T ] && [ "$2" = -- ] && [ "$3" = resource-peer ] &&
    [ "$4" = sy ] && [ "$5" = __serve ] || exit 91
if [ "$SY_DIRECTION" = push ]; then
    /usr/bin/tee "$SY_WIRE" | "$SY_RESOURCE_BINARY" __serve
else
    "$SY_RESOURCE_BINARY" __serve | /usr/bin/tee "$SY_WIRE"
fi
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    fingerprint = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(MIB), b''):
            fingerprint.update(block)
    return fingerprint.hexdigest()


def manifest(root):
    entries = {}
    for path in root.rglob('*'):
        stat = path.lstat()
        name = str(path.relative_to(root))
        require(not path.is_symlink(), f'unexpected symlink: {name}')
        if path.is_dir():
            entries[name] = (stat.st_mode,)
        else:
            require(path.is_file(), f'unexpected filesystem entry: {name}')
            entries[name] = (stat.st_mode, stat.st_mtime_ns, stat.st_size, digest(path))
    return entries


def stamp(path, when=MTIME):
    path.chmod(0o640)
    os.utime(path, ns=(when, when))


def local_fixture(source, destination):
    # Exercise wide listings and deep traversal in the same process.
    for index in range(70_000):
        for root in (source, destination):
            path = root / f'file-{index:05d}'
            path.write_bytes(index.to_bytes(4, 'little'))
            stamp(path)
    parent = source
    for _ in range(132):
        parent /= 'dir'
        parent.mkdir(mode=0o750)
        path = parent / 'file'
        path.write_bytes(b'nested')
        stamp(path)


def delta_fixture(source, destination):
    rng = random.Random(65_536)
    for index in range(DELTA_FILES):
        path = source / f'{index:02d}.bin'
        with path.open('wb') as stream:
            for _ in range(FILE_SIZE // MIB):
                stream.write(rng.randbytes(MIB))
        stamp(path)
        shutil.copy2(path, destination / path.name)
        with path.open('r+b') as stream:
            stream.seek(3 * MIB)
            stream.write(rng.randbytes(EDIT_SIZE))
        stamp(path, MTIME + 3_000_000_000)


def check_case(root, binary, case, memory, tasks, fds):
    source, destination, scratch, bin_dir = (
        root / name for name in ('source', 'destination', 'scratch', 'bin')
    )
    for directory in (source, destination, scratch, bin_dir):
        directory.mkdir(parents=True)
    launcher = bin_dir / 'ssh'
    launcher.write_text(SSH)
    launcher.chmod(0o700)
    args = [str(binary), '-a']
    wire = root / 'wire'
    direction = case.removeprefix('wide-')
    wide = case.startswith('wide-')
    source_arg, dest_arg = f'{source}/', str(destination)
    if case == 'local':
        local_fixture(source, destination)
        # Shift the ordered merge across run and window boundaries.
        for name in ('file-00000-extra', 'file-32767-extra', 'z-extra'):
            (destination / name).touch()
        args.extend(('--delete', '--max-delete=3'))
    elif case == 'deferred':
        # Even the shortest queue holds over 1 MiB of path bytes.
        args.extend(('--delete', '--remove-source-files'))
        for i in range(DEFERRED_DIRS):
            name = f'{i:0190d}'
            for parent in (source, destination):
                (parent / name).mkdir()
            (source / name / 'new').write_bytes(b'x')
            (destination / name / 'extra').write_bytes(b'y')
    else:
        if wide:
            # Shift matching names across window boundaries and exercise
            # prefetch before a streamed listing and resumption after it.
            args.append('--delete')
            for parent in (source, destination):
                for name in ('a', 'wide', 'z'):
                    (parent / name).mkdir()
            for i in range(33000):
                for parent in (source, destination):
                    path = parent / 'wide' / f'{i:05}'
                    path.write_bytes(b'old' if parent == destination and i % 1000 == 0 else b'x')
                    stamp(path)
            (destination / 'wide' / '00000-extra').touch()
            (source / 'z' / 'after').write_bytes(b'end')
        else:
            delta_fixture(source, destination)
        # Count source-to-destination protocol bytes inside the same cgroup.
        # The CLI summary reports reconstructed bytes, not wire traffic.
        if direction == 'push':
            dest_arg = f'resource-peer:{dest_arg}'
        else:
            source_arg = f'resource-peer:{source_arg}'
    expected = manifest(source)
    metrics = root / 'metrics'
    unit = f'{root.parent.name}-{case}'
    command = [
        'systemd-run', '--user', '--wait', '--pipe', '--collect', '--quiet',
        f'--unit={unit}', '--expand-environment=no',
        '-p', f'MemoryMax={memory}', '-p', 'MemorySwapMax=0',
        '-p', f'TasksMax={tasks}', '-p', f'LimitNOFILE={fds}',
        '-p', 'OOMPolicy=continue', '-p', 'TimeoutStartSec=10s',
        '-p', 'RuntimeMaxSec=45s', '-p', 'TimeoutStopSec=3s',
        # No real ssh on PATH, even if the fixture shim cannot be executed.
        '/usr/bin/env', '-i', 'LC_ALL=C', f'PATH={bin_dir}',
        f'HOME={root}', f'XDG_CONFIG_HOME={root / "config"}', f'TMPDIR={scratch}',
        f'SY_DIRECTION={direction}', f'SY_WIRE={wire}', f'SY_RESOURCE_BINARY={binary}', '/bin/sh', '-c', RUNNER, 'resource-check',
        str(memory), str(tasks), str(fds), str(metrics), *args, source_arg, dest_arg,
    ]
    print(f'{case}: {memory // MIB} MiB, no swap, {tasks} tasks, {fds} FDs', flush=True)
    try:
        result = subprocess.run(command, check=False, capture_output=True, text=True, timeout=65)
    except (subprocess.TimeoutExpired, KeyboardInterrupt):
        subprocess.run(['systemctl', '--user', 'stop', unit], check=False, timeout=10)
        raise
    observed = metrics.read_text() if metrics.exists() else 'no cgroup metrics'
    print(observed, end='\n' if not observed.endswith('\n') else '', flush=True)
    if result.returncode != 0:
        tail = '\n'.join(result.stdout.splitlines()[-4:])
        raise RuntimeError(f'{case}: exit {result.returncode}\n{result.stderr.strip()}\nLast output:\n{tail}')
    counters = {key: int(value) for key, value in map(str.split, observed.splitlines())}
    require(counters['memory_oom_kill'] == 0, f'{case}: a process was OOM-killed')
    require(counters['pids_max'] == 0, f'{case}: process creation was refused')
    remaining = expected
    if case == 'deferred':
        remaining = {name: meta for name, meta in expected.items() if len(meta) == 1}
    require(manifest(source) == remaining, f'{case}: unexpected source contents')
    require(manifest(destination) == expected, f'{case}: destination differs from source')
    require(not any(scratch.iterdir()), f'{case}: scratch was not cleaned up')
    if case == 'deferred':
        n = DEFERRED_DIRS
        summary = (f'{n} created, 0 updated, 0 skipped, {n} deleted, 0 backups, '
                   f'0 dirs, {n} bytes, {n} sources removed')
        require(result.stdout.strip() == summary, f'{case}: unexpected summary: {result.stdout!r}')
        return
    if case == 'local':
        counts = '132 created, 0 updated, 70000 skipped'
        dirs, size = 132, 132 * len(b'nested')
    elif wide:
        counts = '1 created, 33 updated, 32967 skipped'
        dirs, size = 0, 36
    else:
        counts = f'0 created, {DELTA_FILES} updated, 0 skipped'
        dirs, size = 0, DELTA_FILES * FILE_SIZE
        sent = wire.stat().st_size
        print(f'{case}: {sent} source wire bytes', flush=True)
        require(DELTA_FILES * EDIT_SIZE <= sent < FILE_SIZE,
                f'{case}: expected delta traffic smaller than one whole file')
    deleted = 3 if case == 'local' else int(wide)
    summary = (f'{counts}, {deleted} deleted, 0 backups, {dirs} dirs, '
               f'{size} bytes, 0 sources removed')
    require(result.stdout.strip() == summary, f'{case}: unexpected summary: {result.stdout!r}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sy-binary', required=True, type=Path, help='candidate release binary')
    args = parser.parse_args()
    try:
        binary = args.sy_binary.resolve(strict=True)
        require(
            sys.platform == 'linux' and Path('/sys/fs/cgroup/cgroup.controllers').is_file(),
            'this check needs Linux with cgroup v2 mounted at /sys/fs/cgroup',
        )
        require(os.geteuid() != 0, 'run this check as an ordinary user')
        require(binary.is_file() and os.access(binary, os.X_OK), f'not an executable: {binary}')
        for name in ('systemd-run', 'systemctl', 'findmnt'):
            require(shutil.which(name), f'{name} is required')
        with tempfile.TemporaryDirectory(prefix='sy-resource-check-') as directory:
            root = Path(directory).resolve()
            filesystem = subprocess.check_output(
                ['findmnt', '-n', '-o', 'FSTYPE', '--target', str(root)], text=True, timeout=5
            ).strip()
            require(filesystem not in ('tmpfs', 'ramfs'), 'set TMPDIR to a disk-backed directory')
            print(f'{binary} (SHA-256 {digest(binary)}); fixture filesystem: {filesystem}', flush=True)
            check_case(root / 'local', binary, 'local', 32 * MIB, 24, 32)
            check_case(root / 'deferred', binary, 'deferred', 32 * MIB, 24, 32)
            for direction in ('push', 'pull'):
                check_case(root / direction, binary, direction, 32 * MIB, 24, 64)
                wide = f'wide-{direction}'
                check_case(root / wide, binary, wide, 32 * MIB, 24, 32)
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        parser.exit(1, f'resource check failed: {error}\n')
    print('All default-concurrency resource checks passed.')


if __name__ == '__main__':
    main()
