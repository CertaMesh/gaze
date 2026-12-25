#!/usr/bin/env python3
"""Run every release benchmark on the exact candidate and gate it against the previous release.

  python3 scripts/release/release_all.py plan --candidate <sha> --previous v0.17.0 \\
      --inputs <inputs.json> --output target/release-all/<version> --check
  python3 scripts/release/release_all.py run --plan target/release-all/<version>/plan.json
  python3 scripts/release/release_all.py gate --plan target/release-all/<version>/plan.json

`plan` writes an ordered list of argv steps. Every step calls an existing
benchmark, receipt or gate script; this runner never computes a benchmark
result itself. `run` executes the steps serially, stops at the first failure
and resumes only steps whose receipt and output hashes still verify. `gate`
reads the gate scripts' own verdict fields and exits 0 only when every gating
row passes. A missing, failed or unreadable gating row is unavailable, never a
pass.

Every receipt records the identity of the plan it ran under: a hash of the whole
plan, including the candidate, the previous release and every pinned input
hash. `run` resumes and `gate` decides only from receipts of the current plan,
so a new candidate planned into the same directory never inherits another
plan's results, and `gate` also refuses when a pinned input has since changed.
A receipt also records the hashes of the upstream outputs its step read (any
earlier step output named in its argv). A step's evidence holds only while its
own outputs and that whole upstream chain still verify, so a rerun upstream
step, even one interrupted before its consumers reran, never lets an older
downstream verdict certify the new bytes. `run` and every `gate` invocation
first remove the previous decision files; a refused gate replaces them with a
refused decision. `plan` marks its output directory as a run directory and
writes the plan there as plan.json; `run` and `gate` accept a plan only at that
place, remove that directory's decision files before reading the plan, and
publish a refused decision there when it cannot be read or is malformed. A plan path outside a marked run directory is refused
without touching anything.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
SCHEMA_VERSION = 1
SEED = '20260710'
BENCH = ['uv', 'run', '--project', 'scripts/bench', '--locked', 'python']
# Contracts v1 and v2 are the release gates; v3 and v4 (the headline) are
# rescored from the same record for publication only.
GATED_CONTRACTS = (1, 2)
RESCORED_CONTRACTS = (1, 2, 3, 4)
EXTERNAL_SETS = ('sealed', 'piibench-commercial', 'pii-trace')
HEX40 = re.compile(r'[0-9a-f]{40}')
HEX64 = re.compile(r'[0-9a-f]{64}')
TAG = re.compile(r'v\d+\.\d+\.\d+')
SPEC_ID = re.compile(r'gaze-benchmark-v1:[0-9a-f]{64}')
PLAN_FILE = 'plan.json'
RUN_MARKER = '.gaze-release-all-run'
DECISION_FILES = ('gate.json', 'gate.md')


class RefusedError(ValueError):
    """A plan, preflight or gate input that the runner refuses."""


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open('rb') as source:
        for block in iter(lambda: source.read(1 << 20), b''):
            digest.update(block)
    return digest.hexdigest()


def write_json(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + '.tmp')
    temporary.write_text(json.dumps(value, indent=2) + '\n', encoding='utf-8')
    temporary.replace(path)


# --- plan -------------------------------------------------------------------

def _field(value, *keys):
    for key in keys:
        if not isinstance(value, dict) or key not in value:
            raise RefusedError(f'inputs: missing {".".join(keys)}')
        value = value[key]
    return value


def _string(value, *keys):
    result = _field(value, *keys)
    if not isinstance(result, str) or not result:
        raise RefusedError(f'inputs: {".".join(keys)} must be a nonempty string')
    return result


def _pin(root, value, *keys):
    pin = _field(value, *keys)
    if (not isinstance(pin, dict) or set(pin) != {'path', 'sha256'} or not isinstance(pin['path'], str)
            or not isinstance(pin['sha256'], str) or not HEX64.fullmatch(pin['sha256'])):
        raise RefusedError(f'inputs: {".".join(keys)} must be {{"path", "sha256"}} with a SHA-256')
    return {'path': str(root / pin['path']), 'sha256': pin['sha256']}


def step(step_id, role, benchmark, argv, cwd, outputs, *, completed=(0,)):
    """One executable step; `role` is gate, report or prerequisite.

    `completed` lists the exit codes after which the step's declared outputs
    hold its result. A gate script exits non-zero after writing a fail or
    not-comparable verdict; that is a recorded verdict, not a stopped run.
    """
    return {'id': step_id, 'role': role, 'benchmark': benchmark, 'argv': [str(arg) for arg in argv],
            'cwd': str(cwd), 'outputs': [str(path) for path in outputs],
            'completed_exit_codes': list(completed)}


def build_plan(candidate, previous, inputs_path, output, root=ROOT):
    """Resolve the inputs into an ordered, argv-only plan. No command runs here."""
    if not HEX40.fullmatch(candidate):
        raise RefusedError('--candidate must be a full 40-hex commit')
    if not TAG.fullmatch(previous):
        raise RefusedError('--previous must be a release tag such as v0.17.0')
    root, output, inputs_path = Path(root).resolve(), Path(output).resolve(), Path(inputs_path).resolve()
    try:
        inputs = json.loads(inputs_path.read_text(encoding='utf-8'))
    except (OSError, ValueError) as error:
        raise RefusedError(f'inputs: cannot read {inputs_path.name}') from error
    if _field(inputs, 'schema_version') != 1:
        raise RefusedError('inputs: schema_version must be 1')
    pins = []

    def path(*keys):
        return root / _string(inputs, *keys)

    def interpreter(value, *keys):
        name = _string(value, *keys)  # a bare name resolves on PATH, a path against the checkout
        return str(root / name) if '/' in name else name

    def pinned(*keys):
        pin = _pin(root, inputs, *keys)
        pins.append(pin)
        return pin['path']

    dataset = inputs.get('dataset')
    dataset_args = ['--dataset', root / dataset] if dataset else []
    models = {}
    for name in ('ner', 'nym'):
        models[name] = path('models', name + '_dir')
        digest = _string(inputs, 'models', name + '_manifest_sha256')
        if not HEX64.fullmatch(digest):
            raise RefusedError(f'inputs: models.{name}_manifest_sha256 must be a SHA-256')
        pins.append({'path': str(models[name] / 'SHA256SUMS'), 'sha256': digest})
    history_plan = pinned('history', 'plan')
    history = path('history', 'output')

    policy = output / 'policy.toml'
    capture = output / 'capture/full'
    record = capture / 'observations-v1.jsonl.gz'
    base = history / previous
    base_record = base / 'observations-v1.jsonl.gz'
    reports, gates, external = output / 'reports', output / 'gates', output / 'external'
    binary = root / 'target/release/examples/clean_for_bench'
    steps = [
        step('freshness', 'report', 'Competitor source freshness',
             [*BENCH, 'scripts/bench/compare/freshness.py',
              '--report', 'docs/reference/benchmarks/comparison.json',
              '--output', reports / 'competitor-freshness.json'],
             root, [reports / 'competitor-freshness.json']),
        step('setup-policy', 'prerequisite', None,
             ['cargo', 'run', '--locked', '-p', 'gaze-cli', '--', 'setup', '--non-interactive', '--force',
              '--policy-out', policy],
             root, [policy]),
        # The candidate is captured fresh, once; every contract is a replay of this record.
        step('capture', 'gate', 'Own corpus C/A/D/R release readiness',
             [*BENCH, 'scripts/bench/run_no_opf_benchmark.py', 'full', '--seed', SEED, '--no-download',
              '--no-cache', '--release', '--policy', policy, '--output-dir', output / 'capture',
              *dataset_args],
             root, [record, capture / 'scorecard-v4.json', capture / 'release-readiness-status.json']),
    ]
    for number in RESCORED_CONTRACTS:
        contract = [] if number == 1 else [
            '--scored-labels', f'docs/reference/benchmarks/scored-labels-v{number}.json']
        if number >= 3:
            contract += ['--agentic-scored-labels', 'docs/reference/benchmarks/scored-labels-agentic.json']
        steps.append(step(f'rescore-v{number}', 'prerequisite', None,
                          [*BENCH, 'scripts/bench/rescore.py', record, *contract,
                           '--output', capture / f'scorecard-v{number}-rescore.json'],
                          root, [capture / f'scorecard-v{number}-rescore.json']))
    # Previous release under the same specification; verified reuse or a fresh measurement.
    steps.append(step('history', 'gate', f'Previous release {previous} under the same specification',
                      [*BENCH, 'scripts/bench/benchmark_history.py', history_plan, '--output', history,
                       '--execute', *dataset_args],
                      root, [history / 'history.json', base_record,
                             *(base / f'scorecard-v{number}.json' for number in GATED_CONTRACTS)]))
    # A previous release can be measured before the candidate is frozen. Keep
    # the scoring checkout separate from the runtime that produced the bytes.
    harness = path('external_harness_root') if 'external_harness_root' in inputs else root
    sets = {}
    for name in EXTERNAL_SETS:
        options = _field(inputs, 'external', name)
        python = interpreter(options, 'python')
        driver = _pin(root, options, 'driver')
        pins.append(driver)
        sets[name] = {'python': python, 'scores': pinned('external', name, 'previous_scores'),
                      'quality': pinned('external', name, 'previous_quality')}
        data = root / _string(options, 'data')
        files = _field(options, 'data_files')
        if not isinstance(files, dict) or not files:
            raise RefusedError(f'inputs: external.{name}.data_files must pin every driver input')
        for relative, digest in files.items():
            if not isinstance(digest, str) or not HEX64.fullmatch(digest):
                raise RefusedError(f'inputs: external.{name}.data_files values must be SHA-256s')
            pins.append({'path': str(data / relative), 'sha256': digest})
        predictions = options.get('predictions_dir')
        if name != 'sealed' and not predictions:
            raise RefusedError(f'inputs: external.{name}.predictions_dir is required')
        scores, quality = external / f'{name}-scores.json', external / f'{name}-quality.json'
        steps.append(step(f'external-receipt-{name}', 'prerequisite', None,
                          [python, '-I', harness / 'scripts/bench/external_quality_receipt.py', '--benchmark', name,
                           '--driver', driver['path'], '--driver-sha256', driver['sha256'],
                           '--harness-root', harness, '--runtime-root', root, '--binary', binary,
                           '--policy', policy, '--model-dir', models['ner'],
                           '--nym-model-dir', models['nym'], '--data', data,
                           '--driver-output', scores, '--quality-output', quality,
                           *(['--predictions-dir', root / predictions] if predictions else [])],
                          harness, [scores, quality]))
    presidio = _field(inputs, 'presidio_research')
    steps.append(step('presidio-research', 'report', 'Presidio Research reproduction',
                      [interpreter(presidio, 'python'), 'scripts/bench/compare/theirbench/presidio_research_repro.py',
                       '--checkout', root / _string(presidio, 'checkout'),
                       '--openmed-model', root / _string(presidio, 'openmed_model'),
                       '--output', reports / 'presidio-research-repro.json'],
                      root, [reports / 'presidio-research-repro.json']))
    steps.append(step('new-exposure', 'report', f'New exposure against {previous}',
                      [*BENCH, 'scripts/bench/leak_diff.py', '--base-record', base_record,
                       '--candidate-record', record, '--config', 'policy-file',
                       '--output', reports / 'new-exposure.json'],
                      root, [reports / 'new-exposure.json']))
    # Verdict steps run after every measurement, so one failed gate cannot hide another benchmark.
    for number in GATED_CONTRACTS:
        steps.append(step(f'agentic-gate-v{number}', 'gate', f'Rule gate, contract v{number}, against {previous}',
                          [*BENCH, 'scripts/bench/agentic_layers.py', 'gate',
                           '--base', base / f'scorecard-v{number}.json',
                           '--candidate', capture / f'scorecard-v{number}-rescore.json',
                           '--base-record', base_record, '--candidate-record', record,
                           '--refusal-contract', '2', '--output', gates / f'agentic-v{number}.json'],
                          root, [gates / f'agentic-v{number}.json'], completed=(0, 1, 2)))
    for name in EXTERNAL_SETS:
        steps.append(step(f'external-gate-{name}', 'gate', f'External {name} against {previous}',
                          [sets[name]['python'], 'scripts/bench/external_release_gate.py',
                           '--base-scores', sets[name]['scores'], '--base-quality', sets[name]['quality'],
                           '--candidate-scores', external / f'{name}-scores.json',
                           '--candidate-quality', external / f'{name}-quality.json',
                           '--output', gates / f'external-{name}.json'],
                          root, [gates / f'external-{name}.json'], completed=(0, 2)))
    return {'schema_version': SCHEMA_VERSION, 'kind': 'gaze-release-all-plan', 'candidate': candidate,
            'previous': previous, 'root': str(root), 'output': str(output),
            'inputs': {'path': str(inputs_path), 'sha256': sha256(inputs_path)},
            'history_plan': history_plan,
            'external_harness': str(harness),
            'pins': pins, 'steps': steps}


def plan_identity(plan):
    """The hash of the whole plan; any change to its candidate, inputs or steps changes it."""
    canonical = json.dumps(plan, sort_keys=True, separators=(',', ':'), ensure_ascii=True)
    return hashlib.sha256(canonical.encode('utf-8')).hexdigest()


# --- preflight --------------------------------------------------------------

def _git(root, *args):
    return subprocess.run(['git', *args], cwd=root, check=True, capture_output=True, text=True).stdout


def pin_problems(plan):
    problems = []
    for pin in [plan['inputs'], *plan['pins']]:
        path = Path(pin['path'])
        if not path.is_file():
            problems.append(f'pinned input is missing: {path}')
        elif sha256(path) != pin['sha256']:
            problems.append(f'pinned input SHA-256 differs: {path}')
    if not problems:
        root = Path(plan['root'])
        harness = Path(plan['external_harness'])
        try:
            inputs = json.loads(Path(plan['inputs']['path']).read_text())
            revision = _git(harness, 'rev-parse', 'HEAD').strip()
            if Path(_git(harness, 'rev-parse', '--show-toplevel').strip()) != harness.resolve() or \
                    _git(harness, 'status', '--porcelain').strip():
                problems.append('external harness must be a clean checkout root')
            scorer = harness / 'scripts/bench/gaze_bench_score.py'
            if not scorer.is_file() or scorer.is_symlink():
                problems.append('external harness scorer missing or linked')
            wrapper = sha256(harness / 'scripts/bench/external_quality_receipt.py')
            history = json.loads(Path(plan['history_plan']).read_text())
            previous, = [job['subject']['revision'] for job in history['releases']
                         if job['version'] == plan['previous']]
            if not HEX40.fullmatch(previous):
                problems.append('invalid previous runtime revision')
            for name in EXTERNAL_SETS:
                options = inputs['external'][name]
                receipt = json.loads((root / options['previous_quality']['path']).read_text())
                expected = {'harness_revision': revision, 'runtime_revision': previous, 'wrapper_sha256': wrapper,
                            'driver_sha256': options['driver']['sha256'],
                            'driver_output_sha256': options['previous_scores']['sha256'],
                            'inputs_sha256': options['data_files'],
                            **{key: inputs['models'][key] for key in ('ner_manifest_sha256', 'nym_manifest_sha256')}}
                if receipt['benchmark'] != name or any(receipt['receipts'][k] != v for k, v in expected.items()):
                    problems.append(f'{name}: previous external measurement inputs differ')
        except (OSError, KeyError, ValueError, TypeError, subprocess.CalledProcessError):
            problems.append('cannot verify external harness and previous receipts')
    return problems


def preflight(plan):
    """Model-free checks; returns (problems, pinned spec ID or None)."""
    root = Path(plan['root'])
    problems = []
    if 'CARGO_TARGET_DIR' in os.environ:
        problems.append('CARGO_TARGET_DIR is set; producer builds require the checkout target/')
    try:
        if _git(root, 'status', '--porcelain', '--untracked-files=normal').strip():
            problems.append('the git tree is dirty (keep the output under an ignored path such as target/)')
        head = _git(root, 'rev-parse', 'HEAD').strip()
        if head != plan['candidate']:
            problems.append(f'HEAD is {head}, not the candidate {plan["candidate"]}')
    except (OSError, subprocess.CalledProcessError):
        problems.append('cannot read the git state of the checkout')
    problems.extend(pin_problems(plan))
    spec = None
    try:
        history = json.loads(Path(plan['history_plan']).read_text(encoding='utf-8'))
        spec = history['benchmark_spec']['id']
        if not isinstance(spec, str) or not SPEC_ID.fullmatch(spec):
            problems.append('the history plan pins no valid benchmark specification ID')
            spec = None
        if plan['previous'] not in (history['current'], history['previous']):
            problems.append(f'the history plan does not measure {plan["previous"]}')
    except (OSError, ValueError, KeyError, TypeError):
        problems.append('the history plan has no readable benchmark_spec, current and previous')
    return problems, spec


def refuse(problems):
    for problem in problems:
        print(f'refused: {problem}', file=sys.stderr)
    return 2


def plan_command(candidate, previous, inputs, output, check=False, root=ROOT):
    try:
        plan = build_plan(candidate, previous, inputs, output, root=root)
    except RefusedError as error:
        return refuse([str(error)])
    if check:
        problems, spec = preflight(plan)
        if problems:
            return refuse(problems)
        print(f'preflight passed for {candidate}')
        print(f'benchmark spec (pinned by the history plan): {spec}')
    target = write_plan(plan)
    print(f'wrote {target} with {len(plan["steps"])} steps')
    return 0


# --- run --------------------------------------------------------------------

def write_plan(plan):
    """Mark the output directory as a run directory and write its one plan."""
    output = Path(plan['output'])
    output.mkdir(parents=True, exist_ok=True)
    (output / RUN_MARKER).write_text('gaze release-all run directory\n', encoding='utf-8')
    target = output / PLAN_FILE
    write_json(target, plan)
    return target


def run_directory(plan_path):
    """The run directory this plan path names, or None when it is not <marked run directory>/plan.json."""
    path = Path(plan_path).absolute()
    if path.name == PLAN_FILE and (path.parent / RUN_MARKER).is_file():
        return path.parent.resolve()
    return None


def _strings(value):
    return isinstance(value, list) and all(isinstance(entry, str) for entry in value)


def _pin_shape(value):
    return isinstance(value, dict) and isinstance(value.get('path'), str) and isinstance(value.get('sha256'), str)


def _step_shape(item):
    return (isinstance(item, dict) and isinstance(item.get('id'), str) and isinstance(item.get('role'), str)
            and _strings(item.get('argv')) and isinstance(item.get('cwd'), str) and _strings(item.get('outputs'))
            and isinstance(item.get('completed_exit_codes'), list)
            and all(type(code) is int for code in item['completed_exit_codes']))


def load_plan(path, directory):
    """The plan in `directory`, validated by type before any field is used."""
    try:
        plan = json.loads(Path(path).read_text(encoding='utf-8'))
    except (OSError, ValueError) as error:
        raise RefusedError(f'cannot read plan {path}') from error
    if not isinstance(plan, dict) or plan.get('kind') != 'gaze-release-all-plan' \
            or plan.get('schema_version') != SCHEMA_VERSION:
        raise RefusedError('not a release-all plan')
    if not (all(isinstance(plan.get(key), str) for key in ('candidate', 'previous', 'root', 'output', 'history_plan', 'external_harness'))
            and _pin_shape(plan.get('inputs')) and isinstance(plan.get('pins'), list)
            and all(_pin_shape(pin) for pin in plan['pins'])
            and isinstance(plan.get('steps'), list) and all(_step_shape(item) for item in plan['steps'])):
        raise RefusedError('the plan is malformed')
    if Path(plan['output']).resolve() != directory:
        raise RefusedError('the plan names another output directory than the one it is in')
    ids = [item['id'] for item in plan['steps']]
    if len(ids) != len(set(ids)) or not all(re.fullmatch(r'[a-z0-9-]+', i) for i in ids):
        raise RefusedError('plan step ids must be unique lowercase names')
    return plan


def open_plan(plan_path):
    """(plan, None), or (None, exit code) after a refusal.

    A plan path outside a marked run directory is refused before anything is
    written. Inside one, both published decision files are removed before the
    plan is read at all, so no read, parse or validation failure, expected or
    not, can leave an earlier decision standing; a refusal then publishes a
    refused decision there.
    """
    directory = run_directory(plan_path)
    if directory is None:
        return None, refuse([f'{plan_path} is not the {PLAN_FILE} of a run directory written by `plan`'])
    for name in DECISION_FILES:
        (directory / name).unlink(missing_ok=True)
    try:
        return load_plan(plan_path, directory), None
    except RefusedError as error:
        write_decision(directory, 'refused', [], [str(error)])
        return None, refuse([str(error)])


def receipt_path(plan, item):
    return Path(plan['output']) / 'steps' / f'{item["id"]}.json'


def read_receipt(plan, item):
    """The step's receipt when it ran under this exact plan and matches this step, else None."""
    try:
        receipt = json.loads(receipt_path(plan, item).read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return None
    if (not isinstance(receipt, dict) or receipt.get('plan_identity') != plan_identity(plan)
            or receipt.get('argv') != item['argv'] or receipt.get('cwd') != item['cwd']
            or not isinstance(receipt.get('outputs'), dict) or set(receipt['outputs']) != set(item['outputs'])):
        return None
    return receipt


def output_verified(receipt, path):
    recorded = receipt['outputs'].get(path)
    return recorded is not None and Path(path).is_file() and sha256(path) == recorded


def upstream(plan, item):
    """The earlier steps that produce an output this step reads, named in its argv."""
    argv, found = set(item['argv']), []
    for other in plan['steps']:
        if other['id'] == item['id']:
            return found
        if argv.intersection(other['outputs']):
            found.append(other)
    return found


def upstream_digests(plan, item):
    """The current bytes of every upstream output this step reads."""
    return {path: (sha256(path) if Path(path).is_file() else None)
            for other in upstream(plan, item) for path in other['outputs']}


def evidence_problem(plan, item, cache):
    """None while the step's receipt, its outputs and its whole upstream chain still verify."""
    if item['id'] in cache:
        return cache[item['id']]
    receipt = read_receipt(plan, item)
    if receipt is None:
        problem = 'no receipt for this plan step'
    elif receipt.get('exit_code') not in item['completed_exit_codes']:
        problem = f'exit {receipt.get("exit_code")}'
    elif not all(output_verified(receipt, path) for path in item['outputs']):
        problem = f'exit {receipt.get("exit_code")}; output missing or changed'
    else:
        problem, expected = None, {}
        for other in upstream(plan, item):
            other_problem = evidence_problem(plan, other, cache)
            if other_problem is not None:
                problem = f'upstream {other["id"]}: {other_problem}'
                break
            # Verified above, so the upstream receipt's digests are the current bytes.
            expected.update(read_receipt(plan, other)['outputs'])
        if problem is None and receipt.get('upstream') != expected:
            problem = 'upstream output changed since this step ran'
    cache[item['id']] = problem
    return problem


def step_verified(plan, item, cache):
    return evidence_problem(plan, item, cache) is None and read_receipt(plan, item).get('exit_code') == 0


def execute(plan, item):
    output = Path(plan['output'])
    receipt_file = receipt_path(plan, item)
    # A stale success receipt must never outlive the rerun that replaces it.
    receipt_file.unlink(missing_ok=True)
    for path in map(Path, item['outputs']):
        # A stale output must never stand in for this run's result, and the
        # receipt and gate scripts refuse to overwrite an existing output.
        # Outputs outside the run directory (the resumable history ledger) stay.
        if path.is_file() and path.resolve().is_relative_to(output):
            path.unlink()
        path.parent.mkdir(parents=True, exist_ok=True)
    inputs = upstream_digests(plan, item)
    log = output / 'logs' / f'{item["id"]}.log'
    log.parent.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    with log.open('wb') as sink:
        try:
            code = subprocess.run(item['argv'], cwd=item['cwd'], stdin=subprocess.DEVNULL,
                                  stdout=sink, stderr=sink).returncode
        except OSError:
            code = 127
    duration = round(time.monotonic() - started, 3)
    outputs = {path: (sha256(path) if Path(path).is_file() else None) for path in item['outputs']}
    write_json(receipt_file, {'schema_version': SCHEMA_VERSION, 'plan_identity': plan_identity(plan),
                              'id': item['id'], 'argv': item['argv'],
                              'cwd': item['cwd'], 'exit_code': code, 'duration_seconds': duration,
                              'log': str(log), 'upstream': inputs, 'outputs': outputs})
    return code, outputs, log


def run_command(plan_path):
    plan, code = open_plan(plan_path)
    if plan is None:
        return code
    problems, _ = preflight(plan)
    if problems:
        return refuse(problems)
    rerun, cache = False, {}
    for item in plan['steps']:
        if not rerun and step_verified(plan, item, cache):
            print(f'skip {item["id"]}: receipt and outputs verified')
            continue
        # Anything unverified reruns, and so does every later step.
        rerun = True
        print(f'run {item["id"]}', flush=True)
        code, outputs, log = execute(plan, item)
        missing = [path for path, digest in outputs.items() if digest is None]
        if code not in item['completed_exit_codes'] or missing:
            reason = f'exit {code}' if missing == [] else f'exit {code}; {len(missing)} declared output(s) missing'
            print(f'stopped: step {item["id"]} failed ({reason}); see {log}', file=sys.stderr)
            return 1
    print('all steps completed; run `gate` for the decision')
    return 0


# --- gate -------------------------------------------------------------------

def _load(path):
    return json.loads(Path(path).read_text(encoding='utf-8'))


def _ending(item, suffix):
    matches = [path for path in item['outputs'] if path.endswith(suffix)]
    if len(matches) != 1:
        raise KeyError(suffix)
    return matches[0]


def readiness_verdict(item, context):
    status = _load(_ending(item, '/release-readiness-status.json'))
    return status['passed'] is True, f'release readiness passed: {status["passed"]}'


def history_verdict(item, context):
    history = _load(_ending(item, '/history.json'))
    row = history['releases'][context['previous']]
    capture = context['steps'].get('capture')
    card = context['verified'](capture, _ending(capture, '/scorecard-v4.json'))
    same = history['benchmark_spec']['id'] == card['benchmark_spec']['id']
    ok = row['status'] == 'available' and same
    detail = f'{context["previous"]} {row["status"]}' + ('' if same else '; specification differs')
    return ok, detail


def agentic_verdict(item, context):
    result = _load(item['outputs'][0])
    verdict = str(result['verdict'])
    return verdict == 'pass', verdict + (f': {result["reason"]}' if result.get('reason') else '')


def external_verdict(item, context):
    gate = _load(item['outputs'][0])['gate']
    return gate['verdict'] == 'pass', f'{gate["verdict"]}: {gate["reason"]}'


# The role of each row comes from this table, never from the plan alone.
GATE_READERS = {
    'capture': readiness_verdict,
    'history': history_verdict,
    **{f'agentic-gate-v{number}': agentic_verdict for number in GATED_CONTRACTS},
    **{f'external-gate-{name}': external_verdict for name in EXTERNAL_SETS},
}
REPORT_STEPS = {'freshness', 'presidio-research', 'new-exposure'}


def evaluate(plan):
    steps = {item['id']: item for item in plan['steps']}
    cache = {}

    def verified(item, path):
        if item is None or evidence_problem(plan, item, cache) is not None or path not in item['outputs']:
            raise ValueError('output missing or changed since its run')
        return _load(path)

    context = {'previous': plan['previous'], 'steps': steps, 'verified': verified}
    rows = []
    for item in plan['steps']:
        if item['role'] not in ('gate', 'report') and item['id'] not in GATE_READERS \
                and item['id'] not in REPORT_STEPS:
            continue
        name = item.get('benchmark') or item['id']
        expected = ('gate' if item['id'] in GATE_READERS else 'report' if item['id'] in REPORT_STEPS
                    else 'prerequisite')
        if item['role'] != expected:
            rows.append(dict(step=item['id'], benchmark=name, role='gate', status='unavailable',
                             detail=f'plan labels this step {item["role"]}; expected {expected}'))
            continue
        receipt = read_receipt(plan, item)
        problem = evidence_problem(plan, item, cache)
        if expected == 'report':
            done = problem is None and receipt.get('exit_code') == 0
            rows.append(dict(step=item['id'], benchmark=name, role='report', status='report',
                             detail='completed' if done else 'not available'))
            continue
        if problem is not None:
            status, detail = 'unavailable', problem
        else:
            try:
                passed, detail = GATE_READERS[item['id']](item, context)
            except (OSError, ValueError, KeyError, TypeError, IndexError):
                status, detail = 'unavailable', 'verdict unreadable'
            else:
                if not passed:
                    status = 'fail'
                elif receipt.get('exit_code') == 0:
                    status = 'pass'
                else:
                    status, detail = 'unavailable', f'verdict pass but exit {receipt.get("exit_code")}'
        rows.append(dict(step=item['id'], benchmark=name, role='gate', status=status, detail=detail))
    for step_id in GATE_READERS:
        if step_id not in steps:
            rows.append(dict(step=step_id, benchmark=step_id, role='gate', status='unavailable',
                             detail='required gating step is absent from the plan'))
    return rows


def markdown(rows):
    lines = ['| Benchmark | Role | Status | Detail |', '| --- | --- | --- | --- |']
    for row in rows:
        cells = [row['benchmark'], row['role'], row['status'], row['detail']]
        lines.append('| ' + ' | '.join(str(cell).replace('|', '\\|') for cell in cells) + ' |')
    return '\n'.join(lines) + '\n'


def write_decision(output, decision, rows, problems=(), plan=None):
    """Publish gate.json and gate.md in the run directory; without a readable plan, a refusal only."""
    output = Path(output)
    candidate, previous = (plan['candidate'], plan['previous']) if plan else (None, None)
    write_json(output / 'gate.json', {'schema_version': SCHEMA_VERSION,
                                      'plan_identity': plan_identity(plan) if plan else None,
                                      'candidate': candidate, 'previous': previous,
                                      'decision': decision, 'refused': list(problems), 'rows': rows})
    table = markdown(rows)
    refused = ''.join(f'- refused: {problem}\n' for problem in problems)
    title = f'{candidate} against {previous}' if plan else 'unreadable plan'
    (output / 'gate.md').write_text(f'# Release gate: {title}\n\n'
                                    + table + refused + f'\nDecision: {decision}\n', encoding='utf-8')
    return table


def gate_command(plan_path):
    plan, code = open_plan(plan_path)
    if plan is None:
        return code
    problems = pin_problems(plan)
    if problems:
        write_decision(plan['output'], 'refused', [], problems, plan)
        return refuse(problems)
    rows = evaluate(plan)
    blocked = [row for row in rows if row['role'] == 'gate' and row['status'] != 'pass']
    decision = 'pass' if not blocked else 'decision required'
    table = write_decision(plan['output'], decision, rows, plan=plan)
    print(table, end='')
    if blocked:
        print('decision required: ' + ', '.join(f'{row["step"]} ({row["status"]})' for row in blocked))
        return 1
    print('all gating rows pass')
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest='command', required=True)
    plan = commands.add_parser('plan', help='write the ordered step plan')
    plan.add_argument('--candidate', required=True, help='exact 40-hex release candidate commit')
    plan.add_argument('--previous', required=True, help='previous release tag, such as v0.17.0')
    plan.add_argument('--inputs', type=Path, required=True, help='pinned inputs JSON')
    plan.add_argument('--output', type=Path, required=True, help='run directory, under an ignored path')
    plan.add_argument('--check', action='store_true', help='model-free preflight before writing the plan')
    for name, help_text in (('run', 'execute the plan serially'), ('gate', 'decide from the receipts')):
        command = commands.add_parser(name, help=help_text)
        command.add_argument('--plan', type=Path, required=True)
    args = parser.parse_args(argv)
    if args.command == 'plan':
        return plan_command(args.candidate, args.previous, args.inputs, args.output, args.check)
    if args.command == 'run':
        return run_command(args.plan)
    return gate_command(args.plan)


if __name__ == '__main__':
    sys.exit(main())
