#!/usr/bin/env python3
"""F8 chat-turn performance envelope: measure a warm daemon against fixed budgets.

The workload is the one decided for gaze 1.0 (F8): a warm `gaze daemon`
session holding a 12-turn EN/DE conversation of about 32 KiB, plus a new user
message of up to 4 KiB that contains PII, under the policy `gaze setup` writes.
Restore is the daemon's source-byte strict restore.

Each sample opens a daemon protocol v2 `text-blocks-v1` session, primes it with
the 12 history blocks in one `clean_blocks` call, then times one or more new
turns. A turn sends the complete inventory: history blocks by hash only, the new
block with its text. This is how a resident integration such as Teyos sends a
conversation. After the timed turns the sample also times a full `resync`
(re-clean of every block) and a strict `restore` of the newest cleaned block,
which must reproduce its raw text exactly.

All text is synthetic. Names are invented, email addresses use
`example.invalid`, phone numbers use the fictional NANPA 555-0100..0199 and
BNetzA drama ranges, and the IBAN is the documented `DE89 3704 0044 0532 0130 00`
example.

Subcommands:

    measure  run the workload against one binary and write a receipt
    check    judge one receipt against docs/reference/benchmarks/f8-budgets.json
    compare  require two receipts to have identical output digests
    gate     the release gate: a candidate receipt against its main-base receipt

A budget listed under an envelope's `report_only` keeps its target and is still
reported by `check`, but does not fail one receipt. `gate` holds it with its
guard instead: `candidate_not_worse_than_base` requires the candidate value to be
no higher than the base value, unrounded and without tolerance. Every other
budget gates the candidate absolutely, whatever the base measured. One receipt is
never release evidence for an envelope with report-only budgets.

Only envelopes with `release_gate: true` gate a release. The others still get a
published, measured receipt; `check` judges it the same way and says it does
not gate.

A receipt records every latency, RSS samples, host load, binary and policy
hashes, and one SHA-256 over the canonical cleaned outputs (manifests and token
metadata included) with random session token prefixes normalized. Equal digests
from a base and a candidate binary show byte-identical output on this workload.

`measure` writes the policy itself with the binary's own `gaze setup` and passes
no other daemon flags, so a receipt always describes the decided profile.

A timing claim needs the Solo `bench-machine` lease and a quiet host. Each
envelope names its quiet rule in `QUIET_RULES`.

The laptop rule (`foreign-cpu-v1`) measures foreign load directly. A 30 s
preflight, judged on its own, must pass before the run. Then a sampler records
contiguous intervals of about 5 s over the whole run, from the preflight's end
through setup, cold starts and the daemon workload to the end. Each interval
carries its monotonic bounds, the host's busy CPU-seconds (Mach
`HOST_CPU_LOAD_INFO` on macOS, /proc/stat on Linux), the CPU-seconds this
harness's own process tree used, and a census of foreign build and benchmark
processes. The host is quiet when the preflight and every interval have no such
process, and foreign CPU averaged over every 30 s of elapsed time, weighted by
time, stays under 2.0 cores. A gap in coverage, an interval over 15 s, or a
sampler or census failure fails the receipt. On the bench Mac at idle, other
processes averaged 0.3 to 0.7 cores and at most 0.95 over 30 s; two competing
busy cores fail. load1 is still probed for diagnosis; macOS load1 also counts
threads waiting on disk I/O and reached 6 in a run whose foreign CPU stayed
under 1 core.

The server rule (`load1-v1`) is the original one: load1 below 2.0 and no
foreign build or benchmark process at every probe (start, every few seconds
during the run, end). Probes taken while the daemon runs subtract the cores the
daemon itself used over the last minute, so its own intra-op threads do not
count as foreign load. It has not been validated against the foreign CPU rule on
the shared-vCPU orb, so it stays as it was. `check` recomputes quietness from the probes
and fails a receipt that is not quiet, that was measured against other budgets,
another platform or extra daemon flags, that misses any budgeted measurement,
or that exceeds any gating budget. Budgets are fixed before measuring; never edit them to fit
a result.

Usage (from the repository root):

    python3 scripts/perf/f8_envelope.py measure --binary target/release/gaze \\
        --envelope laptop --output target/f8/laptop.json
    python3 scripts/perf/f8_envelope.py check target/f8/laptop.json
    python3 scripts/perf/f8_envelope.py compare base.json candidate.json
    python3 scripts/perf/f8_envelope.py gate base.json candidate.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import random
import queue
import signal
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BUDGETS = ROOT / "docs/reference/benchmarks/f8-budgets.json"
SCHEMA = "gaze-f8-envelope-v1"
QUIET_LOAD_1M = 2.0
QUIET_RULES = {"laptop": "foreign-cpu-v1", "server": "load1-v1"}
QUIET_FOREIGN_CORES = 2.0
QUIET_WINDOW_SECONDS = 30.0
PREFLIGHT_SECONDS = 30.0
FOREIGN = re.compile(
    r"cargo (build|test|run|clippy)|rustc |clean_for_bench|run_no_opf_benchmark|"
    r"privacy-filter/venv/bin/opf|opf_daemon|f8_envelope\.py measure|cargo (check|nextest|bench)|"
    r"gaze daemon"
)
# Session prefixes in bracket (`<hex:Class_1>`), bare (`hex:class_1`) and
# fake-email (`email1.hex@gaze-fake.invalid`) token forms.
TOKEN_PREFIX = re.compile(r"(?<![0-9A-Za-z])([0-9a-f]{8})(?=:|@gaze-fake\.invalid)")
PLATFORMS = {"laptop": ("Darwin", "arm64"), "server": ("Linux", "x86_64")}
PROBE_SECONDS = 5.0
MAX_INTERVAL_SECONDS = 15.0
LOAD_TIME_CONSTANT = 60.0
EXCHANGE_TIMEOUT = 600.0
COLD_RUNS_MIN = 5
HISTORY_TURNS = 12
HISTORY_BYTES = 32 * 1024
NEW_MESSAGE_MAX = 4 * 1024
PROFILE = "text-blocks-v1"
PROJECTION = "f8-chat-v1"

# Synthetic, fictional values only (AGENTS.md rule 2).
FIRST = ["Mara", "Jonas", "Lena", "Tobias", "Ines", "Felix", "Greta", "Paul"]
LAST = ["Feldheim", "Quandt", "Ostermeyer", "Brandlow", "Kessler", "Wendrich", "Holmberg"]
STREETS = ["Lindenweg", "Am Kiesgrund", "Birkenallee", "Quellstraße"]
CITIES = [("10115", "Berlin"), ("80331", "München"), ("50667", "Köln"), ("20095", "Hamburg")]
IBAN = "DE89 3704 0044 0532 0130 00"

EN = [
    "Thanks for the summary, that matches what I saw in the logs yesterday.",
    "Can you rewrite the onboarding paragraph so it reads less like a contract?",
    "The release checklist still mentions the old staging cluster; please drop it.",
    "I compared both drafts and prefer the second one, mostly for the shorter intro.",
    "Please keep the tone friendly but direct, and avoid marketing phrases.",
    "We agreed to ship the migration on Tuesday after the backup finishes.",
    "The invoice export failed twice because the date column was empty.",
    "Could you list the open questions at the end so I can forward them?",
]
DE = [
    "Danke für die Zusammenfassung, das deckt sich mit meinen Notizen.",
    "Kannst du den Absatz zur Kündigungsfrist etwas klarer formulieren?",
    "Die Rechnung vom letzten Monat ist noch nicht im System verbucht.",
    "Bitte prüfe, ob der Termin am Donnerstag noch passt.",
    "Wir haben beschlossen, die alte Schnittstelle Ende des Quartals abzuschalten.",
    "Der Export enthält doppelte Zeilen, vermutlich wegen der Zeitzone.",
    "Schick mir bitte eine kurze Liste der offenen Punkte.",
    "Die Lieferung kam beschädigt an, ich habe Fotos gemacht.",
]


def person(rng: random.Random) -> str:
    return f"{rng.choice(FIRST)} {rng.choice(LAST)}"


def pii_sentence(rng: random.Random, german: bool) -> str:
    name = person(rng)
    local = name.lower().replace(" ", ".")
    zipcode, city = rng.choice(CITIES)
    street = f"{rng.choice(STREETS)} {rng.randint(1, 98)}"
    phone_us = f"(415) 555-01{rng.randint(0, 99):02d}"
    phone_de = f"+49 171 39200{rng.randint(0, 99):02d}"
    choices = [
        f"Kontakt: {name}, {local}@example.invalid, Telefon {phone_de}." if german
        else f"Contact {name} at {local}@example.invalid or {phone_us}.",
        f"Bitte überweise den Betrag auf {IBAN}, Kontoinhaber {name}." if german
        else f"Please refund the amount to {IBAN}, account holder {name}.",
        f"Die neue Anschrift lautet {street}, {zipcode} {city}." if german
        else f"Ship it to {name}, {street}, {zipcode} {city}, Germany.",
    ]
    return rng.choice(choices)


def message(rng: random.Random, size: int, german: bool, pii: bool) -> str:
    pool = DE if german else EN
    parts = [pii_sentence(rng, german)] if pii else []
    while sum(len(p.encode()) + 1 for p in parts) < size:
        parts.append(pii_sentence(rng, german) if pii and rng.random() < 0.15 else rng.choice(pool))
    text = " ".join(parts)
    while len(text.encode()) > size and len(parts) > 1:
        parts.pop()
        text = " ".join(parts)
    return text


def conversation(seed: int, turns: int) -> tuple[list[str], list[str]]:
    """Return 12 history blocks of about 32 KiB and `turns` new messages of at most 4 KiB."""
    rng = random.Random(seed)
    per_block = HISTORY_BYTES // HISTORY_TURNS
    history = [message(rng, per_block, german=i % 2 == 1, pii=rng.random() < 0.5)
               for i in range(HISTORY_TURNS)]
    new = [message(rng, rng.randint(512, NEW_MESSAGE_MAX), german=rng.random() < 0.5, pii=True)
           for _ in range(turns)]
    return history, new


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def normalize(value, prefixes: dict[str, str]):
    """Replace random session token prefixes with per-sample ordinals."""
    if isinstance(value, str):
        return TOKEN_PREFIX.sub(lambda m: "S%s" % prefixes.setdefault(m.group(1), str(len(prefixes))), value)
    if isinstance(value, list):
        return [normalize(item, prefixes) for item in value]
    if isinstance(value, dict):
        return {key: normalize(item, prefixes) for key, item in value.items()}
    return value


def percentile(values: list[float], q: float) -> float | None:
    """Nearest-rank percentile; None when there are too few samples to name it."""
    # Rounding keeps float error from turning 1 / 0.05 into 21 required samples.
    if len(values) < math.ceil(round(1 / (1 - q), 9)):
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(round(q * len(ordered), 9)) - 1)]


def rss_bytes(pid: int) -> int | None:
    status = Path(f"/proc/{pid}/status")
    if status.exists():
        for line in status.read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
        return None
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return int(out) * 1024 if out.isdigit() else None


def foreign_processes() -> list[str]:
    """Matching processes other than this harness, its ancestors and its descendants.

    Only the harness's own descendants are excluded; a build started by the same
    shell is a sibling and counts. A failed process census raises.
    """
    run = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True)
    table = []
    for line in run.stdout.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
            table.append((int(parts[0]), int(parts[1]), parts[2]))
    me = os.getpid()
    if run.returncode or not any(pid == me for pid, _, _ in table):
        raise RuntimeError(f"process census failed (ps exit {run.returncode})")
    parent = {pid: ppid for pid, ppid, _ in table}
    mine, cursor = set(), me
    while cursor and cursor not in mine:
        mine.add(cursor)
        cursor = parent.get(cursor, 0)
    children: dict[int, list[int]] = {}
    for pid, ppid, _ in table:
        children.setdefault(ppid, []).append(pid)
    stack = list(children.get(me, []))
    while stack:
        pid = stack.pop()
        if pid not in mine:
            mine.add(pid)
            stack.extend(children.get(pid, []))
    found = {FOREIGN.search(cmd).group(0) for pid, _, cmd in table if pid not in mine and FOREIGN.search(cmd)}
    return sorted(found)


def ps_seconds(clock: str) -> float:
    """`ps` cumulative CPU time, `[[dd-]hh:]mm:ss[.cc]`, in seconds."""
    days, _, clock = clock.rpartition("-")
    seconds = 0.0
    for part in clock.split(":"):
        seconds = seconds * 60 + float(part)
    return seconds + (int(days) * 86400 if days else 0)


def proc_stat(pid: int) -> tuple[int, float] | None:
    """Parent pid and cumulative user and system CPU seconds from /proc."""
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    except (OSError, IndexError):
        return None
    return int(fields[1]), (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def cpu_seconds(pid: int) -> float | None:
    """Cumulative user and system CPU time of one process."""
    if Path("/proc/self/stat").exists():
        stat = proc_stat(pid)
        return stat[1] if stat else None
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return ps_seconds(out) if out else None


def cpu_table_proc() -> dict[int, tuple[int, float]]:
    """Linux: parent pid and cumulative CPU seconds of every live process from /proc."""
    stats = {int(p.name): proc_stat(int(p.name)) for p in Path("/proc").iterdir() if p.name.isdigit()}
    table = {pid: stat for pid, stat in stats.items() if stat}
    if os.getpid() not in table:
        raise RuntimeError("CPU census failed (/proc did not list this process)")
    return table


def cpu_table_ps() -> dict[int, tuple[int, float]]:
    """macOS: parent pid and cumulative CPU seconds of every live process from ps."""
    run = subprocess.run(["ps", "-axo", "pid=,ppid=,time="], capture_output=True, text=True)
    table = {}
    for line in run.stdout.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
            table[int(parts[0])] = (int(parts[1]), ps_seconds(parts[2]))
    if run.returncode or os.getpid() not in table:
        raise RuntimeError(f"CPU census failed (ps exit {run.returncode})")
    return table


def cpu_table() -> dict[int, tuple[int, float]]:
    """Every live process's parent pid and CPU seconds; a failed census raises."""
    return cpu_table_proc() if Path("/proc/self/stat").exists() else cpu_table_ps()


