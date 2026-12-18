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


def check_wide_directory(sy, env, mount):
    # Reuse one inode per side to exceed the 4 MiB listing budget cheaply.
    src, dst = mount / 'wide-src', mount / 'wide-dst'
    for tree in (src, dst):
        tree.mkdir()
        seed = tree / 'middle'
        seed.write_bytes(b'padding')
        os.utime(seed, (1700000000, 1700000000))
        checked('xattr', '-w', 'user.padding', 'x' * 4096, seed)
        for i in range(1100):
            os.link(seed, tree / f'm{i:04}')
    for name in ('Zed', 'alpha'):
        (src / name).write_bytes(b'payload')
        (dst / name.swapcase()).write_bytes(b'old')
    for route in ('local', 'push', 'pull'):
        source = ('removable-peer:' if route == 'pull' else '') + f'{src}/'
        target = ('removable-peer:' if route == 'push' else '') + f'{dst}/'
        for preview in (True, False):
            result = run(sy, '-aX', '--delete', '--max-delete=0', *(['-n'] if preview else []),
                         source, target, env=env)
            require(result.returncode == 0 and b'2 updated' in result.stdout
                    and b'0 deleted' in result.stdout, f'{route}: {result!r}')
            names = os.listdir(dst)
            for name in ('Zed', 'alpha'):
                expected = name.swapcase() if preview else name
                require(expected in names and (dst / expected).read_bytes() ==
                        (b'old' if preview else b'payload'), f'{route}: incorrect spill rename')
        for name in ('Zed', 'alpha'):
            (dst / name).rename(dst / name.swapcase())
            (dst / name).write_bytes(b'old')

    # A collision across runs must fail before any changes or source removals.
    with volume(mount.parent, 'HFSX', 'SYCASE') as sensitive:
        case = sensitive / 'source'
        case.mkdir()
        for name in ('A', 'a'):
            (case / name).write_bytes(name.encode())
        empty = mount / 'empty'
        empty.mkdir()
        for wide in (False, True):
            if wide:
                seed = case / 'middle'
                seed.touch()
                checked('xattr', '-w', 'user.padding', 'x' * 4096, seed)
                for i in range(1100):
                    os.link(seed, case / f'M{i:04}')
            result = run(sy, '-aX', '--remove-source-files', f'{case}/', empty)
            require(result.returncode != 0 and b'collide' in result.stderr
                    and not os.listdir(empty) and (case / 'a').read_bytes() == b'a'
                    and (case / 'A').read_bytes() == b'A', f'unsafe collision: {result!r}')


