"""Model-free tests for the release-all runner: plan shape, preflight, run/resume and gate."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location('release_all', HERE / 'release_all.py')
release_all = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release_all)

SPEC_ID = 'gaze-benchmark-v1:' + '0' * 64
PREVIOUS = 'v0.17.0'


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def git(root, *args):
    return subprocess.run(['git', '-c', 'user.name=Example', '-c', 'user.email=dev@example.invalid',
                           '-c', 'commit.gpgsign=false', *args],
                          cwd=root, check=True, capture_output=True, text=True).stdout.strip()


def quiet(function, *args, **kwargs):
    with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
        code = function(*args, **kwargs)
    return code, out.getvalue() + err.getvalue()


class Fixture(unittest.TestCase):
    """A temporary checkout whose synthetic inputs all match the example's shape."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name).resolve() / 'checkout'
        self.root.mkdir()
        self.env = mock.patch.dict(os.environ)
        self.env.start()
        os.environ.pop('CARGO_TARGET_DIR', None)

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def write(self, relative, content):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content if isinstance(content, str) else json.dumps(content))
        return digest(path)

    def inputs(self):
        """Materialize every pinned file of the example inputs with synthetic bytes."""
        value = json.loads((HERE / 'release-all.example.json').read_text())
        value['history']['plan']['sha256'] = self.write(
            value['history']['plan']['path'],
            {'benchmark_spec': {'id': SPEC_ID}, 'current': 'v0.18.0', 'previous': PREVIOUS, 'releases': []})
        for name in ('ner', 'nym'):
            value['models'][name + '_manifest_sha256'] = self.write(
                value['models'][name + '_dir'] + '/SHA256SUMS', f'synthetic {name} manifest\n')
        for options in value['external'].values():
            options['driver']['sha256'] = self.write(options['driver']['path'], '# synthetic driver\n')
            for key in ('previous_scores', 'previous_quality'):
                options[key]['sha256'] = self.write(options[key]['path'], {'synthetic': key})
            for relative in options['data_files']:
                options['data_files'][relative] = self.write(f"{options['data']}/{relative}", 'synthetic data\n')
        self.write('release-inputs.json', value)
        return self.root / 'release-inputs.json'

    def commit(self):
        self.write('.gitignore', 'target/\nout/\n')
        git(self.root, 'init', '-q')
        git(self.root, 'add', '.')
        git(self.root, 'commit', '-q', '-m', 'synthetic')
        return git(self.root, 'rev-parse', 'HEAD')

    def plan(self, candidate='a' * 40, inputs=None):
        return release_all.build_plan(candidate, PREVIOUS, inputs or self.inputs(), self.root / 'out',
                                      root=self.root)


class PlanTest(Fixture):
    def test_plan_orders_every_benchmark_as_argv_lists(self):
        plan = self.plan()
        ids = [item['id'] for item in plan['steps']]
        self.assertEqual(ids, [
            'freshness', 'setup-policy', 'capture', 'rescore-v1', 'rescore-v2', 'rescore-v3', 'rescore-v4',
            'history', 'external-receipt-sealed', 'external-receipt-piibench-commercial',
            'external-receipt-pii-trace', 'presidio-research', 'new-exposure', 'agentic-gate-v1',
            'agentic-gate-v2', 'external-gate-sealed', 'external-gate-piibench-commercial',
            'external-gate-pii-trace'])
        for item in plan['steps']:
            self.assertIsInstance(item['argv'], list)
            self.assertTrue(all(isinstance(arg, str) for arg in item['argv']))
            self.assertTrue(item['outputs'])
            self.assertIn(item['role'], ('gate', 'report', 'prerequisite'))
        roles = {item['id']: item['role'] for item in plan['steps']}
        self.assertEqual({key for key, role in roles.items() if role == 'report'},
                         {'freshness', 'presidio-research', 'new-exposure'})
        self.assertEqual({key for key, role in roles.items() if role == 'gate'}, set(release_all.GATE_READERS))
        steps = {item['id']: item for item in plan['steps']}
        capture = steps['capture']['argv']
        self.assertIn('scripts/bench/run_no_opf_benchmark.py', capture)
        for flag in ('full', '--release', '--no-download', '--no-cache'):
            self.assertIn(flag, capture)
        self.assertEqual(capture[capture.index('--seed') + 1], '20260710')
        self.assertNotIn('--scored-labels', capture)  # capture once; contracts are replays
        record = steps['rescore-v1']['argv'][steps['rescore-v1']['argv'].index('scripts/bench/rescore.py') + 1]
        for number in (1, 2, 3, 4):
            self.assertIn(record, steps[f'rescore-v{number}']['argv'])
        self.assertNotIn('--scored-labels', steps['rescore-v1']['argv'])
        self.assertIn('docs/reference/benchmarks/scored-labels-v2.json', steps['rescore-v2']['argv'])
        self.assertIn('--execute', steps['history']['argv'])
        for name in release_all.EXTERNAL_SETS:
            argv = steps[f'external-receipt-{name}']['argv']
            self.assertEqual(argv[argv.index('--benchmark') + 1], name)
        self.assertEqual(steps['agentic-gate-v1']['completed_exit_codes'], [0, 1, 2])

    def test_plan_refuses_a_short_candidate_and_an_unpinned_input(self):
        inputs = self.inputs()
        with self.assertRaises(release_all.RefusedError):
            release_all.build_plan('abc', PREVIOUS, inputs, self.root / 'out', root=self.root)
        value = json.loads(inputs.read_text())
        value['history']['plan'] = {'path': 'x.json'}
        inputs.write_text(json.dumps(value))
        with self.assertRaises(release_all.RefusedError):
            self.plan(inputs=inputs)


