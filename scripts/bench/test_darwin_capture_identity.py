"""Model-free checks for the Darwin native capture closure."""

from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import capture_identity as identity


class DarwinCaptureIdentityTests(unittest.TestCase):
    def test_unloaded_detector_with_absolute_edges_keeps_legacy_inventory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            detector, library = root / 'detector', root / 'external.dylib'
            system = '/usr/lib/libSystem.B.dylib'
            library.write_bytes(b'fixture')
            commands = {detector: (None, [str(library)], []), library: (str(library), [system], [])}
            with patch.object(identity, '_darwin_images', return_value=(root / 'python', {library})), \
                    patch.object(identity, '_darwin_commands', side_effect=commands.__getitem__):
                self.assertEqual(identity._darwin_libraries({detector}, 'build'), {
                    str(library): {'sha256': identity.file_digest(library)},
                    system: {'apple_os_build': identity.digest('build')}})
                # A child process cannot borrow the parent's live library binding.
                commands[library] = (None, ['@loader_path/external.dylib'], [])
                with self.assertRaisesRegex(ValueError, 'unloaded root'):
                    identity._darwin_libraries({detector}, 'build')

    def test_token_edges_bind_transitive_bytes_and_require_loaded_images(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            exe, owner, dep, leaf, other = [root / p for p in
                ('bin/python', 'wheel/module.so', 'wheel/lib/dep', 'bin/leaf', 'other/lib/dep')]
            for file in (exe, owner, dep, leaf, other):
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(b'original')
            name = '@rpath/lib/dep'
            commands = {exe: (None, [], []), owner: (None, [name], ['@loader_path']),
                        dep: (name, ['@executable_path/leaf'], []), leaf: (None, [], []),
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
                for image in (owner, dep, leaf):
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