class ForeignCpu:
    """Host busy CPU and this harness's own CPU between consecutive samples.

    Host-wide busy CPU comes from /proc/stat on Linux (steal excluded: it is time
    other virtual machines got) and the Mach host CPU tick counters on macOS, so
    processes that start and exit between samples count. The harness's own share
    is its own and its reaped children's rusage (cold starts, `gaze setup`, the
    daemon after it exits) plus every live descendant, so the daemon's own
    threads never count as foreign. Ancestors, such as the shell or agent that
    started the harness, are foreign.
    """

    # 32-bit Mach tick counters wrap; deltas are taken modulo this.
    MACH_WRAP = 2 ** 32

    def __init__(self, origin: float):
        self.origin = origin
        self._mach = None
        if not Path("/proc/stat").exists():
            import ctypes
            lib = ctypes.CDLL("/usr/lib/libSystem.dylib")
            lib.mach_host_self.restype = ctypes.c_uint
            self._mach = (ctypes, lib, lib.mach_host_self())
        self._last: tuple[float, list[int], float] | None = None

    def _host_busy_ticks(self) -> list[int]:
        if self._mach is None:
            # user nice system idle iowait irq softirq steal; idle and iowait are not busy.
            fields = [int(x) for x in Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:9]]
            return [fields[0], fields[1], fields[2], fields[5], fields[6]]
        ctypes, lib, host = self._mach
        ticks, count = (ctypes.c_uint * 4)(), ctypes.c_uint(4)
        # HOST_CPU_LOAD_INFO: user, system, idle, nice ticks summed over every core.
        if lib.host_statistics(host, 3, ticks, ctypes.byref(count)):
            raise OSError("host_statistics(HOST_CPU_LOAD_INFO) failed")
        return [ticks[0], ticks[1], ticks[3]]

    @staticmethod
    def _own_seconds() -> float:
        import resource
        me = os.getpid()
        used = sum(r.ru_utime + r.ru_stime for r in (resource.getrusage(resource.RUSAGE_SELF),
                                                      resource.getrusage(resource.RUSAGE_CHILDREN)))
        table = cpu_table()
        children: dict[int, list[int]] = {}
        for pid, (ppid, _) in table.items():
            children.setdefault(ppid, []).append(pid)
        stack, seen = list(children.get(me, [])), set()
        while stack:
            pid = stack.pop()
            if pid not in seen:
                seen.add(pid)
                used += table[pid][1]
                stack.extend(children.get(pid, []))
        return used

    def sample(self) -> dict | None:
        """The interval since the previous sample; None for the first."""
        now, busy, own = time.monotonic(), self._host_busy_ticks(), self._own_seconds()
        last, self._last = self._last, (now, busy, own)
        if last is None:
            return None
        then, busy_before, own_before = last
        wrap = self.MACH_WRAP if self._mach else None
        ticks = sum((b - a) % wrap if wrap else b - a for a, b in zip(busy_before, busy))
        return {"start_s": round(then - self.origin, 6), "end_s": round(now - self.origin, 6),
                "busy_s": round(ticks / os.sysconf("SC_CLK_TCK"), 4), "own_s": round(own - own_before, 4)}


