"""Model-free checks of the F8 budget gate and workload generator."""
import importlib.util
import json
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("f8_envelope", Path(__file__).with_name("f8_envelope.py"))
f8 = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(f8)
BUDGETS = json.loads(f8.BUDGETS.read_text())


QUIET = {"load": [0.5, 0.5, 0.5], "foreign": [], "quiet": True}


def foreign_record(cores=(0.7,) * 24, lengths=None, preflight_cores=0.3):
    """A `foreign-cpu-v1` record: a 30 s preflight, then contiguous intervals."""
    lengths = lengths or [5.0] * len(cores)
    pre = {"start_s": 0.0, "end_s": 30.0, "busy_s": 30.0 * preflight_cores + 3.0, "own_s": 3.0, "foreign": []}
    samples, t = [], 30.0
    for c, n in zip(cores, lengths):
        samples.append({"start_s": t, "end_s": t + n, "busy_s": c * n + 3.4 * n, "own_s": 3.4 * n, "foreign": []})
        t += n
    return {"rule": "foreign-cpu-v1", "preflight": pre, "samples": samples, "workload_end_s": t, "error": None}


def receipt(turn, quiet=True, concurrency=1, **overrides):
    probes = [QUIET, QUIET, QUIET]
    record = foreign_record() if quiet else foreign_record(cores=(0.7,) * 6 + (2.6,) * 6 + (0.7,) * 6)
    base = {
        "schema": f8.SCHEMA, "envelope": "laptop", "quiet": True,
        "budgets_sha256": f8.sha256_file(f8.BUDGETS),
        "harness_sha256": f8.sha256_file(Path(f8.__file__)),
        "policy_source": "gaze setup --non-interactive",
        "host": {"os": "Darwin", "machine": "arm64", "cpu_count": 18, "probes": probes, "foreign_cpu": record,
                 "release": "25.5.0", "boot_sha256": "a" * 64, "cpu": "Apple M5 Max"},
        "workload": {"seed": 20261126, "samples": len(turn), "turns_per_sample": 1,
                     "history_turns": 12, "history_bytes_target": 32768, "new_message_max_bytes": 4096,
                     "concurrent_sessions": concurrency, "daemon_args": []},
        "samples_ms": {"turn": turn, "reclean": [100.0] * len(turn), "restore": [5.0] * len(turn),
                       "cold_start": [900.0] * 5},
        "rss_bytes": {"steady": 800_000_000, "peak": 1_000_000_000},
    }
    base.update(overrides)
    return base


def test_passing_receipt_has_no_failures():
    assert f8.check(receipt([100.0] * 100), BUDGETS) == []


def test_p99_needs_one_hundred_turns():
    # 99 fast turns cannot name a p99, so the gate must not pass them.
    failures = f8.check(receipt([10.0] * 99), BUDGETS)
    assert failures == ["turn_p99_ms: missing measurement (not a pass)"]


def test_p99_allows_one_slow_turn_in_one_hundred_but_not_two():
    assert f8.check(receipt([100.0] * 99 + [1_200.0]), BUDGETS) == []
    turns = [100.0] * 98 + [1_200.0] * 2
    assert f8.check(receipt(turns), BUDGETS) == ["turn_p99_ms: 1200.0 exceeds budget 1000"]


def server_receipt(probes):
    r = receipt([100.0] * 100, concurrency=4, envelope="server")
    r["host"] = {"os": "Linux", "machine": "x86_64", "cpu_count": 4, "probes": probes}
    return r


def foreign_failures(record):
    r = receipt([100.0] * 100)
    r["host"]["foreign_cpu"] = record
    return [f for f in f8.check(r, BUDGETS) if "not quiet" in f]


def test_a_noisy_preflight_fails_however_quiet_the_run_after_it():
    assert foreign_failures(foreign_record(preflight_cores=2.2))
    assert foreign_failures(foreign_record(preflight_cores=1.5)) == []


