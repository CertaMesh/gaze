"""Static, process-specific Mach-O inventory for fresh captures, never cache reuse."""

import ctypes
from functools import cache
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

    @cache
    def commands(image):
        return load_commands(image, command)

    def expand(name, image, exe):
        anchor, _, suffix = name.partition('/')
        if anchor in ('@loader_path', '@executable_path'):
            return ({'@loader_path': image, '@executable_path': exe}[anchor].parent / suffix)
        if not Path(name).is_absolute():
            raise ValueError(f'unresolved Mach-O path: {image}: {name}')
        return Path(name)

    def paths(image, exe):
        return frozenset(expand(name, image, exe).resolve() for name in commands(image)[0])

    python = python.resolve()
    edges, files, seen = {}, {}, set()
    pending = [(path.resolve(), python, paths(python, python)) for path in roots - set(producers)]
    pending.extend((path.resolve(), path.resolve(), frozenset()) for path in producers)
    while pending:
        image, exe, inherited = pending.pop()
        # Order cannot break ties: every chain must have exactly one file per import.
        runpaths = inherited | paths(image, exe)
        context = (exe, image, runpaths)
        if context in seen:
            continue
        seen.add(context)
        targets = edges.setdefault(str(exe), {}).setdefault(str(image), {})
        for name in commands(image)[1]:
            candidates = ([base / name[len('@rpath/'):] for base in runpaths]
                          if name.startswith('@rpath/') else [expand(name, image, exe)])
            matches = {p.resolve() if p.is_file() else p for p in candidates if p.is_file() or system(p)}
            if len(matches) != 1:
                raise ValueError(f'unresolved or ambiguous Mach-O import: {image}: {name} ({len(matches)} matches)')
            target = matches.pop()
            if targets.setdefault(name, str(target)) != str(target):
                raise ValueError(f'conflicting Mach-O load chains: {image}: {name}')
            if system(target):
                files[str(target)] = {'apple_os_build': os_digest}
            else:
                if str(target) not in files:
                    files[str(target)] = {'sha256': file_digest(target)}
                pending.append((target, exe, runpaths))
    return {'mode': 'static-load-commands', 'by_executable': edges, 'files': files}