class CheckTest(Fixture):
    def check(self, candidate):
        return quiet(release_all.plan_command, candidate, PREVIOUS, self.root / 'release-inputs.json',
                     self.root / 'out', check=True, root=self.root)

    def test_check_passes_on_a_clean_exact_candidate(self):
        self.inputs()
        head = self.commit()
        code, output = self.check(head)
        self.assertEqual(code, 0, output)
        self.assertIn(SPEC_ID, output)
        self.assertTrue((self.root / 'out/plan.json').is_file())

    def test_check_refuses_a_dirty_tree(self):
        self.inputs()
        head = self.commit()
        self.write('untracked.txt', 'dirty\n')
        code, output = self.check(head)
        self.assertEqual(code, 2)
        self.assertIn('dirty', output)
        self.assertFalse((self.root / 'out/plan.json').exists())

    def test_check_refuses_a_wrong_head(self):
        self.inputs()
        self.commit()
        code, output = self.check('b' * 40)
        self.assertEqual(code, 2)
        self.assertIn('not the candidate', output)

    def test_check_refuses_a_missing_pinned_input(self):
        inputs = self.inputs()
        value = json.loads(inputs.read_text())
        head = self.commit()
        # The example keeps pinned inputs under ignored target/, so the tree stays clean.
        (self.root / value['external']['sealed']['previous_scores']['path']).unlink()
        code, output = self.check(head)
        self.assertEqual(code, 2)
        self.assertIn('pinned input is missing', output)

    def test_check_refuses_a_history_plan_without_a_valid_spec_id(self):
        inputs = self.inputs()
        value = json.loads(inputs.read_text())
        plan = value['history']['plan']
        plan['sha256'] = self.write(plan['path'], {'benchmark_spec': {'id': 'not-a-spec'}, 'current': 'v0.18.0',
                                                   'previous': PREVIOUS, 'releases': []})
        self.write('release-inputs.json', value)
        head = self.commit()
        code, output = self.check(head)
        self.assertEqual(code, 2)
        self.assertIn('no valid benchmark specification ID', output)

    def test_check_refuses_a_changed_pinned_input(self):
        inputs = self.inputs()
        value = json.loads(inputs.read_text())
        self.write(value['external']['pii-trace']['data'] + '/train.parquet', 'changed synthetic data\n')
        head = self.commit()
        code, output = self.check(head)
        self.assertEqual(code, 2)
        self.assertIn('SHA-256 differs', output)