def test_foreign_cpu_windows_are_weighted_by_elapsed_time():
    # One 14 s interval at 3.5 cores among 1 s intervals: an average over six
    # samples would read 1.2 cores; over 30 s of elapsed time it is 2.0.
    cores, lengths = (0.7,) * 20 + (3.5,) + (0.7,) * 16, [5.0] * 20 + [14.0] + [1.0] * 16
    assert foreign_failures(foreign_record(cores=cores, lengths=lengths))


def test_a_sustained_competitor_fails_but_a_brief_burst_does_not():
    assert foreign_failures(foreign_record(cores=(0.7,) * 6 + (4.0,) + (0.7,) * 6)) == []
    assert foreign_failures(foreign_record(cores=(0.7,) * 6 + (2.5,) * 6 + (0.7,) * 6))


def test_gaps_stalls_short_coverage_and_sampler_failures_fail():
    gap = foreign_record()
    gap["samples"][5]["start_s"] += 1.0
    stall = foreign_record(cores=(0.7,) * 3, lengths=[5.0, 16.0, 5.0])
    short = foreign_record()
    short["workload_end_s"] += 5.0
    no_end = foreign_record()
    del no_end["workload_end_s"]
    failed = dict(foreign_record(), error="RuntimeError: process census failed")
    missing = None
    for record in (gap, stall, short, no_end, failed, missing):
        assert foreign_failures(record), record


def test_non_finite_or_negative_values_fail():
    # A NaN workload end skips the coverage check, and a NaN CPU value can make
    # the busiest window compare as quiet; a negative own time inflates nothing.
    nan_end = dict(foreign_record(cores=(0.7,)), workload_end_s=float("nan"))
    nan_busy = foreign_record()
    nan_busy["samples"][2]["busy_s"] = float("nan")
    inf_busy = foreign_record()
    inf_busy["samples"][2]["busy_s"] = float("inf")
    negative = foreign_record()
    negative["samples"][2]["own_s"] = -1.0
    text = foreign_record()
    text["samples"][2]["busy_s"] = "3.0"
    for record in (nan_end, nan_busy, inf_busy, negative, text):
        assert foreign_failures(record), record


def test_workload_end_must_fall_after_the_preflight_and_within_coverage():
    record = foreign_record()
    pre_end, last = record["preflight"]["end_s"], record["samples"][-1]["end_s"]
    for end in (-1.0, 0.0, pre_end, last + 0.001):
        assert foreign_failures(dict(record, workload_end_s=end)), end
    for end in (pre_end + 0.001, last):
        assert foreign_failures(dict(record, workload_end_s=end)) == [], end


def test_a_negative_preflight_start_cannot_dilute_the_preflight():
    # 63 busy and 3 own CPU-seconds is 2.0 foreign cores over [0, 30] but 1.94 over [-1, 30].
    record = foreign_record()
    record["preflight"].update(busy_s=63.0, own_s=3.0)
    assert foreign_failures(record)
    record["preflight"]["start_s"] = -1.0
    assert foreign_failures(record)
    quiet = foreign_record()
    quiet["preflight"]["start_s"] = -1.0
    assert foreign_failures(quiet)


def test_windows_aligned_to_either_boundary_are_checked():
    # 10 s at 0, 3 and 1.5 cores, then 13 s at 1.7: no window ending at a boundary
    # reaches 2.0, but 10-40 s averages (30 + 15 + 17) / 30 = 2.07 cores.
    assert foreign_failures(foreign_record(cores=(0.0, 3.0, 1.5, 1.7), lengths=[10.0, 10.0, 10.0, 13.0]))


def test_every_interval_and_the_preflight_need_a_process_census():
    for where in ("sample", "preflight"):
        record = foreign_record()
        del (record["samples"][1] if where == "sample" else record["preflight"])["foreign"]
        assert foreign_failures(record), where


