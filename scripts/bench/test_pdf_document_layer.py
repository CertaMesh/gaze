"""Model-free checks of the PDF corpus and of the two-sided gate."""
import copy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pdf_document_layer as p


def record(corpus, spans, **fields):
    row = {"body": "", "report": {}, "restore_exact": True, "manifest_valid": True}
    rows = {case.document.uid: {path: {**row, "spans": spans(case), **fields} for path in p.PATHS} for case in corpus}
    return {"schema": 1, "corpus_sha256": p.CORPUS_SHA256, "complete": True, "harness": {}, "environment": {},
            "binaries": {}, "revision": "", "rows": rows,
            "controls": {"text": {"json_restored": [0, True, ""], "session_restored": [0, True, ""],
                                  "overwritten": [0, "", "", True, 0o600], "overwrite_restored": [0, True, ""],
                                  "daemon_restored": True, "restores_earlier": True}}}


def gold(case):
    return [[span.start, span.end, "email"] for span in case.document.spans]


class PdfDocumentLayerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.corpus = p.cases()

    def test_corpus_is_pinned_labelled_and_has_benign_and_mixed_pages(self):
        self.assertEqual(p.corpus_sha256(self.corpus), p.CORPUS_SHA256)
        named = {case.document.uid: case for case in self.corpus}
        letter = named["pdf-letter"].document
        self.assertEqual([letter.text.encode()[s.start:s.end].decode() for s in letter.spans],
                         ["Mara", "Lindqvist", "14", "Drusk Street", "Kalvik", "office.lindqvist@example.invalid", "Schmidt"])
        mixed = named["pdf-text_then_scan"]
        self.assertEqual([type(page) for page in mixed.pages], [str, p.Scan])
        self.assertEqual(mixed.document.text.split("\n\n")[1], "\n".join(a + b for a, b in p.SCAN))
        self.assertFalse(named["pdf-benign_minutes"].document.spans)

    def test_text_that_email_repair_would_change_is_not_printable(self):
        for text in ("my key is abc@ this week", "ask @desk: Mara", "a@example. invalid"):
            self.assertFalse(p.printable(text), text)
        for text in ("@desk Mara is in", "write to a@example.invalid today"):
            self.assertTrue(p.printable(text), text)

    def test_gate_reports_leaks_false_positives_and_coverage(self):
        base = record(self.corpus, lambda case: [])
        exact = record(self.corpus, gold)
        # Protecting exactly the gold bytes passes under both contracts and paths.
        result = p.gate(base, exact)
        self.assertEqual({(d["verdict"], *d["failed_checks"]) for d in result["gates"].values()}, {("pass",)})
        # Protecting every byte removes the same leaks and pays for the benign text.
        everything = record(self.corpus, lambda case: [[0, len(case.document.text.encode()), p.RESIDUAL]])
        result = p.gate(base, everything)
        for decision in result["gates"].values():
            self.assertEqual(decision["verdict"], "fail")
            self.assertEqual(decision["failed_checks"], ["credit guard", "net bytes"])
            self.assertGreater(decision["layers"]["D"]["false_positive_candidate"], 0)
            self.assertEqual({row["headline_leaked_candidate"] for row in decision["layers"].values()}, {0})
        self.assertEqual(result["cases"]["cli"]["candidate_cases_with_visible_text"], [])
        named = copy.deepcopy(everything)
        named["rows"]["pdf-letter"]["cli"]["report"] = {"title": "Mara Lindqvist"}
        named["rows"]["pdf-value_only"]["cli"]["spans"] = []
        self.assertEqual(p.gate(base, named)["cases"]["cli"]["candidate_cases_with_visible_text"],
                         ["pdf-letter", "pdf-value_only"])
        # Losing one recognized span is visible even when the byte gate still passes.
        lost = copy.deepcopy(exact)
        lost["rows"]["pdf-value_only"]["mcp"]["spans"] = []
        result = p.gate(exact, lost)
        cases = result["cases"]
        self.assertIn("mcp recognized_span_changes", result["failed_identity_checks"])
        self.assertEqual(cases["mcp"]["cases_with_lost_coverage"], ["pdf-value_only"])
        self.assertEqual(cases["cli"]["cases_with_lost_coverage"], [])
        self.assertEqual(cases["mcp"]["recognized_span_changes"], {"lost email": 1})

    def test_gate_refuses_incomparable_sides_and_counts_refusals(self):
        base = record(self.corpus, gold)
        for field, value in (("harness", {"x": "1"}), ("environment", {"machine": "other"}), ("complete", False)):
            with self.subTest(field), self.assertRaises(ValueError):
                p.gate(base, {**copy.deepcopy(base), field: value})
        refused = copy.deepcopy(base)
        refused["rows"]["pdf-letter"]["cli"] = {"refused": "error"}
        gates = p.gate(base, refused)["gates"]
        self.assertIn("refusals rose", gates["v2/cli"]["failed_checks"])
        self.assertEqual(gates["v2/mcp"]["layers"][p.PAGES]["failed_closed_candidate"], 0)
        # A document refused only by the base must not shrink the base totals unseen.
        result = p.gate(refused, base)
        self.assertIn("base refused documents", result["gates"]["v2/cli"]["failed_checks"])
        self.assertEqual(result["cases"]["cli"]["refused_cases"], {"pdf-letter": ["error", None]})
        path = Path("/work/input.pdf")
        self.assertEqual(p.refusal("unsupported token spelling", path), {"refused": "unsupported token spelling"})
        for broken in ("", "pdfium dynamic library not found", "BackendUnavailable"):
            with self.subTest(broken), self.assertRaises(ValueError):
                p.refusal(broken, path)

    def test_host_pass_tokens_are_not_counted_as_lost_recognized_spans(self):
        base = record(self.corpus, lambda case: [])
        whole = record(self.corpus, lambda case: [[0, len(case.document.text.encode()), p.RESIDUAL]])
        base["rows"]["pdf-letter"]["mcp"]["spans"] = [[5, 9, "name"]]
        result = p.gate(base, whole)
        self.assertEqual(result["cases"]["mcp"]["recognized_span_changes"], {})
        self.assertEqual(result["cases"]["mcp"]["base_host_pass_spans"], {"name": 1})
        self.assertEqual(result["failed_identity_checks"], [f"{path} image_cases_changed" for path in p.PATHS])

    def test_changed_non_pdf_controls_fail(self):
        base = record(self.corpus, gold)
        for field, value in (("daemon_restored", False), ("overwrite_restored", [0, False, ""]),
                             ("overwritten", [0, "", "", False, 0o600])):
            changed = copy.deepcopy(base)
            changed["controls"]["text"][field] = value
            result = p.gate(base, changed)
            self.assertEqual(result["non_pdf_controls"], {"cases": 1, "changed": ["text"], "not_restored": ["text"]})
            self.assertIn("non-PDF controls changed", result["failed_identity_checks"])

    def test_coverage_is_rejected_when_the_body_does_not_rebuild_the_source(self):
        entries = [{"token": "<0a1b2c3d:Email_1>", "raw": "ä@x", "class": "email"}]
        body = "To <0a1b2c3d:Email_1>!"
        self.assertEqual(p.covered_from_entries("To ä@x!", body, entries), [[3, 7, "email"]])
        self.assertIsNone(p.covered_from_entries("To b@x!", body, entries))
        spans = [{"raw_span": {"start": 3, "end": 7}, "clean_span": {"start": 3, "end": 21}, "class": "Email"}]
        self.assertEqual(p.covered_from_manifest("To ä@x!", body, spans), [[3, 7, "Email"]])
        self.assertIsNone(p.covered_from_manifest("Ax ä@x!", body, spans))
        # A span over literal text is no coverage, even over a literal token spelling.
        literal = "<deadbeef:Email_1>"
        both = spans + [{"raw_span": {"start": 7, "end": 25}, "clean_span": {"start": 21, "end": 39}, "class": "Name"}]
        self.assertIsNone(p.covered_from_manifest("To ä@x" + literal, "To <0a1b2c3d:Email_1>" + literal, both))
        named = [{"raw_span": {"start": 0, "end": 4}, "clean_span": {"start": 0, "end": 4}, "class": "Name"}]
        self.assertIsNone(p.covered_from_manifest("Mara", "Mara", named))


if __name__ == "__main__":
    unittest.main()
