"""Targeted diagnostic, not a gain certificate. Run from the repository root.

Pass clean_for_bench (built with safety-net-nym) and a fresh gaze setup policy.
Square brackets mark linked roles for inspection only: neither contract has a
profession label. Titles, name parts and email addresses receive gold credit.
"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'bench'))
import gaze_bench_score as score


CASES = {
    'de-demo': '<FIRSTNAME:Erika> wird am Montag mit dem [Anwalt] <TITLE:Dr.> <FIRSTNAME:Max> <SURNAME:Muster> reden.',
    'de-repeat': 'Bitte den Anwalt informieren. [Anwalt] <TITLE:Dr.> <FIRSTNAME:Erika> <SURNAME:Beispiel> ruft an. Der Anwalt wartet.',
    'de-followup': 'Die [Ärztin] <TITLE:Prof. Dr.> <FIRSTNAME:Anna> <SURNAME:Muster> hat geantwortet. Bitte <FIRSTNAME:Anna> <SURNAME:Muster> zurückrufen.',
    'de-email': 'Rückfrage von [Ingenieurin] <TITLE:Dr.> <FIRSTNAME:Eva-Marie> <SURNAME:Beispiel> an <EMAIL:team@example.invalid>.',
    'de-short': 'Wir warten auf [Rechtsanwältin] <TITLE:Dr.> <SURNAME:Beispiel>.',
    'de-plain': 'Bitte mit [Lehrer] <FIRSTNAME:Max> <SURNAME:Muster> klären.',
    'de-generic': 'Fragen Sie einen Anwalt Ihres Vertrauens. Die Ärztin hat heute keine Zeit.',
    'de-heading': 'Lehrer Fortbildung Berlin: Wie melde ich mich an?',
    'de-break': 'Gesucht: Anwalt Dr.\nNeue Anfrage zum Vertrag.',
    'en-repeat': 'We need an attorney. Our [attorney] <TITLE:Dr.> <FIRSTNAME:Alex> <SURNAME:Example> replied. Ask the attorney to confirm.',
    'en-followup': 'The [engineer] <TITLE:Prof.> <FIRSTNAME:Sam> <SURNAME:Example> signed off. Please copy <FIRSTNAME:Sam> <SURNAME:Example>.',
    'en-email': 'Forward this to our [lawyer] <TITLE:Dr.> <FIRSTNAME:Robin> <SURNAME:O’Example> at <EMAIL:legal@example.invalid>.',
    'en-tab': 'Assigned [teacher]\t<TITLE:Dr.> <FIRSTNAME:Jane> <SURNAME:Example> will call tomorrow.',
    'en-short': 'My [doctor] <TITLE:Dr.> <SURNAME:Example> is on leave.',
    'en-plain': 'Our [teacher] <FIRSTNAME:Jane> <SURNAME:Example> asked for a refund.',
    'en-generic': 'Can a lawyer help? The doctor will call you back.',
    'en-heading': 'Where is the Teacher Training Program listed?',
    'en-break': 'Looking for an attorney Dr.\nNext Steps for applicants.',
}


def document(uid, annotated):
    text = ''
    spans = []
    end = 0
    for match in re.finditer(r'<([A-Z]+):([^>]+)>|\[([^\]]+)\]', annotated):
        text += annotated[end:match.start()]
        start = len(text.encode())
        text += match[2] or match[3]
        if match[1]:
            spans.append(score.Span(start, len(text.encode()), match[1]))
        end = match.end()
    return score.Document(uid, text + annotated[end:], uid[:2], 'DE' if uid.startswith('de') else 'US',
                          'support-names', tuple(spans))


def capture(binary, policy, docs):
    requests = ''.join(json.dumps(dict(fixture_id=d.uid, text=d.text, locale_chain=d.locale_chain))
                       + '\n' for d in docs)
    result = subprocess.run([binary, '--config', 'policy-file'], input=requests, text=True,
                            stdout=subprocess.PIPE, check=True, timeout=300,
                            env=dict(os.environ, GAZE_BENCH_POLICY=str(policy.resolve())))
    predictions = []
    for doc, line in zip(docs, result.stdout.splitlines(), strict=True):
        row = score.validate_response(doc, json.loads(line), split_composite_source_ids=True)
        if 'pipeline_error_code' in row or not row['restore']['exact'] or any(
                value for key, value in row['manifest_integrity'].items() if key != 'spans'):
            raise ValueError(f'{doc.uid}: refusal, restore or manifest failure')
        print(doc.uid, row['clean_text'])
        predictions.append(score.final_trace_predictions(doc, row))
    return predictions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('policy', type=Path)
    args = parser.parse_args()
    docs = [document(uid, case) for uid, case in CASES.items()]
    pack = Path('docs/how-to/policy/support-names.toml').resolve(strict=True)
    original = args.policy.read_text()
    enabled = original.replace('[policy.rulepacks]', f'[policy.rulepacks]\npaths = [{json.dumps(str(pack))}]')
    expected = tomllib.loads(original)
    expected['policy']['rulepacks']['paths'] = [str(pack)]
    if tomllib.loads(enabled) != expected:
        raise ValueError('expected a setup policy without external packs')
    print('binary', score.sha256_file(args.binary), 'policy', score.sha256_file(args.policy),
          'pack', score.sha256_file(pack))
    with tempfile.TemporaryDirectory(dir=args.policy.parent) as tmp:
        on = Path(tmp) / 'on.toml'
        on.write_text(enabled)
        off_rows = capture(args.binary, args.policy, docs)
        on_rows = capture(args.binary, on, docs)
    for contract in (score.load_scored_label_contract(Path('docs/reference/benchmarks/scored-labels-v2.json')),
                     score.SCORED_LABEL_CONTRACT_V1):
        ruled = score.apply_scored_label_contract(docs, contract)
        before, after = score.MetricAccumulator(), score.MetricAccumulator()
        for doc, off, on in zip(ruled, off_rows, on_rows, strict=True):
            before.add(doc, off)
            after.add(doc, on)
            lost = score.subtract_intervals(score.merge_intervals((s.start, s.end) for s in off),
                                            score.merge_intervals((s.start, s.end) for s in on))
            if score.intersection_length(lost, score.contract_scoring_view(doc, off)[0]):
                print(contract.contract_id, doc.uid, 'new gold exposure')
        print(contract.contract_id, 'leaked / false-positive bytes (off, on):',
              [(m.pii_bytes - m.true_positive_bytes, m.false_positive_bytes) for m in (before, after)])


if __name__ == '__main__':
    main()
