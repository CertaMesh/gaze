"""Reproduce scorecards, gates and source attribution from value-free records."""
import collections
import gzip
import hashlib
import json
import os
from pathlib import Path
import sys
ROOT=Path(__file__).resolve().parents[5]
EVIDENCE=Path(__file__).resolve().parent
sys.path.insert(0,str(ROOT/'scripts/bench'))
import agentic_layers as agentic
import bench_json
import gaze_bench_score as score
import scorecard_record as record
import verify_record_scorecards as verify


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def card(comparison,side,version):
    return bench_json.load(EVIDENCE/f'{comparison}-{side}-v{version}.json.gz')


def escape_cells(prefix='credentials_escapes_'):
    result={}
    for layer in ('A','D','R'):
        result[layer]={}
        for side in ('base','candidate'):
            selected=[row['utf8_bytes'] for cell,row in card('main',side,2)['layers'][layer]['runs'][0]['per_cell'].items() if prefix in cell]
            result[layer][side]={key:sum(row[key] for row in selected) for key in ('pii','leaked','false_positive')}
    return result


def false_positives():
    cards={side:card('main',side,2) for side in ('base','candidate')}
    changed={}
    for layer in ('A','D','R'):
        base=cards['base']['layers'][layer]['runs'][0]['per_cell']
        candidate=cards['candidate']['layers'][layer]['runs'][0]['per_cell']
        rows=[]
        for cell in base.keys()|candidate.keys():
            old=base[cell]['utf8_bytes']['false_positive']
            new=candidate[cell]['utf8_bytes']['false_positive']
            if old!=new:
                rows.append(dict(cell=cell,base=old,candidate=new,delta=new-old))
        rows.sort(key=lambda row:(-row['delta'],row['cell']))
        changed[layer]=dict(delta=sum(row['delta'] for row in rows),cells=rows)
    selected={row['cell'] for layer in changed.values() for row in layer['cells']}
    version=cards['base']['layers']['generator']['generator_version']
    generated=agentic.records_as_of(version,agentic.generate('test'))
    assert hashlib.sha256(agentic.corpus_bytes(generated)).hexdigest()==cards['base']['layers']['generator']['corpus_sha256']
    synthetic={row.uid:row for row in generated}
    totals={}
    for side,source in cards.items():
        found=collections.Counter()
        with gzip.open(EVIDENCE/source['observation_record']['file'],'rt',encoding='utf-8') as stream:
            header=json.loads(next(stream))
            documents={row['id']:row for row in header['documents'] if row['cell'] in selected}
            for line in stream:
                observation=json.loads(line)
                document=documents.get(observation['document_id'])
                if document is None or observation['response'].get('refused'):
                    continue
                text=synthetic[document['id']].text.encode()
                gold=score.merge_intervals((span[0],span[1]) for span in document['gold'])
                for item in observation['response']['final_protection_trace']:
                    outside=score.subtract_intervals([(item['raw_start'],item['raw_end'])],gold)
                    for start,end in outside:
                        context='SQL keyword VALUES' if text[start:end]==b'VALUES' else 'other synthetic context'
                        source_id='+'.join(item['provenance']['source_ids'])
                        found[(document['layer'],source_id,item['class'],context)]+=end-start
        totals[side]=found
    attribution=[]
    for key in sorted(totals['base'].keys()|totals['candidate'].keys()):
        old,new=totals['base'][key],totals['candidate'][key]
        if old!=new:
            attribution.append(dict(layer=key[0],source=key[1],predicted_class=key[2],context=key[3],base=old,candidate=new,delta=new-old))
    for layer,details in changed.items():
        assert sum(row['delta'] for row in attribution if row['layer']==layer)==details['delta']
    return dict(schema_version=1,method='Non-gold byte portions of retained final protection traces in every generated cell with changed raw false positives; joined to committed synthetic generator inputs.',changed_cell_totals=changed,source_context_deltas=attribution)


def materialize_policies():
    manifest = json.loads((EVIDENCE / 'policies.json').read_text())
    pins = json.loads((EVIDENCE.parent / 'portable-policy-pins.json').read_text())
    replay = {}
    for comparison in ('main', 'mechanism'):
        for side in ('base', 'candidate'):
            entry = manifest[f'{comparison}-{side}']
            snapshot = EVIDENCE / entry['file']
            assert snapshot.resolve().is_relative_to((EVIDENCE / 'policies').resolve())
            raw = snapshot.read_bytes()
            digest = entry['sha256']
            assert snapshot.name == f'{digest}.toml'
            assert hashlib.sha256(raw).hexdigest() == entry['portable_sha256'] == pins[digest]
            for version in (1, 2, 3, 4):
                source = card(comparison, side, version)
                proof = source['runner_provenance']['policy']
                assert digest == proof['sha256'] == source['parameters']['policy_sha256']
                assert proof['path'] == entry['recorded_path']
            # Only the mechanism gate opens a policy. Bind its in-memory inputs
            # to the portable bytes, never changing the retained scorecards.
            if comparison == 'mechanism':
                replay[side] = entry['portable_sha256']
                destination = Path(entry['recorded_path'])
                assert not destination.is_absolute() and '~' not in destination.parts
                assert destination.resolve().is_relative_to(ROOT.resolve())
                destination.parent.mkdir(parents=True, exist_ok=True)
                if destination.exists():
                    assert destination.read_bytes() == raw, destination
                else:
                    destination.write_bytes(raw)
    return replay


