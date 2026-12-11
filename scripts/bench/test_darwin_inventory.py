"""A fresh static inventory must never guess an install-name binding."""

from pathlib import Path
import sys

import pytest

from capture_identity import file_digest
from darwin_inventory import inventory


@pytest.mark.skipif(sys.platform != 'darwin', reason='uses the host dyld shared cache')
def test_static_bindings_follow_each_executable_and_refuse_missing_or_ambiguous(tmp_path):
    tmp_path = tmp_path.resolve()
    python = tmp_path / 'python' / 'runner'
    detector = tmp_path / 'detector' / 'runner'
    owner = tmp_path / 'plugin.dylib'
    for path in (python, detector, owner):
        path.parent.mkdir(exist_ok=True)
        path.touch()

    def command(*args):
        image = Path(args[-1])
        commands = [('LC_ID_DYLIB', 'name', '@rpath/lib.dylib')]
        if image == owner:
            commands += [('LC_RPATH', 'path', '@executable_path'), ('LC_RPATH', 'path', '@loader_path'),
                         ('LC_LOAD_WEAK_DYLIB', 'name', '@rpath/lib.dylib')]
        if image == detector:
            commands += [('LC_LOAD_DYLIB', 'name', str(owner))]
        return '\n'.join(f'Load command {i}\n cmd {cmd}\n {key} {value} (offset 24)'
                         for i, (cmd, key, value) in enumerate(commands))

    def read():
        return inventory({python, detector, owner}, python, [detector], command=command,
                         file_digest=file_digest, os_digest='synthetic')

    with pytest.raises(ValueError, match=r'plugin.dylib: @rpath/lib.dylib \(0 matches\)'):
        read()
    for exe in (python, detector):
        (exe.parent / 'lib.dylib').write_bytes(exe.parent.name.encode())
    observed = read()
    assert observed['mode'] == 'static-load-commands'
    for exe in (python, detector):
        assert observed['by_executable'][str(exe)][str(owner)]['@rpath/lib.dylib'] == str(exe.parent / 'lib.dylib')
    (owner.parent / 'lib.dylib').touch()
    with pytest.raises(ValueError, match=r'plugin.dylib: @rpath/lib.dylib \(2 matches\)'):
        read()


@pytest.mark.skipif(sys.platform != 'darwin', reason='uses the host dyld shared cache')
def test_chain_runpaths_are_relative_to_the_declarer_and_checked_on_every_arrival(tmp_path, monkeypatch):
    import darwin_inventory
    root = tmp_path.resolve()
    exe, a, b, plugin = (root / p for p in ('bin/exe', 'a/lib', 'b/lib', 'shared/plugin'))
    first, second, local = (p.parent / 'deps/libX' for p in (a, b, plugin))
    for path in (exe, a, b, plugin, first, second, local):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
    commands = {exe: ([], [str(a)]), a: (['@loader_path/deps'], [str(plugin)]),
                b: (['@loader_path/deps'], [str(plugin)]), plugin: ([], ['@rpath/libX'])}
    monkeypatch.setattr(darwin_inventory, 'load_commands', lambda image, _: commands.get(image, ([], [])))

    def read():
        return inventory({exe}, exe, [], command=None, file_digest=file_digest, os_digest='synthetic')

    assert read()['by_executable'][str(exe)][str(plugin)]['@rpath/libX'] == str(first)
    commands[plugin][0].append('@loader_path/deps')
    with pytest.raises(ValueError, match=r'plugin: @rpath/libX \(2 matches\)'):
        read()
    commands[plugin][0].clear()
    commands[exe][1].append(str(b))
    with pytest.raises(ValueError, match=r'conflicting.*plugin: @rpath/libX'):
        read()
