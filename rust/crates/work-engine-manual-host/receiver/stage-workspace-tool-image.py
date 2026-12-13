#!/usr/bin/env python3
"""Offline source adapter for the exact A11 workspace-tool root, not a launcher."""
import collections
import gzip
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib

PACKER = runpy.run_path(str(Path(__file__).with_name('stage-one-init-image.py')))
TOOL_INDEX = 'sha256:dda6d32b2c2df1064f056db0db4cff894c833089ccf92862331359c0e6072754'
EXPORT_SHA = '1cd56939d26004180138db136ad77a74c122b5919c0f782925d171c43e58a44e'
EXPORT_BYTES = 308099072
TOOLCHAIN_MANIFEST = '21dff28d8734b92b8412843c48b388a8f143ae681b59157505268e1f2b798fd7'
HISTORICAL_MANIFEST = 'ed85380d9328cbe52df383a135a019f5d095c0c85f43cca93a88c85e392a27ae'
HISTORICAL_MISMATCH = '5b9db11ac5cd57d76320b09482c48e8d2aa9eb2b7e6b5b05e5753746520b2964'
BASELINE_COMMIT = 'a18fc7ff21e39741967a1a5f98a90c2c83e0558e'
BASELINE_TREE = '265559b812969313b7bc84211da6192ea9ea22ab'
BASELINE_LOCK = '72b8d5a2ff0addcbcd8a49ec0f62b44d723d6ddcae631436a7d1f9f2c7640ff8'
BASELINE_OFFLINE_GRAPH = '20c34069e693a9908d7caf592cb34981a87816f351890cd25e323ab8c28688eb'
READELF = Path('/usr/bin/readelf')
READELF_SHA = 'a13c29afdce2ec844558d8d18777fca6f1044f81b386bd5694d699c2a78f44cb'
LAYER_BYTES = 2 * 1024**3


def need(test, message):
    if not test:
        raise ValueError(message)


def parse(raw):
    def one(values):
        out = dict(values)
        need(len(out) == len(values), 'duplicate JSON member')
        return out
    return json.loads(raw, object_pairs_hook=one)