def measurement_identity_and_gain():
    document_hashes = {}
    for comparison in ('main', 'mechanism'):
        for side in ('base', 'candidate'):
            source = card(comparison, side, 2)
            with gzip.open(EVIDENCE / source['observation_record']['file'], 'rt', encoding='utf-8') as stream:
                header = json.loads(next(stream))
            document_hashes[f'{comparison}-{side}'] = hashlib.sha256(
                json.dumps(header['documents'], sort_keys=True, separators=(',', ':')).encode()).hexdigest()
    assert len(set(document_hashes.values())) == 1
    # Check the reported new-cell subset on both isolated and main arms.
    for side in ('base', 'candidate'):
        for layer in ('A', 'D', 'R'):
            selected = []
            for comparison in ('main', 'mechanism'):
                cells = card(comparison, side, 2)['layers'][layer]['runs'][0]['per_cell']
                selected.append({key: value for key, value in cells.items() if 'credentials_prefixes_' in key})
            assert selected[0] == selected[1], (side, layer)
    totals = collections.Counter()
    layers = {}
    for layer in ('A', 'D', 'R'):
        base = card('main', 'base', 2)['layers'][layer]['runs'][0]['per_cell']
        candidate = card('main', 'candidate', 2)['layers'][layer]['runs'][0]['per_cell']
        rows = collections.Counter()
        assert base.keys() == candidate.keys()
        for cell, old in base.items():
            family = next((prefix for prefix in ('credentials_prefixes_', 'credentials_separators_', 'credentials_escapes_', 'credentials_review_', 'credentials_') if prefix in cell), 'other')
            delta = old['utf8_bytes']['leaked'] - candidate[cell]['utf8_bytes']['leaked']
            rows[family] += delta
            totals[family] += delta
        layers[layer] = dict(rows)
    gate = json.loads((EVIDENCE / 'main-gate-v2.json').read_text())
    c = gate['layers']['C']
    totals['primary_C'] = c['leaked_base'] - c['leaked_candidate']
    assert sum(totals.values()) == gate['summary']['leaked_bytes_decrease']
    return dict(documents_sha256=document_hashes, identical_documents=True, prefix_cell_metrics_equal=True,
                leaked_bytes_removed_by_family=dict(totals), generated_layers=layers)


def main():
    if sys.argv[1:] not in ([],['--record']):
        raise SystemExit('Usage: python3 verify.py [--record]')
    os.chdir(ROOT)
    replay = materialize_policies()
    checks=[]
    for comparison in ('main','mechanism'):
        for side in ('base','candidate'):
            for version in (1,2,3,4):
                path=EVIDENCE/f'{comparison}-{side}-v{version}.json.gz'
                expected=bench_json.load(path)
                archive=EVIDENCE/expected['observation_record']['file']
                assert sha(archive)==expected['observation_record']['sha256']
                relative=f'docs/reference/benchmarks/scored-labels-v{version}.json'
                contract=score.SCORED_LABEL_CONTRACT_V1 if version==1 else score.load_scored_label_contract(ROOT/relative,display_path=relative)
                actual=record.rescore(archive,contract,max_workers=1)
                assert verify.exact_except_timing(actual,expected),path.name
                checks.append(dict(file=path.name,sha256=sha(path),record_sha256=sha(archive),exact_except_timing=True))
                print('REPLAY_OK',path.name,flush=True)
        for version in (1,2,3,4):
            delta=Path('scripts/bench/mechanisms/password-code-credentials.toml') if comparison=='mechanism' else None
            inputs = {side: card(comparison, side, version) for side in ('base', 'candidate')}
            path=EVIDENCE/f'{comparison}-gate-v{version}.json'
            expected = json.loads(path.read_text())
            if delta:
                for side, source in inputs.items():
                    assert expected['policy_digests'][side] == source['parameters']['policy_sha256']
                    expected['policy_digests'][side] = replay[side]
                    source['runner_provenance']['policy']['sha256'] = replay[side]
                    source['parameters']['policy_sha256'] = replay[side]
            # These historical gates predate refusal v2 and leak-diff reporting.
            actual = agentic.gate(**inputs, policy_delta=delta, refusal_contract_version=1)
            assert actual.pop('refusal_contract_version') == 1
            assert actual.pop('leak_diff_unavailable') == 'supply both observation records to report new exposure'
            assert actual == expected and actual['verdict'] == 'pass', path.name
            checks.append(dict(file=path.name,sha256=sha(path),gate_reproduces=True,verdict='pass'))
    equivalence={}
    for version in (1,2,3,4):
        main_gate=json.loads((EVIDENCE/f'main-gate-v{version}.json').read_text())
        mechanism_gate=json.loads((EVIDENCE/f'mechanism-gate-v{version}.json').read_text())
        equivalence[f'v{version}']=dict(same_layer_metrics=main_gate['layers']==mechanism_gate['layers'])
    derived={'measurement-identity-and-gain.json':measurement_identity_and_gain(),'source-escape-cells.json':escape_cells(),'source-separator-cells.json':escape_cells('credentials_separators_'),'source-prefix-cells.json':escape_cells('credentials_prefixes_'),'false-positive-attribution.json':false_positives(),'mechanism-main-equivalence.json':equivalence}
    for filename,value in derived.items():
        path=EVIDENCE/filename
        if sys.argv[1:]==['--record']:
            path.write_text(json.dumps(value,indent=2)+'\n')
        else:
            assert json.loads(path.read_text())==value,filename
        checks.append(dict(file=filename,sha256=sha(path),reproduces=True))
    result=dict(schema_version=1,method='Retained-record rescore; exact comparison except timing; gain gates; byte trace attribution.',checks=checks)
    path=EVIDENCE/'verification.json'
    if sys.argv[1:]==['--record']:
        path.write_text(json.dumps(result,indent=2)+'\n')
    else:
        assert json.loads(path.read_text())==result
    print('PREFIX_EVIDENCE_VERIFIED',flush=True)


if __name__=='__main__':
    main()
