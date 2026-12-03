"""Integrity and ledger rules of the frozen F1 supported-workflow suite."""

import contextlib
import importlib.util
import io
import json
import shutil
import tempfile
import unittest
from unittest import mock
from pathlib import Path

SUITE = Path(__file__).resolve().parents[1] / "f1"
# The frozen v1 ledger, canonical JSON. v1 and its ledger are never edited.
V1_LEDGER_DIGEST = "c17b6de226b62b50eb26c65f4f757b0193b3773e76d5f412bff458a4f708c7fd"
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

    def test_checked_in_suites_match_pinned_specs(self):
        for suite, pinned in (("v1", f1.SPEC_ID_V1), ("v2", f1.SPEC_ID_V2)):
            with self.subTest(suite=suite):
                manifest = f1.verify(SUITE, suite)
                self.assertEqual(manifest["spec_id"], pinned)
                self.assertEqual(len(manifest["cells"]), 37)
        # v1 stays exactly as frozen: its ID and its ledger are the recorded ones.
        self.assertEqual(f1.SPEC_ID_V1, "gaze-f1-suite-v1:"
                         "1bc4ca6325da5a6336cd6eda9de67281ec8a8afc659a2c076cae6addcf46a8a4")
        v1_ledger = json.loads((SUITE / "known-failures.json").read_text("utf-8"))
        self.assertEqual(f1.hashlib.sha256(json.dumps(v1_ledger, sort_keys=True).encode()).hexdigest(),
                         V1_LEDGER_DIGEST)

    def test_v2_changes_only_the_openai_email_key_expectation(self):
        changed = {}
        for path in sorted((SUITE / "fixtures/v1").iterdir()):
            v1 = json.loads(path.read_text("utf-8"))
            v2 = json.loads((SUITE / "fixtures/v2" / path.name).read_text("utf-8"))
            if v1 != v2:
                changed[path.stem] = (v1, v2)
        self.assertEqual(sorted(changed), ["proxy-openai-email-as-json-key"])
        v1, v2 = changed["proxy-openai-email-as-json-key"]
        self.assertEqual({k: v for k, v in v1.items() if k != "expect"},
                         {k: v for k, v in v2.items() if k != "expect"})
        self.assertEqual(v2["expect"], {"kind": "protected", "restore": "exact"})
        anthropic = json.loads((SUITE / "fixtures/v2/proxy-anthropic-email-as-json-key.json")
                               .read_text("utf-8"))
        self.assertEqual(anthropic["expect"]["kind"], "refusal")

    def test_one_byte_fixture_edit_fails(self):
        path = self.root / "fixtures/v1/cli-en-prose.json"
        path.write_bytes(path.read_bytes().replace(b"Schmidt", b"Schmidd", 1))
        with self.assertRaisesRegex(f1.SuiteError, "SHA-256"):
            f1.verify(self.root, "v1")

    def test_v2_edit_fails_and_leaves_v1_valid(self):
        path = self.root / "fixtures/v2/proxy-openai-email-as-json-key.json"
        path.write_bytes(path.read_bytes().replace(b'"protected"', b'"refusal"', 1))
        with self.assertRaisesRegex(f1.SuiteError, "SHA-256"):
            f1.verify(self.root, "v2")
        f1.verify(self.root, "v1")

    def test_unlisted_fixture_fails(self):
        shutil.copy(self.root / "fixtures/v1/cli-en-prose.json",
                    self.root / "fixtures/v1/cli-en-prose-2.json")
        with self.assertRaisesRegex(f1.SuiteError, "unlisted"):
            f1.verify(self.root, "v1")

    def test_repinned_manifest_still_fails_against_constant(self):
        # Editing a fixture and recomputing every hash in the manifest is
        # exactly the silent re-pin the constant exists to stop.
        path = self.root / "fixtures/v1/cli-en-prose.json"
        path.write_bytes(path.read_bytes().replace(b"Schmidt", b"Schmidd", 1))
        manifest_path = self.root / "manifest-v1.json"
        manifest = json.loads(manifest_path.read_text("utf-8"))
        for entry in manifest["cells"]:
            entry["sha256"] = f1.hashlib.sha256((self.root / entry["path"]).read_bytes()).hexdigest()
        manifest["spec_id"] = f1.spec_id(manifest["cells"], "v1")
        manifest_path.write_text(json.dumps(manifest), "utf-8")
        with self.assertRaisesRegex(f1.SuiteError, "pinned"):
            f1.verify(self.root, "v1")