def image_layers(image, scratch):
    """Authenticate platform manifest, config and compressed/uncompressed layers."""
    need(image.stat().st_size == EXPORT_BYTES and PACKER['sha'](image) == EXPORT_SHA,
         'not the single authorized local export')
    with tarfile.open(image, 'r:') as archive:
        members = archive.getmembers()
        entries = {entry.name: entry for entry in members}
        need(len(members) == len(entries) <= 64, 'invalid outer archive inventory')

        def descriptor(d, media_type):
            need(d.get('mediaType') == media_type and not ({'urls', 'data'} & d.keys()),
                 'unexpected OCI descriptor')
            digest = d.get('digest', '')
            need(re.fullmatch(r'sha256:[0-9a-f]{64}', digest), 'bad descriptor digest')
            name = 'blobs/sha256/' + digest[7:]
            entry = entries.get(name)
            need(entry and entry.isreg() and d.get('size') == entry.size and entry.size > 0,
                 'OCI blob is not present at its exact size')
            return entry, digest

        def json_blob(d, media_type):
            entry, digest = descriptor(d, media_type)
            need(entry.size <= 128 * 1024, 'OCI metadata exceeds bound')
            with archive.extractfile(entry) as stream:
                raw = stream.read()
            need('sha256:' + hashlib.sha256(raw).hexdigest() == digest, 'OCI metadata SHA mismatch')
            return parse(raw)

        index_kind = 'application/vnd.oci.image.index.v1+json'
        manifest_kind = 'application/vnd.oci.image.manifest.v1+json'
        entry = entries.get('index.json')
        need(entry and entry.isreg() and entry.size <= 16 * 1024, 'missing archive index')
        with archive.extractfile(entry) as f:
            export_index = parse(f.read())
        roots = export_index['manifests']
        need(export_index['schemaVersion'] == 2 and len(roots) == 1
             and roots[0]['digest'] == TOOL_INDEX, 'wrong local image target')
        index = json_blob(roots[0], index_kind)
        candidates = [m for m in index['manifests'] if m.get('platform') ==
                      {'os': 'linux', 'architecture': 'amd64'}]
        # The other descriptor in the original index is an attestation, not a root layer.
        need(index['schemaVersion'] == 2 and len(candidates) == 1, 'ambiguous Linux/amd64 target')
        chosen = candidates[0]
        manifest = json_blob(chosen, manifest_kind)
        config = json_blob(manifest['config'], 'application/vnd.oci.image.config.v1+json')
        need(manifest['schemaVersion'] == 2 and config['os'] == 'linux'
             and config['architecture'] == 'amd64' and config['rootfs']['type'] == 'layers',
             'wrong selected rootfs platform')
        diff_ids = config['rootfs']['diff_ids']
        need(len(manifest['layers']) == len(diff_ids) == 6, 'unexpected layer count')
        paths = []
        total = 0
        for slot, (layer, diff) in enumerate(zip(manifest['layers'], diff_ids, strict=True)):
            entry, digest = descriptor(layer, 'application/vnd.oci.image.layer.v1.tar+gzip')
            with archive.extractfile(entry) as source:
                need('sha256:' + hashlib.file_digest(source, 'sha256').hexdigest() == digest,
                     f'compressed layer {slot} SHA mismatch')
                source.seek(0)
                path = scratch / f'layer-{slot}.tar'
                with gzip.GzipFile(fileobj=source) as raw, path.open('xb') as out:
                    h = hashlib.sha256()
                    size = 0
                    while chunk := raw.read(1024**2):
                        size += len(chunk)
                        total += len(chunk)
                        need(size <= LAYER_BYTES and total <= 3 * 1024**3, 'layer byte bound')
                        h.update(chunk)
                        out.write(chunk)
                need('sha256:' + h.hexdigest() == diff, f'uncompressed layer {slot} SHA mismatch')
            paths.append(path)
    return paths, {'tool_index': TOOL_INDEX, 'tool_manifest': chosen['digest'],
                   'tool_config': manifest['config']['digest'], 'ordered_diff_ids': diff_ids,
                   'export_sha256': EXPORT_SHA, 'uncompressed_layer_bytes': total}


# Projection of the authenticated distro. No image runtime defaults are used.
# Do not import its mutable homes, root/profile, apt state, or /dev and /proc.
BASE_PATHS = ('bin', 'sbin', 'lib', 'lib64', 'usr/bin', 'usr/sbin', 'usr/lib',
              'usr/lib64', 'usr/libexec', 'usr/include', 'usr/local', 'usr/share/git-core',
              'usr/share/locale', 'usr/share/terminfo', 'usr/share/misc', 'usr/share/pkgconfig',
              'etc/alternatives', 'etc/passwd', 'etc/group', 'etc/nsswitch.conf')
MOUNTS = ('proc', 'dev', 'tmp', 'scratch', 'workspace')
CRATES_INDEX = 'index.crates.io-1949cf8c6b5b557f'
REGISTRY = 'cargo-home/registry'
CACHED_SRC = REGISTRY + '/src'


def path_name(raw):
    name = raw.removeprefix('./')
    p = PurePosixPath(name)
    need(bool(p.parts) and p.as_posix() == name and not p.is_absolute()
         and '..' not in p.parts and len(p.parts) < 64
         and not any(ord(c) < 32 for c in name), f'noncanonical archive path {raw!r}')
    return name


def projected(name):
    return any(name == p or name.startswith(p + '/') for p in BASE_PATHS)


def parents(root, rel):
    node = root
    for part in PurePosixPath(rel).parts[:-1]:
        node /= part
        if not node.exists() and not node.is_symlink():
            node.mkdir(mode=0o700)
            node.chmod(0o755)
        need(not node.is_symlink() and node.is_dir(), f'archive parent is not a directory: {rel}')


def leaf_mode(mode):
    return 0o755 if mode & 0o111 else 0o644


