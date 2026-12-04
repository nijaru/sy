#!/usr/bin/env python3
"""Opt-in macOS copy check with disposable exFAT and FAT32 disk images."""

import argparse
import json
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


def snapshot(root):
    return {path.relative_to(root): (path.read_bytes() if path.is_file() else None)
            for path in root.rglob('*')}


def check_refusal(sy, env, format_name, route, arguments, roots,
                  diagnostic="cannot enforce private 0700 staging"):
    before = [snapshot(root) for root in roots]
    for flags in [('--dry-run', '--diff'), ()]:
        result = run(sy, *flags, *arguments, env=env)
        stderr = result.stderr.decode(errors='replace')
        phase = 'preview' if flags else 'apply'
        require(result.returncode != 0 and diagnostic in stderr,
                f'{format_name} {route} {phase}: expected early refusal, got\n'
                f'{result.stdout.decode(errors="replace")}{stderr}')
        require([snapshot(root) for root in roots] == before,
                f'{format_name} {route} {phase}: target changed or staging names were retained')
    print(f'{format_name} {route}: preview and apply refused without effects')


def check_volume(sy, env, mount, scratch, local, format_name):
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


def applied(sy, env, *arguments):
    result = run(sy, *arguments, env=env)
    require(result.returncode == 0,
            f'{arguments!r} failed: {result.stdout!r}\n{result.stderr!r}')
    return result


def check_exclusive(sy, env, mount, scratch, local, format_name):
    source = scratch / f'exclusive-{mount.name}'
    source.mkdir()
    destination = mount / 'output'
    destination.mkdir()
    payloads = {
        'fresh': b'fresh bytes',
        'empty': b'',
        'replace': b'NEW and longer',
        'replace-empty': b'',
        'nested/child': b'nested bytes',
    }
    for name, data in payloads.items():
        path = source / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        # Odd seconds exercise the FAT32 clock bucket on the repeat run.
        os.utime(path, ns=(1_700_000_001_120_000_000,) * 2)
    for name in ('replace', 'replace-empty', 'deleted', 'skipped-link'):
        (destination / name).write_bytes(b'OLD')

    common = ('--assume-exclusive-destination', '-a', '--no-perms')
    route = (f'{source}/', f'{destination}/')
    check_refusal(sy, env, format_name, 'mode preservation',
                  ('--assume-exclusive-destination', '-a', *route), [mount],
                  '-a --no-perms')
    push_target = destination / 'push'
    push_route = (source / 'fresh', f'removable-peer:{push_target}')
    check_refusal(sy, env, format_name, 'default SSH PUSH',
                  ('-a', '--no-perms', *push_route), [mount], 'private 0700 staging')
    applied(sy, env, '-n', *common, *push_route)
    require(not push_target.exists(), f'{format_name}: SSH PUSH preview wrote the target')
    applied(sy, env, '--verify=after', *common, *push_route)
    require(push_target.read_bytes() == payloads['fresh'], f'{format_name}: SSH PUSH bytes differ')
    push_target.unlink()
    (source / 'skipped-link').symlink_to('fresh')
    check_refusal(sy, env, format_name, 'unrepresentable symlink',
                  (*common, *route), [mount], '--no-links')
    options = (*common, '--no-links', '--delete', '--max-delete=unlimited', '--backup',
               '--exclude=*~', '--exclude=._*', '--verify=after')
    applied(sy, env, *options, *route)
    for name, expected in payloads.items():
        require((destination / name).read_bytes() == expected, f'{format_name}: {name}')
    for name in ('replace', 'replace-empty', 'deleted'):
        require((destination / f'{name}~').read_bytes() == b'OLD',
                f'{format_name}: lost backup of {name}')
    require(not (destination / 'deleted').exists(), f'{format_name}: stale file survived')
    require((destination / 'skipped-link').read_bytes() == b'OLD',
            f'{format_name}: --no-links did not protect the skipped name')

    repeat = applied(sy, env, '--json', *options, *route)
    events = [json.loads(line) for line in repeat.stdout.splitlines()]
    summary, = (event for event in events if event['type'] == 'summary')
    require(summary['files_updated'] == summary['files_created'] == summary['bytes_transferred'] == 0,
            f'{format_name}: repeated run did not converge: {summary!r}')
    for name, expected in payloads.items():
        require((destination / name).read_bytes() == expected,
                f'{format_name}: {name} changed on repeat')

    # The scan must report the retained artifact to mirror deletion and
    # prune its contents, even when the parent is absent from SOURCE.
    artifact = destination / 'obsolete' / '.sy-stage-123-4' / '._contents'
    artifact.parent.mkdir(parents=True)
    artifact.write_bytes(b'retained')
    preview = applied(sy, env, '--dry-run', '--itemize-changes', *options, *route)
    require(b'*deleting   obsolete' not in preview.stderr,
            f'{format_name}: preview tried to delete a retained stage parent')
    applied(sy, env, *options, *route)
    require(artifact.read_bytes() == b'retained', f'{format_name}: retained stage was removed')

    (source / 'bad:name').write_bytes(b'illegal')
    check_refusal(sy, env, format_name, 'illegal filename',
                  (*options, *route), [mount], 'Windows-illegal filename')

    pull = destination / 'ssh-pull'
    applied(sy, env, *common, f'removable-peer:{source / "fresh"}', pull)
    require(pull.read_bytes() == payloads['fresh'], f'{format_name}: SSH PULL bytes')

    existing = local / 'external-backup-old'
    existing.write_bytes(b'old APFS bytes')
    backup = mount / 'external-backup'
    applied(sy, env, *common, '--backup-dir', backup, source / 'fresh', existing)
    require(existing.read_bytes() == payloads['fresh'], f'{format_name}: APFS replacement')
    require((backup / 'external-backup-old~').read_bytes() == b'old APFS bytes',
            f'{format_name}: external backup bytes')
    print(f'{format_name}: exclusive sync, convergence, backup, deletion and SSH PULL passed')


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
        with volume(scratch, 'APFS', 'SYAPFS') as local:
            for filesystem, label in [('ExFAT', 'SYEXFAT'), ('MS-DOS FAT32', 'SYFAT32')]:
                with volume(scratch, filesystem, label) as mount:
                    check_volume(sy, env, mount, scratch, local, filesystem)
                    check_exclusive(sy, env, mount, scratch, local, filesystem)
    print('Removable-filesystem checks passed; scratch images detached and removed.')


if __name__ == '__main__':
    main()
