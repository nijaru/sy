#!/usr/bin/env python3
"""Local clean-slate sy vs rsync benchmark (desktop).

Fixtures: nested = 7 ancestors, 700 dirs x 4 files of 1 KiB;
flat = 2800 files of 1 KiB. Cases edit one byte per file (same
size, fresh mtime), fresh copies into an empty destination, or
unchanged trees. Six interleaved iterations, medians reported;
fixture copies and result verification are outside the timed region.
Pass wide-delete explicitly for the 20,000-name --max-delete precheck.
On Windows, measure sy -t alone (elapsed time, no rsync comparison).
On Windows BENCH_ROOT selects the parent of a temporary fixture.

Env: BENCH_BINARY (default ./target/release/sy),
BENCH_ROOT (default /var/tmp/sy-clean-bench).
"""
import os, shutil, subprocess, sys, time
if os.name != 'nt':
    import resource
from pathlib import Path
from statistics import median

WINDOWS = os.name == 'nt'
if not WINDOWS:
    ROOT = Path(os.environ.get('BENCH_ROOT', '/var/tmp/sy-clean-bench'))
SY = os.environ.get('BENCH_BINARY', './target/release/sy')
RSYNC = 'rsync'

def build_fixture():
    if ROOT.exists():
        shutil.rmtree(ROOT)
    src = ROOT / 'src'
    leaf = src
    for i in range(7):
        leaf = leaf / ('a%d' % i)
    for d in range(700):
        dd = leaf / ('d%03d' % d)
        dd.mkdir(parents=True)
        for f in range(4):
            (dd / ('f%d.txt' % f)).write_bytes(bytes([d % 251]) * 1024)
    flat = ROOT / 'flat-src'
    flat.mkdir(parents=True)
    for i in range(2800):
        (flat / ('f%04d.txt' % i)).write_bytes(bytes([i % 251]) * 1024)
    return src, flat

def copy_tree(src, dst):
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(src, dst)

def edit_tree(root):
    now = time.time() + 2
    for p in root.rglob('*.txt'):
        data = bytearray(p.read_bytes())
        data[0] ^= 0xFF
        p.write_bytes(bytes(data))
        os.utime(p, (now, now))

def timed(argv):
    if not WINDOWS:
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    r = subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    elapsed = (time.perf_counter() - t0) * 1000
    if r.returncode:
        raise RuntimeError((argv, r.stderr.decode(errors='replace')[:400]))
    if WINDOWS:
        return elapsed, None
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = ((after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)) * 1000
    return elapsed, cpu

def verify(src, dst):
    if set(os.listdir(src)) != set(os.listdir(dst)):
        raise RuntimeError(f'name mismatch: {dst}')
    for source in src.iterdir():
        target = dst / source.name
        before, after = source.stat(), target.lstat()
        if before.st_mode != after.st_mode:
            raise RuntimeError(f'type or mode mismatch: {target}')
        if WINDOWS and before.st_mtime_ns != after.st_mtime_ns:
            raise RuntimeError(f'NTFS timestamp mismatch: {target}')
        if source.is_dir():
            verify(source, target)
        elif (source.read_bytes() != target.read_bytes() or
              before.st_mtime_ns // 10**9 != after.st_mtime_ns // 10**9):
            raise RuntimeError(f'content or timestamp mismatch: {target}')

def bench(case, fixture, edit=False, fresh=False, runs=6, delete=False):
    sy_t, sy_c, rs_t, rs_c = [], [], [], []
    for i in range(runs):
        order = ['sy'] if WINDOWS else ['sy', 'rsync']
        if i % 2:
            order.reverse()
        for who in order:
            tag = '%s-%s' % (case, who)
            src = ROOT / ('w-' + tag + '-src')
            dst = ROOT / ('w-' + tag + '-dst')
            copy_tree(fixture, src)
            if fresh:
                if dst.exists():
                    shutil.rmtree(dst)
            else:
                copy_tree(src, dst)
                if edit:
                    edit_tree(src)
            flags = ['-t'] if WINDOWS else ['-a']
            if delete:
                (dst / 'extra').write_bytes(b'extra')
                flags.extend(['--delete', '--max-delete=1'])
            binary = SY if who == 'sy' else RSYNC
            e, c = timed([binary, *flags, str(src) + '/', str(dst)])
            verify(src, dst)
            if who == 'sy':
                sy_t.append(e); sy_c.append(c)
            else:
                rs_t.append(e); rs_c.append(c)
            shutil.rmtree(src); shutil.rmtree(dst)
    if WINDOWS:
        print(f'{case}: sy -t {median(sy_t):.1f}ms median; samples (ms):',
              ', '.join(f'{t:.1f}' for t in sy_t))
    else:
        print(f"{case}: sy {median(sy_t):.1f}ms/{median(sy_c):.0f}cpu rsync {median(rs_t):.1f}ms/{median(rs_c):.0f}cpu")

def main():
    cases = sys.argv[1:] or ['nested-edit', 'flat-edit', 'nested-fresh', 'nested-unchanged']
    if WINDOWS and 'wide-delete' in cases:
        sys.exit('Deletion is not supported on Windows')
    nested_src, flat_src = build_fixture()
    if 'nested-edit' in cases:
        bench('nested-edit', nested_src, edit=True)
    if 'flat-edit' in cases:
        bench('flat-edit', flat_src, edit=True)
    if 'nested-fresh' in cases:
        bench('nested-fresh', nested_src, fresh=True)
    if 'nested-unchanged' in cases:
        bench('nested-unchanged', nested_src)
    if 'wide-delete' in cases:
        wide = ROOT / 'wide'
        wide.mkdir()
        for i in range(20_000):
            (wide / f'f{i:05d}').write_bytes(b'same')
        bench('wide-delete', wide, delete=True)

if __name__ == '__main__':
    if WINDOWS:
        import tempfile
        with tempfile.TemporaryDirectory(dir=os.environ.get('BENCH_ROOT')) as work:
            ROOT = Path(work) / 'trees'
            print(f'Benchmark fixture: {ROOT}')
            main()
    else:
        main()
