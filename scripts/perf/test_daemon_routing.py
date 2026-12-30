"""Model-free checks for the one-vs-two daemon diagnostic."""
from concurrent.futures import ThreadPoolExecutor
from queue import Queue
from types import SimpleNamespace

import pytest

import daemon_routing as routing


def test_queue_rotation_preserves_session_ownership():
    for count in (1, 2):
        orders = [routing.routes(count, turn) for turn in range(4)]
        for worker in range(count):
            expected = set(range(worker, 4, count))
            assert all(sorted(order[worker]) == sorted(expected) for order in orders)
            assert {order[worker][0] for order in orders} == expected


def test_dispatch_keeps_results_in_session_order_and_rejects_swaps():
    sessions = [SimpleNamespace(sid=i, accept=lambda r, op: None) for i in range(4)]
    requests = [{'session_id': i, 'next_request_seq': 1} for i in range(4)]
    echo = SimpleNamespace(exchange=lambda reqs: [(r, 0) for r in reqs])
    swapped = SimpleNamespace(exchange=lambda reqs: [(r, 0) for r in reversed(reqs)])
    with ThreadPoolExecutor(2) as pool:
        results = routing.exchange(pool, [echo, echo], sessions, 3, 'open', requests)
        assert [r for r, _ in results] == requests
        with pytest.raises(RuntimeError, match='wrong identity'):
            routing.exchange(pool, [echo, swapped], sessions, 3, 'open', requests)


def test_comparison_ignores_random_prefix_but_detects_span_drift():
    left, right = routing.Conversation('s'), routing.Conversation('s')
    block = {'clean_text': '1234abcd:1', 'manifest': [{'raw_span': [2, 9]}]}
    reply = {'blocks': [block], 'conversation_revision': 1, 'manifest_generation': 1}
    original = left.fingerprint(reply)
    block['clean_text'] = 'dedcabba:1'
    assert right.fingerprint(reply) == original
    assert left.fingerprint(reply) != original
    block['manifest'][0]['raw_span'][0] += 1
    assert right.fingerprint(reply) != original


def test_arrival_precedes_flush_and_decode(monkeypatch):
    daemon = object.__new__(routing.TimedDaemon)
    daemon._lines = Queue()
    clock = [1.0]
    monkeypatch.setattr(routing.time, 'perf_counter', lambda: clock[0])

    def write(batch):
        clock[0] = 2.0
        daemon._read()
        clock[0] = 3.0

    daemon.proc = SimpleNamespace(stdout=[b'{}\n'], stdin=SimpleNamespace(write=write, flush=lambda: None))
    assert daemon.exchange([{}]) == [({}, 2.0)]


def test_wrong_cpu_count_fails_before_setup(monkeypatch):
    monkeypatch.setattr(routing.os, 'sched_getaffinity', lambda pid: set(range(8)), raising=False)
    with pytest.raises(RuntimeError, match='four CPUs'):
        routing.cpu_budget()


def test_bad_restore_fails_the_burst(monkeypatch):
    session = routing.Conversation('s')
    session.state.update(next_request_seq=1, daemon_epoch='d', session_epoch='s', pipeline_id='p',
                         conversation_revision=0, manifest_generation=0)
    daemon = SimpleNamespace(proc=SimpleNamespace(pid=1), rss=lambda: 1)
    monkeypatch.setattr(routing.f8, 'cpu_seconds', lambda pid: 1)
    replies = iter([[({'blocks': [{'cache_hit': False, 'clean_text': 'text'}]}, 1)], [({'text': 'wrong'}, 1)]])
    monkeypatch.setattr(routing, 'exchange', lambda *args: next(replies))
    with pytest.raises(RuntimeError, match='restore mismatch'):
        routing.burst(None, [daemon], [session], 1, [{'n': 'text'}])


def test_pair_rejects_drift_and_excludes_priming(monkeypatch, tmp_path):
    def fake_daemon(*args):
        return SimpleNamespace(proc=SimpleNamespace(pid=routing.os.getpid(), returncode=0),
                               peak=100, close=lambda: None)

    drift = False

    def fake_burst(pool, daemons, sessions, turn, blocks):
        changed = drift and turn == 2 and len(daemons) == 2
        return dict(workers=len(daemons), digests=[changed], cpu_s=8 if turn else 1000,
                    reply_s=[1, 2, 4, 9] if turn else [1000] * 4)

    monkeypatch.setattr(routing, 'TimedDaemon', fake_daemon)
    monkeypatch.setattr(routing, 'cpu_budget', lambda: {'cpus': [0]})
    monkeypatch.setattr(routing, 'Path', lambda path: SimpleNamespace(iterdir=lambda: [SimpleNamespace(name='1')]))
    monkeypatch.setattr(routing.os, 'sched_getaffinity', lambda pid: {0}, raising=False)
    monkeypatch.setattr(routing.subprocess, 'run', lambda *args, **kwargs: None)
    monkeypatch.setattr(routing, 'exchange', lambda *args: None)
    monkeypatch.setattr(routing, 'burst', fake_burst)
    policy = tmp_path / 'policy.toml'
    policy.touch()
    report = routing.compare(policy, tmp_path)
    assert report['summary'][2] == dict(median_s=3, p95_s=9, median_burst_s=9,
                                        cpu_s_per_reply=2, sum_peak_bytes=200)
    assert [pair[0]['workers'] for pair in report['rounds']] == [1, 2] * 4
    drift = True
    with pytest.raises(RuntimeError, match='different outputs on turn 2'):
        routing.compare(policy, tmp_path)