class RunTest(Fixture):
    """Stub `python -c` steps exercise run and resume without a benchmark."""

    def stub_plan(self, steps):
        inputs = self.inputs()
        head = self.commit()
        plan = self.plan(candidate=head, inputs=inputs)
        out = Path(plan['output'])
        plan['steps'] = [release_all.step(step_id, 'prerequisite', None, [sys.executable, '-c', code],
                                          self.root, [out / f'{step_id}.txt'])
                         for step_id, code in steps]
        path = out / 'plan.json'
        release_all.write_json(path, plan)
        return path, out

    @staticmethod
    def writer(name, extra=''):
        return (f'import pathlib,sys; p=pathlib.Path("out/{name}.txt"); '
                f'p.write_text(p.read_text()+"x" if p.exists() else "x"); '
                f'pathlib.Path("out/calls").open("a").write("{name}\\n"){extra}')

    def calls(self, out):
        path = out / 'calls'
        return path.read_text().split() if path.exists() else []

    def test_success_writes_receipts_without_stdout(self):
        plan, out = self.stub_plan([('one', self.writer('one') + '; print("bench" + "mark-output-text")'),
                                    ('two', self.writer('two'))])
        code, _ = quiet(release_all.run_command, plan)
        self.assertEqual(code, 0)
        receipt = json.loads((out / 'steps/one.json').read_text())
        self.assertEqual(receipt['exit_code'], 0)
        self.assertEqual(receipt['outputs'], {str(out / 'one.txt'): digest(out / 'one.txt')})
        self.assertIsInstance(receipt['duration_seconds'], float)
        self.assertNotIn('benchmark-output-text', json.dumps(receipt))
        self.assertIn('benchmark-output-text', (out / 'logs/one.log').read_text())
        self.assertEqual(self.calls(out), ['one', 'two'])

    def test_stops_at_the_first_failure(self):
        plan, out = self.stub_plan([('one', self.writer('one')), ('two', self.writer('two') + '; sys.exit(3)'),
                                    ('three', self.writer('three'))])
        code, output = quiet(release_all.run_command, plan)
        self.assertEqual(code, 1)
        self.assertIn('two', output)
        self.assertEqual(self.calls(out), ['one', 'two'])
        self.assertEqual(json.loads((out / 'steps/two.json').read_text())['exit_code'], 3)
        self.assertFalse((out / 'steps/three.json').exists())

    def test_missing_declared_output_is_a_failure(self):
        plan, out = self.stub_plan([('one', 'pass'), ('two', self.writer('two'))])
        code, _ = quiet(release_all.run_command, plan)
        self.assertEqual(code, 1)
        self.assertFalse((out / 'steps/two.json').exists())

    def test_resume_skips_verified_steps(self):
        plan, out = self.stub_plan([('one', self.writer('one')), ('two', self.writer('two') + '; sys.exit(3)')])
        quiet(release_all.run_command, plan)
        # Repair the failing step in place; its argv changes, so its receipt no longer matches.
        value = json.loads(plan.read_text())
        value['steps'][1] = release_all.step('two', 'prerequisite', None,
                                             [sys.executable, '-c', self.writer('two')], self.root,
                                             [out / 'two.txt'])
        release_all.write_json(plan, value)
        code, output = quiet(release_all.run_command, plan)
        self.assertEqual(code, 0)
        self.assertIn('skip one', output)
        self.assertEqual(self.calls(out), ['one', 'two', 'two'])

    def test_tampered_output_reruns_that_step_and_every_later_one(self):
        plan, out = self.stub_plan([('one', self.writer('one')), ('two', self.writer('two')),
                                    ('three', self.writer('three'))])
        quiet(release_all.run_command, plan)
        (out / 'two.txt').write_text('tampered')
        code, output = quiet(release_all.run_command, plan)
        self.assertEqual(code, 0)
        self.assertIn('skip one', output)
        self.assertEqual(self.calls(out), ['one', 'two', 'three', 'two', 'three'])
        receipt = json.loads((out / 'steps/two.json').read_text())
        self.assertEqual(receipt['outputs'][str(out / 'two.txt')], digest(out / 'two.txt'))

    def test_run_refuses_a_dirty_tree(self):
        plan, out = self.stub_plan([('one', self.writer('one'))])
        self.write('untracked.txt', 'dirty\n')
        code, _ = quiet(release_all.run_command, plan)
        self.assertEqual(code, 2)
        self.assertEqual(self.calls(out), [])