class ForeignSampler:
    """Samples foreign CPU and the process census on a thread over the whole run."""

    def __init__(self, meter: ForeignCpu):
        self.meter = meter
        self.samples: list[dict] = []
        self.error: str | None = None
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def take(self) -> None:
        sample = self.meter.sample()
        sample["foreign"] = foreign_processes()
        self.samples.append(sample)

    def _run(self):
        try:
            while not self._stop.wait(PROBE_SECONDS):
                self.take()
        except Exception as error:  # noqa: BLE001 - any sampler failure voids the receipt
            self.error = f"{type(error).__name__}: {error}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        """Stop and take the final interval up to now."""
        self._stop.set()
        self._thread.join()
        if self.error is None:
            try:
                self.take()
            except Exception as error:  # noqa: BLE001
                self.error = f"{type(error).__name__}: {error}"


def foreign_cores(sample: dict) -> float:
    return (sample["busy_s"] - sample["own_s"]) / (sample["end_s"] - sample["start_s"])


def preflight_failures(pre: dict | None) -> list[str]:
    """The preflight is judged on its own; later quiet samples cannot dilute it."""
    if not pre or pre["end_s"] - pre["start_s"] < PREFLIGHT_SECONDS:
        return ["preflight missing or shorter than 30 s"]
    if not isinstance(pre.get("foreign"), list):
        return ["preflight has no process census"]
    if pre.get("foreign") or foreign_cores(pre) >= QUIET_FOREIGN_CORES:
        return [f"preflight not quiet: {foreign_cores(pre):.2f} foreign cores, {pre.get('foreign')}"]
    return []


def malformed_foreign_cpu(record: dict) -> str | None:
    """A NaN or infinity makes every comparison false, so it could skip a coverage or
    window check: every time and CPU value must be a finite number, CPU never negative."""
    def number(value) -> bool:
        return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)
    intervals = ([record["preflight"]] if record.get("preflight") else []) + list(record.get("samples") or [])
    for t in intervals:
        if not isinstance(t, dict) or not all(number(t.get(k)) for k in ("start_s", "end_s", "busy_s", "own_s")):
            return "foreign CPU record has a missing or non-finite interval value"
        if t["busy_s"] < 0 or t["own_s"] < 0:
            return "foreign CPU record has negative CPU time"
    if record.get("preflight") and record["preflight"]["start_s"] < 0:
        # The sampler's clock is elapsed time from 0: an earlier start only dilutes the preflight.
        return "foreign CPU record has a negative preflight start"
    end = record.get("workload_end_s")
    if end is not None and not number(end):
        return "foreign CPU record has a non-finite workload end"
    return None


def foreign_cpu_failures(record: dict | None) -> list[str]:
    """Why a `foreign-cpu-v1` record is not quiet; empty when it is."""
    if not record or record.get("rule") != "foreign-cpu-v1":
        return ["no foreign CPU record"]
    if record.get("error"):
        return [f"foreign CPU sampler failed: {record['error']}"]
    malformed = malformed_foreign_cpu(record)
    if malformed:
        return [malformed]
    pre, samples, end = record.get("preflight"), record.get("samples") or [], record.get("workload_end_s")
    failures = preflight_failures(pre)
    if not pre:
        return failures
    if not samples or end is None:
        return failures + ["no samples over the run, or no recorded workload end"]
    cursor = pre["end_s"]
    for s in samples:
        length = s["end_s"] - s["start_s"]
        if s["start_s"] != cursor or length <= 0 or length > MAX_INTERVAL_SECONDS:
            return failures + [f"sampling gap or stall at {s['start_s']:.1f} s"]
        if not isinstance(s.get("foreign"), list):
            return failures + [f"no process census in the interval at {s['start_s']:.1f} s"]
        cursor = s["end_s"]
    if not pre["end_s"] < end:
        failures.append(f"workload end {end:.1f} s is not after the preflight end {pre['end_s']:.1f} s")
    elif cursor < end:
        failures.append(f"sampling stops at {cursor:.1f} s, before the workload ended at {end:.1f} s")
    if any(s["foreign"] for s in samples):
        failures.append("foreign build or benchmark process during the run")
    # Foreign CPU is uniform within an interval, so the cumulative curve is piecewise
    # linear and the busiest 30 s window starts or ends at an interval boundary.
    # Check both alignments, clipped to the run; a shorter run is one window.
    start = pre["end_s"]
    bounds = [start] + [s["end_s"] for s in samples]
    windows = {(max(start, b - QUIET_WINDOW_SECONDS), b) for b in bounds[1:]}
    windows |= {(b, min(cursor, b + QUIET_WINDOW_SECONDS)) for b in bounds[:-1]}
    worst = None
    for lo, hi in windows:
        if hi - lo < min(QUIET_WINDOW_SECONDS, cursor - start) - 1e-9:
            continue
        foreign = sum((t["busy_s"] - t["own_s"]) * (min(t["end_s"], hi) - max(t["start_s"], lo))
                      / (t["end_s"] - t["start_s"])
                      for t in samples if min(t["end_s"], hi) > max(t["start_s"], lo))
        cores = foreign / (hi - lo)
        if worst is None or cores > worst[0]:
            worst = (cores, lo, hi)
    if worst and worst[0] >= QUIET_FOREIGN_CORES:
        failures.append(f"foreign CPU {worst[0]:.2f} cores over {worst[1]:.0f}-{worst[2]:.0f} s")
    return failures


def own_load(load_1m: float, own_cores: float) -> float:
    """load1 without the measured daemon's own share."""
    return load_1m - own_cores


