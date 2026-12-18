#!/usr/bin/env python3
"""Check copies on disposable macOS APFS, exFAT and FAT32 disk images."""

import argparse
import os
import plistlib
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path

# Only the fixture alias is allowed; these requests never reach real SSH.
SSH = r'''#!/bin/sh
[ "$#" = 5 ] && [ "$1" = -T ] && [ "$2" = -- ] && [ "$3" = removable-peer ] &&
    [ "$4" = sy ] && [ "$5" = __serve ] || exit 91
exec "$SY_REMOVABLE_BINARY" __serve
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(*argv, env=None):
    return subprocess.run(argv, check=False, env=env, capture_output=True, timeout=45)


def checked(*argv):
    result = run(*argv)
    if result.returncode:
        raise RuntimeError(f'{argv[0]} {argv[1]} failed: {result.stderr.decode(errors="replace")}')
    return result.stdout


@contextmanager
def volume(scratch, filesystem, label, owners='off'):
    image = scratch / f'{label}.dmg'
    mount = scratch / label
    mount.mkdir()
    checked('hdiutil', 'create', '-size', '128m', '-fs', filesystem, '-volname', label,
            '-nospotlight', image)
    entities = plistlib.loads(checked('hdiutil', 'attach', '-nobrowse', '-owners', owners, '-mountpoint', mount,
                                     '-plist', image))['system-entities']
    device = entities[0]['dev-entry']
    try:
        require(any(entry.get('mount-point') == str(mount) for entry in entities),
                f'image did not attach at its scratch mountpoint: {entities!r}')
        yield mount
    finally:
        checked('hdiutil', 'detach', device)


def check_volume(sy, env, mount, filesystem):
    # FAT32 only represents even seconds. Use a fractional timestamp elsewhere
    # so an accidental loss of APFS precision or exFAT convergence is visible.
    tick = {'APFS': 1, 'ExFAT': 10_000_000, 'MS-DOS FAT32': 2_000_000_000}[filesystem]
    stamp = 1_700_000_000_000_000_000
    if filesystem != 'MS-DOS FAT32':
        stamp += 129_999_999
    flag = '-t' if filesystem == 'MS-DOS FAT32' else '-a'
    for route in ('local', 'push', 'pull'):
        src = mount.parent / f'{mount.name}-{route}'
        src.write_bytes(b'first')
        os.utime(src, ns=(stamp, stamp))
        dst = mount / route
        source = f'removable-peer:{src}' if route == 'pull' else src
        target = f'removable-peer:{dst}' if route == 'push' else dst

        def sync(*flags):
            result = run(sy, flag, *flags, source, target, env=env)
            require(result.returncode == 0,
                    f'{filesystem} {route}: {result.stdout!r} {result.stderr!r}')
            return result.stdout

        sync('-n')
        require(not dst.exists(), f'{route}: preview wrote the target')
        sync()
        before = dst.stat()
        require(dst.read_bytes() == b'first' and before.st_mtime_ns == stamp // tick * tick,
                f'{filesystem} {route}: wrong bytes or timestamp {before.st_mtime_ns}')
        for flags in [('-n',), ()]:
            output = sync(*flags)
            require(b'1 skipped' in output and dst.stat().st_ino == before.st_ino,
                    f'{filesystem} {route}: repeated work: {output!r}')
        src.write_bytes(b'other')
        os.utime(src, ns=((stamp // tick + 1) * tick,) * 2)
        sync()
        require(dst.read_bytes() == b'other', f'{filesystem} {route}: missed next tick')
        reverse = src.with_suffix('.reverse')
        result = run(sy, '-t', dst, reverse, env=env)
        require(result.returncode == 0 and reverse.read_bytes() == b'other',
                f'{filesystem} reverse copy: {result.stderr!r}')
        print(f'{filesystem} {route}: copy, repeat, next tick and reverse passed')

    # Keep destructive operations inside a dedicated directory on the image.
    tree = mount.parent / f'{mount.name}-source'
    dest = mount / 'mirror'
    tree.mkdir()
    dest.mkdir()
    (tree / 'entry').write_bytes(b'new bytes')
    (dest / 'entry').write_bytes(b'old')
    (dest / 'extra').write_bytes(b'extra')
    for preview in (True, False):
        flags = ['-n'] if preview else []
        result = run(sy, *flags, '--delete', '--backup', '--exclude=._*',
                     f'{tree}/', f'{dest}/', env=env)
        require(result.returncode == 0, f'{filesystem} mirror: {result.stderr!r}')
        expected = ({'entry': b'old', 'extra': b'extra'} if preview else
                    {'entry': b'new bytes', 'entry~': b'old', 'extra~': b'extra'})
        actual = {p.name: p.read_bytes() for p in dest.iterdir() if not p.name.startswith('._')}
        require(actual == expected, f'{filesystem} mirror preview={preview}: {actual!r}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sy-binary', type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != 'darwin':
        parser.error('requires macOS and hdiutil')
    sy = args.sy_binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='sy-removable-check.') as directory:
        scratch = Path(directory).resolve()
        ssh = scratch / 'ssh'
        ssh.write_text(SSH)
        ssh.chmod(0o700)
        env = dict(os.environ, PATH=f'{scratch}{os.pathsep}{os.environ["PATH"]}',
                   SY_REMOVABLE_BINARY=str(sy))
        for filesystem, label in [('APFS', 'SYAPFS'), ('ExFAT', 'SYEXFAT'),
                                  ('MS-DOS FAT32', 'SYFAT32')]:
            with volume(scratch, filesystem, label) as mount:
                check_volume(sy, env, mount, filesystem)
    print('Removable-filesystem checks passed; scratch images detached and removed.')


if __name__ == '__main__':
    main()
