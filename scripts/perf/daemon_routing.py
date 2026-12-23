"""Linux diagnostic: compare four conversations on one and two resident daemons.

Use synthetic F8 conversations, but alternate warm bursts on growing histories.
This is not an F8 receipt. No text or token mappings go into the report.
"""
import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

import f8_envelope as f8


LANES = 4
ROUNDS = 8
SEED = 20261223


class TimedDaemon(f8.Daemon):
    def _read(self):
        # A reply can arrive before the writer finishes flushing the batch.
        self.arrivals = deque()
        for line in self.proc.stdout:
            self.arrivals.append(time.perf_counter())
            self._lines.put(line)
        self._lines.put(b'')

    def exchange(self, requests):
        return [(reply, self.arrivals.popleft()) for reply, _ in super().exchange(requests)]


class Conversation(f8.Session):
    def __init__(self, sid):
        super().__init__(sid)
        self.prefixes = {}

    def fingerprint(self, reply):
        return f8.digest_outputs(f8.normalize([
            reply['blocks'], reply['conversation_revision'], reply['manifest_generation'],
        ], self.prefixes))


def cpu_budget():
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) != 4:
        raise RuntimeError('run with four CPUs in the affinity mask')
    root = Path('/sys/fs/cgroup')
    group = Path('/proc/self/cgroup').read_text().strip().removeprefix('0::/')
    if ':' in group or '..' in Path(group).parts:
        raise RuntimeError('expected a visible cgroup v2 hierarchy')
    quotas = []
    directory = root / group
    while directory.is_relative_to(root):
        limit = directory / 'cpu.max'
        if limit.exists():
            quota, period = limit.read_text().split()
            if quota != 'max':
                quotas.append(int(quota) / int(period))
        directory = directory.parent
    return dict(cpus=cpus, visible_quota_cores=min(quotas, default=None))


def routes(workers, turn):
    # Rotate queue position without moving a conversation to another process.
    order = [(turn + i) % LANES for i in range(LANES)]
    return [[i for i in order if i % workers == worker] for worker in range(workers)]


def exchange(pool, daemons, sessions, turn, op, requests):
    def send(daemon, lanes):
        replies = daemon.exchange([requests[i] for i in lanes])
        for i, (reply, arrival) in zip(lanes, replies, strict=True):
            req = requests[i]
            keys = ('session_id', 'request_id', 'request_seq', 'daemon_epoch', 'session_epoch', 'pipeline_id')
            if any(reply.get(k) != req[k] for k in keys if k in req):
                raise RuntimeError(f'{op} failed or returned the wrong identity: {reply.get("error")}')
            if reply['next_request_seq'] != req.get('request_seq', 0) + 1:
                raise RuntimeError('wrong reply sequence')
            sessions[i].accept(reply, op)
            results[i] = (reply, arrival - start)

    results = [None] * LANES
    groups = routes(len(daemons), turn)
    start = time.perf_counter()
    jobs = [pool.submit(send, daemon, lanes) for daemon, lanes in zip(daemons, groups, strict=True)]
    for job in jobs:
        job.result()
    return results


def burst(pool, daemons, sessions, turn, blocks):
    def cpu():
        return sum(f8.cpu_seconds(d.proc.pid) for d in daemons)

    requests = [s.clean(b) for s, b in zip(sessions, blocks, strict=True)]
    before = cpu()
    results = exchange(pool, daemons, sessions, turn, 'clean_blocks', requests)
    cpu_s = cpu() - before
    rss = sum(d.rss() for d in daemons)
    replies, times = zip(*results)
    if turn:
        if any(r['blocks'][-1]['cache_hit'] for r in replies):
            raise RuntimeError('new block unexpectedly reused')
        restores = [s.restore(r['blocks'][-1]['clean_text']) for s, r in zip(sessions, replies)]
        restored = exchange(pool, daemons, sessions, turn, 'restore', restores)
        for s, (r, _) in zip(sessions, restored):
            if r['text'] != s.retained[s.blocks[-1]]:
                raise RuntimeError('strict restore mismatch')
    return dict(workers=len(daemons), reply_s=times, cpu_s=cpu_s, rss_bytes=rss,
                history_hits=sum(b['cache_hit'] for r in replies for b in r['blocks'][:-1]),
                digests=[s.fingerprint(r) for s, r in zip(sessions, replies)])


def compare(binary, work):
    budget = cpu_budget()
    policy = work / 'policy.toml'
    subprocess.run([binary, 'setup', '--non-interactive', '--policy-out', policy],
                   check=True, stdout=subprocess.DEVNULL)
    conversations = [f8.conversation(SEED + i, ROUNDS) for i in range(LANES)]
    rounds = []
    with ExitStack() as stack:
        arms = {}
        for count in (1, 2):
            daemons = []
            for _ in range(count):
                daemon = TimedDaemon(binary, policy, work / 'daemon.log')
                stack.callback(daemon.close)
                daemons.append(daemon)
            arms[count] = daemons, [Conversation(f's{i}') for i in range(LANES)]
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=2))
        for daemons, sessions in arms.values():
            exchange(pool, daemons, sessions, 0, 'open', [s.open() for s in sessions])
        for turn in range(ROUNDS + 1):
            blocks = [({f'n{turn}': new[turn - 1]} if turn else
                       {f'h{i}': text for i, text in enumerate(history)}) for history, new in conversations]
            pair = [burst(pool, *arms[n], turn, blocks) for n in ((1, 2) if turn % 2 else (2, 1))]
            if pair[0]['digests'] != pair[1]['digests']:
                raise RuntimeError(f'different outputs on turn {turn}')
            if cpu_budget() != budget:
                raise RuntimeError('CPU budget changed')
            for daemons, _ in arms.values():
                for daemon in daemons:
                    for task in Path(f'/proc/{daemon.proc.pid}/task').iterdir():
                        if not os.sched_getaffinity(int(task.name)).issubset(budget['cpus']):
                            raise RuntimeError('daemon escaped CPU budget; use a four-CPU cpuset')
            if turn:
                rounds.append(pair)
    summary = {}
    for count, (daemons, _) in arms.items():
        if any(d.proc.returncode or not d.peak for d in daemons):
            raise RuntimeError('daemon exit or peak RSS unavailable')
        rows = [row for pair in rounds for row in pair if row['workers'] == count]
        times = [t for row in rows for t in row['reply_s']]
        summary[count] = dict(median_s=statistics.median(times), p95_s=f8.percentile(times, .95),
                              median_burst_s=statistics.median(max(r['reply_s']) for r in rows),
                              cpu_s_per_reply=sum(r['cpu_s'] for r in rows) / len(times),
                              sum_peak_bytes=sum(d.peak for d in daemons))
    return dict(binary_sha256=f8.sha256_file(binary), policy_sha256=f8.sha256_file(policy),
                cpu_budget=budget, seed=SEED, summary=summary, rounds=rounds)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        print(json.dumps(compare(args.binary.resolve(), Path(tmp)), indent=2))
