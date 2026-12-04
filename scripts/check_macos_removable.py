#!/usr/bin/env python3
"""Opt-in macOS copy check with disposable exFAT and FAT32 disk images."""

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
    result.check_returncode()
    return result.stdout


@contextmanager
def volume(scratch, filesystem, label):
    image = scratch / f'{label}.dmg'
    mount = scratch / label
    mount.mkdir()
    checked('hdiutil', 'create', '-size', '128m', '-fs', filesystem, '-volname', label,
            '-nospotlight', image)
    entities = plistlib.loads(checked('hdiutil', 'attach', '-nobrowse', '-mountpoint', mount,
                                     '-plist', image))['system-entities']
    device = entities[0]['dev-entry']
    try:
        require(any(entry.get('mount-point') == str(mount) for entry in entities),
                f'image did not attach at its scratch mountpoint: {entities!r}')
        yield mount
    finally:
        checked('hdiutil', 'detach', device)


def snapshot(root):
    return {path.relative_to(root): (path.read_bytes() if path.is_file() else None)
            for path in root.rglob('*')}


def check_refusal(sy, env, format_name, route, arguments, roots):
    before = [snapshot(root) for root in roots]
    for flags in [('--dry-run', '--diff'), ()]:
        result = run(sy, *flags, *arguments, env=env)
        stderr = result.stderr.decode(errors='replace')
        phase = 'preview' if flags else 'apply'
        require(result.returncode != 0 and 'do not support safe private staging' in stderr,
                f'{format_name} {route} {phase}: expected early staging refusal, got\n'
                f'{result.stdout.decode(errors="replace")}{stderr}')
        require([snapshot(root) for root in roots] == before,
                f'{format_name} {route} {phase}: target changed or staging names were retained')
    print(f'{format_name} {route}: preview and apply refused without effects')


def check_volume(sy, env, mount, scratch, format_name):
    src = scratch / 'source' / 'entry'
    old = mount / 'existing'
    old.write_bytes(b'OLD')
    missing = mount / 'missing' / 'output'
    for name, source, destination in [
        ('local', src, old),
        ('PUSH', src, f'removable-peer:{old}'),
        ('PULL', f'removable-peer:{src}', old),
        ('pending tree', f'{src.parent}/', f'{missing}/'),
    ]:
        check_refusal(sy, env, format_name, name, (source, destination), [mount])
    local = scratch / 'local'
    existing = local / 'existing'
    existing.write_bytes(b'local OLD')
    check_refusal(sy, env, format_name, 'pending external backup',
                  ('--backup-dir', mount / 'backup', src, existing), [mount, local])

    # A source-side guard would break this positive case. Use distinct names
    # so neither volume can pass by skipping an already-synchronized file.
    output = local / f'from-{mount.name.lower()}'
    result = run(sy, old, output, env=env)
    require(result.returncode == 0 and output.read_bytes() == b'OLD',
            f'{format_name} read-only source copy failed: {result.stderr!r}')
    result = run(sy, src, existing, env=env)
    require(result.returncode == 0 and existing.read_bytes() == src.read_bytes(),
            f'control copy on the scratch filesystem failed: {result.stderr!r}')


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
        source = scratch / 'source'
        source.mkdir()
        (source / 'entry').write_bytes(b'NEW scratch data')
        (scratch / 'local').mkdir()
        for filesystem, label in [('ExFAT', 'SYEXFAT'), ('MS-DOS FAT32', 'SYFAT32')]:
            with volume(scratch, filesystem, label) as mount:
                check_volume(sy, env, mount, scratch, filesystem)
    print('Removable-filesystem checks passed; scratch images detached and removed.')


if __name__ == '__main__':
    main()
