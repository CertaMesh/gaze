"""Content identities for local native captures; unresolved inputs disable reuse."""

from __future__ import annotations

import hashlib
import importlib.machinery
import importlib.metadata
import json
import os
import platform
import subprocess
import sys
import sysconfig
from pathlib import Path


SCHEMA_VERSION = 5
ENVIRONMENT_KEYS = frozenset({
    "CARGO_ENCODED_RUSTFLAGS", "CARGO_HOME", "CC", "CFLAGS", "CPPFLAGS", "CXX", "CXXFLAGS",
    "HOME", "LDFLAGS", "MACOSX_DEPLOYMENT_TARGET", "PATH", "RUSTC", "RUSTC_WRAPPER",
    "RUSTFLAGS", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "SDKROOT", "LANG", "LANGUAGE", "TZ", "TZDIR",
    "PYTHONHASHSEED", "PYTHONDONTWRITEBYTECODE", "PYTHONUTF8", "PYTHONIOENCODING",
})
ENVIRONMENT_PREFIXES = (
    "CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_", "DYLD_", "GAZE_", "LC_", "LD_",
    "JEMALLOC_", "MALLOC_", "MIMALLOC_", "MKL_", "OMP_", "ORT_", "RAYON_", "TOKENIZERS_",
    "OPENBLAS_", "GOTO_", "BLIS_", "KMP_", "VECLIB_", "NUMEXPR_", "ARROW_", "PYARROW_", "NUMPY_",
)


def observation_environment(environment: dict[str, str]) -> dict[str, str]:
    """Declared build/runtime inputs, excluding orchestration IDs and output destinations."""
    return {name: value for name, value in sorted(environment.items())
            if name in ENVIRONMENT_KEYS or name.startswith(ENVIRONMENT_PREFIXES)}


def digest(value: object) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"),
                                     allow_nan=False).encode()).hexdigest()


def file_digest(path: Path) -> str:
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(chunk)
    return result.hexdigest()


def tree(path: Path) -> dict[str, str]:
    if path.is_symlink() or not path.is_dir():
        raise ValueError("model tree must be a local directory without symlinks")
    result = {}
    for child in sorted(path.rglob("*")):
        if child.is_symlink():
            raise ValueError("model tree contains a symlink")
        if child.is_file():
            result[child.relative_to(path).as_posix()] = file_digest(child)
    if not result:
        raise ValueError("model tree is empty")
    return result


def _command(*args: str) -> str:
    return subprocess.check_output(args, text=True, stderr=subprocess.PIPE,
                                   env={**os.environ, "LC_ALL": "C"}).strip()


def _machine() -> tuple[str, str, str]:
    system = platform.system()
    if system == "Darwin":
        return (system, _command("/usr/bin/sw_vers"),
                _command("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string", "hw.machine", "hw.ncpu"))
    if system == "Linux":
        return (system, platform.platform(),
                "\n".join(line for line in _command("lscpu").splitlines()
                          if not line.startswith(("CPU MHz:", "CPU(s) scaling MHz:"))))
    raise ValueError("native cache runtime is unsupported")


def machine_identity() -> dict:
    """The OS build and CPU a capture ran on; a gain gate compares only equal machines."""
    system, os_build, hardware = _machine()
    return {"system": system, "os_build_sha256": digest(os_build), "hardware_sha256": digest(hardware)}


def _verify_mapped_file(path: Path, mapped_device: int, mapped_inode: int, process_start_ns: int):
    disk = path.stat()
    if ((disk.st_dev, disk.st_ino) != (mapped_device, mapped_inode)
            or max(disk.st_ctime_ns, disk.st_mtime_ns) >= process_start_ns):
        raise ValueError(f'loaded image differs from disk or changed since process start: {path}')


