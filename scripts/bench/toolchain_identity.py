"""Keyed commitments to complete producer responses, before compact scorecard replay."""

import hashlib
import hmac
import json
import math
import os
from pathlib import Path
import subprocess

from capture_identity import digest, file_digest
from gaze_bench_score import pinned_toolchain


def producer_tools(root):
    channel = pinned_toolchain(root)
    if os.environ.get('RUSTUP_TOOLCHAIN') != channel or any(os.environ.get(k) for k in (
        'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC', 'CARGO_BUILD_RUSTC_WRAPPER',
        'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER', 'CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR',
    )):
        raise ValueError('identity capture requires the subject toolchain and an isolated target')
    tools = {}
    for name in ('cargo', 'rustc', 'rustdoc'):
        path = Path(subprocess.check_output(['rustup', 'which', '--toolchain', channel, name],
                                            cwd=root, text=True).strip()).resolve(strict=True)
        if name != 'cargo' and Path(os.environ.get(name.upper(), '')).resolve() != path:
            raise ValueError(f'identity capture requires {name.upper()} bound to the subject toolchain')
        version = subprocess.check_output([path, '-Vv'], cwd=root, text=True).strip()
        if not version.startswith(f'{name} {channel} '):
            raise ValueError('producer version differs from checkout pin')
        tools[name] = {'version': version, 'sha256': file_digest(path)}
    return tools


class IdentityLedger:
    def __init__(self, key):
        if len(key) != 32:
            raise ValueError('expected a private 32-byte identity key')
        self.key = key
        self.layers = {layer: {} for layer in ('C', 'A', 'D', 'R')}

    def add(self, layer, config, fixture, response):
        if config != 'policy-file' or response['fixture_id'] != fixture or fixture in self.layers[layer]:
            raise ValueError('unexpected or duplicate identity fixture')
        timing = dict(response['timing'])
        for field in ('clean_ms', 'restore_ms', 'post_policy_scan_ms', 'total_ms'):
            if field in timing and timing[field] is not None:
                value = timing[field]
                if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
                    raise ValueError('unexpected producer timing')
                timing[field] = 'elapsed'
        data = json.dumps({**response, 'timing': timing}, sort_keys=True, allow_nan=False,
                          separators=(',', ':')).encode()
        self.layers[layer][fixture] = hmac.new(self.key, data, hashlib.sha256).hexdigest()

    def receipt(self, spec):
        for layer, rows in self.layers.items():
            expected = spec['inputs']['population'][layer]
            if (len(rows) != expected['documents'] or not rows
                    or digest(sorted(rows)) != expected['document_ids_sha256']):
                raise ValueError('identity fixture set differs from specification')
        return {'specification': spec['id'], 'layers': self.layers}