def check_volume(sy, env, mount, filesystem):
    if filesystem == 'APFS':
        check_wide_directory(sy, env, mount)
    if filesystem in ('APFS', 'HFS+'):
        src, dst = mount.parent / f'{mount.name}-unicode', mount / 'unicode'
        src.mkdir()
        dst.mkdir()
        (src / '\u00e9').write_bytes(b'payload')
        (dst / 'e\u0301').write_bytes(b'old')
        for _ in range(2):
            output = checked(sy, '-a', '--delete', '--max-delete=0', f'{src}/', dst)
        require(b'1 skipped' in output and (dst / '\u00e9').read_bytes() == b'payload',
                f'{filesystem}: Unicode alias did not converge: {output!r}')

    tick = {'APFS': 1, 'ExFAT': 10_000_000, 'HFS+': 1_000_000_000,
            'MS-DOS FAT32': 2_000_000_000}[filesystem]
    stamp = 1_700_000_001_129_999_999
    for route in ('local', 'push', 'pull'):
        src = mount.parent / f'{mount.name}-{route}'
        src.write_bytes(b'first')
        os.utime(src, ns=(stamp, stamp))
        dst = mount / route
        source = f'removable-peer:{src}' if route == 'pull' else src
        target = f'removable-peer:{dst}' if route == 'push' else dst

        def sync(*flags):
            result = run(sy, '-a', *flags, source, target, env=env)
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

    # Exercise listing in both directions. macOS owns AppleDouble sidecars on FAT.
    source = mount.parent / f'{mount.name}-attrs'
    source.mkdir()
    (source / 'data').write_bytes(b'payload')
    target = mount / 'attrs'
    for value in ('original', 'changed', 'changed'):
        checked('xattr', '-w', 'user.sytest', value, source / 'data')
        output = checked(sy, '-aX', '--delete', f'{source}/', f'{target}/')
        require(checked('xattr', '-p', 'user.sytest', target / 'data').strip() == value.encode(),
                f'{filesystem}: lost xattr')
    require(b'1 skipped' in output and b'0 deleted' in output, f'{filesystem}: {output!r}')
    reverse = source.with_suffix('.reverse')
    checked(sy, '-aX', f'{target}/', f'{reverse}/')
    require([p.name for p in reverse.iterdir()] == ['data']
            and checked('xattr', '-p', 'user.sytest', reverse / 'data').strip() == b'changed',
            f'{filesystem}: reverse xattrs or unexpected sidecars')

    # The old spelling must not be counted as a deletion, or left queued
    # for removal after a case-only rename.
    (source / 'data').rename(source / 'Data')
    for flags in [('-n',), ()]:
        output = checked(sy, '-aX', '--delete', '--max-delete=0', *flags, f'{source}/', f'{target}/')
        require(b'1 updated' in output and b'0 deleted' in output, f'{filesystem}: {output!r}')
        expected = 'data' if flags else 'Data'
        require(expected in os.listdir(target) and (target / expected).read_bytes() == b'payload'
                and checked('xattr', '-p', 'user.sytest', target / expected).strip() == b'changed',
                f'{filesystem}: case-only rename failed')

    # A ._ prefix by itself is not a reason to drop an ordinary file.
    (target / '._notes').write_bytes(b'literal user data')
    checked(sy, '-aX', f'{target}/', f'{reverse}/')
    require((reverse / '._notes').read_bytes() == b'literal user data',
            f'{filesystem}: missing literal ._ file')

    checked(sy, '-aX', target / '._notes', reverse / 'literal')
    require((reverse / 'literal').read_bytes() == b'literal user data',
            f'{filesystem}: direct ._ copy failed')
    if filesystem in ('ExFAT', 'MS-DOS FAT32'):
        # Even without -X, macOS moves ._ files along with their base name.
        result = run(sy, '-a', '--remove-source-files', reverse / 'literal', target / '._Data')
        require(result.returncode != 0 and (reverse / 'literal').exists()
                and checked('xattr', '-p', 'user.sytest', target / 'Data').strip() == b'changed',
                f'{filesystem}: managed sidecar overwritten')
        result = run(sy, '-a', '--remove-source-files', target / '._Data', reverse / 'sidecar')
        require(result.returncode != 0 and (target / '._Data').exists()
                and not (reverse / 'sidecar').exists(), f'{filesystem}: managed sidecar removed')
        for flags in ([], ['-X']):
            result = run(sy, '-a', *flags, '--remove-source-files', reverse / 'literal', target / 'notes')
            require(result.returncode != 0 and (reverse / 'literal').exists()
                    and not (target / 'notes').exists()
                    and (target / '._notes').read_bytes() == b'literal user data',
                    f'{filesystem}: literal ._ file overwritten')
        checked('xattr', '-w', 'user.sytest', 'value', reverse / 'literal')
        result = run(sy, '-aX', '--remove-source-files', reverse / 'literal', target / '._other')
        require(result.returncode != 0 and (reverse / 'literal').exists()
                and not (target / '._other').exists(), f'{filesystem}: lost reserved-name xattr')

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
        result = run(sy, *flags, '--delete', '--backup',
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
        for filesystem, label in [('APFS', 'SYAPFS'), ('HFS+', 'SYHFS'), ('ExFAT', 'SYEXFAT'),
                                  ('MS-DOS FAT32', 'SYFAT32')]:
            with volume(scratch, filesystem, label) as mount:
                check_volume(sy, env, mount, filesystem)
    print('Removable-filesystem checks passed; scratch images detached and removed.')


if __name__ == '__main__':
    main()