def _darwin_images() -> tuple[Path, set[Path]]:
    import ctypes
    import struct

    dyld = ctypes.CDLL(None)
    try:
        count = dyld._dyld_image_count
        name = dyld._dyld_get_image_name
        header = dyld._dyld_get_image_header
        info = ctypes.CDLL('/usr/lib/libproc.dylib').proc_pidinfo
    except AttributeError as error:
        raise ValueError('dyld image enumeration unavailable') from error
    count.argtypes, count.restype = [], ctypes.c_uint32
    name.argtypes, name.restype = [ctypes.c_uint32], ctypes.c_char_p
    header.argtypes, header.restype = [ctypes.c_uint32], ctypes.c_void_p
    info.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
    info.restype = ctypes.c_int

    def pidinfo(flavor, address, size):
        buf = ctypes.create_string_buffer(size)
        if info(os.getpid(), flavor, address, buf, size) != size:
            raise ValueError('unverifiable Darwin process or mapping information')
        return buf.raw

    # sys/proc_info.h: PROC_PIDTBSDINFO, proc_bsdinfo ends in start seconds/useconds.
    bsd = struct.Struct('=12I16s32s6IQQ')
    sec, usec = bsd.unpack(pidinfo(3, 0, bsd.size))[-2:]
    start_ns = sec * 1_000_000_000 + usec * 1000
    # PROC_PIDREGIONPATHINFO: proc_regioninfo + vnode_info_path. Its vnode stat
    # identifies the backing object, even if the pathname now names a replacement.
    region = struct.Struct('=4IQ14IQQ')
    size = count()
    paths = []
    for i in range(size):
        value = name(i)
        if not value or not os.path.isabs(value):
            raise ValueError('unverifiable dyld image')
        reported = Path(os.fsdecode(value))
        path = reported.resolve()
        system_image = ('/usr/lib/', '/System/Library/')
        if not (str(reported).startswith(system_image) and str(path).startswith(system_image)
                and '..' not in reported.parts):
            address = header(i)
            if not address:
                raise ValueError('missing loaded image header')
            data = pidinfo(8, address, region.size + 152 + 1024)
            base, length = region.unpack_from(data)[-2:]
            device, _, _, inode = struct.unpack_from('=IHHQ', data, region.size)
            if not base <= address < base + length or not inode:
                raise ValueError(f'no backing vnode for loaded image: {path}')
            _verify_mapped_file(path, device, inode, start_ns)
        paths.append(path)
    if not paths or count() != size or len(set(paths)) != size:
        raise ValueError('unstable or ambiguous dyld image inventory')
    return paths[0], set(paths)


def _darwin_commands(binary: Path):
    """Only read the running architecture. LC_ID_DYLIB names self, not a dependency."""
    import re

    output = _command('/usr/bin/otool', '-arch', platform.machine(), '-l', str(binary))
    blocks = re.split(r'^Load command \d+\s*$', output, flags=re.MULTILINE)[1:]
    if not blocks:
        raise ValueError(f'no Mach-O load commands: {binary}')
    install_name, deps, rpaths = None, [], []
    for block in blocks:
        cmd = re.search(r'^\s*cmd (\S+)$', block, re.MULTILINE)
        if not cmd:
            raise ValueError('unverifiable Mach-O load command')
        kind = cmd[1]
        if kind not in {'LC_ID_DYLIB', 'LC_RPATH', 'LC_LOAD_DYLIB', 'LC_LOAD_WEAK_DYLIB',
                        'LC_REEXPORT_DYLIB', 'LC_LAZY_LOAD_DYLIB', 'LC_LOAD_UPWARD_DYLIB'}:
            continue
        value = re.search(r'^\s*(?:name|path) (.+) \(offset \d+\)$', block, re.MULTILINE)
        if not value:
            raise ValueError(f'unverifiable {kind}: {binary}')
        if kind == 'LC_ID_DYLIB':
            install_name = value[1]
        elif kind == 'LC_RPATH':
            rpaths.append(value[1])
        else:
            # New dylib_use_command layouts also carry per-edge flags. Don't
            # interpret one as an old unconditional dylib_command (nameoff 24).
            if not value[0].endswith('(offset 24)'):
                raise ValueError(f'unverified dylib use flags: {binary}: {value[1]}')
            deps.append((kind, value[1]))
    return install_name, deps, rpaths