def test_a_foreign_build_at_any_sample_fails_without_using_cpu():
    record = foreign_record()
    record["samples"][3]["foreign"] = ["cargo build"]
    assert foreign_failures(record)


def test_load1_without_foreign_cpu_does_not_fail_a_laptop_receipt():
    # macOS load1 also counts threads waiting on disk I/O; the laptop rule gates on foreign CPU.
    r = receipt([100.0] * 100)
    r["host"]["probes"] = [QUIET, {"load": [6.4, 4.2, 3.4], "own_cores": 3.1, "foreign": [], "quiet": False}, QUIET]
    assert f8.check(r, BUDGETS) == []


def test_load_in_the_middle_of_a_run_fails_even_if_the_stored_flag_says_quiet():
    failures = f8.check(receipt([100.0] * 100, quiet=False, rss_bytes={"steady": None, "peak": 1}), BUDGETS)
    assert any("not quiet" in f for f in failures)
    assert "steady_rss_bytes: missing measurement (not a pass)" in failures


def test_nonpositive_or_inverted_rss_is_invalid_on_either_side():
    # Each would sit under the RSS ceilings and pass; the boundary cases next to them stay valid.
    for bad in ({"steady": 0, "peak": 1_000_000_000}, {"steady": -1, "peak": 1_000_000_000},
                {"steady": 800_000_000, "peak": 0}, {"steady": 800_000_001, "peak": 800_000_000}):
        failures = f8.check(receipt([100.0] * 100, rss_bytes=bad), BUDGETS)
        assert failures and all("not a pass" in f for f in failures), bad
        assert f8.gate(side("b", [3_000.0] * 100, rss_bytes=bad), side("c", [2_900.0] * 100), BUDGETS)["failures"]
        assert f8.gate(side("b", [3_000.0] * 100), side("c", [2_900.0] * 100, rss_bytes=bad), BUDGETS)["failures"]
    for good in ({"steady": 1, "peak": 1}, {"steady": 800_000_000, "peak": 800_000_000}):
        assert f8.check(receipt([100.0] * 100, rss_bytes=good), BUDGETS) == [], good


def test_laptop_budget_label_names_the_foreign_cpu_rule():
    assert "load1" not in BUDGETS["envelopes"]["laptop"]["machine"]
    assert "foreign CPU" in BUDGETS["envelopes"]["laptop"]["machine"]


def test_receipt_must_match_the_decided_configuration():
    cases = {
        "daemon flags": {"workload": {"seed": 20261126, "samples": 100, "turns_per_sample": 1,
                                      "concurrent_sessions": 1, "daemon_args": ["--safety-net", "none"]}},
        "budgets file": {"budgets_sha256": "0" * 64},
        "gaze setup": {"policy_source": "custom"},
        "platform": {"host": {"os": "Linux", "machine": "x86_64", "cpu_count": 4, "probes": [QUIET, QUIET]}},
    }
    for needle, override in cases.items():
        failures = f8.check(receipt([100.0] * 100, **override), BUDGETS)
        assert any(needle in f for f in failures), (needle, failures)


def test_cold_start_needs_five_runs():
    r = receipt([100.0] * 100)
    r["samples_ms"]["cold_start"] = [900.0] * 4
    assert any("fewer than 5" in f for f in f8.check(r, BUDGETS))


def test_wrong_concurrency_fails():
    assert any("concurrent" in f for f in f8.check(receipt([100.0] * 100, concurrency=4), BUDGETS))


def test_workload_shape_is_deterministic_and_in_bounds():
    history, new = f8.conversation(7, 3)
    assert (history, new) == f8.conversation(7, 3)
    size = sum(len(h.encode()) for h in history)
    assert len(history) == 12 and 28 * 1024 <= size <= 32 * 1024
    assert all(len(n.encode()) <= 4 * 1024 for n in new)
    assert all("@" in n or "DE89" in n or "straße" in n.lower() or "Germany" in n or "Anschrift" in n for n in new)


