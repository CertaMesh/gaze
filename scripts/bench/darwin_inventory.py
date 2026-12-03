"""Static, process-specific Mach-O inventory for fresh captures, never cache reuse."""

import ctypes
from pathlib import Path
import platform
import re


def load_commands(image, command):
    output = command('/usr/bin/otool', '-arch', platform.machine(), '-l', str(image))
    blocks = re.split(r'^Load command [0-9]+$', output, flags=re.M)[1:]
    if not blocks:
        raise ValueError(f'no Mach-O load commands: {image}')
    rpaths, imports = [], []
    for block in blocks:
        kind = re.search(r'^\s*cmd (\S+)$', block, re.M)[1]
        if kind == 'LC_RPATH':
            rpaths.append(re.search(r'^\s*path (.+) \(offset \d+\)$', block, re.M)[1])
        elif 'DYLIB' in kind and kind != 'LC_ID_DYLIB':
            imports.append(re.search(r'^\s*name (.+) \(offset \d+\)$', block, re.M)[1])
        elif kind in ('LC_LOAD_DYLINKER', 'LC_LOADFVMLIB'):
            imports.append(re.search(r'^\s*name (.+) \(offset \d+\)$', block, re.M)[1])
    return rpaths, imports


def inventory(roots, python, producers, *, command, file_digest, os_digest):
    cached = ctypes.CDLL(None)._dyld_shared_cache_contains_path
    cached.argtypes, cached.restype = [ctypes.c_char_p], ctypes.c_bool

    def system(path):
        return cached(bytes(path))

    edges, files = {}, {}
    pending = [(path.resolve(), python.resolve()) for path in roots - set(producers)]
    pending.extend((path.resolve(), path.resolve()) for path in producers)
    while pending:
        image, exe = pending.pop()
        bindings = edges.setdefault(str(exe), {})
        if str(image) in bindings:
            continue
        bindings[str(image)] = targets = {}
        rpaths, imports = load_commands(image, command)

        def expand(name):
            anchor, _, suffix = name.partition('/')
            if anchor in ('@loader_path', '@executable_path'):
                return ({'@loader_path': image, '@executable_path': exe}[anchor].parent / suffix)
            if not Path(name).is_absolute():
                raise ValueError(f'unresolved Mach-O path: {image}: {name}')
            return Path(name)

        for name in imports:
            candidates = ([expand(base) / name[len('@rpath/'):] for base in rpaths]
                          if name.startswith('@rpath/') else [expand(name)])
            matches = {p.resolve() if p.is_file() else p for p in candidates if p.is_file() or system(p)}
            if len(matches) != 1:
                raise ValueError(f'unresolved or ambiguous Mach-O import: {image}: {name} ({len(matches)} matches)')
            target = matches.pop()
            targets[name] = str(target)
            if system(target):
                files[str(target)] = {'apple_os_build': os_digest}
            else:
                if str(target) not in files:
                    files[str(target)] = {'sha256': file_digest(target)}
                pending.append((target, exe))
    return {'mode': 'static-load-commands', 'by_executable': edges, 'files': files}
