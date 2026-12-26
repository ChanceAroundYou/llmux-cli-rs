"""Local debug cache only. Without --apply, list candidates (Cargo may build)."""
import argparse
import fcntl
import json
import re
import shutil
import subprocess
from pathlib import Path

GIB = 1 << 30
ARTIFACT = re.compile(r'[A-Za-z0-9_]+-[0-9a-f]{16}(?:\.(?:rlib|rmeta|so))?')


def policy(size, free):
    return size > 8 * GIB or free < 10 * GIB, size > 12 * GIB or free < 10 * GIB


def idle():
    return subprocess.run(['pgrep', '-x', 'cargo|rustc'], stdout=subprocess.DEVNULL).returncode == 1


def tracked(root):
    return bool(subprocess.check_output(['git', 'ls-files', '--', 'target/debug'], cwd=root))


def parse(output, deps):
    keep = set()
    finished = False
    for line in output.splitlines():
        msg = json.loads(line)
        if finished:
            raise ValueError('unexpected trailing Cargo output')
        if msg['reason'] == 'build-finished':
            finished = msg['success'] is True
        elif msg['reason'] == 'compiler-artifact':
            for name in msg['filenames'] + [msg['executable']]:
                if name and Path(name).parent == deps:
                    keep.add(Path(name).name)
    if not finished or not keep:
        raise ValueError('incomplete Cargo manifest')
    return keep


def manifest(root):
    keep = set()
    cargo = Path.home() / '.cargo/bin/cargo'
    for command in (['test', '--no-run'], ['build']):
        output = subprocess.check_output([cargo, *command, '--frozen', '--workspace', '-j', '2',
                                          '--target-dir', root / 'target', '--message-format=json'], cwd=root)
        keep.update(parse(output, root / 'target/debug/deps'))
    return keep


def validate(debug):
    for p in (debug.parent, debug, debug / 'deps', debug / 'incremental', debug / '.cargo-lock'):
        if p.is_symlink() or p.resolve() != p or p.is_mount():
            raise ValueError(f'non-local cache path: {p}')


def prune(debug, keep, apply, incremental):
    deps = debug / 'deps'
    # Preserve all siblings of a live hash (.rmeta may be implicit in Cargo output).
    live = {Path(name).stem.removeprefix('lib') for name in keep}
    stale = []
    for p in deps.iterdir():
        if not ARTIFACT.fullmatch(p.name) or p.stem.removeprefix('lib') in live:
            continue
        if not p.is_symlink() and p.is_file() and p.stat().st_nlink == 1:
            stale.append(p)
    size = sum(p.stat().st_blocks * 512 for p in stale)
    inc = debug / 'incremental'
    clear = incremental and inc.is_dir()
    print(f'apply={apply} stale={len(stale)} ({size/GIB:.2f} GiB) incremental={clear}', flush=True)
    if apply:
        for p in stale:
            p.unlink()
        if clear:
            shutil.rmtree(inc)


def collect(root, apply, incremental):
    debug = root / 'target/debug'
    validate(debug)
    if not idle() or tracked(root):
        print('skip: compiler active or tracked cache')
        return
    keep = manifest(root)
    validate(debug)
    with (debug / '.cargo-lock').open('r+') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print('skip: Cargo lock held')
            return
        if idle() and not tracked(root):
            prune(debug, keep, apply, incremental)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--apply', action='store_true')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    target = root / 'target'
    if not (target / 'debug/deps').is_dir():
        return
    validate(target / 'debug')
    size = int(subprocess.check_output(['du', '-sx', '-B1', target]).split()[0])
    free = shutil.disk_usage(target).free
    needed, incremental = policy(size, free)
    print(f'target={size/GIB:.2f} GiB free={free/GIB:.2f} GiB', flush=True)
    if needed:
        collect(root, args.apply, incremental)


if __name__ == '__main__':
    main()