def test_token_prefixes_normalize_per_sample():
    value = {"t": "<0a1b2c3d:EMAIL_1> and <ffffffff:IBAN_1> <0a1b2c3d:EMAIL_2>",
             "u": ["email1.0a1b2c3d@gaze-fake.invalid", "ffffffff:name_1", "deadbeef0a1b2c3d:x"]}
    assert f8.normalize(value, {}) == {"t": "<S0:EMAIL_1> and <S1:IBAN_1> <S0:EMAIL_2>",
                                       "u": ["email1.S0@gaze-fake.invalid", "S1:name_1", "deadbeef0a1b2c3d:x"]}


def test_exchange_reads_a_burst_of_replies_written_at_once(tmp_path, monkeypatch):
    # A server-mode burst: the daemon answers four frames in one write. The
    # harness must not strand buffered replies behind an empty descriptor.
    import stat
    import sys
    fake = tmp_path / "fake-gaze"
    fake.write_text(
        f"#!{sys.executable}\n"
        "import sys\n"
        "lines = [sys.stdin.readline() for _ in range(4)]\n"
        "sys.stdout.write(''.join(lines)); sys.stdout.flush()\n"
        "sys.stdin.read()\n"
    )
    fake.chmod(fake.stat().st_mode | stat.S_IEXEC)
    monkeypatch.setattr(f8, "EXCHANGE_TIMEOUT", 5.0)
    daemon = f8.Daemon(fake, tmp_path / "policy.toml", tmp_path / "stderr.log")
    try:
        replies = daemon.exchange([{"n": i} for i in range(4)])
        assert [r for r, _ in replies] == [{"n": i} for i in range(4)]
    finally:
        daemon.close()
    assert daemon.proc.returncode == 0 and daemon.peak > 0


def test_the_server_keeps_the_load1_rule_and_the_daemons_own_cores_do_not_count():
    busy_self = {"load": [3.5, 2.0, 1.0], "own_cores": 2.0, "foreign": [], "quiet": True}
    busy_other = {"load": [3.5, 2.0, 1.0], "own_cores": 1.0, "foreign": [], "quiet": True}
    assert not [f for f in f8.check(server_receipt([QUIET, busy_self, QUIET]), BUDGETS) if "not quiet" in f]
    assert any("not quiet" in f for f in f8.check(server_receipt([QUIET, busy_other, QUIET]), BUDGETS))


def test_a_sibling_build_of_the_same_shell_is_foreign_but_a_child_is_not():
    import subprocess
    import sys
    sleeper = [sys.executable, "-c", "import time; time.sleep(30)", "cargo", "build"]
    probe = (f"import importlib.util; s = importlib.util.spec_from_file_location('f8', {str(f8.__file__)!r}); "
             "m = importlib.util.module_from_spec(s); s.loader.exec_module(m); print(m.foreign_processes())")
    script = f"{subprocess.list2cmdline(sleeper)} & S=$!; {subprocess.list2cmdline([sys.executable, '-c', probe])}; kill $S"
    shell = subprocess.run(["sh", "-c", script], capture_output=True, text=True, timeout=60)
    assert "cargo build" in shell.stdout, shell
    before = f8.foreign_processes()
    child = subprocess.Popen(sleeper)
    try:
        assert f8.foreign_processes() == before
    finally:
        child.kill(), child.wait()


def raises(census):
    try:
        census()
    except RuntimeError:
        return True
    return False


def test_a_failed_ps_census_raises(monkeypatch):
    # The process census and the macOS CPU census both read ps on every platform here.
    import subprocess
    monkeypatch.setattr(f8.subprocess, "run",
                        lambda *a, **k: subprocess.CompletedProcess(a[0], 1, stdout="", stderr="denied"))
    assert raises(f8.foreign_processes) and raises(f8.cpu_table_ps)