class GateTest(Fixture):
    """Synthetic outputs in the gate scripts' own verdict shapes, with real receipts."""

    CONTENT = {
        '/release-readiness-status.json': {'passed': True},
        '/scorecard-v4.json': {'benchmark_spec': {'id': SPEC_ID}},
        '/history.json': {'benchmark_spec': {'id': SPEC_ID}, 'releases': {PREVIOUS: {'status': 'available'}}},
    }

    def setUp(self):
        super().setUp()
        self.plan_value = self.plan()
        self.out = Path(self.plan_value['output'])

    def content(self, item, path):
        for suffix, value in self.CONTENT.items():
            if path.endswith(suffix):
                return value
        if item['id'].startswith('agentic-gate'):
            return {'verdict': 'pass', 'config': 'policy-file'}
        if item['id'].startswith('external-gate'):
            return {'gate': {'verdict': 'pass', 'reason': 'net_bytes_improved'}}
        return {'synthetic': True}

    def complete(self, skip=(), overrides=None, exit_codes=None):
        overrides, exit_codes = overrides or {}, exit_codes or {}
        for item in self.plan_value['steps']:
            if item['id'] in skip:
                continue
            for path in item['outputs']:
                Path(path).parent.mkdir(parents=True, exist_ok=True)
                Path(path).write_text(json.dumps(overrides.get(item['id'], self.content(item, path))))
            release_all.write_json(release_all.receipt_path(self.plan_value, item), {
                'schema_version': 1, 'id': item['id'], 'argv': item['argv'], 'cwd': item['cwd'],
                'exit_code': exit_codes.get(item['id'], 0), 'duration_seconds': 0.0, 'log': 'synthetic',
                'outputs': {path: digest(path) for path in item['outputs']}})
        path = self.out / 'plan.json'
        release_all.write_json(path, self.plan_value)
        return path

    def gate(self, plan):
        code, output = quiet(release_all.gate_command, plan)
        return code, output, json.loads((self.out / 'gate.json').read_text())

    def test_all_pass_exits_zero(self):
        code, output, result = self.gate(self.complete())
        self.assertEqual(code, 0, output)
        self.assertEqual(result['decision'], 'pass')
        statuses = {row['step']: row['status'] for row in result['rows']}
        self.assertEqual({statuses[key] for key in release_all.GATE_READERS}, {'pass'})
        self.assertEqual({statuses[key] for key in release_all.REPORT_STEPS}, {'report'})
        self.assertIn('| Benchmark | Role | Status | Detail |', (self.out / 'gate.md').read_text())

    def test_one_fail_requires_a_decision(self):
        plan = self.complete(overrides={'external-gate-sealed': {
            'gate': {'verdict': 'fail', 'reason': 'per_set_regression'}}}, exit_codes={'external-gate-sealed': 2})
        code, output, result = self.gate(plan)
        self.assertNotEqual(code, 0)
        self.assertIn('decision required: external-gate-sealed (fail)', output)

    def test_not_comparable_is_not_a_pass(self):
        plan = self.complete(overrides={'agentic-gate-v2': {'verdict': 'not_comparable', 'differing': []}},
                             exit_codes={'agentic-gate-v2': 2})
        code, output, _ = self.gate(plan)
        self.assertNotEqual(code, 0)
        self.assertIn('agentic-gate-v2 (fail)', output)

    def test_missing_step_is_unavailable(self):
        code, output, result = self.gate(self.complete(skip={'external-gate-sealed'}))
        self.assertNotEqual(code, 0)
        self.assertIn('external-gate-sealed (unavailable)', output)
        self.assertEqual(result['decision'], 'decision required')

    def test_unreadable_or_changed_output_is_unavailable(self):
        plan = self.complete()
        (self.out / 'gates/agentic-v1.json').write_text('{"verdict": "pass", "tampered": true}')
        code, output, _ = self.gate(plan)
        self.assertNotEqual(code, 0)
        self.assertIn('agentic-gate-v1 (unavailable)', output)

    def test_pass_verdict_with_a_failed_exit_is_unavailable(self):
        code, output, _ = self.gate(self.complete(exit_codes={'external-gate-sealed': 1}))
        self.assertNotEqual(code, 0)
        self.assertIn('external-gate-sealed (unavailable)', output)

    def test_report_row_mislabelled_as_gating_is_not_a_pass(self):
        steps = {item['id']: item for item in self.plan_value['steps']}
        steps['freshness']['role'] = 'gate'
        code, output, _ = self.gate(self.complete())
        self.assertNotEqual(code, 0)
        self.assertIn('freshness (unavailable)', output)

    def test_gating_row_relabelled_as_report_is_not_a_pass(self):
        steps = {item['id']: item for item in self.plan_value['steps']}
        steps['capture']['role'] = 'report'
        code, output, _ = self.gate(self.complete())
        self.assertNotEqual(code, 0)
        self.assertIn('capture (unavailable)', output)

    def test_a_failed_report_row_does_not_block(self):
        code, output, result = self.gate(self.complete(skip={'presidio-research'}))
        self.assertEqual(code, 0, output)
        row = next(row for row in result['rows'] if row['step'] == 'presidio-research')
        self.assertEqual((row['status'], row['detail']), ('report', 'not available'))


if __name__ == '__main__':
    unittest.main()