def _darwin_libraries(roots: set[Path], os_build: str, *, child_roots=()) -> dict:
    from functools import cache

    commands = cache(_darwin_commands)
    executable, loaded = _darwin_images()
    apple = ('/usr/lib/', '/System/Library/')
    libraries = {}

    def anchor(value, owner):
        head, _, tail = value.partition('/')
        if head in ('@loader_path', '@executable_path'):
            return ((owner if head == '@loader_path' else executable).parent / tail).resolve()
        if Path(value).is_absolute():
            return Path(value).resolve()
        raise ValueError(f'unverifiable Darwin path: {value}')

    @cache
    def install_names():
        return {path: commands(path)[0] for path in loaded if not str(path).startswith(apple)}

    children = {p.resolve() for p in child_roots}
    pending = [(p, p in loaded and p not in children, p not in children)
               for p in sorted({p.resolve() for p in roots})]
    seen = set()
    while pending:
        owner, live, in_python = pending.pop()
        if (owner, live, in_python) in seen:
            continue
        seen.add((owner, live, in_python))
        install_name, deps, rpaths = commands(owner)
        # otool -L included absolute self IDs in previously successful inventories.
        if install_name and Path(install_name).is_absolute():
            deps = [('LC_ID_DYLIB', install_name), *deps]
        for kind, name in deps:
            if kind in ('LC_LOAD_WEAK_DYLIB', 'LC_LAZY_LOAD_DYLIB'):
                raise ValueError(f'unverified optional binding: {owner}: {kind} {name}')
            path = Path(name)
            if not path.is_absolute():
                if not live and not (in_python and name.startswith('@rpath/')):
                    raise ValueError(f'unloaded root has unverifiable edge: {owner}: {name}')
                if name.startswith('@rpath/'):
                    suffix = name.removeprefix('@rpath/')
                    if not suffix or suffix.startswith('/') or '..' in Path(suffix).parts:
                        raise ValueError(f'unverifiable Darwin path: {name}')
                    local = {(anchor(rpath, owner) / suffix).resolve() for rpath in rpaths}
                    if not live:
                        # An unobserved owner supplies no load chain. Require a unique
                        # file at its own runpaths AND an already mapped exact install
                        # name: dyld reuses that image before searching inherited paths.
                        # A disk-only candidate might be rejected at map time, letting
                        # dyld continue to an unknown inherited path. Never guess it.
                        on_disk = {p for p in local if p.is_file()}
                        if not on_disk:
                            raise ValueError(f'missing owner runpath target: {owner}: {name}')
                        if len(on_disk) > 1:
                            raise ValueError(f'ambiguous owner runpath targets: {owner}: {name}')
                        local = on_disk
                    candidates = local & loaded
                    # A matching install name alone cannot establish the owner's binding.
                    # Refuse competing images even outside this owner's local runpaths.
                    possible = {p for p, ident in install_names().items()
                                if ident == name or str(p).endswith('/' + suffix)}
                    if len(possible | candidates) > 1:
                        raise ValueError(f'ambiguous loaded dependency: {owner}: {name}')
                    if not live and not candidates:
                        raise ValueError(f'owner runpath target not mapped: {owner}: {name}')
                    candidates &= {p for p, ident in install_names().items() if ident == name}
                else:
                    candidates = {anchor(name, owner)} & loaded
                if len(candidates) != 1:
                    raise ValueError(f'unresolved loaded dependency: {owner}: {name}')
                path, = candidates
                libraries[f'{owner}: {name}'] = {'loaded_path' if live else 'static_path': str(path)}
            if str(path).startswith(apple) and '..' not in path.parts:
                libraries[str(path)] = {'apple_os_build': digest(os_build)}
            else:
                target = path.resolve()
                if live and target not in loaded:
                    raise ValueError(f'unresolved loaded dependency: {owner}: {name}')
                if not path.is_file():
                    raise ValueError(f'missing dynamic library: {path}')
                if str(path) not in libraries:
                    libraries[str(path)] = {'sha256': file_digest(path)}
                pending.append((target, in_python and target in loaded, in_python))
    if (executable, loaded) != _darwin_images():
        raise ValueError('loaded images changed during runtime inventory')
    return libraries


