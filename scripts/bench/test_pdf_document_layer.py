"""Model-free checks of the PDF and image corpus and of the two-sided gate."""
import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pdf_document_layer as p


def record(corpus, spans, **fields):
    row = {"body": "", "report": {}, "restore_exact": True, "manifest_valid": True}
    rows = {case.document.uid: {"text": case.document.text,
                                **{path: {**row, "spans": spans(case), **fields} for path in p.PATHS}} for case in corpus}
    return {"schema": 2, "corpus_sha256": p.CORPUS_SHA256, "pictures_sha256": "", "complete": True, "harness": {},
            "environment": {}, "binaries": {}, "revision": "", "rows": rows,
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
        # Every one-page text PDF has a picture with the same text, labels and layer.
        picture = named["image-pdf-letter"]
        self.assertEqual((picture.surface, picture.pages), ("png", named["pdf-letter"].pages))
        self.assertEqual((picture.document.text, picture.document.spans, picture.document.cell),
                         (letter.text, letter.spans, letter.cell))
        self.assertNotIn("image-pdf-report_two_pages", named)

    def test_a_picture_is_drawn_from_its_pdf(self):
        named = {case.document.uid: case for case in self.corpus}
        drawn = []

        def rasterize(data, lines):
            drawn.append((data, lines))
            return 2, [b"\x00\xff", b"\xff\x00"]

        self.assertEqual(p.render(named["image-pdf-invoice"], rasterize), p.png(2, [b"\x00\xff", b"\xff\x00"]))
        self.assertEqual(drawn, [(p.pdf(named["pdf-invoice"].pages), 9)])
        self.assertTrue(p.render(named["pdf-invoice"], rasterize).startswith(b"%PDF"))
        self.assertTrue(p.render(named["image-012"], rasterize).startswith(b"\x89PNG"))
        self.assertEqual(len(drawn), 1)

    def test_text_that_email_repair_would_change_is_not_printable(self):
        for text in ("my key is abc@ this week", "ask @desk: Mara", "a@example. invalid"):
            self.assertFalse(p.printable(text), text)
        for text in ("@desk Mara is in", "write to a@example.invalid today"):
            self.assertTrue(p.printable(text), text)

    def test_gate_reports_leaks_false_positives_and_coverage(self):
        base = record(self.corpus, lambda case: [])
        exact = record(self.corpus, gold)
        # Protecting exactly the gold bytes passes under both contracts and paths.
        result = p.gate(base, exact, "pdf")
        self.assertEqual({(d["verdict"], *d["failed_checks"]) for d in result["gates"].values()}, {("pass",)})
        # Protecting every byte removes the same leaks and pays for the benign text.
        everything = record(self.corpus, lambda case: [[0, len(case.document.text.encode()), p.RESIDUAL]])
        result = p.gate(base, everything, "pdf")
        for decision in result["gates"].values():
            self.assertEqual(decision["verdict"], "fail")
            self.assertEqual(decision["failed_checks"], ["credit guard", "net bytes"])
            self.assertGreater(decision["layers"]["D"]["false_positive_candidate"], 0)
            self.assertEqual({row["headline_leaked_candidate"] for row in decision["layers"].values()}, {0})
        self.assertEqual(result["cases"]["cli"]["candidate_cases_with_visible_text"], [])
        named = copy.deepcopy(everything)
        named["rows"]["pdf-letter"]["cli"]["report"] = {"title": "Mara Lindqvist"}
        named["rows"]["pdf-value_only"]["cli"]["spans"] = []
        self.assertEqual(p.gate(base, named, "pdf")["cases"]["cli"]["candidate_cases_with_visible_text"],
                         ["pdf-letter", "pdf-value_only"])
        # Losing one recognized span is visible even when the byte gate still passes.
        lost = copy.deepcopy(exact)
        lost["rows"]["pdf-value_only"]["mcp"]["spans"] = []
        result = p.gate(exact, lost, "pdf")
        cases = result["cases"]
        self.assertIn("mcp recognized_span_changes", result["failed_identity_checks"])
        self.assertEqual(cases["mcp"]["cases_with_lost_coverage"], ["pdf-value_only"])
        self.assertEqual(cases["cli"]["cases_with_lost_coverage"], [])
        self.assertEqual(cases["mcp"]["recognized_span_changes"], {"lost email": 1})

    def test_gate_refuses_incomparable_sides_and_counts_refusals(self):
        base = record(self.corpus, gold)
        for field, value in (("harness", {"x": "1"}), ("pictures_sha256", "other"), ("environment", {"machine": "other"}), ("complete", False)):
            with self.subTest(field), self.assertRaises(ValueError):
                p.gate(base, {**copy.deepcopy(base), field: value}, "pdf")
        refused = copy.deepcopy(base)
        refused["rows"]["pdf-letter"]["cli"] = {"refused": "error"}
        gates = p.gate(base, refused, "pdf")["gates"]
        self.assertIn("refusals rose", gates["v2/cli"]["failed_checks"])
        self.assertEqual(gates["v2/mcp"]["layers"][p.PAGES]["failed_closed_candidate"], 0)
        # A PDF is never treated as misread.
        wrong = copy.deepcopy(base)
        wrong["rows"]["pdf-letter"]["text"] = "other"
        with self.assertRaises(ValueError):
            p.gate(wrong, wrong, "pdf")
        # A document refused only by the base must not shrink the base totals unseen.
        result = p.gate(refused, base, "pdf")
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
        result = p.gate(base, whole, "pdf")
        self.assertEqual(result["cases"]["mcp"]["recognized_span_changes"], {})
        self.assertEqual(result["cases"]["mcp"]["base_host_pass_spans"], {"name": 1})
        self.assertEqual(result["failed_identity_checks"], [f"{path} other_cases_changed" for path in p.PATHS])

    def test_image_gate_scores_exactly_read_pictures_and_checks_every_picture(self):
        def spans(case, covered):
            return covered(case) if case.surface == "png" else gold(case)

        base = record(self.corpus, lambda case: spans(case, lambda case: []))
        exact = record(self.corpus, lambda case: spans(case, gold))
        result = p.gate(base, exact, "png")
        self.assertEqual({(d["verdict"], *d["failed_checks"]) for d in result["gates"].values()}, {("pass",)})
        self.assertEqual({path: result["cases"][path]["other_cases_changed"] for path in p.PATHS}, {"cli": [], "mcp": []})
        # A misread picture leaves the byte score, but its text must still be hidden.
        read = "Dear Mara Lindquist"
        for side in (base, exact):
            side["rows"]["image-pdf-letter"]["text"] = read
        for path in p.PATHS:
            exact["rows"]["image-pdf-letter"][path]["spans"] = [[0, 4, p.RESIDUAL]]
        misread = p.gate(base, exact, "png")
        self.assertEqual(misread["scored_cases"], result["scored_cases"] - 1)
        self.assertEqual(misread["misread_cases"], {"pages": 1, "A": 0, "D": 0, "R": 0})
        self.assertIn("image-pdf-letter", misread["cases"]["cli"]["candidate_cases_with_visible_text"])
        for path in p.PATHS:
            exact["rows"]["image-pdf-letter"][path]["spans"] = [[0, len(read), p.RESIDUAL]]
        misread = p.gate(base, exact, "png")
        self.assertNotIn("image-pdf-letter", misread["cases"]["cli"]["candidate_cases_with_visible_text"])
        # So are its restore and its manifest.
        for field, check in (("restore_exact", "candidate_cases_not_restored"),
                             ("manifest_valid", "candidate_cases_with_invalid_manifest")):
            for path in p.PATHS:
                with self.subTest(field=field, path=path):
                    row = exact["rows"]["image-pdf-letter"][path]
                    row[field] = False
                    broken = p.gate(base, exact, "png")
                    self.assertEqual(broken["cases"][path][check], ["image-pdf-letter"])
                    self.assertIn(f"{path} {check}", broken["failed_identity_checks"])
                    row[field] = True
        # A refused misread picture is reported although it is not scored.
        exact["rows"]["image-pdf-letter"]["cli"] = {"refused": "error"}
        self.assertIn("cli refused_cases", p.gate(base, exact, "png")["failed_identity_checks"])
        # A change to PDF output fails the image gate, and both sides must read the same text.
        exact["rows"]["pdf-letter"]["mcp"]["body"] = "changed"
        self.assertEqual(p.gate(base, exact, "png")["cases"]["mcp"]["other_cases_changed"], ["pdf-letter"])
        exact["rows"]["image-pdf-letter"]["text"] = "Dear Mara"
        with self.assertRaises(ValueError):
            p.gate(base, exact, "png")

    def test_capture_checks_the_text_each_path_read(self):
        """Fake producers answer for one document; the capture code around them is real."""
        def run_capture(uid, mcp_text, cli_text, drawn=b"\x00", restore=None, **reply):
            def run(arguments, **options):
                out = subprocess.CompletedProcess(arguments, 0, stdout="", stderr="")
                if arguments[0].name == "host":
                    out.stdout = json.dumps({"body": mcp_text, "entries": [], "restored": mcp_text, "audit": [1, 1, 0],
                                             "metadata": {}, **reply})
                elif arguments[1] == "document":
                    bundle = arguments[-1]
                    for name in ("agent", "owner"):
                        (bundle / name).mkdir(parents=True)
                    kind = arguments[3].suffix[1:]
                    (bundle / "agent/clean.md").write_text(
                        f"# gaze-document safe bundle\n\nSource kind: `{kind}`\n\n---\n\n{cli_text}")
                    (bundle / "agent/report.json").write_text("{}")
                    (bundle / "owner/manifest.json").write_text('{"spans": []}')
                    if restore:
                        (bundle / "owner/session.json").write_text("{}")
                elif arguments[1] == "restore":
                    out.returncode, out.stdout = restore
                else:
                    self.fail(f"unexpected command {arguments}")
                return out

            with tempfile.TemporaryDirectory() as directory:
                work = Path(directory)
                for name in ("gaze", "host", "pdfium"):
                    (work / name).write_bytes(b"")
                empty = p.sha256(b"")
                (work / "build.json").write_text(json.dumps({"revision": "", "binaries": {"gaze": empty, "host": empty}}))
                with (mock.patch.object(p.subprocess, "run", run), mock.patch.dict(p.os.environ),
                      mock.patch.object(p.subprocess, "check_output", return_value="tesseract"),
                      mock.patch.object(p, "observe_controls", return_value={}),
                      mock.patch.object(p, "Rasterizer", return_value=lambda data, lines: (1, [drawn]))):
                    return p.capture(work / "gaze", work / "host", work / "pdfium", [uid])

        picture, text = "image-pdf-value_only", "a.berg@example.invalid"
        row = run_capture(picture, "a.borg", "a.borg")["rows"][picture]
        self.assertEqual((row["text"], row["cli"]["spans"], row["mcp"]["restore_exact"], row["mcp"]["manifest_valid"]),
                         ("a.borg", [], True, True))
        self.assertFalse(run_capture(picture, text, text, restored="other")["rows"][picture]["mcp"]["restore_exact"])
        self.assertFalse(run_capture(picture, text, text, audit=[1, 0, 1])["rows"][picture]["mcp"]["manifest_valid"])
        for restore, exact in ((None, False), ((0, b"a.borg"), True), ((0, b"other"), False), ((4, b"a.borg"), False)):
            with self.subTest(restore=restore):
                row = run_capture(picture, "a.borg", "a.borg", restore=restore)["rows"][picture]
                self.assertEqual(row["cli"]["restore_exact"], exact)
        self.assertNotEqual(run_capture(picture, text, text)["pictures_sha256"],
                            run_capture(picture, text, text, drawn=b"\x01")["pictures_sha256"])
        for uid, mcp_text, cli_text, message in ((picture, "a.borg", text, "cli output"),
                                                 ("pdf-value_only", "a.borg", "a.borg", "mcp output")):
            with self.subTest(uid), self.assertRaisesRegex(ValueError, message):
                run_capture(uid, mcp_text, cli_text)
        with self.assertRaisesRegex(ValueError, "mcp refusal: 'unsupported'"):
            run_capture(picture, "", "a.borg", error="unsupported")

    def test_changed_text_controls_fail(self):
        base = record(self.corpus, gold)
        for field, value in (("daemon_restored", False), ("overwrite_restored", [0, False, ""]),
                             ("overwritten", [0, "", "", False, 0o600])):
            changed = copy.deepcopy(base)
            changed["controls"]["text"][field] = value
            result = p.gate(base, changed, "pdf")
            self.assertEqual(result["text_controls"], {"cases": 1, "changed": ["text"], "not_restored": ["text"]})
            self.assertIn("text controls changed", result["failed_identity_checks"])

    def test_coverage_is_rejected_when_the_body_does_not_rebuild_the_source(self):
        entries = [{"token": "<0a1b2c3d:Email_1>", "raw": "ä@x", "class": "email"}]
        body = "To <0a1b2c3d:Email_1>!"
        self.assertEqual(p.rebuild(body, entries), ("To ä@x!", [[3, 7, "email"]]))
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