def test_a_proc_census_without_this_process_raises(monkeypatch, tmp_path):
    # The Linux CPU census reads /proc; one that does not list this process fails closed.
    (tmp_path / "1").mkdir()
    real_path = f8.Path
    monkeypatch.setattr(f8, "Path", lambda p: tmp_path if p == "/proc" else real_path(p))
    monkeypatch.setattr(f8, "proc_stat", lambda pid: (0, 1.0))
    assert raises(f8.cpu_table_proc)


def test_cpu_table_dispatches_by_platform(monkeypatch):
    linux = f8.Path("/proc/self/stat").exists()
    monkeypatch.setattr(f8, "cpu_table_proc", lambda: "proc")
    monkeypatch.setattr(f8, "cpu_table_ps", lambda: "ps")
    assert f8.cpu_table() == ("proc" if linux else "ps")


def test_foreign_cpu_excludes_own_children_and_counts_other_processes():
    # The same busy work, once as this process's children and once detached from
    # it as a run of short-lived processes that exit between samples.
    import shlex
    import subprocess
    import sys
    import time
    # Two parallel workers, each six 0.25 s bursts in separate processes.
    burst = shlex.join([sys.executable, "-c", "import time\nend = time.time() + 0.25\nwhile time.time() < end: pass"])
    work = " & ".join([f"( {' ; '.join([burst] * 6)} )"] * 2)
    meter = f8.ForeignCpu(time.monotonic())
    meter.sample()
    subprocess.run(["sh", "-c", f"{work} ; wait"], check=True)
    own = f8.foreign_cores(meter.sample())
    subprocess.run(["sh", "-c", f"( {work} ; wait ) >/dev/null 2>&1 &"], check=True)
    time.sleep(1.8)
    other = f8.foreign_cores(meter.sample())
    assert other - own > 1.0, (own, other)


def test_cpu_seconds_reads_this_process():
    import os
    import time
    start = f8.cpu_seconds(os.getpid())
    deadline = time.process_time() + 0.3
    while time.process_time() < deadline:
        pass
    assert f8.cpu_seconds(os.getpid()) - start >= 0.2


def test_own_share_never_exceeds_what_the_daemon_added_to_load1():
    # Four busy cores for 30 s add 4 * (1 - e^-0.5) to load1; the estimate must stay below.
    import math
    daemon = f8.Daemon.__new__(f8.Daemon)
    daemon._last_cpu, daemon.own_cores = None, 0.0
    for step in range(7):
        daemon.observe_cpu(step * 5.0, step * 5.0 * 4)
    assert 0 < daemon.own_cores <= 4 * (1 - math.exp(-0.5))
    assert daemon.own_cores_at(30.0 + 60.0) < daemon.own_cores * 0.37


def test_own_cores_outside_the_possible_range_fail():
    r = receipt([100.0] * 100)
    r["host"]["probes"] = [QUIET, {"load": [0.5] * 3, "own_cores": 99.0, "foreign": [], "quiet": True}, QUIET]
    assert any("own_cores" in f for f in f8.check(r, BUDGETS))
    r["host"]["probes"] = [dict(QUIET, own_cores=1.0), QUIET]
    assert any("own_cores" in f for f in f8.check(r, BUDGETS))

def test_every_amendment_matches_the_live_budget():
    # A budget changes only through a dated amendment; the latest one per budget is in force.
    latest = {}
    for amendment in BUDGETS["amendments"]:
        assert amendment["date"] and amendment["reason"] and amendment["measurements"]
        for name, change in amendment["change"].items():
            latest[(amendment["envelope"], name)] = change["to"]
    for (envelope, name), value in latest.items():
        live = BUDGETS["envelopes"][envelope]
        assert (live["budgets"][name] if name in live["budgets"] else live[name]) == value
    # Every envelope gates unless its latest amendment says otherwise.
    for name, envelope in BUDGETS["envelopes"].items():
        assert envelope["release_gate"] is latest.get((name, "release_gate"), True)
        # A report-only budget keeps its target, names a known guard, and came by amendment.
        assert envelope.get("report_only", {}) == latest.get((name, "report_only"), {})
        for budget, rule in envelope.get("report_only", {}).items():
            assert budget in envelope["budgets"] and rule["guard"] == "candidate_not_worse_than_base"