def native_runtime(binaries: dict[str, Path]) -> dict:
    """Bind the actual loader closure, including OS-shipped shared-cache libraries."""
    native_roots = {Path(sys.executable), *binaries.values()}

    def include_native(path: Path) -> None:
        if (any(str(path).endswith(suffix) for suffix in importlib.machinery.EXTENSION_SUFFIXES)
                or ".so" in path.suffixes or path.suffix == ".dylib"):
            if not path.is_file():
                raise ValueError("missing Python native module")
            native_roots.add(path)

    # Include lazy imports too: a module first loaded during scoring must be pinned.
    for module in tuple(sys.modules.values()):
        filename = getattr(module, "__file__", None)
        if isinstance(filename, str):
            include_native(Path(filename))
    packages = {}
    for distribution in importlib.metadata.distributions():
        if distribution.files is None:
            raise ValueError("installed package has no file inventory")
        for path in distribution.files:
            include_native(Path(distribution.locate_file(path)))
        packages[distribution.metadata["Name"]] = {
            str(path): file_digest(Path(distribution.locate_file(path)))
            for path in distribution.files if Path(distribution.locate_file(path)).is_file()
        }
    standard_library = Path(sysconfig.get_path("stdlib"))
    python_files = {
        path.relative_to(standard_library).as_posix(): file_digest(path)
        for path in standard_library.rglob("*")
        if path.is_file() and not {"site-packages", "dist-packages"}.intersection(path.relative_to(standard_library).parts)
    }
    loaded_roots = set(native_roots)
    for path in standard_library.rglob("*"):
        if path.is_file():
            include_native(path)
    # Stdlib extensions nothing has imported yet. One may still be imported
    # lazily, so its closure is bound, but a dependency the loader cannot find
    # means it can never load (uv's _tkinter without Tcl/Tk): record that
    # instead of refusing the whole inventory.
    unimported = native_roots - loaded_roots
    system, os_build, hardware = _machine()
    root_hashes = {str(path): file_digest(path) for path in sorted(native_roots)}
    libraries = {}
    if system == "Darwin":
        libraries = _darwin_libraries(native_roots, os_build, child_roots=binaries.values())
    else:
        # Sorted, so the walk order (and which side reaches a shared library first) is fixed.
        pending = [(path, path in unimported) for path in sorted(native_roots)]
        seen = set()
        while pending:
            binary, optional = pending.pop()
            if (binary, optional) in seen or (binary, False) in seen:
                continue
            seen.add((binary, optional))
            output = _command("ldd", str(binary))
            if not output:
                raise ValueError("unresolved dynamic library closure")
            # glibc's dynamic loader (and any static object) has no
            # dependencies; its own bytes are bound by the object loading it.
            if output == "statically linked":
                continue
            for line in output.splitlines():
                line = line.strip()
                if line.startswith("linux-vdso"):
                    continue
                if optional and line.endswith("=> not found"):
                    libraries[f"{binary}: {line.split('=>', 1)[0].strip()}"] = {"unresolved": True}
                    continue
                name = (line.split("=>", 1)[-1] if "=>" in line else line).strip().split(" (", 1)[0]
                path = Path(name)
                if not path.is_absolute() or not path.is_file():
                    raise ValueError("unresolved dynamic library")
                libraries[name] = {"sha256": file_digest(path)}
                pending.append((path, optional))
    return {"system": system, "os_build_sha256": digest(os_build),
            "hardware_sha256": digest(hardware), "libraries": libraries,
            "native_roots": root_hashes,
            "python_sha256": root_hashes[str(Path(sys.executable))],
            "python_version": sys.version, "stdlib_sha256": digest(python_files),
            "packages_sha256": digest(packages)}


def snapshot(*, files: dict[str, Path], models: dict[str, Path], environment: dict[str, str],
             runtime: dict) -> dict:
    if "GAZE_BENCH_RANDOM_SESSION" in environment:
        raise ValueError("random sessions cannot be replayed")
    if any(name.startswith(("LD_", "DYLD_", "ORT_")) for name in environment):
        raise ValueError("external runtime overrides are not supported by capture reuse")
    if any(environment.get(name) for name in ("PYTHONPATH", "PYTHONHOME")):
        raise ValueError("external Python import roots are not supported by capture reuse")
    return {"schema_version": SCHEMA_VERSION,
            "files": {role: file_digest(path) for role, path in sorted(files.items())},
            "models": {role: tree(path) for role, path in sorted(models.items())},
            "environment_sha256": digest(observation_environment(environment)),
            "runtime": runtime}
