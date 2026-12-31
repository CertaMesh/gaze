import unittest

import semver_gate as gate


class ReleaseType(unittest.TestCase):
    def test_breaks_need_a_declaration_before_one_point_zero(self):
        self.assertEqual(gate.release_type(False, '0.17.0', '0.17.0'), 'minor')
        self.assertEqual(gate.release_type(True, '0.17.0', '0.17.0'), 'major')

    def test_a_prerelease_admits_only_declared_breaks(self):
        self.assertEqual(gate.release_type(False, '0.17.0', '1.0.0-beta.1'), 'major')
        self.assertEqual(gate.release_type(False, '1.0.0-beta.1', '1.0.0-beta.1'), 'minor')
        self.assertEqual(gate.release_type(True, '1.0.0-beta.1', '1.0.0-beta.1'), 'major')
        self.assertEqual(gate.release_type(True, '1.0.0-beta.1', '1.0.0-beta.2'), 'major')

    def test_a_minor_or_patch_prerelease_admits_no_break(self):
        self.assertEqual(gate.release_type(True, '1.0.0', '1.1.0-beta.1'), 'minor')
        self.assertEqual(gate.release_type(True, '1.0.0', '1.0.1-rc.1'), 'minor')
        self.assertEqual(gate.release_type(True, '1.1.0-beta.1', '1.1.0'), 'minor')

    def test_from_one_point_zero_only_a_major_bump_admits_a_break(self):
        self.assertEqual(gate.release_type(True, '0.17.0', '1.0.0'), 'major')
        self.assertEqual(gate.release_type(True, '1.0.0-beta.2', '1.0.0'), 'minor')
        self.assertEqual(gate.release_type(True, '1.0.0', '1.0.0'), 'minor')
        self.assertEqual(gate.release_type(False, '1.0.0', '1.1.0'), 'minor')
        self.assertEqual(gate.release_type(False, '1.4.0', '2.0.0'), 'major')

    def test_push_needs_a_real_base(self):
        for base in ['', '0' * 40]:
            with self.subTest(base=base), self.assertRaises(ValueError):
                gate.baseline('push', base)
        with self.assertRaises(ValueError):
            gate.baseline('schedule', 'abc')


class Declaration(unittest.TestCase):
    def diff(self, path, *lines):
        return '\n'.join([f'diff --git a/{path} b/{path}', f'--- a/{path}', f'+++ b/{path}',
                          '@@ -1,0 +1,1 @@', *lines])

    def test_an_added_breaking_entry_declares_a_break(self):
        self.assertTrue(gate.declares_breaking(
            self.diff('changelog.d/x.changed.md', '+- **Breaking:** `Foo` is gone.')))

    def test_editing_an_existing_breaking_fragment_does_not(self):
        # The unchanged `- **Breaking:**` line is context, not an added line.
        self.assertFalse(gate.declares_breaking(self.diff(
            'changelog.d/x.changed.md', '-  typo', '+  fixed')))
        self.assertFalse(gate.declares_breaking(self.diff(
            'changelog.d/x.changed.md', '-- **Breaking:** `Foo` is gone.')))

    def test_rewording_an_existing_breaking_line_does_not(self):
        self.assertFalse(gate.declares_breaking(self.diff(
            'changelog.d/x.changed.md', '-- **Breaking:** the safty-net default',
            '+- **Breaking:** the safety-net default')))

    def test_header_lookalikes_inside_a_hunk_are_content(self):
        # Removing `-- a/README.md` from a fragment shows as `--- a/README.md`.
        self.assertFalse(gate.declares_breaking(self.diff(
            'changelog.d/x.changed.md', '--- a/README.md', '-- **Breaking:** old',
            '+++ b/y.md', '+- **Breaking:** old reworded')))

    def test_the_fragment_readme_and_deleted_files_do_not(self):
        self.assertFalse(gate.declares_breaking(
            self.diff('changelog.d/README.md', '+- **Breaking:** example')))
        self.assertFalse(gate.declares_breaking(
            'diff --git a/changelog.d/x.md b/changelog.d/x.md\n--- a/changelog.d/x.md\n'
            '+++ /dev/null\n@@ -1 +0,0 @@\n-- **Breaking:** old'))


if __name__ == '__main__':
    unittest.main()