def side(commit, reclean, turn=None, **overrides):
    fields = {"commit": commit, "binary_sha256": commit * 8, "output_sha256": "d" * 64, **overrides}
    r = receipt(turn or [100.0] * 100, **fields)
    r["samples_ms"]["reclean"] = reclean
    return r


def paired(base_reclean, cand_reclean, **cand_overrides):
    return f8.gate(side("b", base_reclean), side("c", cand_reclean, **cand_overrides), BUDGETS)


def test_reclean_is_report_only_for_one_laptop_receipt_but_keeps_its_target():
    r = side("c", [3_000.0] * 100)
    assert f8.check(r, BUDGETS) == []
    assert f8.evaluate(r, BUDGETS)["reports"] == [
        "reclean_p95_ms: 3000.0 misses target 2000 (report-only; paired guard in gate)"]
    assert BUDGETS["envelopes"]["laptop"]["budgets"]["reclean_p95_ms"] == 2000


def test_gate_passes_a_candidate_that_improves_on_a_base_over_target_and_reports_the_miss():
    result = paired([3_000.0] * 100, [2_500.0] * 100)
    assert result["pass"], result["failures"]
    (guard,) = result["guards"]
    assert (guard["target"], guard["base"], guard["candidate"], guard["delta"]) == (2000, 3000.0, 2500.0, -500.0)
    assert not guard["candidate_meets_target"] and guard["known_miss"]
    assert result["candidate_reports"]


def test_gate_accepts_equal_reclean_without_tolerance_either_way():
    assert paired([2_500.0] * 100, [2_500.0] * 100)["pass"]
    # 0.1 ms worse, unrounded, is worse.
    assert not paired([2_500.0] * 100, [2_500.1] * 100)["pass"]


def test_gate_fails_a_reclean_regression_above_and_below_the_target():
    for base, cand in ((2_500.0, 2_600.0), (1_000.0, 1_500.0)):
        result = paired([base] * 100, [cand] * 100)
        assert any("worse than base" in f for f in result["failures"]), (base, cand)


def test_a_base_miss_of_a_hard_budget_never_excuses_the_candidate():
    slow = [100.0] * 98 + [1_200.0] * 2
    base = side("b", [3_000.0] * 100, turn=slow)
    cand = side("c", [2_900.0] * 100, turn=slow)
    result = f8.gate(base, cand, BUDGETS)
    assert result["failures"] == ["candidate: turn_p99_ms: 1200.0 exceeds budget 1000"]
    # A base-only hard miss is reported and does not fail a clean candidate.
    result = f8.gate(base, side("c", [2_900.0] * 100), BUDGETS)
    assert result["pass"] and result["base_misses"] == ["turn_p99_ms: 1200.0 exceeds budget 1000"]


def test_steady_rss_still_gates_the_candidate():
    result = paired([3_000.0] * 100, [2_900.0] * 100, rss_bytes={"steady": 1_350_000_001, "peak": 1_400_000_000})
    assert result["failures"] == ["candidate: steady_rss_bytes: 1350000001.0 exceeds budget 1350000000"]


def test_gate_fails_closed_on_missing_malformed_or_noisy_evidence():
    assert not paired([3_000.0] * 100, [2_900.0] * 99)["pass"]          # one re-clean value short
    assert not paired([3_000.0] * 100, ["fast"] * 100)["pass"]           # malformed samples
    assert not paired([3_000.0] * 100, [float("nan")] * 100)["pass"]     # not a number
    for field in ("samples", "turns_per_sample", "seed"):
        unsized = side("c", [2_900.0] * 100)
        del unsized["workload"][field]
        assert any("workload" in f for f in f8.gate(side("b", [3_000.0] * 100), unsized, BUDGETS)["failures"])
    cold = side("c", [2_900.0] * 100)
    cold["samples_ms"]["cold_start"][0] = -1.0
    assert not f8.gate(side("b", [3_000.0] * 100), cold, BUDGETS)["pass"]
    noisy = f8.gate(side("b", [3_000.0] * 100, quiet=False), side("c", [2_900.0] * 100), BUDGETS)
    assert any(f.startswith("base invalid: host was not quiet") for f in noisy["failures"])