def project_base(layers, root):
    for path in layers:
        written = set()
        with tarfile.open(path, 'r:') as layer:
            for index, entry in enumerate(layer):
                need(index < 50_000, 'too many layer entries')
                rel = path_name(entry.name)
                need(not any(part.startswith('.wh.') for part in PurePosixPath(rel).parts),
                     'no whiteout is part of the exact source layers')
                if not projected(rel):
                    continue
                need(rel not in written, f'duplicate layer path: {rel}')
                written.add(rel)
                parents(root, rel)
                leaf = root / rel
                if entry.isdir():
                    leaf.mkdir(mode=0o700, exist_ok=True)
                    need(not leaf.is_symlink() and leaf.is_dir(), f'non-directory overlay: {rel}')
                    leaf.chmod(0o755)
                    continue
                if leaf.is_symlink() or leaf.is_file():
                    leaf.unlink()
                need(not leaf.exists(), f'unsupported directory replacement: {rel}')
                if entry.issym():
                    target = entry.linkname
                    need(bool(target) and not any(ord(c) < 32 for c in target), f'bad link: {rel}')
                    # Rebase image-absolute links into the same relative root; never resolve in Host /.
                    image_dir = '/' + posixpath.dirname(rel)
                    to = posixpath.normpath(posixpath.join(image_dir, target)).lstrip('/')
                    need(bool(to), f'root alias: {rel}')
                    leaf.symlink_to(posixpath.relpath('/' + to, image_dir))
                elif entry.islnk():
                    other = path_name(entry.linkname)
                    need(projected(other), f'hardlink points beyond projection: {rel}')
                    parents(root, other)
                    source = root / other
                    need(not source.is_symlink() and source.is_file(), f'bad hardlink source: {rel}')
                    shutil.copyfile(source, leaf, follow_symlinks=False)
                    leaf.chmod(stat.S_IMODE(source.stat().st_mode))
                elif entry.isreg():
                    with layer.extractfile(entry) as source, leaf.open('xb') as sink:
                        shutil.copyfileobj(source, sink, length=1024**2)
                    need(leaf.stat().st_size == entry.size, f'incomplete projected layer file: {rel}')
                    leaf.chmod(leaf_mode(entry.mode))
                else:
                    raise ValueError(f'unsupported archive entry {rel}')
    # These are distribution adjunct links whose targets are outside the projection.
    # Missing required targets are separately fatal in the closed executable check.
    removed = []
    for link in sorted(root.rglob('*')):
        if not link.is_symlink():
            continue
        try:
            resolved = link.resolve(strict=True)
        except FileNotFoundError:
            removed.append([link.relative_to(root).as_posix(), os.readlink(link)])
            link.unlink()
        else:
            need(resolved.is_relative_to(root), f'distro link leaves root: {link}')
    return removed


def project_toolchain(staging, root):
    raw = (staging / 'toolchain-manifest.json').read_bytes()
    need(len(raw) <= 24 * 1024**2 and hashlib.sha256(raw).hexdigest() == TOOLCHAIN_MANIFEST,
         'wrong private toolchain baseline pin')
    expected = parse(raw)
    seen = {}
    omitted = 0
    source = staging / 'toolchain'
    target = root / 'toolchain'
    target.mkdir(mode=0o700)
    target.chmod(0o755)
    for path in sorted(source.rglob('*')):
        rel = path.relative_to(source).as_posix()
        leaf = target / rel
        meta = path.lstat()
        retained_sources = rel == CACHED_SRC or rel.startswith(CACHED_SRC + '/')
        if stat.S_ISDIR(meta.st_mode):
            if retained_sources:
                continue
            leaf.mkdir(mode=0o700)
            leaf.chmod(0o755)
            continue
        need(stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1 and rel in expected,
             f'non-independent/extra toolchain entry: {rel}')
        h = hashlib.sha256()
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW), 'rb') as src:
            need(os.path.samestat(meta, os.fstat(src.fileno())), f'switched toolchain entry: {rel}')
            if retained_sources:
                # Verify and preserve the retained baseline, but do not project
                # mutable-history build outputs into the immutable tool root.
                h = hashlib.file_digest(src, 'sha256')
                omitted += 1
            else:
                with leaf.open('xb') as dst:
                    while data := src.read(1024**2):
                        h.update(data)
                        dst.write(data)
                    need(os.fstat(dst.fileno()).st_nlink == 1, f'linked package path: {rel}')
                leaf.chmod(leaf_mode(meta.st_mode))
        row = {'kind': 'file', 'sha256': h.hexdigest()}
        need(row == expected[rel], f'changed toolchain entry: {rel}')
        seen[rel] = row
    need(seen == expected, 'private toolchain inventory not complete')
    return omitted


