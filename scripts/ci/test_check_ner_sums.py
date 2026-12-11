"""Run scripts/release/test_check_ner_sums.py under `python3 -m unittest discover -s scripts/ci`."""
import importlib.util
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location('test_check_ner_sums', ROOT / 'scripts/release/test_check_ner_sums.py')
tests = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(tests)


def load_tests(loader, standard_tests, pattern):
    standard_tests.addTests(loader.loadTestsFromModule(tests))
    return standard_tests
