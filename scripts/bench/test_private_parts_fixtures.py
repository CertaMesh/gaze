import json
import unittest
from collections import Counter

from private_parts_fixtures import FIXTURE, cases, clean_frame, clean_offsets, inventory, registration


class RegisteredOperations(unittest.TestCase):
    def setUp(self):
        self.index = cases()
        self.state = dict(daemon_epoch='daemon', session_epoch='session', pipeline_id='pipeline',
                          session_id='fixture', projection_id='fixture-v1', framing_profile='private-parts-v1',
                          next_request_seq=3, conversation_revision=1, manifest_generation=1)

    def test_registered_gain_pairs_share_every_input_except_declarations(self):
        self.assertEqual(registration(self.index), json.loads(FIXTURE.with_suffix('.sha256.json').read_bytes()))
        counts = Counter()
        for key, case in self.index.items():
            if 'retry' in case:
                continue
            counts[tuple(key.split('-')[:2])] += 1
            with self.subTest(case=key):
                issued = '<fixture-token>' if '$issued' in ''.join(case['gold']) else None
                _, gold, _ = inventory(case, issued)
                on = json.loads(clean_frame(case, self.state, arm='declared', issued=issued))
                off = json.loads(clean_frame(case, self.state, arm='empty', issued=issued))
                declared = [(int(p['block_id'][1:]), p['start'], p['end']) for g in on.pop('private_parts')
                            for p in g['pieces'] if p['end'] != p['start']]
                self.assertEqual(sorted(declared), gold)
                self.assertEqual(off.pop('private_parts'), [])
                self.assertEqual(on, off)
                self.assertEqual(on['framing_profile'], 'private-parts-v1')
                legacy_state = dict(self.state, framing_profile='text-blocks-v1')
                legacy = json.loads(clean_frame(case, legacy_state, arm='compatibility', issued=issued))
                self.assertEqual(legacy, dict(on, framing_profile='text-blocks-v1'))
                with self.assertRaises(ValueError):
                    clean_frame(case, legacy_state, arm='empty', issued=issued)
        self.assertEqual(counts, {(layer, lang): 4 for layer in 'ADR' for lang in ('de', 'en')})

    def test_malformed_projections_are_distinct_from_the_unconsumed_retry(self):
        faults = set()
        for row in self.index.values():
            if 'retry' not in row:
                continue
            case = self.index[row['retry']]
            fault = row['fault']
            faults.add(fault)
            good = json.loads(clean_frame(case, self.state, arm='declared'))
            frame = clean_frame(case, self.state, arm='declared', fault=fault)
            if fault == 'duplicate-join':
                self.assertEqual(frame.count(b'"join":'), 2)
                continue
            bad = json.loads(frame)
            self.assertNotEqual(good, bad)
            self.assertEqual(good['request_seq'], bad['request_seq'])
            self.assertEqual(good['blocks'], bad['blocks'])
            if fault == 'split-utf8':
                start = bad['private_parts'][0]['pieces'][0]['start']
                with self.assertRaises(UnicodeDecodeError):
                    bad['blocks'][0]['text'].encode()[:start].decode()
        self.assertEqual(faults, {'duplicate-join', 'split-utf8', 'overlap', 'missing-block', 'wrong-epoch', 'unknown-class'})

    def test_public_twin_cannot_replace_private_occurrence_in_oracle(self):
        case = self.index['A-en-whole']
        src, _, restores = inventory(case)
        blocks = [dict(b, clean_text=b['text'], manifest=[], tokens=[]) for b in src]
        # Replace the twin in the wrong block. Global substring and byte totals would agree.
        token = '<token>'
        blocks[1].update(clean_text='shelf ' + token, tokens=[{'token': token}], manifest=[{
            'raw_span': {'start': 6, 'end': 11}, 'clean_span': {'start': 6, 'end': 13}}])
        self.assertEqual(clean_offsets(case, blocks, restores, {token: 'Qivex'}), {
            'exposed': [(0, n) for n in range(7, 12)], 'false_positive': [(1, n) for n in range(6, 11)]})
        with self.assertRaises(ValueError):
            clean_offsets(case, blocks, restores, {token: 'wrong'})

    def test_existing_setup_token_gets_no_gain_credit_without_a_manifest_span(self):
        case = self.index['R-de-owned']
        token = '<bound-token>'
        src, _, restores = inventory(case, token)
        blocks = [dict(b, clean_text=b['text'], manifest=[], tokens=[]) for b in src]
        self.assertEqual(restores, ['zemu@example.invalid', 'Fach 72'])
        self.assertEqual(clean_offsets(case, blocks, restores, {token: restores[0]}, token),
                         {'exposed': [], 'false_positive': []})
