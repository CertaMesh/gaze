"""Integrity and ledger rules of the frozen F1 supported-workflow suite."""

import importlib.util
import json
import shutil
import tempfile
import unittest
from pathlib import Path

SUITE = Path(__file__).resolve().parents[1] / "f1"
_spec = importlib.util.spec_from_file_location("run_f1_suite", SUITE / "run_f1_suite.py")
f1 = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(f1)


class FrozenFixtures(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.root = self.tmp / "f1"
        shutil.copytree(SUITE, self.root)

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_checked_in_suite_matches_pinned_spec(self):
        manifest = f1.verify(SUITE)
        self.assertEqual(manifest["spec_id"], f1.SPEC_ID_V1)
        self.assertEqual(len(manifest["cells"]), 37)

    def test_one_byte_fixture_edit_fails(self):
        path = self.root / "fixtures/v1/cli-en-prose.json"
        path.write_bytes(path.read_bytes().replace(b"Schmidt", b"Schmidd", 1))
        with self.assertRaisesRegex(f1.SuiteError, "SHA-256"):
            f1.verify(self.root)

    def test_unlisted_fixture_fails(self):
        shutil.copy(self.root / "fixtures/v1/cli-en-prose.json",
                    self.root / "fixtures/v1/cli-en-prose-2.json")
        with self.assertRaisesRegex(f1.SuiteError, "unlisted"):
            f1.verify(self.root)

    def test_repinned_manifest_still_fails_against_constant(self):
        # Editing a fixture and recomputing every hash in the manifest is
        # exactly the silent re-pin the constant exists to stop.
        path = self.root / "fixtures/v1/cli-en-prose.json"
        path.write_bytes(path.read_bytes().replace(b"Schmidt", b"Schmidd", 1))
        manifest_path = self.root / "manifest-v1.json"
        manifest = json.loads(manifest_path.read_text("utf-8"))
        for entry in manifest["cells"]:
            entry["sha256"] = f1.hashlib.sha256((self.root / entry["path"]).read_bytes()).hexdigest()
        manifest["spec_id"] = f1.spec_id(manifest["cells"])
        manifest_path.write_text(json.dumps(manifest), "utf-8")
        with self.assertRaisesRegex(f1.SuiteError, "pinned"):
            f1.verify(self.root)


class Ledger(unittest.TestCase):
    CELLS = {"proxy-anthropic-text-en", "cli-en-prose"}

    def entry(self, **overrides):
        entry = {"cell": "proxy-anthropic-text-en", "issue": 977,
                 "observed": {"kind": "refusal", "status": 422, "error": "ControlWouldMutate"}}
        entry.update(overrides)
        return entry

    def check(self, ledger, survey=False, release_gate=False):
        f1.check_ledger(ledger, self.CELLS, survey=survey, release_gate=release_gate)

    def test_fail_closed_entry_with_issue_is_accepted(self):
        self.check([self.entry()])

    def test_release_gate_requires_empty_ledger(self):
        self.check([], release_gate=True)
        with self.assertRaisesRegex(f1.SuiteError, "empty ledger"):
            self.check([self.entry()], release_gate=True)

    def test_leak_is_ledgerable_only_in_survey(self):
        leak = self.entry(observed={"kind": "leak"})
        self.check([leak], survey=True)
        with self.assertRaisesRegex(f1.SuiteError, "survey"):
            self.check([leak])

    def test_entry_needs_public_issue(self):
        for issue in (None, 0, "977", True):
            with self.subTest(issue=issue), self.assertRaisesRegex(f1.SuiteError, "issue"):
                self.check([self.entry(issue=issue)])

    def test_unknown_or_duplicate_cell_fails(self):
        with self.assertRaisesRegex(f1.SuiteError, "unknown cell"):
            self.check([self.entry(cell="no-such-cell")])
        with self.assertRaisesRegex(f1.SuiteError, "twice"):
            self.check([self.entry(), self.entry()])


class Driver(unittest.TestCase):
    def test_escaped_json_value_still_counts_as_leak(self):
        raw = b'{"content": "mail alice\\u0040example.invalid"}'
        self.assertEqual(f1.leaked(raw, ["alice@example.invalid"]), ["alice@example.invalid"])
        with self.assertRaises(f1.CellFailed) as caught:
            f1.assert_no_leak(raw, ["alice@example.invalid"], "upstream")
        self.assertEqual(caught.exception.kind, "leak")
        self.assertNotIn("alice", str(caught.exception))

    def test_reordered_object_keys_compare_equal(self):
        self.assertEqual(f1.string_leaves({"model": "m", "messages": [{"content": "c"}]}),
                         f1.string_leaves({"messages": [{"content": "c"}], "model": "m"}))

    def test_reserialized_tool_arguments_compare_equal(self):
        original = {"arguments": '{"to": "a", "n": 1}'}
        upstream = {"arguments": '{"n":1,"to":"a"}'}
        self.assertEqual(f1.string_leaves(original), f1.string_leaves(upstream))

    def test_restore_diff_names_shape_not_values(self):
        diff = f1.restore_diff(["a", "alice@example.invalid"], ["a", "<deadbeef:Email_1>", "x"])
        self.assertEqual(diff, {"leaves_expected": 2, "leaves_got": 3, "first_diff": 1,
                                "unrestored_tokens": 1, "expected_len": 21, "got_len": 18})
        self.assertNotIn("alice", json.dumps(diff))

    def test_ledger_entry_must_match_the_observed_refusal(self):
        ledger = {"c": {"cell": "c", "issue": 1,
                        "observed": {"kind": "refusal", "error": "Untransformable"}}}
        same = f1.CellFailed("refusal", "x", {"error": "Untransformable"})
        other = f1.CellFailed("refusal", "x", {"error": "Pipeline"})
        self.assertEqual(f1.classify("c", same, ledger), "known")
        self.assertEqual(f1.classify("c", other, ledger), "fail-refusal")
        self.assertEqual(f1.classify("c", None, ledger), "stale-ledger")
        self.assertEqual(f1.classify("d", f1.CellFailed("leak", "x"), ledger), "fail-leak")


if __name__ == "__main__":
    unittest.main()