def host_probe(own_cores: float = 0.0) -> dict:
    load = os.getloadavg()
    foreign = foreign_processes()
    return {"load": [round(x, 2) for x in load], "own_cores": round(own_cores, 2), "foreign": foreign,
            "quiet": own_load(load[0], own_cores) < QUIET_LOAD_1M and not foreign}


class Daemon:
    def __init__(self, binary: Path, policy: Path, stderr: Path, probes: list | None = None):
        self._stderr = stderr.open("ab")
        self.proc = subprocess.Popen(
            [str(binary), "daemon", "--policy", str(policy)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self._stderr,
            env={k: v for k, v in os.environ.items() if not k.startswith("GAZE_PERF")},
        )
        self.peak = 0
        self.samples: list[int] = []
        self.probes = probes
        # The daemon's share of load1, damped like load1 itself and starting at 0.
        self._last_cpu: tuple[float, float] | None = None
        self.own_cores = 0.0
        # A reader thread owns stdout, so buffered replies are never stranded
        # behind a select() on an already drained descriptor.
        self._lines: queue.Queue[bytes] = queue.Queue()
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()
        self._stop = threading.Event()
        self._poller = threading.Thread(target=self._poll, daemon=True)
        self._poller.start()

    def _read(self):
        for line in self.proc.stdout:
            self._lines.put(line)
        self._lines.put(b"")

    def _poll(self):
        # The kernel's ru_maxrss at exit gives the true peak; polling only adds
        # host probes and a coarse running peak, so it stays cheap.
        while not self._stop.is_set() and self.proc.returncode is None:
            rss = rss_bytes(self.proc.pid)
            if rss:
                self.peak = max(self.peak, rss)
            if self.probes is not None:
                self.probes.append(host_probe(self._own_cores()))
            self._stop.wait(PROBE_SECONDS)

    def _own_cores(self) -> float:
        self.observe_cpu(time.monotonic(), cpu_seconds(self.proc.pid))
        return self.own_cores

    def observe_cpu(self, now: float, used: float | None) -> None:
        """Fold one CPU-time sample into the damped share.

        load1 is an exponentially damped average with a 60 s time constant. Each
        increment is damped by one extra step, so the estimate stays below the
        daemon's true share and never hides foreign load.
        """
        if used is None:
            return
        if self._last_cpu is not None:
            then, before = self._last_cpu
            dt = now - then
            if dt > 0:
                a = math.exp(-dt / LOAD_TIME_CONSTANT)
                cores = max(0.0, used - before) / dt
                self.own_cores = self.own_cores * a + cores * (1 - a) * a
        self._last_cpu = (now, used)

    def own_cores_at(self, now: float) -> float:
        """The share after the daemon stopped: load1 keeps decaying it."""
        if self._last_cpu is None:
            return 0.0
        return self.own_cores * math.exp(-max(0.0, now - self._last_cpu[0]) / LOAD_TIME_CONSTANT)

    def rss(self) -> int | None:
        rss = rss_bytes(self.proc.pid)
        if rss:
            self.samples.append(rss)
            self.peak = max(self.peak, rss)
        return rss

    def exchange(self, requests: list[dict]) -> list[tuple[dict, float]]:
        """Write every frame at once (concurrent sessions), then time each response."""
        start = time.perf_counter()
        self.proc.stdin.write(b"".join(json.dumps(r, separators=(",", ":")).encode() + b"\n" for r in requests))
        self.proc.stdin.flush()
        out = []
        deadline = start + EXCHANGE_TIMEOUT
        for _ in requests:
            try:
                line = self._lines.get(timeout=max(0.0, deadline - time.perf_counter()))
            except queue.Empty:
                raise RuntimeError("daemon did not respond within the exchange timeout") from None
            if not line:
                raise RuntimeError("daemon exited before responding")
            out.append((json.loads(line), time.perf_counter() - start))
        return out

    def close(self):
        """Stop the daemon and fold the kernel's peak RSS into `peak`."""
        self._stop.set()
        self._poller.join()
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            deadline = time.monotonic() + 30
            while True:
                pid, status, usage = os.wait4(self.proc.pid, os.WNOHANG)
                if pid:
                    break
                if time.monotonic() > deadline:
                    os.kill(self.proc.pid, signal.SIGKILL)
                    pid, status, usage = os.wait4(self.proc.pid, 0)
                    break
                time.sleep(0.05)
            self.proc.returncode = os.waitstatus_to_exitcode(status)
            # ru_maxrss is bytes on macOS and KiB on Linux.
            maxrss = usage.ru_maxrss if platform.system() == "Darwin" else usage.ru_maxrss * 1024
            self.peak = max(self.peak, maxrss)
        except ChildProcessError:
            # Already reaped elsewhere: the kernel peak is lost, so report none.
            self.peak = 0
        finally:
            self._reader.join(timeout=5)
            # A reader still blocked in read() holds the buffer lock; closing
            # would wait for it forever.
            if not self._reader.is_alive():
                self.proc.stdout.close()
            self._stderr.close()


class Session:
    def __init__(self, sid: str):
        self.sid = sid
        self.state: dict = {}
        self.retained: dict[str, str] = {}
        self.blocks: list[str] = []

    def open(self) -> dict:
        return {"version": 2, "op": "open", "request_id": "open", "session_id": self.sid,
                "cache": "blocks", "framing_profile": PROFILE, "projection_id": PROJECTION}

    def _common(self, op: str, name: str) -> dict:
        s = self.state
        return {"version": 2, "op": op, "request_id": name, "request_seq": s["next_request_seq"],
                "session_id": self.sid, "daemon_epoch": s["daemon_epoch"], "session_epoch": s["session_epoch"],
                "pipeline_id": s["pipeline_id"], "framing_profile": PROFILE, "projection_id": PROJECTION}

    def clean(self, new: dict[str, str]) -> dict:
        request = self._common("clean_blocks", f"clean-{self.state['next_request_seq']}")
        request["expected_conversation_revision"] = self.state["conversation_revision"]
        request["expected_manifest_generation"] = self.state["manifest_generation"]
        self.blocks += [bid for bid in new if bid not in self.blocks]
        blocks = []
        for bid in self.blocks:
            text = new.get(bid, self.retained.get(bid))
            entry = {"id": bid, "sha256": sha256_text(text)}
            if bid in new:
                entry["text"] = text
            blocks.append(entry)
        self.retained.update(new)
        request["blocks"] = blocks
        return request

    def resync(self) -> dict:
        request = self._common("resync", f"resync-{self.state['next_request_seq']}")
        request["blocks"] = [{"id": b, "sha256": sha256_text(self.retained[b]), "text": self.retained[b]}
                             for b in self.blocks]
        return request

    def restore(self, text: str) -> dict:
        request = self._common("restore", f"restore-{self.state['next_request_seq']}")
        request["minimum_manifest_generation"] = self.state["manifest_generation"]
        request["text"] = text
        return request

    def accept(self, response: dict, op: str) -> dict:
        if response.get("op") != op or "error" in response:
            raise RuntimeError(f"{op} failed: {response.get('error')} {response.get('reason', '')}".strip())
        for key in ("daemon_epoch", "session_epoch", "pipeline_id", "conversation_revision",
                    "manifest_generation", "next_request_seq"):
            self.state[key] = response[key]
        if op in ("clean_blocks", "resync"):
            ids = [b["id"] for b in response["blocks"]]
            if ids != self.blocks:
                raise RuntimeError(f"{op} returned a different block inventory")
        return response


def digest_outputs(outputs: list) -> str:
    return hashlib.sha256(json.dumps(outputs, sort_keys=True, separators=(",", ":"),
                                     ensure_ascii=False).encode()).hexdigest()


def cold_start(args, policy: Path, stderr: Path) -> tuple[float, str]:
    """Spawn to first validated clean of a short PII message (page cache warm)."""
    start = time.perf_counter()
    daemon = Daemon(args.binary, policy, stderr)
    try:
        session = Session("cold")
        [(opened, _)] = daemon.exchange([session.open()])
        session.accept(opened, "open")
        [(cleaned, _)] = daemon.exchange([session.clean({"m0": message(random.Random(1), 256, False, True)})])
        session.accept(cleaned, "clean_blocks")
        elapsed = time.perf_counter() - start
        return elapsed, cleaned["pipeline_id"]
    finally:
        daemon.close()


def laptop_identity() -> dict:
    # A boot-specific identifier binds the pair without publishing a persistent device ID.
    boot = subprocess.check_output(["sysctl", "-n", "kern.bootsessionuuid"], text=True).strip()
    if not re.fullmatch(r"[0-9a-fA-F-]{36}", boot):
        raise RuntimeError("cannot identify the laptop boot session")
    cpu = subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
    return {"boot_sha256": sha256_text(boot), "cpu": cpu}


def measure(args) -> dict:
    budgets = json.loads(BUDGETS.read_text())
    envelope = budgets["envelopes"][args.envelope]
    identity = laptop_identity() if args.envelope == "laptop" and platform.system() == "Darwin" else {}
    harness_sha256 = sha256_file(Path(__file__))
    concurrency = args.concurrency or envelope["workload"]["concurrent_sessions"]
    meter = ForeignCpu(time.monotonic())
    meter.sample()
    time.sleep(PREFLIGHT_SECONDS)
    preflight = meter.sample()
    preflight["foreign"] = foreign_processes()
    start_probe = host_probe()
    quiet_now = not preflight_failures(preflight) if QUIET_RULES[args.envelope] == "foreign-cpu-v1" else start_probe["quiet"]
    if not args.allow_noisy and not quiet_now:
        sys.exit(f"host not quiet at start: {preflight} {start_probe}; pass --allow-noisy for a diagnostic run")
    sampler = ForeignSampler(meter)
    sampler.start()
    if args.samples % concurrency:
        sys.exit("--samples must be a multiple of the concurrent session count")
    work = Path(tempfile.mkdtemp(prefix="gaze-f8-"))
    policy = work / "policy.toml"
    stderr = args.output.with_suffix(".daemon.log")
    stderr.parent.mkdir(parents=True, exist_ok=True)
    # The binary's own setup profile, exactly as `gaze setup` writes it.
    setup = subprocess.run([str(args.binary), "setup", "--non-interactive", "--force", "--policy-out", str(policy)],
                           capture_output=True, text=True)
    if setup.returncode:
        shutil.rmtree(work, ignore_errors=True)
        sys.exit(f"gaze setup failed ({setup.returncode}):\n{setup.stderr}")

    probes = [start_probe]
    cold = [cold_start(args, policy, stderr) for _ in range(args.cold_runs)]
    daemon = Daemon(args.binary, policy, stderr, probes)
    turn_ms, reclean_ms, restore_ms, outputs = [], [], [], []
    try:
        for group in range(args.samples // concurrency):
            sessions, convs = [], []
            for lane in range(concurrency):
                index = group * concurrency + lane
                sessions.append(Session(f"s{index}"))
                convs.append(conversation(args.seed + index, args.turns))
            for s, (r, _) in zip(sessions, daemon.exchange([s.open() for s in sessions])):
                s.accept(r, "open")
            history = [{f"h{i}": text for i, text in enumerate(h)} for h, _ in convs]
            for s, (r, _) in zip(sessions, daemon.exchange([s.clean(h) for s, h in zip(sessions, history)])):
                s.accept(r, "clean_blocks")
            daemon.rss()
            sample_outputs = [[] for _ in sessions]
            for turn in range(args.turns):
                requests = [s.clean({f"n{turn}": new[turn]}) for s, (_, new) in zip(sessions, convs)]
                for lane, (s, (r, elapsed)) in enumerate(zip(sessions, daemon.exchange(requests))):
                    s.accept(r, "clean_blocks")
                    turn_ms.append(elapsed * 1000)
                    sample_outputs[lane].append([{k: b[k] for k in ("id", "clean_text", "manifest", "tokens")}
                                                 for b in r["blocks"]])
            daemon.rss()
            for lane, (s, (r, elapsed)) in enumerate(zip(sessions, daemon.exchange([s.resync() for s in sessions]))):
                s.accept(r, "resync")
                reclean_ms.append(elapsed * 1000)
                sample_outputs[lane].append([{k: b[k] for k in ("id", "clean_text", "manifest", "tokens")}
                                             for b in r["blocks"]])
                sample_outputs[lane].append({k: r[k] for k in ("conversation_revision", "manifest_generation")})
            newest = [s.blocks[-1] for s in sessions]
            cleaned = [sample_outputs[lane][args.turns - 1][-1]["clean_text"] for lane in range(len(sessions))]
            responses = daemon.exchange([s.restore(c) for s, c in zip(sessions, cleaned)])
            for s, bid, (r, elapsed) in zip(sessions, newest, responses):
                s.accept(r, "restore")
                if r["text"] != s.retained[bid]:
                    raise RuntimeError("strict restore did not reproduce the raw block")
                restore_ms.append(elapsed * 1000)
            for lane, s in enumerate(sessions):
                outputs.append(normalize(sample_outputs[lane], {}))
                [(closed, _)] = daemon.exchange([s._common("close", "close")])
                s.accept(closed, "close")
            print(f"group {group + 1}/{args.samples // concurrency}: last turn {turn_ms[-1]:.1f} ms",
                  file=sys.stderr)
    finally:
        daemon.close()
        steady = sorted(daemon.samples)[len(daemon.samples) // 2] if daemon.samples else None
        peak = daemon.peak or None
        policy_sha = sha256_file(policy)
        shutil.rmtree(work, ignore_errors=True)
    # load1 still carries the daemon's last minute right after it exits.
    workload_end = time.monotonic()
    end_probe = host_probe(daemon.own_cores_at(time.monotonic()))
    probes.append(end_probe)
    sampler.stop()
    foreign_cpu = {"rule": "foreign-cpu-v1", "preflight": preflight, "samples": sampler.samples,
                   "workload_end_s": round(workload_end - meter.origin, 6),
                   "error": sampler.error}

    pipeline_ids = {pid for _, pid in cold}
    return {
        "schema": SCHEMA,
        "envelope": args.envelope,
        "harness_sha256": harness_sha256,
        "budgets_sha256": sha256_file(BUDGETS),
        "binary_sha256": sha256_file(args.binary),
        "policy_sha256": policy_sha,
        "policy_source": "gaze setup --non-interactive",
        "commit": args.commit,
        "workload": {"seed": args.seed, "samples": args.samples, "turns_per_sample": args.turns,
                     "concurrent_sessions": concurrency, "history_turns": HISTORY_TURNS,
                     "history_bytes_target": HISTORY_BYTES, "new_message_max_bytes": NEW_MESSAGE_MAX,
                     "daemon_args": [], "pipeline_ids_distinct": len(pipeline_ids)},
        "host": {**identity, "os": platform.system(), "release": platform.release(), "machine": platform.machine(),
                 "cpu_count": os.cpu_count(), "probes": probes, "foreign_cpu": foreign_cpu},
        "quiet_rule": QUIET_RULES[args.envelope],
        "quiet": host_quiet(args.envelope, probes, foreign_cpu),
        "output_sha256": digest_outputs(outputs),
        "samples_ms": {"turn": turn_ms, "reclean": reclean_ms, "restore": restore_ms,
                       "cold_start": [c * 1000 for c, _ in cold]},
        "rss_bytes": {"steady": steady, "peak": peak},
    }


def metrics(receipt: dict) -> dict[str, float | None]:
    s = receipt["samples_ms"]
    return {
        "turn_p50_ms": percentile(s["turn"], 0.50),
        "turn_p95_ms": percentile(s["turn"], 0.95),
        "turn_p99_ms": percentile(s["turn"], 0.99),
        "reclean_p95_ms": percentile(s["reclean"], 0.95),
        "restore_p95_ms": percentile(s["restore"], 0.95),
        "cold_start_max_ms": max(s["cold_start"]) if s["cold_start"] else None,
        "steady_rss_bytes": receipt["rss_bytes"]["steady"],
        "peak_rss_bytes": receipt["rss_bytes"]["peak"],
    }


def load1_quiet(probes: list[dict]) -> bool:
    return len(probes) >= 2 and all(own_load(p.get("load", [99])[0], p.get("own_cores", 0.0)) < QUIET_LOAD_1M
                                    and not p.get("foreign") for p in probes)


def host_quiet(envelope: str, probes: list[dict], foreign_cpu: dict | None) -> bool:
    if QUIET_RULES[envelope] == "foreign-cpu-v1":
        return not foreign_cpu_failures(foreign_cpu)
    return load1_quiet(probes)


def evaluate(receipt: dict, budgets: dict) -> dict[str, list[str]]:
    """Judge one receipt: `invalid` (not usable evidence), `misses` (gating budgets
    exceeded) and `reports` (report-only budgets exceeded, gated only by `gate`)."""
    invalid, misses, reports = [], [], []
    if receipt.get("schema") != SCHEMA:
        return {"invalid": [f"unknown receipt schema {receipt.get('schema')!r}"], "misses": [], "reports": []}
    envelope = budgets["envelopes"].get(receipt.get("envelope"))
    if envelope is None:
        return {"invalid": [f"unknown envelope {receipt.get('envelope')!r}"], "misses": [], "reports": []}
    shape = sample_shape_problems(receipt)
    if shape:
        # A percentile over a truncated or malformed sample list can hide a regression: stop here.
        return {"invalid": shape, "misses": [], "reports": []}
    probes = receipt.get("host", {}).get("probes") or []
    if QUIET_RULES[receipt["envelope"]] == "foreign-cpu-v1":
        reasons = foreign_cpu_failures(receipt.get("host", {}).get("foreign_cpu"))
        if reasons:
            invalid.append(f"host was not quiet ({'; '.join(reasons)}); the receipt is diagnostic only")
    elif not load1_quiet(probes):
        invalid.append("host was not quiet at every probe; the receipt is diagnostic only")
    cpus = receipt.get("host", {}).get("cpu_count") or 0
    if probes and (probes[0].get("own_cores", 0.0) != 0.0
                   or not all(0.0 <= p.get("own_cores", 0.0) <= cpus for p in probes)):
        invalid.append("probe own_cores out of range; the receipt is diagnostic only")
    if receipt.get("budgets_sha256") != sha256_file(BUDGETS):
        invalid.append("receipt was measured against a different budgets file")
    if receipt.get("workload", {}).get("daemon_args"):
        invalid.append("receipt used extra daemon flags; the envelope uses the setup profile only")
    if receipt.get("policy_source") != "gaze setup --non-interactive":
        invalid.append("receipt policy was not written by the binary's own gaze setup")
    host = receipt.get("host", {})
    if (host.get("os"), host.get("machine")) != PLATFORMS[receipt["envelope"]]:
        invalid.append(f"platform {host.get('os')}/{host.get('machine')} does not match the envelope")
    workload = envelope["workload"]
    if receipt["workload"]["concurrent_sessions"] != workload["concurrent_sessions"]:
        invalid.append("concurrent session count differs from the envelope workload")
    if len(receipt["samples_ms"]["cold_start"]) < COLD_RUNS_MIN:
        invalid.append(f"cold_start: fewer than {COLD_RUNS_MIN} runs (not a pass)")
    observed = metrics(receipt)
    steady, peak = observed["steady_rss_bytes"], observed["peak_rss_bytes"]
    rss = [f"{name}: {value} is not positive (not a pass)"
           for name, value in (("steady_rss_bytes", steady), ("peak_rss_bytes", peak)) if finite(value) and value <= 0]
    if finite(steady) and finite(peak) and peak < steady:
        rss.append(f"peak_rss_bytes {peak} is below steady_rss_bytes {steady} (not a pass)")
    if rss:
        # A zero, negative or inverted RSS would pass a ceiling: judge no budget on it.
        return {"invalid": invalid + rss, "misses": [], "reports": []}
    report_only = envelope.get("report_only", {})
    for name, limit in envelope["budgets"].items():
        value = observed.get(name)
        if not finite(value):
            # A missing or malformed report-only value fails closed too: the paired guard needs it.
            invalid.append(f"{name}: missing measurement (not a pass)")
        elif value > limit:
            if name in report_only:
                reports.append(f"{name}: {value:.1f} misses target {limit} (report-only; paired guard in gate)")
            else:
                misses.append(f"{name}: {value:.1f} exceeds budget {limit}")
    return {"invalid": invalid, "misses": misses, "reports": reports}


def positive_int(value) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def sample_shape_problems(receipt: dict) -> list[str]:
    """The sample lists must be exactly what `measure` produces for the declared workload:
    samples x turns turn values, one re-clean and one restore value per sample, and every
    observation (cold starts included) a finite, nonnegative number."""
    workload = receipt.get("workload")
    samples_ms = receipt.get("samples_ms")
    if not isinstance(workload, dict) or not isinstance(samples_ms, dict):
        return ["workload or samples_ms missing (not a pass)"]
    problems = [f"workload.{key} must be a positive integer (not a pass)"
                for key in ("samples", "turns_per_sample", "concurrent_sessions") if not positive_int(workload.get(key))]
    if not isinstance(workload.get("seed"), int) or isinstance(workload.get("seed"), bool):
        problems.append("workload.seed must be an integer (not a pass)")
    if problems:
        return problems
    samples, turns = workload["samples"], workload["turns_per_sample"]
    if samples % workload["concurrent_sessions"]:
        problems.append("workload.samples is not a multiple of concurrent_sessions (not a pass)")
    expected = {"turn": samples * turns, "reclean": samples, "restore": samples, "cold_start": None}
    for name, count in expected.items():
        values = samples_ms.get(name)
        if not isinstance(values, list):
            problems.append(f"samples_ms.{name} missing (not a pass)")
            continue
        if count is not None and len(values) != count:
            problems.append(f"samples_ms.{name}: {len(values)} values, the workload produces {count} (not a pass)")
        if not all(finite(v) and v >= 0 for v in values):
            problems.append(f"samples_ms.{name}: every value must be a finite nonnegative number (not a pass)")
    return problems


def finite(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def check(receipt: dict, budgets: dict) -> list[str]:
    """Every failure of one receipt as text; empty means it is valid and meets every
    gating budget. Report-only budgets never fail here: only `gate` judges them."""
    verdict = evaluate(receipt, budgets)
    return verdict["invalid"] + verdict["misses"]


def gate(base: dict, cand: dict, budgets: dict) -> dict:
    """The F8 release gate: a candidate receipt judged against its own main-base receipt.

    The candidate must be valid and meet every gating budget; base misses of absolute
    budgets never excuse it. The base must be valid evidence too. Both must be distinct
    measurements (different commit and binary) of the same envelope and workload with
    byte-identical output. Each report-only budget is held by its guard: the candidate
    value must not exceed the base value, compared unrounded and without tolerance.
    """
    failures, guards = [], []
    b, c = evaluate(base, budgets), evaluate(cand, budgets)
    failures += [f"base invalid: {f}" for f in b["invalid"]]
    failures += [f"candidate invalid: {f}" for f in c["invalid"]]
    failures += [f"candidate: {f}" for f in c["misses"]]
    if base.get("envelope") != cand.get("envelope"):
        failures.append("receipts are for different envelopes")
    sides = [r.get("workload") if isinstance(r.get("workload"), dict) else {} for r in (base, cand)]
    if cand.get("envelope") == "laptop":
        harness = sha256_file(Path(__file__))
        for name, receipt, workload in zip(("base", "candidate"), (base, cand), sides):
            host = receipt.get("host", {})
            if (host.get("cpu") != "Apple M5 Max" or not host.get("release")
                    or not isinstance(host.get("cpu_count"), int) or host["cpu_count"] <= 0
                    or not re.fullmatch(r"[0-9a-f]{64}", str(host.get("boot_sha256")))):
                failures.append(f"{name}: missing or invalid laptop identity")
            if receipt.get("harness_sha256") != harness:
                failures.append(f"{name}: receipt does not match this F8 harness")
            if (workload.get("history_turns"), workload.get("history_bytes_target"),
                    workload.get("new_message_max_bytes")) != (HISTORY_TURNS, HISTORY_BYTES, NEW_MESSAGE_MAX):
                failures.append(f"{name}: workload does not match this F8 generator")
        if any(base.get("host", {}).get(k) != cand.get("host", {}).get(k)
               for k in ("boot_sha256", "release", "cpu_count")):
            failures.append("laptop receipts must come from the same boot and hardware configuration")
    for field in ("commit", "binary_sha256"):
        if not base.get(field) or not cand.get(field):
            failures.append(f"{field} missing; a pair needs both sides' provenance")
        elif base[field] == cand[field]:
            failures.append(f"base and candidate share {field}; one receipt is not a pair")
    keys = ("seed", "samples", "turns_per_sample", "concurrent_sessions")
    if any(k not in w for w in sides for k in keys):
        failures.append("workload fields missing on a side; the workloads cannot be matched")
    elif [sides[0][k] for k in keys] != [sides[1][k] for k in keys]:
        failures.append("receipts used different workloads")
    if not base.get("output_sha256") or base.get("output_sha256") != cand.get("output_sha256"):
        failures.append("outputs differ")
    envelope = budgets["envelopes"].get(cand.get("envelope"), {})
    for name, rule in envelope.get("report_only", {}).items():
        if rule.get("guard") != "candidate_not_worse_than_base":
            failures.append(f"{name}: unknown report-only guard {rule.get('guard')!r}")
            continue
        # Only a well-formed side has a value; a malformed one fails below as missing.
        bv, cv = (metrics(r).get(name) if not sample_shape_problems(r) else None for r in (base, cand))
        target = envelope["budgets"].get(name)
        guard = {"name": name, "target": target, "base": bv, "candidate": cv,
                 "delta": cv - bv if finite(bv) and finite(cv) else None,
                 "base_meets_target": finite(bv) and bv <= target,
                 "candidate_meets_target": finite(cv) and cv <= target,
                 "known_miss": rule.get("known_miss")}
        if not (finite(bv) and finite(cv)):
            failures.append(f"{name}: missing or malformed on a side; the guard cannot pass")
        elif cv > bv:
            failures.append(f"{name}: candidate {cv:.1f} is worse than base {bv:.1f}")
        guards.append(guard)
    return {"pass": not failures, "failures": failures, "guards": guards,
            "base_misses": b["misses"], "base_reports": b["reports"], "candidate_reports": c["reports"],
            "release_gate": envelope.get("release_gate", True)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    m = sub.add_parser("measure")
    m.add_argument("--binary", type=Path, required=True)
    m.add_argument("--envelope", choices=["laptop", "server"], required=True)
    m.add_argument("--output", type=Path, required=True)
    m.add_argument("--commit", default=None, help="source commit of the binary, recorded verbatim")
    m.add_argument("--samples", type=int, default=100, help="timed sessions; p99 needs at least 100 turns")
    m.add_argument("--turns", type=int, default=1, help="timed turns per session after the 32 KiB history")
    m.add_argument("--concurrency", type=int, default=None, help="defaults to the envelope's session count")
    m.add_argument("--cold-runs", type=int, default=5)
    m.add_argument("--seed", type=int, default=20261126)
    m.add_argument("--allow-noisy", action="store_true", help="diagnostic run on a loaded host")
    c = sub.add_parser("check")
    c.add_argument("receipt", type=Path)
    d = sub.add_parser("compare")
    d.add_argument("base", type=Path)
    d.add_argument("candidate", type=Path)
    g = sub.add_parser("gate", help="the release gate: a candidate receipt against its main-base receipt")
    g.add_argument("base", type=Path)
    g.add_argument("candidate", type=Path)
    args = parser.parse_args()

    if args.command == "measure":
        receipt = measure(args)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
        print(json.dumps({"quiet": receipt["quiet"], "output_sha256": receipt["output_sha256"],
                          **metrics(receipt)}, indent=2))
        return 0
    if args.command == "check":
        receipt = json.loads(args.receipt.read_text())
        budgets = json.loads(BUDGETS.read_text())
        verdict = evaluate(receipt, budgets)
        failures = verdict["invalid"] + verdict["misses"]
        print(json.dumps(metrics(receipt), indent=2))
        for failure in failures:
            print(f"FAIL {failure}")
        for report in verdict["reports"]:
            print(f"REPORT {report}")
        print("F8 PASS" if not failures else "F8 FAIL")
        envelope = budgets["envelopes"].get(receipt["envelope"], {})
        if envelope.get("report_only"):
            print("note: one receipt is not release evidence for this envelope; its report-only budgets "
                  "are gated by `gate <base> <candidate>`")
        if not envelope.get("release_gate", True):
            print(f"note: the {receipt['envelope']} envelope is a published receipt and does not gate the release")
        return 1 if failures else 0
    if args.command == "gate":
        base, cand = (json.loads(p.read_text()) for p in (args.base, args.candidate))
        result = gate(base, cand, json.loads(BUDGETS.read_text()))
        print(json.dumps({k: result[k] for k in ("guards", "base_misses", "base_reports", "candidate_reports")},
                         indent=2))
        for failure in result["failures"]:
            print(f"FAIL {failure}")
        print("F8 GATE PASS" if result["pass"] else "F8 GATE FAIL")
        if not result["release_gate"]:
            print("note: this envelope is a published receipt and does not gate the release")
        return 0 if result["pass"] else 1
    base, cand = (json.loads(p.read_text()) for p in (args.base, args.candidate))
    keys = ("seed", "samples", "turns_per_sample", "concurrent_sessions")
    if [base["workload"][k] for k in keys] != [cand["workload"][k] for k in keys]:
        print("FAIL receipts used different workloads")
        return 1
    if base["policy_sha256"] != cand["policy_sha256"]:
        print("note: policies differ; each side uses its own `gaze setup` policy")
    same = base["output_sha256"] == cand["output_sha256"]
    print("outputs byte-identical" if same else "FAIL outputs differ")
    return 0 if same else 1


if __name__ == "__main__":
    sys.exit(main())