def test_one_receipt_is_not_a_pair():
    r = side("c", [2_900.0] * 100)
    assert any("one receipt is not a pair" in f for f in f8.gate(r, r, BUDGETS)["failures"])
    unsourced = side("b", [3_000.0] * 100)
    del unsourced["commit"]
    assert any("commit missing" in f for f in f8.gate(unsourced, r, BUDGETS)["failures"])


def test_gate_requires_identical_output_and_workload():
    assert "outputs differ" in paired([3_000.0] * 100, [2_900.0] * 100, output_sha256="e" * 64)["failures"]
    cand = side("c", [2_900.0] * 100)
    cand["workload"]["seed"] = 1
    assert "receipts used different workloads" in f8.gate(side("b", [3_000.0] * 100), cand, BUDGETS)["failures"]


def test_laptop_gate_requires_one_boot_and_one_harness():
    base = side("b", [3_000.0] * 100)
    for section, field, changed in [("host", "boot_sha256", "b" * 64), ("host", "release", "25.6.0"),
                                    ("host", "cpu_count", 16), ("host", "cpu", "Apple M4"),
                                    ("workload", "history_bytes_target", 1024),
                                    ("workload", "new_message_max_bytes", 512), ("workload", "history_turns", 1)]:
        cand = side("c", [2_900.0] * 100)
        cand[section][field] = changed
        assert not f8.gate(base, cand, BUDGETS)["pass"], field
        del cand[section][field]
        assert not f8.gate(base, cand, BUDGETS)["pass"], field
    for digest in (None, "e" * 64):
        assert not paired([3_000.0] * 100, [2_900.0] * 100, harness_sha256=digest)["pass"]


def test_server_reclean_keeps_its_absolute_budget():
    server = BUDGETS["envelopes"]["server"]
    assert "report_only" not in server and server["release_gate"] is False
    r = receipt([100.0] * 100, concurrency=4, envelope="server",
                host={"os": "Linux", "machine": "x86_64", "cpu_count": 4, "probes": [QUIET, QUIET]})
    r["samples_ms"]["reclean"] = [3_500.0] * 100
    assert f8.check(r, BUDGETS) == ["reclean_p95_ms: 3500.0 exceeds budget 3000"]


def test_a_truncated_tail_cannot_hide_a_reclean_regression():
    # The slow tail fails the guard; dropping it to fake a faster p95 must fail too.
    base = [3_000.0] * 100
    assert not paired(base, [2_900.0] * 94 + [10_000.0] * 6)["pass"]
    truncated = paired(base, [2_900.0] * 94)
    assert any("94 values, the workload produces 100" in f for f in truncated["failures"])


def test_a_malformed_observation_outside_the_percentile_still_fails():
    # The NaN would sort past the p95 rank; it must be rejected, not ignored.
    for bad in (float("nan"), float("inf"), -1.0, "2900", None, True):
        result = paired([3_000.0] * 100, [2_900.0] * 99 + [bad])
        assert any("finite nonnegative" in f for f in result["failures"]), bad
    turns = [100.0] * 99 + [float("nan")]
    assert any("samples_ms.turn" in f for f in f8.check(receipt(turns), BUDGETS))


def test_a_receipt_without_a_workload_is_invalid_not_a_crash():
    r = receipt([100.0] * 100)
    del r["workload"]
    assert f8.check(r, BUDGETS) == ["workload or samples_ms missing (not a pass)"]