# Static preflight for the fixed entry and selected build utilities. No loader,
# emulator, chroot, ELF from the input, or container is executed. These are the
# default amd64 loader paths of the archived distro; no host library fallback.
LOADER = '/lib64/ld-linux-x86-64.so.2'
LIB_DIRS = ('/lib/x86_64-linux-gnu', '/usr/lib/x86_64-linux-gnu', '/lib64', '/lib', '/usr/lib')
GCC_EXEC = '/usr/libexec/gcc/x86_64-linux-gnu/13/'
GCC_LINK = '/usr/lib/gcc/x86_64-linux-gnu/13/'
MULTIARCH = '/usr/lib/x86_64-linux-gnu/'
EXECUTABLES = (
    '/bin/sh', '/usr/bin/bash', '/usr/bin/git', '/usr/bin/cc', '/usr/bin/c++',
    '/usr/bin/as', '/usr/bin/ld', '/usr/bin/pkg-config', '/usr/bin/ls',
    '/usr/bin/cat', '/usr/bin/grep', '/usr/bin/find', '/usr/bin/sed',
    *('/usr/lib/git-core/git-remote-' + name for name in ('http', 'https')),
    *(GCC_EXEC + name for name in ('cc1', 'cc1plus', 'collect2', 'lto-wrapper', 'lto1')),
    *('/toolchain/bin/' + name for name in ('cargo', 'rustc', 'rustdoc', 'rustfmt', 'clippy-driver')),
)
LINK_INPUTS = (
    *(GCC_LINK + name for name in ('crtbeginS.o', 'crtendS.o', 'libgcc.a', 'liblto_plugin.so')),
    *(MULTIARCH + name for name in ('Scrt1.o', 'crti.o', 'crtn.o', 'libc.so', 'libc_nonshared.a')),
    '/usr/include/stdio.h', '/usr/include/stdc-predef.h',
)


def require_file(root, name):
    p = (root / name.removeprefix('/')).resolve(strict=True)
    need(p.is_relative_to(root) and p.is_file(), f'not a root file: {name}')
    return p


