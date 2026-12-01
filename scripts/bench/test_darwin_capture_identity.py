"""Model-free checks for the Darwin native capture closure."""

from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import capture_identity as identity


def required(name):
    return ('LC_LOAD_DYLIB', name)


class DarwinCaptureIdentityTests(unittest.TestCase):
    def test_replaced_file_cannot_identify_a_prior_mapping(self):
        with tempfile.TemporaryDirectory() as tmp:
            image = Path(tmp) / 'library'
            image.write_bytes(b'first')
            original = image.stat()
            start = max(original.st_ctime_ns, original.st_mtime_ns) + 1
            identity._verify_mapped_file(image, original.st_dev, original.st_ino, start)
            replacement = image.with_suffix('.new')
            replacement.write_bytes(b'other')
            replacement.replace(image)
            # Even when both timestamps qualify, the old vnode does not.
            changed = image.stat()
            with self.assertRaisesRegex(ValueError, 'differs from disk'):
                identity._verify_mapped_file(image, original.st_dev, original.st_ino,
                                             max(changed.st_ctime_ns, changed.st_mtime_ns) + 1)
            with self.assertRaisesRegex(ValueError, 'changed since process start'):
                identity._verify_mapped_file(image, changed.st_dev, changed.st_ino, changed.st_ctime_ns)

    def test_independently_loaded_target_does_not_prove_optional_binding(self):
        owner, target = Path('/owner'), Path('/independent')
        for kind in ('LC_LOAD_WEAK_DYLIB', 'LC_LAZY_LOAD_DYLIB'):
            output = f'{owner}:\nLoad command 0\n cmd {kind}\n cmdsize 40\n name {target} (offset 24)'
            with self.subTest(kind=kind), patch.object(identity, '_command', return_value=output), \
                    patch.object(identity, '_darwin_images', return_value=(owner, {owner, target})), \
                    self.assertRaisesRegex(ValueError, f'unverified optional binding: .*{kind}'):
                identity._darwin_libraries({owner}, 'build')

    def test_unloaded_detector_with_absolute_edges_keeps_legacy_inventory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            detector, library = root / 'detector', root / 'external.dylib'
            system = '/usr/lib/libSystem.B.dylib'
            library.write_bytes(b'fixture')
            commands = {detector: (None, [required(str(library))], []),
                        library: (str(library), [required(system)], [])}
            with patch.object(identity, '_darwin_images', return_value=(root / 'python', {library})), \
                    patch.object(identity, '_darwin_commands', side_effect=commands.__getitem__):
                self.assertEqual(identity._darwin_libraries({detector}, 'build', child_roots={detector}), {
                    str(library): {'sha256': identity.file_digest(library)},
                    system: {'apple_os_build': identity.digest('build')}})
                # A child process cannot borrow the parent's live library binding.
                commands[library] = (None, [required('@loader_path/external.dylib')], [])
                with self.assertRaisesRegex(ValueError, 'unloaded root'):
                    identity._darwin_libraries({detector}, 'build', child_roots={detector})

    def test_token_edges_bind_transitive_bytes_and_require_loaded_images(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            exe, owner, dep, leaf, other = [root / p for p in
                ('bin/python', 'wheel/module.so', 'wheel/lib/dep', 'bin/leaf', 'other/lib/dep')]
            for file in (exe, owner, dep, leaf, other):
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b'original')
            name = '@rpath/lib/dep'
            commands = {exe: (None, [], []), owner: (None, [required(name)], ['@loader_path']),
                        dep: (name, [required('@executable_path/leaf')], []), leaf: (None, [], []),
                        other: (name, [], [])}
            loaded = {exe, owner, dep, leaf}
            with patch.object(identity, '_darwin_images', return_value=(exe, loaded)), \
                    patch.object(identity, '_darwin_commands', side_effect=commands.__getitem__):
                def closure():
                    return identity._darwin_libraries({owner}, 'build')

                original = closure()
                self.assertEqual(original[str(leaf)], {'sha256': identity.file_digest(leaf)})
                leaf.write_bytes(b'changed')
                self.assertNotEqual(original, closure())
                loaded.add(other)
                with self.assertRaisesRegex(ValueError, 'ambiguous'):
                    closure()
                loaded.remove(other)
                for image in (dep, leaf):
                    loaded.remove(image)
                    with self.subTest(image=image), self.assertRaises(ValueError):
                        closure()
                    loaded.add(image)

    @unittest.skipUnless(sys.platform == 'darwin', 'needs dyld and the locked PyArrow wheel')
    def test_loaded_pyarrow_binds_arrow_python(self):
        import pyarrow.lib
        import pyarrow.parquet  # Match the capture reader's imports.

        libs = identity._darwin_libraries({Path(pyarrow.lib.__file__)}, 'test-build')
        [(path, value)] = [(Path(k), v) for k, v in libs.items()
                           if 'sha256' in v and Path(k).name.startswith('libarrow_python.')]
        self.assertEqual(value, {'sha256': identity.file_digest(path)})

    def test_unloaded_python_owner_requires_unique_local_and_mapped_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            owner, dep, leaf = (root / n for n in ('extension.so', 'lib.dylib', 'leaf'))
            other = root / 'alternative/lib.dylib'
            other.parent.mkdir()
            for file in (owner, dep, leaf):
                file.write_bytes(b'original')
            name = '@rpath/lib.dylib'
            key = f'{owner}: {name}'
            commands = {owner: (None, [required(name)], ['@loader_path', '@loader_path/alternative']),
                        dep: (name, [required(str(leaf))], []), leaf: (None, [], []), other: (name, [], [])}
            loaded = {dep, leaf}
            with patch.object(identity, '_darwin_images', return_value=(root / 'python', loaded)), \
                    patch.object(identity, '_darwin_commands', side_effect=commands.__getitem__):
                def closure():
                    return identity._darwin_libraries({owner}, 'build')

                original = closure()
                self.assertEqual(original[key], {'static_path': str(dep)})
                leaf.write_bytes(b'changed transitive dependency')
                self.assertNotEqual(original[str(leaf)], closure()[str(leaf)])
                other.write_bytes(b'competing file not loaded')
                with self.assertRaisesRegex(ValueError, 'ambiguous owner runpath'):
                    closure()
                commands[owner] = (None, [required(name)], ['@loader_path'])
                loaded.add(other)
                with self.assertRaisesRegex(ValueError, 'ambiguous loaded dependency'):
                    closure()
                loaded.remove(other)
                loaded.remove(dep)
                with self.assertRaisesRegex(ValueError, 'unresolved loaded dependency'):
                    closure()
                dep.unlink()
                with self.assertRaisesRegex(ValueError, 'missing or ambiguous owner runpath'):
                    closure()
