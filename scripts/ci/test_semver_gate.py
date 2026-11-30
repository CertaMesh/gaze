import unittest

import semver_gate as gate


class ReleaseType(unittest.TestCase):
    def test_breaks_need_a_declaration_before_one_point_zero(self):
        self.assertEqual(gate.release_type(False, 0, 0), 'minor')
        self.assertEqual(gate.release_type(True, 0, 0), 'major')

    def test_from_one_point_zero_only_a_major_bump_admits_a_break(self):
        self.assertEqual(gate.release_type(True, 0, 1), 'major')
        self.assertEqual(gate.release_type(True, 1, 1), 'minor')
        self.assertEqual(gate.release_type(False, 1, 1), 'minor')
        self.assertEqual(gate.release_type(False, 1, 2), 'major')

    def test_push_and_merge_group_need_a_real_base(self):
        for event in ['push', 'merge_group']:
            for base in ['', '0' * 40]:
                with self.subTest(event=event, base=base), self.assertRaises(ValueError):
                    gate.baseline(event, base)
        with self.assertRaises(ValueError):
            gate.baseline('schedule', 'abc')


if __name__ == '__main__':
    unittest.main()
