"""Prepare the private-parts-v1 operation suite offline. Never starts a producer."""
import hashlib
import json
import re
from pathlib import Path


FIXTURE = Path(__file__).with_name('fixtures') / 'private-parts-v1.jsonl'
IDENTITY = ('daemon_epoch', 'session_epoch', 'pipeline_id', 'projection_id', 'framing_profile')


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':')).encode()


def cases():
    rows = [json.loads(line) for line in FIXTURE.read_bytes().splitlines()]
    index = {row['id']: row for row in rows}
    if len(index) != len(rows):
        raise ValueError('duplicate fixture id')
    return index


def inventory(case, issued=None):
    """Independent byte gold comes from marked text, never declaration indices."""
    blocks, gold, restores = [], [], []
    for i, marked in enumerate(case['gold']):
        chunks = re.split(r'\[([^\[\]]+)\]', marked)
        raw = bytearray()
        owner = []
        for j, chunk in enumerate(chunks):
            if '[' in chunk or ']' in chunk:
                raise ValueError('invalid gold markup')
            if chunk == '$issued':
                if not issued:
                    raise ValueError('bind token from setup first')
                chunk = issued
                owner.append(case['setup'])
            else:
                owner.append(chunk)
            start = len(raw)
            raw.extend(chunk.encode())
            if j % 2:
                gold.append((i, start, len(raw)))
        blocks.append({'id': f'b{i}', 'text': raw.decode(), 'sha256': digest(raw)})
        restores.append(''.join(owner))
    return blocks, gold, restores


def clean_frame(case, state, *, arm, request_id='measure', issued=None, fault=None):
    """Project an owner-authored case onto a negotiated session. Return exact line bytes."""
    blocks, _, _ = inventory(case, issued)
    req = {key: state[key] for key in IDENTITY}
    req.update(version=2, op='clean_blocks', session_id=state['session_id'], request_id=request_id,
               request_seq=state['next_request_seq'], expected_manifest_generation=state['manifest_generation'],
               expected_conversation_revision=state['conversation_revision'], blocks=blocks)
    if arm == 'compatibility' and state['framing_profile'] == 'text-blocks-v1' and fault is None:
        return encode(req) + b'\n'
    if state['framing_profile'] != 'private-parts-v1' or arm not in ('declared', 'empty'):
        raise ValueError('arm/profile mismatch')
    if arm == 'empty':
        if fault is not None:
            raise ValueError('faults require declared arm')
        req['private_parts'] = []
        return encode(req) + b'\n'
    pieces = [{'block_id': f'b{i}', 'start': start, 'end': len(issued.encode()) if end == 'issued-end' else end}
              for i, start, end in case['pieces']]
    group = {'class': 'name', 'join': case.get('join', 'concat'), 'pieces': pieces}
    req['private_parts'] = [group] if pieces else []
    if fault == 'missing-block':
        pieces[-1]['block_id'] = 'absent'
    elif fault == 'overlap':
        pieces.append(pieces[0].copy())
    elif fault == 'split-utf8':
        pieces[0]['start'] = 7  # Inside ü in the registered German two-piece case.
    elif fault == 'unknown-class':
        group['class'] = 'unregistered'
    elif fault == 'wrong-epoch':
        req['session_epoch'] += '-wrong'
    elif fault == 'duplicate-join':
        return encode(req).replace(b'"join":', b'"join":"space","join":', 1) + b'\n'
    elif fault is not None:
        raise ValueError('unknown fault')
    return encode(req) + b'\n'


def registration(index):
    """A refusal binds the complete corrected input too, not just the fault name."""
    return {key: digest(encode([row, index[row['retry']]] if 'retry' in row else row))
            for key, row in index.items()}


def clean_offsets(case, blocks, owner_restores, token_restores, issued=None):
    """Score one successful clean projection, not logs, refusal, or stream boundaries.

    The caller supplies observed owner-only restores, including a strict restore
    for each reported token. Missing or malformed observations are not zeroes.
    """
    source, ranges, expected = inventory(case, issued)
    if len(blocks) != len(source) or expected != owner_restores:
        raise ValueError('inventory or restore mismatch')
    private = {(i, k) for i, start, end in ranges for k in range(start, end)}
    protected = set()
    for i, (src, block) in enumerate(zip(source, blocks)):
        if any(src[key] != block[key] for key in ('id', 'sha256')):
            raise ValueError('block order or digest mismatch')
        raw, clean = src['text'].encode(), block['clean_text'].encode()
        raw_pos = clean_pos = 0
        for span in block['manifest']:
            a, b = (span['raw_span'][key] for key in ('start', 'end'))
            c, d = (span['clean_span'][key] for key in ('start', 'end'))
            if not (all(type(n) is int for n in (a, b, c, d)) and raw_pos <= a < b <= len(raw)
                    and clean_pos <= c < d <= len(clean) and raw[raw_pos:a] == clean[clean_pos:c]):
                raise ValueError('invalid manifest or changed public gap')
            token, original = clean[c:d].decode(), raw[a:b].decode()
            target = case['setup'] if issued is not None and original == issued else original
            if (target in token or token_restores.get(token) != target
                    or not any(t['token'] == token for t in block['tokens'])):
                raise ValueError('unverified replacement')
            protected.update((i, k) for k in range(a, b))
            raw_pos, clean_pos = b, d
        if raw[raw_pos:] != clean[clean_pos:]:
            raise ValueError('unaccounted changed bytes')
        if issued is not None and src['text'] == issued:
            # Both arms start with this opaque token. It is neither exposed gold
            # nor a gain even if the ordinary profile emits no replacement span.
            if block['clean_text'] != issued or token_restores.get(issued) != case['setup']:
                raise ValueError('setup mapping changed')
            protected.update((i, k) for k in range(len(raw)))
    return {'exposed': sorted(private - protected), 'false_positive': sorted(protected - private)}


if __name__ == '__main__':
    print(json.dumps(registration(cases()), indent=2, sort_keys=True))