def executable_closure(root):
    need(PACKER['sha'](READELF) == READELF_SHA, 'changed offline ELF parser')
    parsed = {}

    def elf(path):
        if path not in parsed:
            need(len(parsed) < 512, 'selected ELF closure exceeds bound')
            raw = subprocess.run((READELF, '-W', '-h', '-l', '-d', '-V', path), check=True,
                                 capture_output=True, text=True, timeout=5,
                                 env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C'}).stdout
            need(re.search(r'^\s*Machine:\s+Advanced Micro Devices X86-64$', raw, re.M)
                 and re.search(r'^\s*Class:\s+ELF64$', raw, re.M)
                 and not re.search(r'\((?:FILTER|AUXILIARY|AUDIT|DEPAUDIT)\)', raw),
                 f'wrong or extensible ELF ABI: {path.relative_to(root)}')
            interp = re.search(r'\[Requesting program interpreter: (.*?)\]', raw)
            needed = re.findall(r'\(NEEDED\)\s+Shared library: \[(.*?)\]', raw)
            routes = re.findall(r'\((?:RPATH|RUNPATH)\)\s+Library (?:rpath|runpath): \[(.*?)\]', raw)
            need(len(routes) <= 1, f'ambiguous library lookup: {path.relative_to(root)}')
            versions = {}
            defined = set()
            section = None
            library = None
            for line in raw.splitlines():
                if line.startswith('Version '):
                    section = line.split()[1]
                if section == 'definition':
                    if name := re.search(r'\bRev:.*\bName: (\S+)', line):
                        defined.add(name[1])
                elif section == 'needs':
                    if slot := re.search(r'\bFile: (\S+)', line):
                        library = slot[1]
                    if name := re.search(r'\bName: (\S+)', line):
                        need(library, 'version without a dependency')
                        versions.setdefault(library, set()).add(name[1])
            need(versions.keys() <= set(needed), f'versions reference undeclared object: {path}')
            parsed[path] = (interp[1] if interp else None, needed, routes, versions, defined)
        return parsed[path]

    visited = set()
    edges = set()

    def visit(path, executable=False):
        interp, needed, routes, versions, _ = elf(path)
        if executable:
            need(path.stat().st_mode & 0o111 and interp == LOADER,
                 f'wrong executable or interpreter: {path.relative_to(root)}')
        if path in visited:
            return
        visited.add(path)
        if interp:
            need(interp == LOADER, 'interpreter crosses the exact root ABI')
            visit(require_file(root, interp))
        origin = '/' + path.parent.relative_to(root).as_posix()
        dirs = []
        for token in routes[0].split(':') if routes else ():
            expanded = token.replace('${ORIGIN}', origin).replace('$ORIGIN', origin)
            need(expanded.startswith('/') and '$' not in expanded, f'unbound library lookup: {token}')
            dirs.append(posixpath.normpath(expanded))
        for name in needed:
            need(re.fullmatch(r'[A-Za-z0-9_+.-]+', name) and name not in ('.', '..'),
                 f'non-local ELF dependency name: {name}')
            dep = next((d + '/' + name for d in (*dirs, *LIB_DIRS)
                        if (root / d.lstrip('/') / name).is_file()), None)
            need(dep, f'missing dependency {name} for {path.relative_to(root)}')
            obj = require_file(root, dep)
            have = elf(obj)[4]
            need(versions.get(name, set()) <= have,
                 f'{dep} lacks {sorted(versions.get(name, set()) - have)} for {path.relative_to(root)}')
            edges.add((path.relative_to(root).as_posix(), name, obj.relative_to(root).as_posix()))
            visit(obj)

    for path in EXECUTABLES:
        visit(require_file(root, path), executable=True)
    for path in LINK_INPUTS:
        require_file(root, path)
    visit(require_file(root, GCC_LINK + 'liblto_plugin.so'))
    need((root / 'usr/share/git-core/templates').is_dir(), 'missing git templates')
    return {'executables': list(EXECUTABLES), 'link_inputs': list(LINK_INPUTS),
            'elf_files': len(visited), 'dependency_edges': sorted(edges),
            'readelf_sha256': READELF_SHA}


def expand_locked_archives(root, lock):
    raw = lock.read_bytes()
    need(hashlib.sha256(raw).hexdigest() == BASELINE_LOCK, 'wrong Work Engine baseline Cargo.lock')
    registry = root / 'toolchain' / REGISTRY
    cache = registry / 'cache' / CRATES_INDEX
    expanded = registry / 'src' / CRATES_INDEX
    parents(registry, 'src/' + CRATES_INDEX + '/leaf')
    count = files = size = 0
    for package in tomllib.loads(raw.decode())['package']:
        if 'source' not in package:
            continue
        need(package['source'] == 'registry+https://github.com/rust-lang/crates.io-index',
             'unselected Cargo source')
        stem = f'{package["name"]}-{package["version"]}'
        archive = cache / (stem + '.crate')
        need(PACKER['sha'](archive) == package['checksum'], f'locked checksum mismatch: {stem}')
        leaf = expanded / stem
        leaf.mkdir(mode=0o700)
        leaf.chmod(0o755)
        seen = set()
        with tarfile.open(archive, 'r:gz') as crate:
            for item in crate:
                name = path_name(item.name)
                need(name not in seen and (name == stem or name.startswith(stem + '/')),
                     f'crossed or duplicate crate member: {name}')
                seen.add(name)
                parents(expanded, name)
                p = expanded / name
                if item.isdir():
                    p.mkdir(mode=0o700, exist_ok=True)
                    p.chmod(0o755)
                    continue
                need(item.isreg(), f'nonregular crate member: {name}')
                files += 1
                size += item.size
                need(files <= 120_000 and size <= 3 * 1024**3, 'crate expansion exceeds bound')
                with crate.extractfile(item) as src, p.open('xb') as dst:
                    shutil.copyfileobj(src, dst, length=1024**2)
                need(p.stat().st_size == item.size, f'incomplete crate member: {name}')
                p.chmod(leaf_mode(item.mode))
        # Cargo 1.92's completion marker, installed only after the entire
        # lock-checksummed archive has been expanded into this new directory.
        with (leaf / '.cargo-ok').open('xb') as f:
            f.write(b'{"v":1}')
        (leaf / '.cargo-ok').chmod(0o644)
        count += 1
    need(count == 382, 'unexpected locked registry archive count')
    return {'archives': count, 'expanded_files': files, 'expanded_bytes': size}


def resolve_locked_offline(root, lock, disposable):
    tool = root / 'toolchain'
    cargo_home = tool / 'cargo-home'
    modes = [(path, stat.S_IMODE(path.stat().st_mode))
             for path in [cargo_home, *cargo_home.rglob('*')]]
    home = disposable / 'metadata-home'
    home.mkdir(mode=0o700)
    try:
        for path, mode in modes:
            path.chmod(mode & ~0o222)
        result = subprocess.run(
            (tool / 'bin/cargo', 'metadata', '--locked', '--offline', '--format-version=1',
             '--filter-platform', 'x86_64-unknown-linux-gnu', '--manifest-path', lock.with_suffix('.toml')),
            cwd=lock.parent, check=True, timeout=60, stdout=subprocess.PIPE,
            env={'PATH': f'{tool}/bin:/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': str(home),
                 'TMPDIR': str(home), 'CARGO_HOME': str(cargo_home), 'CARGO_NET_OFFLINE': 'true',
                 'RUSTC': str(tool / 'bin/rustc')})
    finally:
        for path, mode in modes:
            path.chmod(mode)
    need(PACKER['sha'](lock) == BASELINE_LOCK, 'locked verification changed the source Cargo.lock')
    graph = parse(result.stdout)
    need(len(graph['resolve']['nodes']) == 390 and len(graph['workspace_members']) == 56,
         'resolved different Work Engine dependency shape')
    joined = json.dumps({'resolve': graph['resolve'], 'workspace_members': graph['workspace_members']},
                        sort_keys=True, separators=(',', ':')).replace(str(lock.parent), '<baseline-rust>')
    digest = hashlib.sha256(joined.encode()).hexdigest()
    need(digest == BASELINE_OFFLINE_GRAPH, 'dependency graph differs from clean locked offline extraction')
    return {'packages': 390, 'workspace_members': 56, 'resolved_graph_sha256': digest}


def stage(image, staging, lock, output):
    PACKER['require_packers']()
    need(not output.exists() and not output.is_symlink(), 'output already exists')
    for name, pin in (('historical-toolchain-manifest.json', HISTORICAL_MANIFEST),
                      ('historical-mismatch.jsonl', HISTORICAL_MISMATCH)):
        need(PACKER['sha'](staging / name) == pin, f'missing retained historical evidence: {name}')
    with tempfile.TemporaryDirectory(dir=output.parent, prefix='.workspace-tool-') as temp:
        scratch = Path(temp)
        root = scratch / 'root'
        root.mkdir(mode=0o700)
        root.chmod(0o755)
        layers, source = image_layers(image, scratch)
        removed = project_base(layers, root)
        for layer in layers:
            layer.unlink()
        print('authenticated distro projected', flush=True)
        omitted_sources = project_toolchain(staging, root)
        crates = expand_locked_archives(root, lock)
        resolution = resolve_locked_offline(root, lock, scratch)
        entry = Path(__file__).with_name('workspace-tool-entry.sh').read_bytes()
        with (root / 'workspace-tool-entry.sh').open('xb') as f:
            f.write(entry)
        (root / 'workspace-tool-entry.sh').chmod(0o644)
        for name in MOUNTS:
            mount = root / name
            mount.mkdir(mode=0o700)
            mount.chmod(0o755)
        elf = executable_closure(root)
        print(f'projected independent toolchain, {crates["archives"]} locked archives, '
              f'{elf["elf_files"]} ELF files', flush=True)
        package = scratch / 'package'
        package.mkdir(mode=0o700)
        packed = PACKER['pack_root'](root, package, scratch, 'workspace-tool')
        receipt = {'schema': 1, **source, **packed, 'entry_sha256': hashlib.sha256(entry).hexdigest(),
                   'mount_points': list(MOUNTS), 'omitted_unresolved_distribution_links': removed,
                   'toolchain_manifest_sha256': TOOLCHAIN_MANIFEST,
                   'historical_manifest_sha256': HISTORICAL_MANIFEST,
                   'historical_mismatch_sha256': HISTORICAL_MISMATCH,
                   'work_engine_baseline_commit': BASELINE_COMMIT,
                   'work_engine_baseline_tree': BASELINE_TREE,
                   'work_engine_baseline_lock_sha256': BASELINE_LOCK,
                   'retained_expanded_source_files_not_projected': omitted_sources,
                   'locked_registry_projection': crates, 'locked_offline_resolution': resolution,
                   'elf_preflight': elf}
        receipt_path = package / 'workspace-tool-image.json'
        receipt_path.write_text(json.dumps(receipt, sort_keys=True) + '\n')
        receipt_sha = PACKER['sha'](receipt_path)
        for leaf in package.iterdir():
            leaf.chmod(0o400)
        # Publish with the receipt last, only after the complete readback.
        output.mkdir(mode=0o700)
        for name in ('workspace-tool.squashfs', 'workspace-tool-startup-inventory.json',
                     'workspace-tool-image.json'):
            (package / name).rename(output / name)
    print(json.dumps({'output': str(output), **packed, 'provenance_sha256': receipt_sha},
                     sort_keys=True), flush=True)


def inspect(image, parent):
    with tempfile.TemporaryDirectory(dir=parent, prefix='.layer-auth-') as scratch:
        paths, proof = image_layers(image, Path(scratch))
        print(json.dumps(proof, sort_keys=True), flush=True)
        for path in paths:
            types = collections.Counter()
            prefixes = collections.Counter()
            white = []
            special = []
            core = []
            with tarfile.open(path, 'r:') as layer:
                for entry in layer:
                    name = entry.name.removeprefix('./')
                    types[entry.type.decode('ascii')] += 1
                    prefixes[name.split('/')[0]] += 1
                    if '.wh.' in name:
                        white.append(name)
                    if not (entry.isreg() or entry.isdir() or entry.issym() or entry.islnk()):
                        special.append(name)
                    if name in ('bin', 'lib', 'lib64', 'sbin', 'usr/bin/bash', 'usr/bin/dash',
                                'usr/bin/git', 'usr/bin/cc', 'usr/bin/gcc', 'usr/bin/python3', 'usr/bin/ld'):
                        core.append([name, entry.linkname, oct(entry.mode)])
            print(json.dumps({'layer': path.name, 'types': types, 'prefixes': prefixes,
                              'whiteout_sample': white[:10], 'whiteout_count': len(white),
                              'special_sample': special[:10], 'core': core}, sort_keys=True), flush=True)


if __name__ == '__main__':
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == 'inspect':
        image = Path(sys.argv[2]).resolve(strict=True)
        inspect(image, image.parent)
    elif len(sys.argv) == 6 and sys.argv[1] == 'stage':
        stage(*(Path(arg).resolve(strict=True) for arg in sys.argv[2:5]), Path(sys.argv[5]).absolute())
    else:
        sys.exit('usage: stage-workspace-tool-image.py {inspect EXACT_SAVED_IMAGE | '
                 'stage EXACT_SAVED_IMAGE PRIVATE_TOOLCHAIN_INPUT BASELINE_CARGO_LOCK NEW_OUTPUT}')