class Ledger(unittest.TestCase):
    CELLS = {"proxy-anthropic-text-en", "cli-en-prose"}

    def entry(self, **overrides):
        entry = {"cell": "proxy-anthropic-text-en", "issue": 977,
                 "observed": {"kind": "refusal", "status": 422, "error": "ControlWouldMutate"}}
        entry.update(overrides)
        return entry

    def check(self, ledger, survey=False, suite="v1"):
        f1.check_ledger(ledger, self.CELLS, suite=suite, survey=survey)

    def test_fail_closed_entry_with_issue_is_accepted(self):
        self.check([self.entry()])

    def test_v2_refusal_needs_positive_no_dispatch_evidence(self):
        with self.assertRaisesRegex(f1.SuiteError, "upstream_dispatches 0"):
            self.check([self.entry()], suite="v2")
        for dispatches in (1, None, False, "0"):
            entry = self.entry()
            entry["observed"]["upstream_dispatches"] = dispatches
            with self.subTest(dispatches=dispatches), \
                    self.assertRaisesRegex(f1.SuiteError, "upstream_dispatches 0"):
                self.check([entry], suite="v2")
        entry = self.entry()
        entry["observed"]["upstream_dispatches"] = 0
        self.check([entry], suite="v2")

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


class ReleaseGate(unittest.TestCase):
    """The reviewed 1.0.0 exception and the empty-ledger gate for every other release."""

    def setUp(self):
        self.cells = {c["id"] for c in f1.verify(SUITE, "v2")["cells"]}
        self.ledger = json.loads((SUITE / "known-failures-v2.json").read_text("utf-8"))

    def gate(self, ledger, release="1.0.0", suite="v2"):
        f1.check_ledger(ledger, self.cells, suite=suite, survey=False, release=release)

    def test_checked_in_ledger_is_exactly_the_exception(self):
        self.gate(self.ledger)
        exception = f1.RELEASE_EXCEPTIONS["1.0.0"]
        self.assertEqual(sorted(entry["cell"] for entry in self.ledger), sorted(exception["cells"]))
        self.assertEqual({entry["issue"] for entry in self.ledger}, {994})
        self.assertEqual(list(f1.RELEASE_EXCEPTIONS), ["1.0.0"])
        self.assertEqual(exception["spec_id"], f1.SPEC_ID_V2)
        self.assertNotIn("proxy-gemini-phone-as-json-number", exception["cells"])

    def test_exception_expires_with_1_0_0(self):
        self.gate([], release="1.0.1")
        for release in ("1.0.1", "1.1.0", "2.0.0", "1.0.0-rc.1", "0.18.0"):
            with self.subTest(release=release), self.assertRaisesRegex(f1.SuiteError, "empty ledger"):
                self.gate(self.ledger, release=release)

    def test_release_gate_uses_v2_and_a_real_version(self):
        v1_ledger = json.loads((SUITE / "known-failures.json").read_text("utf-8"))
        v1_cells = {c["id"] for c in f1.verify(SUITE, "v1")["cells"]}
        with self.assertRaisesRegex(f1.SuiteError, "uses suite v2"):
            f1.check_ledger(v1_ledger, v1_cells, suite="v1", survey=False, release="1.0.0")
        for release in ("", "1.0", "v1.0.0", "1.0.0 "):
            with self.subTest(release=release), self.assertRaisesRegex(f1.SuiteError, "version"):
                self.gate(self.ledger, release=release)

    def mutated(self, change):
        ledger = json.loads(json.dumps(self.ledger))
        change(ledger)
        return ledger

    def test_any_deviation_from_the_exception_blocks(self):
        def observed(key, value):
            return lambda ledger: ledger[0]["observed"].__setitem__(key, value)
        advisory = {"cell": "proxy-gemini-phone-as-json-number", "issue": 994,
                    "observed": dict(self.ledger[0]["observed"])}
        unrelated = {"cell": "cli-en-prose", "issue": 994, "observed": dict(self.ledger[0]["observed"])}
        controls = {
            "missing cell": lambda ledger: ledger.pop(),
            "extra advisory cell": lambda ledger: ledger.append(advisory),
            "extra unrelated cell": lambda ledger: ledger.append(unrelated),
            "another issue": lambda ledger: ledger[0].__setitem__("issue", 995),
            "another error": observed("error", "Untransformable"),
            "another status": observed("status", 422),
            "another phase": observed("phase", "ResponseTransform"),
            "added reason": observed("reason", "json_number_no_text_only_path"),
            "missing status": lambda ledger: ledger[0]["observed"].pop("status"),
            "swapped cell": lambda ledger: ledger[0].__setitem__("cell", "proxy-anthropic-text-en"),
        }
        for name, change in controls.items():
            with self.subTest(control=name), self.assertRaises(f1.SuiteError):
                self.gate(self.mutated(change))

    def test_dispatch_or_leak_entries_are_refused_before_the_exception(self):
        for name, change in {
            "one dispatch": lambda ledger: ledger[0]["observed"].__setitem__("upstream_dispatches", 1),
            "no evidence": lambda ledger: ledger[0]["observed"].pop("upstream_dispatches"),
            "leak": lambda ledger: ledger[0].__setitem__("observed", {"kind": "leak"}),
        }.items():
            with self.subTest(control=name), self.assertRaises(f1.SuiteError):
                self.gate(self.mutated(change))
            with self.subTest(control=name, gate=False), self.assertRaises(f1.SuiteError):
                f1.check_ledger(self.mutated(change), self.cells, suite="v2", survey=False)

    def test_known_cell_must_show_the_recorded_refusal_and_no_dispatch(self):
        ledger = {entry["cell"]: entry for entry in self.ledger}
        cell = "proxy-anthropic-tool-result-en"
        seen = {"error": "InvalidToken", "reason": None, "exit": None, "status": 502,
                "code": "InvalidToken", "phase": "RequestTransform", "upstream_dispatches": 0}
        self.assertEqual(f1.classify(cell, f1.CellFailed("refusal", "x", seen), ledger), "known")
        for key, value in (("upstream_dispatches", 1), ("upstream_dispatches", None),
                           ("status", 422), ("error", "Untransformable")):
            with self.subTest(key=key, value=value):
                failure = f1.CellFailed("refusal", "x", {**seen, key: value})
                self.assertEqual(f1.classify(cell, failure, ledger), "fail-refusal")
        self.assertEqual(f1.classify(cell, f1.CellFailed("leak", "x"), ledger), "fail-leak")
        self.assertEqual(f1.classify(cell, None, ledger), "stale-ledger")

    def test_known_cells_are_never_reported_as_passes(self):
        passing = {"outcome": "pass", "upstream_dispatches": 1}
        known = {"outcome": "known", "upstream_dispatches": 0}
        self.assertEqual(f1.decide({"a": passing}, survey=False), ("pass", []))
        self.assertEqual(f1.decide({"a": passing, "k": known}, survey=False),
                         ("known-failures-only", []))
        result, problems = f1.decide({"a": passing, "k": known, "b": {"outcome": "fail"}},
                                     survey=False)
        self.assertEqual((result, problems), ("fail", ["b"]))
        # Without a cell that reached the mock, zero dispatch proves nothing.
        result, problems = f1.decide({"a": {"outcome": "pass", "upstream_dispatches": 0},
                                      "k": known}, survey=False)
        self.assertEqual(result, "fail")
        self.assertIn("dispatch control", problems[0])

    def test_certification_needs_the_exact_release_binary(self):
        f1.check_binary("1.0.0", "gaze 1.0.0", certifying=True)
        for version in ("gaze 0.17.0", "gaze 1.0.0-rc.1", "gaze 1.0.1", "gaze 2.0.0"):
            with self.subTest(version=version), self.assertRaisesRegex(f1.SuiteError, "certifies only"):
                f1.check_binary("1.0.0", version, certifying=True)
        f1.check_binary("1.0.0-rc.1", "gaze 1.0.0-rc.1", certifying=True)
        with self.assertRaisesRegex(f1.SuiteError, "unsupported version output"):
            f1.check_binary("1.0.0", "gaze", certifying=True)

    def test_only_a_complete_version_line_is_read(self):
        self.assertEqual(f1.binary_release("gaze 1.0.0\n"), "1.0.0")
        self.assertEqual(f1.binary_release("gaze 1.0.0-rc.1"), "1.0.0-rc.1")
        unsupported = ("gaze 1.0.0+local", "gaze 1.0.0+local\n", "gaze 1.0.0 (abc1234)",
                       "gaze-cli 1.0.0", "warning: x\ngaze 1.0.0", "gaze 1.0.0\nextra",
                       "gaze 1.0.0\n\n", "  gaze 1.0.0", "gaze v1.0.0", "gaze 1.0",
                       "gaze 01.0.0", "gaze 1.0.0-", "gaze 1.0.0-rc..1", "release 1.0.0", "")
        for line in unsupported:
            with self.subTest(line=line), self.assertRaisesRegex(f1.SuiteError, "unsupported"):
                f1.binary_release(line)
            with self.subTest(line=line, gate=True), self.assertRaises(f1.SuiteError):
                f1.check_binary("1.0.0", line, certifying=True)
        for release in ("1.0.0+local", "1.0.0-", "01.0.0"):
            with self.subTest(release=release), self.assertRaisesRegex(f1.SuiteError, "version"):
                f1.check_release([], "v2", release)

    def test_version_command_must_succeed(self):
        ok = mock.Mock(returncode=0, stdout=b"gaze 1.0.0\n")
        self.assertEqual(f1.read_version(ok), "gaze 1.0.0")
        for result in (mock.Mock(returncode=1, stdout=b"gaze 1.0.0\n"),
                       mock.Mock(returncode=-9, stdout=b"gaze 1.0.0\n"),
                       mock.Mock(returncode=0, stdout=b"gaze 1.0.0+local\n"),
                       mock.Mock(returncode=0, stdout=b"\xff gaze 1.0.0\n")):
            with self.subTest(result=result), self.assertRaises(f1.SuiteError):
                f1.read_version(result)

    def test_runs_refuse_a_bad_version_before_writing_a_receipt(self):
        for kwargs in ({"release": "1.0.0"}, {"rehearse": "1.0.0"}, {}):
            with self.subTest(**kwargs, case="failed command"):
                code, error = self.run_faked("gaze 1.0.0", exit_code=2, **kwargs)
                self.assertIsNone(code)
                self.assertIn("exited 2", error)
            with self.subTest(**kwargs, case="+local"):
                code, error = self.run_faked("gaze 1.0.0+local", **kwargs)
                self.assertIsNone(code)
                self.assertIn("unsupported", error)
            with self.subTest(**kwargs, case="multiline"):
                code, error = self.run_faked("note: built locally\ngaze 1.0.0", **kwargs)
                self.assertIsNone(code)
                self.assertIn("unsupported", error)

    def test_rehearsal_takes_earlier_candidates_never_later_ones(self):
        for version in ("gaze 0.17.0", "gaze 1.0.0-rc.1", "gaze 1.0.0"):
            f1.check_binary("1.0.0", version, certifying=False)
        for version in ("gaze 1.0.1", "gaze 1.1.0", "gaze 2.0.0"):
            with self.subTest(version=version), self.assertRaisesRegex(f1.SuiteError, "later binary"):
                f1.check_binary("1.0.0", version, certifying=False)

    def run_faked(self, version, exit_code=0, **kwargs):
        """run_suite with the binary-driving Runner faked: the #994 cells refused
        before dispatch and every other proxy cell dispatching once."""
        known = {"error": "InvalidToken", "reason": None, "exit": None, "status": 502,
                 "code": "InvalidToken", "phase": "RequestTransform"}

        class Fake:
            def __init__(self, *_args):
                self.mock = mock.Mock(bodies=[])
                self.log = mock.Mock()

            def gaze(self, *_args, **_kwargs):
                return mock.Mock(stdout=version.encode() + b"\n", returncode=exit_code)

            def setup(self):
                pass

            def run_cell(self, cell):
                if cell["id"] in f1.RELEASE_EXCEPTIONS.get("1.0.0", {}).get("cells", ()) or \
                        cell["id"] in ("proxy-anthropic-email-as-json-key",
                                       "proxy-anthropic-phone-as-json-number",
                                       "proxy-anthropic-tool-result-en",
                                       "proxy-anthropic-tool-use-input-de"):
                    raise f1.CellFailed("refusal", "refused", known)
                if cell["surface"].startswith("proxy"):
                    self.mock.bodies.append(("/x", b"{}"))

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(f1, "Runner", Fake), \
                contextlib.redirect_stdout(io.StringIO()):
            binary = Path(tmp) / "gaze"
            binary.write_bytes(b"fake")
            try:
                code = f1.run_suite(binary, Path(tmp) / "r", survey=False, only=None,
                                    public=True, **kwargs)
            except f1.SuiteError as error:
                return None, str(error)
            return code, json.loads((Path(tmp) / "r/summary.json").read_text("utf-8"))

    def test_only_an_exact_release_run_writes_a_certifying_receipt(self):
        code, summary = self.run_faked("gaze 1.0.0", release="1.0.0")
        self.assertEqual(code, 0)
        self.assertEqual((summary["release_gate"], summary["certifying"], summary["rehearsal"]),
                         ("1.0.0", True, None))
        self.assertEqual(summary["result"], "known-failures-only")
        for version in ("gaze 0.17.0", "gaze 1.0.0-rc.1", "gaze 1.0.1"):
            with self.subTest(version=version):
                code, error = self.run_faked(version, release="1.0.0")
                self.assertIsNone(code)
                self.assertIn("certifies only", error)

    def test_a_rehearsal_receipt_never_certifies(self):
        for version in ("gaze 0.17.0", "gaze 1.0.0-rc.1", "gaze 1.0.0"):
            with self.subTest(version=version):
                code, summary = self.run_faked(version, rehearse="1.0.0")
                self.assertEqual(code, 0)
                self.assertIsNone(summary["release_gate"])
                self.assertIs(summary["certifying"], False)
                self.assertEqual(summary["rehearsal"], {"release": "1.0.0", "certifying": False})
                self.assertEqual(summary["counts"], {"pass": 33, "known": 4})
                self.assertEqual(summary["spec_id"], f1.SPEC_ID_V2)
                self.assertEqual(summary["version"], version)
        _code, error = self.run_faked("gaze 1.0.1", rehearse="1.0.0")
        self.assertIn("later binary", error)
        _code, error = self.run_faked("gaze 1.0.0", release="1.0.0", rehearse="1.0.0")
        self.assertIn("not both", error)

    def test_a_rehearsal_enforces_the_same_exception(self):
        with mock.patch.object(f1, "RELEASE_EXCEPTIONS", {}):
            _code, error = self.run_faked("gaze 0.17.0", rehearse="1.0.0")
        self.assertIn("empty ledger", error)
        _code, error = self.run_faked("gaze 0.17.0", rehearse="1.0.0-rc.1")
        self.assertIn("empty ledger", error)

    def test_hosted_run_is_a_non_certifying_rehearsal_in_public_mode(self):
        workflow = (SUITE.parents[1] / ".github/workflows/f1-suite.yml").read_text("utf-8")
        start = workflow.index("python3 -I checks/scripts/f1/run_f1_suite.py run")
        command = workflow[start:].split("\n      - ", 1)[0]
        for flag in ("--suite v2", "--rehearse-release 1.0.0", "--public-output"):
            self.assertIn(flag, command)
        for flag in ("--release-gate", "--survey", "--cell"):
            self.assertNotIn(flag, command)

    def test_release_gate_run_covers_every_cell(self):
        for kwargs in ({"survey": True, "only": None}, {"survey": False, "only": "cli-en-prose"}):
            with self.subTest(**kwargs), self.assertRaisesRegex(f1.SuiteError, "every cell"):
                f1.run_suite(Path("gaze"), Path("receipts"), release="1.0.0", **kwargs)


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
