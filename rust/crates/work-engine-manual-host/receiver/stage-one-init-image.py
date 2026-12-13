#!/usr/bin/env python3
"""Pack the governed receiver offline. No mount, task, profile or approval input."""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

BASE = 'ab34a39f36e40ea2eed7b4e16875b49c2c785155134ed6f85df16a00d9da5fb8'
TOOLS = {
    '/usr/bin/mksquashfs': '41c82ab9270c08f5716b7143f264151d2895d153ce3c224d2d3d9269a75bc3ff',
    '/usr/bin/unsquashfs': '003a7e9d70fbdcd05dfe132101c4b7bbb19a217976777f5393573eff21ddc202',
}
OVERLAY = ('pi-one-init-core.mjs', 'pi-one-init-input.mjs', 'pi-native-tools.mjs')
MOUNTS = ('profile', 'config', 'spool')
PI_VERSION = '1.5.2'
PI_PACKAGES = ('pi-coding-agent', 'pi-agent-core', 'pi-ai')


def sha(p):
    with p.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def run(*args, umask=0o077):
    subprocess.run(args, check=True, umask=umask,
                   env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C'})


def inventory(root):
    rows = []
    for p in sorted(root.rglob('*')):
        rel = p.relative_to(root).as_posix()
        m = p.lstat()
        mode = stat.S_IMODE(m.st_mode)
        if mode & 0o6000 or os.listxattr(p, follow_symlinks=False):
            raise ValueError(f'unsafe image metadata: {rel}')
        if stat.S_ISDIR(m.st_mode):
            rows.append(['directory', rel, oct(mode)])
        elif stat.S_ISREG(m.st_mode):
            rows.append(['file', rel, oct(mode), m.st_size, sha(p)])
        elif stat.S_ISLNK(m.st_mode):
            link = os.readlink(p)
            if Path(link).is_absolute() or not p.resolve(strict=True).is_relative_to(root):
                raise ValueError(f'outside symlink: {rel}')
            rows.append(['symlink', rel, link])
        else:
            raise ValueError(f'special file: {rel}')
    return rows


UNPACK = ('/usr/bin/unsquashfs', '-processors', '2', '-no-progress', '-no-xattrs', '-d')
PACK = ('-noappend', '-no-xattrs', '-all-root', '-all-time', '0', '-mkfs-time', '0',
        '-processors', '2', '-no-progress', '-quiet', '-comp', 'gzip')


def require_packers():
    if os.geteuid() == 0:
        raise ValueError('offline unprivileged packaging only')
    for tool, digest in TOOLS.items():
        if sha(Path(tool)) != digest:
            raise ValueError(f'changed packer: {tool}')


def pack_root(root, output, scratch, stem):
    """Same deterministic pack, independent replay and entire inventory readback."""
    require_packers()
    expected = inventory(root)
    image = output / f'{stem}.squashfs'
    replay = Path(scratch) / 'replay.squashfs'
    if image.exists() or image.is_symlink():
        raise ValueError('image output already exists')
    run('/usr/bin/mksquashfs', root, image, *PACK)
    run('/usr/bin/mksquashfs', root, replay, *PACK)
    pin = sha(image)
    if sha(replay) != pin:
        raise ValueError('non-identical offline pack replay')
    extracted = Path(scratch) / 'readback'
    run(*UNPACK, extracted, image, umask=0o022)
    if inventory(extracted) != expected:
        raise ValueError('readback does not match exact image inputs')
    manifest = output / f'{stem}-startup-inventory.json'
    manifest.write_text(json.dumps(expected, ensure_ascii=True, separators=(',', ':')) + '\n')
    return {'image_sha256': pin, 'image_bytes': image.stat().st_size,
            'inventory_sha256': sha(manifest)}


def stage(base, output):
    require_packers()
    if sha(base) != BASE:
        raise ValueError('not the selected inert Node/Pi 1.5.2 baseline')
    output.mkdir(mode=0o700)
    receiver = Path(__file__).resolve().parent
    source = {name: (receiver / name).read_bytes() for name in OVERLAY}
    with tempfile.TemporaryDirectory(dir=output) as scratch:
        root = Path(scratch) / 'input'
        run(*UNPACK, root, base, umask=0o022)
        if sha(base) != BASE:
            raise ValueError('baseline changed during readback')
        packages = {}
        for name in PI_PACKAGES:
            qualified_name = f'@earendil-works/{name}'
            raw = (root / 'pi' / 'node_modules' / qualified_name / 'package.json').read_bytes()
            manifest = json.loads(raw)
            if manifest['name'] != qualified_name or manifest['version'] != PI_VERSION:
                raise ValueError(f'unexpected Pi package: {qualified_name}')
            packages[qualified_name] = {'version': manifest['version'],
                                        'manifest_sha256': hashlib.sha256(raw).hexdigest()}
        for name, raw in source.items():
            leaf = root / 'receiver' / name
            with leaf.open('xb') as f:
                f.write(raw)
            leaf.chmod(0o644)
        for mount in MOUNTS:
            leaf = root / mount
            leaf.mkdir()
            leaf.chmod(0o755)
        packed = pack_root(root, output, scratch, 'hosted')
    receipt = {'schema': 2, 'baseline_sha256': BASE, **packed, 'pi_packages': packages,
               'receiver_sha256': {name: hashlib.sha256(raw).hexdigest()
                                   for name, raw in source.items()}}
    (output / 'hosted-image.json').write_text(json.dumps(receipt, sort_keys=True) + '\n')
    print(json.dumps(receipt, sort_keys=True), flush=True)


if __name__ == '__main__':
    if len(sys.argv) != 3:
        sys.exit('usage: stage-one-init-image.py EXACT_INERT_BASELINE NEW_OUTPUT_DIRECTORY')
    os.umask(0o077)
    stage(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).absolute())
