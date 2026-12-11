"""Tests for check_ner_sums.py against the real pin in pinned.rs."""
import importlib.util
import io
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("check_ner_sums", HERE / "check_ner_sums.py")
check = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check)

PINNED = check.PINNED.read_text(encoding="utf-8")
FETCH = check.FETCH_SCRIPT.read_text(encoding="utf-8")
EXPECTED = check.pinned_sums(PINNED)


class CheckNerSumsTest(unittest.TestCase):
    def run_main(self, sums, pinned=PINNED, fetch=FETCH):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "sums").write_bytes(sums)
            (root / "pinned.rs").write_text(pinned, encoding="utf-8")
            (root / "fetch.sh").write_text(fetch, encoding="utf-8")
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as err:
                code = check.main([
                    str(root / "sums"),
                    "--pinned", str(root / "pinned.rs"),
                    "--fetch-script", str(root / "fetch.sh"),
                ])
            return code, err.getvalue()

    def test_the_pinned_text_passes(self):
        self.assertEqual(self.run_main(EXPECTED.encode()), (0, ""))
        self.assertEqual(len(EXPECTED.splitlines()), 7)

    def test_a_changed_digest_fails(self):
        first = EXPECTED.split()[0]
        changed = EXPECTED.replace(first, ("0" if first[0] != "0" else "1") + first[1:], 1)
        code, err = self.run_main(changed.encode())
        self.assertEqual(code, 1)
        self.assertIn("unexpected:", err)

    def test_reordered_or_unterminated_lines_fail(self):
        lines = EXPECTED.splitlines(keepends=True)
        self.assertEqual(self.run_main("".join(reversed(lines)).encode())[0], 1)
        self.assertEqual(self.run_main(EXPECTED.rstrip("\n").encode())[0], 1)

    def test_a_fetch_script_on_another_revision_fails(self):
        commit = check._const_str(PINNED, "DAVLAN_NER_HF_COMMIT")
        code, err = self.run_main(EXPECTED.encode(), fetch=FETCH.replace(commit, "0" * 40))
        self.assertEqual(code, 1)
        self.assertIn("HF_COMMIT_SHA", err)

    def test_an_inconsistent_bundle_digest_fails(self):
        bundle = check._const_str(PINNED, "DAVLAN_NER_BUNDLE_SHA256")
        code, err = self.run_main(EXPECTED.encode(), pinned=PINNED.replace(bundle, "0" * 64))
        self.assertEqual(code, 1)
        self.assertIn("DAVLAN_NER_BUNDLE_SHA256", err)

    def test_an_unreadable_pin_is_an_input_error(self):
        code, _ = self.run_main(EXPECTED.encode(), pinned="// no constants\n")
        self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main()
