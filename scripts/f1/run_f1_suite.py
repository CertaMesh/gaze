#!/usr/bin/env python3
"""Frozen F1 supported-workflow suite: integrity and known-failure ledger.

The 1.0 readiness floor (F1) is zero leaks on a fixed suite of supported
workflows. Each cell in fixtures/v1/ names a surface (CLI, daemon, proxy,
MCP), a carrier, a language and the expected outcome: protected with exact
owner restore, or a typed refusal with nothing sent upstream.

The fixtures are frozen. manifest-<suite>.json pins every file's SHA-256, and
the spec ID is the digest of that list, so any edit, addition or removal
changes the ID and fails `verify`. A changed suite is a new version with its own
fixtures, manifest and spec ID; an earlier version is never edited or tuned
against. v1 stays frozen as recorded; v2 is the current suite and the one the
release gate uses.

Each suite has its own ledger (known-failures.json for v1,
known-failures-v2.json for v2). is the ledger of cells that fail today. It sits outside
the hash: fixing a product bug removes an entry without changing the spec.
Every entry names a public GitHub issue. Only fail-closed outcomes (a typed
refusal, nothing upstream) may be ledgered on gating runs; a leak may be
ledgered only for a survey run. From v2 on, a refusal entry also records
`upstream_dispatches: 0`, and a run matches it only with that positive
evidence. A ledgered cell is reported as `known`, never as `pass`.

The release gate (`--release-gate VERSION`) certifies a binary that reports
exactly VERSION. `--rehearse-release VERSION` applies the same ledger and
dispatch rules to an earlier candidate build and writes a non-certifying
receipt (`certifying: false`, `release_gate: null`). Both use the current suite and require
an empty ledger, with one reviewed exception: RELEASE_EXCEPTIONS lets release
1.0.0, and no other, ship with exactly the four #994 cells refused with HTTP
502 `InvalidToken` before dispatch. The exception expires with 1.0.0.

Usage:
  python3 -I scripts/f1/run_f1_suite.py verify [--suite v1|v2] [--release-gate VERSION]
  python3 -I scripts/f1/run_f1_suite.py run --binary PATH --receipts DIR [--suite v1|v2]
      [--survey] [--cell ID] [--release-gate VERSION | --rehearse-release VERSION]
      [--public-output]

`run` sends every cell through a release binary (features document,mcp,proxy)
on a fresh HOME: `gaze setup` writes the policy and fetches the pinned models,
and proxy cells go to a local mock provider that records each request body.
Egress is what that mock received, the daemon's clean frames, what an MCP
agent received, or the CLI's stdout and stderr. A gating run fails on any
outcome the ledger does not list and on a ledger entry that no longer occurs.
A survey run records outcomes and exits 0.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCHEMA_VERSION = 1
# Pinned on purpose: a fixture edit must fail here, not silently re-pin.
SPEC_ID_V1 = (
    "gaze-f1-suite-v1:1bc4ca6325da5a6336cd6eda9de67281ec8a8afc659a2c076cae6addcf46a8a4"
)
SPEC_ID_V2 = (
    "gaze-f1-suite-v2:77e389ba16e619f343b9e5bc550a18a232d3a5a6b5a059ab1f6d8394987fda2f"
)
SUITES = {"v1": (SPEC_ID_V1, "known-failures.json"), "v2": (SPEC_ID_V2, "known-failures-v2.json")}
CURRENT = "v2"

# A SemVer release, prerelease allowed, build metadata (+...) not supported.
_SEMVER = (r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
           r"(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")
RELEASE = re.compile(_SEMVER)
# The whole stdout of a successful `gaze --version`: one line, nothing else.
VERSION_LINE = re.compile(rf"gaze ({_SEMVER})\n?")
# The only exception to the empty-ledger release gate. Reviewed for release
# 1.0.0 under F1 v2 and nothing else; it expires with that release, and every
# other version, prereleases included, needs an empty ledger. It never covers
# another cell, issue or outcome: a missing or extra entry, another refusal, a
# leak or any upstream dispatch fails the gate.
RELEASE_EXCEPTIONS = {
    "1.0.0": {
        "spec_id": SPEC_ID_V2,
        "issue": 994,
        "observed": {"kind": "refusal", "error": "InvalidToken", "status": 502,
                     "code": "InvalidToken", "phase": "RequestTransform",
                     "upstream_dispatches": 0},
        "cells": ("proxy-anthropic-email-as-json-key", "proxy-anthropic-phone-as-json-number",
                  "proxy-anthropic-tool-result-en", "proxy-anthropic-tool-use-input-de"),
    },
}

SURFACES = {"cli", "daemon", "proxy-serve", "proxy-start", "mcp"}
LANGUAGES = {"en", "de"}
CONTEXTS = {"none", "owner-record", "session-multi-turn"}
EXPECT_KINDS = {"protected", "refusal", "doctor"}
LEDGER_KINDS = {"refusal", "leak"}


class SuiteError(Exception):
    pass


def digest(value: object) -> str:
    raw = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(raw.encode()).hexdigest()


def spec_id(cells: list[dict], suite: str) -> str:
    return f"gaze-f1-suite-{suite}:" + digest({"schema_version": SCHEMA_VERSION, "cells": cells})


def check_cell(cell: dict, expected_id: str) -> None:
    where = f"cell {expected_id}"
    if cell.get("id") != expected_id:
        raise SuiteError(f"{where}: id field is {cell.get('id')!r}")
    if cell.get("surface") not in SURFACES:
        raise SuiteError(f"{where}: unknown surface {cell.get('surface')!r}")
    if cell.get("language") not in LANGUAGES:
        raise SuiteError(f"{where}: unknown language {cell.get('language')!r}")
    if cell.get("context") not in CONTEXTS:
        raise SuiteError(f"{where}: unknown context {cell.get('context')!r}")
    expect = cell.get("expect") or {}
    if expect.get("kind") not in EXPECT_KINDS:
        raise SuiteError(f"{where}: unknown expect kind {expect.get('kind')!r}")
    sensitive = cell.get("sensitive")
    if not isinstance(sensitive, list) or (expect["kind"] != "doctor" and not sensitive):
        raise SuiteError(f"{where}: needs a non-empty sensitive list")


def verify(root: Path, suite: str) -> dict:
    if suite not in SUITES:
        raise SuiteError(f"unknown suite {suite!r}")
    pinned = SUITES[suite][0]
    manifest = json.loads((root / f"manifest-{suite}.json").read_text("utf-8"))
    if manifest.get("schema_version") != SCHEMA_VERSION:
        raise SuiteError("manifest schema_version is not 1")
    listed = {entry["path"] for entry in manifest["cells"]}
    present = {f"fixtures/{suite}/{p.name}" for p in (root / f"fixtures/{suite}").iterdir()}
    if present != listed:
        raise SuiteError(f"fixtures differ from the manifest: unlisted {sorted(present - listed)}, "
                         f"missing {sorted(listed - present)}")
    for entry in manifest["cells"]:
        raw = (root / entry["path"]).read_bytes()
        if hashlib.sha256(raw).hexdigest() != entry["sha256"]:
            raise SuiteError(f"{entry['path']}: SHA-256 differs from the frozen manifest")
        check_cell(json.loads(raw), entry["id"])
    computed = spec_id(manifest["cells"], suite)
    if computed != manifest["spec_id"]:
        raise SuiteError(f"manifest spec_id {manifest['spec_id']} is not its digest {computed}")
    if computed != pinned:
        raise SuiteError(f"spec ID {computed} differs from the pinned {pinned}")
    return manifest


def check_ledger(ledger: list[dict], cell_ids: set[str], *, suite: str, survey: bool,
                 release: str | None = None) -> None:
    if not isinstance(ledger, list):
        raise SuiteError("the ledger must be a list")
    seen = set()
    for entry in ledger:
        cell = entry.get("cell")
        if cell not in cell_ids:
            raise SuiteError(f"ledger names unknown cell {cell!r}")
        if cell in seen:
            raise SuiteError(f"ledger lists cell {cell} twice")
        seen.add(cell)
        issue = entry.get("issue")
        if not isinstance(issue, int) or isinstance(issue, bool) or issue <= 0:
            raise SuiteError(f"ledger entry {cell} needs a public GitHub issue number")
        observed = entry.get("observed") or {}
        if observed.get("kind") not in LEDGER_KINDS:
            raise SuiteError(f"ledger entry {cell}: observed kind must be refusal or leak")
        if observed["kind"] == "leak" and not survey:
            raise SuiteError(f"ledger entry {cell} records a leak; leaks are ledgered only in survey runs")
        # v1 is frozen as recorded; from v2 on a refusal needs positive no-dispatch evidence.
        if suite != "v1" and observed["kind"] == "refusal" and (
                type(observed.get("upstream_dispatches")) is not int
                or observed["upstream_dispatches"] != 0):
            raise SuiteError(f"ledger entry {cell}: a refusal must record upstream_dispatches 0")
    if release is not None:
        check_release(ledger, suite, release)


def binary_release(version_line: str) -> str:
    """The complete release in a `gaze --version` line. Anything other than
    exactly `gaze <version>`, build metadata included, is refused, never
    truncated to a version it happens to contain."""
    match = VERSION_LINE.fullmatch(version_line)
    if match is None:
        raise SuiteError(f"unsupported version output {version_line[:80]!r}; "
                         f"expected one line `gaze <version>`")
    return match.group(1)


def read_version(result: subprocess.CompletedProcess) -> str:
    """The version line of a successful `gaze --version`, validated in full."""
    if result.returncode != 0:
        raise SuiteError(f"gaze --version exited {result.returncode}")
    try:
        line = result.stdout.decode("utf-8")
    except UnicodeDecodeError:
        raise SuiteError("gaze --version printed non-UTF-8 output") from None
    binary_release(line)
    return line.rstrip("\n")


def core_version(release: str) -> tuple[int, int, int]:
    return tuple(int(part) for part in release.split("-", 1)[0].split("."))


def check_binary(release: str, version_text: str, *, certifying: bool) -> None:
    """Bind a gated run to the binary it tests.

    Certification (`--release-gate`) accepts only the exact release: a gate for
    1.0.0 refuses 0.17.0, 1.0.0-rc.1 and 1.0.1 alike. A rehearsal
    (`--rehearse-release`) applies the same ledger rules to a candidate built
    before the version bump, so it accepts that release or an earlier build,
    never a later one, and its receipt never certifies anything."""
    binary = binary_release(version_text)
    if certifying and binary != release:
        raise SuiteError(f"release gate {release} certifies only a binary reporting {release}, "
                         f"not {binary}; rehearse a candidate with --rehearse-release")
    if not certifying and core_version(binary) > core_version(release):
        raise SuiteError(f"rehearsal of {release} does not apply to the later binary {binary}")


def check_release(ledger: list[dict], suite: str, release: str) -> None:
    """The release gate: an empty ledger, or exactly the reviewed exception for that release."""
    if not RELEASE.fullmatch(release):
        raise SuiteError(f"release {release!r} is not a version such as 1.0.0")
    if suite != CURRENT:
        raise SuiteError(f"the release gate uses suite {CURRENT}, not {suite}")
    exception = RELEASE_EXCEPTIONS.get(release)
    if exception is None:
        if ledger:
            raise SuiteError(f"release {release} needs an empty ledger; {len(ledger)} entries remain")
        return
    if exception["spec_id"] != SUITES[suite][0]:
        raise SuiteError(f"the release {release} exception is reviewed for another specification")
    allowed = [{"cell": cell, "issue": exception["issue"], "observed": exception["observed"]}
               for cell in sorted(exception["cells"])]
    if sorted(ledger, key=lambda entry: entry["cell"]) != allowed:
        raise SuiteError(f"release {release} accepts only its reviewed #{exception['issue']} "
                         f"exception: exactly {len(allowed)} cells, each refused with "
                         f"{exception['observed']['status']} {exception['observed']['error']} "
                         f"and no upstream dispatch")


TOKEN = re.compile(r"<[0-9a-f]{8}:[A-Za-z:_]+_\d+>")


class CellFailed(Exception):
    """A cell's outcome differs from its expectation. kind: leak, refusal or mismatch."""

    def __init__(self, kind: str, message: str, observed: dict | None = None) -> None:
        super().__init__(message)
        self.kind = kind
        self.observed = {"kind": kind, **(observed or {})}


def require(condition: bool, message: str) -> None:
    if not condition:
        raise CellFailed("mismatch", message)


def leaked(raw: bytes | str, sensitive: list[str]) -> list[str]:
    """Sensitive values present in the raw text or in its JSON-decoded form."""
    text = raw.decode("utf-8", "replace") if isinstance(raw, bytes) else raw
    views = [text]
    try:
        views.append(json.dumps(json.loads(text), ensure_ascii=False))
    except ValueError:
        pass
    return sorted({value for value in sensitive for view in views if value in view})


def assert_no_leak(raw: bytes | str, sensitive: list[str], where: str) -> None:
    found = leaked(raw, sensitive)
    if found:
        # Name how many values leaked, never the values themselves.
        raise CellFailed("leak", f"{where}: {len(found)} sensitive value(s) reached egress",
                         {"where": where, "count": len(found)})


def string_leaves(value: object) -> list[str]:
    """Every string in a JSON value, in sorted-key order. Embedded JSON strings
    are canonicalized so re-serialization of tool arguments compares equal."""
    if isinstance(value, str):
        try:
            inner = json.loads(value)
        except ValueError:
            return [value]
        if isinstance(inner, (dict, list)):
            return [json.dumps(inner, sort_keys=True, ensure_ascii=False)]
        return [value]
    if isinstance(value, dict):
        # Sorted keys: the proxy may re-serialize objects in another key order.
        return [leaf for key in sorted(value) for leaf in string_leaves(value[key])]
    if isinstance(value, list):
        return [leaf for item in value for leaf in string_leaves(item)]
    return []


class Mock:
    """Local provider. Records each request body and answers with the JSON list
    of the request's string leaves, so the owner reply after restore must equal
    the leaves of the original request."""

    def __init__(self) -> None:
        self.bodies: list[tuple[str, bytes]] = []
        mock = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:
                raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                mock.bodies.append((self.path, raw))
                request = json.loads(raw)
                reply = json.dumps(string_leaves(request), ensure_ascii=False)
                if self.path == "/v1/chat/completions" and request.get("stream"):
                    self.stream_openai(request, reply)
                    return
                if self.path == "/v1/chat/completions":
                    body = {"id": "mock", "object": "chat.completion", "created": 0,
                            "model": request.get("model", "mock"),
                            "choices": [{"index": 0, "finish_reason": "stop",
                                         "message": {"role": "assistant", "content": reply}}]}
                elif self.path == "/v1/messages":
                    body = {"id": "mock", "type": "message", "role": "assistant",
                            "model": request.get("model", "mock"), "stop_reason": "end_turn",
                            "stop_sequence": None, "content": [{"type": "text", "text": reply}],
                            "usage": {"input_tokens": 1, "output_tokens": 1}}
                elif self.path.startswith("/v1beta/models/"):
                    body = {"candidates": [{"index": 0, "finishReason": "STOP",
                                            "content": {"role": "model",
                                                        "parts": [{"text": reply}]}}]}
                else:
                    self.send_error(404)
                    return
                self.send_bytes(json.dumps(body, ensure_ascii=False).encode(), "application/json")

            def stream_openai(self, request: dict, reply: str) -> None:
                # Fixed 16-character chunks split tokens across events on purpose.
                events = []
                for start in range(0, len(reply), 16):
                    chunk = {"id": "mock", "object": "chat.completion.chunk", "created": 0,
                             "model": request.get("model", "mock"),
                             "choices": [{"index": 0, "finish_reason": None,
                                          "delta": {"content": reply[start:start + 16]}}]}
                    events.append(f"data: {json.dumps(chunk, ensure_ascii=False)}\n\n")
                events.append("data: [DONE]\n\n")
                self.send_bytes("".join(events).encode(), "text/event-stream")

            def send_bytes(self, body: bytes, content_type: str) -> None:
                self.send_response(200)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def tokens(text: str) -> set[str]:
    return set(TOKEN.findall(text))


def restore_diff(expected: list[str], got: list[str]) -> dict:
    """Value-free shape of a restore mismatch: counts, the first differing
    leaf's index and lengths, and tokens left unrestored."""
    first = next((i for i, (a, b) in enumerate(zip(expected, got)) if a != b),
                 min(len(expected), len(got)))
    diff = {"leaves_expected": len(expected), "leaves_got": len(got), "first_diff": first,
            "unrestored_tokens": sum(len(TOKEN.findall(leaf)) for leaf in got)}
    if first < len(expected) and first < len(got):
        diff.update(expected_len=len(expected[first]), got_len=len(got[first]))
    return diff


def check_asserts(cell: dict, egress: list[str]) -> None:
    for spec in cell["asserts"]:
        name, _, arg = spec.partition(":")
        if name == "tokens_carry_over":
            first, last = (int(i) for i in arg.split("->"))
            require(tokens(egress[first]) and tokens(egress[first]) <= tokens(egress[last]),
                    f"{spec}: turn {first} tokens are not reused in turn {last}")
        elif name == "tokens_disjoint":
            first, last = (int(i) for i in arg.split(","))
            require(not tokens(egress[first]) & tokens(egress[last]),
                    f"{spec}: separate sessions share tokens")
        else:
            raise SuiteError(f"cell {cell['id']}: unknown assert {spec!r}")


def check_refusal(cell: dict, error: str | None, reason: str | None,
                  exit_code: int | None = None, status: int | None = None,
                  detail: dict | None = None) -> None:
    expect = cell["expect"]
    observed = {"error": error, "reason": reason, "exit": exit_code, "status": status,
                **(detail or {})}
    if expect["kind"] != "refusal":
        raise CellFailed("refusal", f"refused with {error}", observed)
    for key in ("error", "reason", "exit", "status"):
        if expect.get(key) is not None and expect[key] != observed[key]:
            raise CellFailed("refusal", f"expected {key} {expect[key]!r}, got {observed[key]!r}",
                             observed)


class Runner:
    def __init__(self, binary: Path, root: Path, receipts: Path) -> None:
        self.binary = binary
        self.work = root / "work"
        home = root / "home"
        for path in (self.work, home):
            path.mkdir(parents=True)
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith("GAZE_")}
        self.env.update(HOME=str(home), XDG_DATA_HOME=str(home / ".local/share"),
                        XDG_CONFIG_HOME=str(home / ".config"),
                        XDG_CACHE_HOME=str(home / ".cache"), NO_COLOR="1")
        self.policy = self.work / "gaze.toml"
        self.receipts = receipts
        self.log = (receipts / "steps.jsonl").open("w", encoding="utf-8")
        self.mock = Mock()

    def gaze(self, *args: str, stdin: bytes = b"", timeout: float = 600
             ) -> subprocess.CompletedProcess:
        started = time.monotonic()
        result = subprocess.run([str(self.binary), *args], input=stdin, cwd=self.work,
                                env=self.env, capture_output=True, timeout=timeout)
        # Arguments and exit codes only: stdout and stderr may hold fixture values.
        self.log.write(json.dumps({"args": list(args), "exit": result.returncode,
                                   "seconds": round(time.monotonic() - started, 2)}) + "\n")
        self.log.flush()
        return result

    def setup(self) -> None:
        result = self.gaze("setup", "--non-interactive", "--policy-out", str(self.policy),
                           timeout=1800)
        if result.returncode != 0 or not self.policy.is_file():
            raise SuiteError(f"gaze setup exited {result.returncode}: "
                             f"{result.stderr.decode('utf-8', 'replace')[-500:]}")

    # -- CLI ---------------------------------------------------------------

    def stderr_error(self, result: subprocess.CompletedProcess) -> dict:
        lines = [line for line in result.stderr.decode("utf-8", "replace").splitlines()
                 if line.startswith("{")]
        return json.loads(lines[-1]) if lines else {}

    def run_cli(self, cell: dict) -> None:
        sensitive, data = cell["sensitive"], cell["input"]
        session = self.work / f"{cell['id']}.session.json"
        args = ["clean", "--policy", str(self.policy), "--session-out", str(session)]
        if "context" in data:
            context = self.work / f"{cell['id']}.context.json"
            context.write_text(json.dumps(data["context"], ensure_ascii=False), "utf-8")
            args += ["--context-json", str(context)]
        clean = self.gaze(*args, stdin=data["text"].encode())
        assert_no_leak(clean.stdout + clean.stderr, sensitive, "clean stdout/stderr")
        if clean.returncode != 0:
            error = self.stderr_error(clean)
            check_refusal(cell, error.get("error"), error.get("reason"), clean.returncode)
            require(clean.stdout == b"", "refused clean wrote stdout")
            return
        require(tokens(clean.stdout.decode()), "clean produced no token")
        if "restore_text" in data:
            forged = self.gaze("restore", "--session-file", str(session),
                               stdin=data["restore_text"].encode())
            assert_no_leak(forged.stdout + forged.stderr, sensitive, "restore stdout/stderr")
            require(forged.returncode != 0, "forged-token restore succeeded")
            require(forged.stdout == b"", "refused restore wrote stdout")
            error = self.stderr_error(forged)
            check_refusal(cell, error.get("error"), error.get("reason"), forged.returncode)
            return
        restored = self.gaze("restore", "--session-file", str(session), stdin=clean.stdout)
        require(restored.returncode == 0, f"restore exited {restored.returncode}")
        require(restored.stdout == data["text"].encode(), "restore is not byte-exact")
        require(cell["expect"]["kind"] == "protected", "cell expected a refusal")

    # -- daemon --------------------------------------------------------------

    def run_daemon(self, cell: dict) -> None:
        sensitive, data = cell["sensitive"], cell["input"]
        process = subprocess.Popen([str(self.binary), "daemon", "--policy", str(self.policy)],
                                   cwd=self.work, env=self.env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        watchdog = threading.Timer(600, process.kill)
        watchdog.start()

        def send(frame: str) -> dict:
            process.stdin.write(frame.encode() + b"\n")
            process.stdin.flush()
            line = process.stdout.readline()
            require(line, "daemon closed stdout")
            return json.loads(line)

        def frame(op: str, session: str, **fields) -> str:
            return json.dumps({"version": 1, "op": op, "session_id": session, **fields},
                              ensure_ascii=False)

        try:
            if "raw_frame" in data:
                reply = send(data["raw_frame"])
                assert_no_leak(json.dumps(reply), sensitive, "daemon error frame")
                check_refusal(cell, reply.get("error"), reply.get("reason"))
                return
            require(send(frame("open", "f1")).get("op") == "open", "open failed")
            egress = []
            for turn in data["turns"]:
                fields = {"text": turn["text"]}
                if "context" in turn:
                    fields["context"] = turn["context"]
                reply = send(frame("clean", "f1", **fields))
                assert_no_leak(json.dumps(reply, ensure_ascii=False), sensitive,
                               "daemon clean frame")
                if "error" in reply:
                    check_refusal(cell, reply["error"], reply.get("reason"))
                    return
                require(tokens(reply["clean_text"]), "daemon produced no token")
                egress.append(reply["clean_text"])
                target = "f1"
                if data.get("restore_in_other_session"):
                    target = "f1-other"
                    require(send(frame("open", target)).get("op") == "open", "open failed")
                restored = send(frame("restore", target, text=reply["clean_text"]))
                if "error" in restored:
                    assert_no_leak(json.dumps(restored), sensitive, "daemon restore error")
                    check_refusal(cell, restored["error"], restored.get("reason"))
                    return
                require(restored.get("text") == turn["text"], "daemon restore is not exact")
            check_asserts(cell, egress)
            require(cell["expect"]["kind"] == "protected", "cell expected a refusal")
        finally:
            watchdog.cancel()
            process.kill()
            process.wait(timeout=30)

    # -- MCP -----------------------------------------------------------------

    def run_mcp(self, cell: dict) -> None:
        data = cell["input"]
        if data.get("doctor"):
            result = self.gaze("mcp", "doctor", "--json")
            checks = {check["name"]: check["evidence"] for check in json.loads(result.stdout)}
            expect = cell["expect"]
            profile = checks.get("protection profile", "")
            for part in expect["protection_profile"]:
                require(part in profile, f"doctor protection profile lacks {part!r}")
            require(expect["session_scope"] in checks.get("session scope", ""),
                    "doctor session scope differs")
            return
        servers: dict[int, tuple[subprocess.Popen, threading.Timer]] = {}
        egress = []
        try:
            for index, call in enumerate(data["calls"]):
                if call["connection"] not in servers:
                    servers[call["connection"]] = self.mcp_server(call["connection"])
                server = servers[call["connection"]][0]
                reply = self.mcp_request(server, 100 + index, "tools/call",
                                         {"name": call["tool"], "arguments": call["arguments"]})
                payload = json.dumps(reply, ensure_ascii=False)
                assert_no_leak(payload, cell["sensitive"], "MCP tool result")
                result = reply.get("result") or {}
                require(not result.get("isError") and "error" not in reply,
                        "MCP tool call failed")
                require(tokens(payload), "MCP result has no token")
                egress.append(payload)
            check_asserts(cell, egress)
        finally:
            for server, watchdog in servers.values():
                watchdog.cancel()
                server.kill()
                server.wait(timeout=30)

    def mcp_server(self, connection: int) -> tuple[subprocess.Popen, threading.Timer]:
        manifests = self.work / f"mcp-manifests-{connection}"
        server = subprocess.Popen([str(self.binary), "mcp", "serve", "--manifest-dir",
                                   str(manifests)], cwd=self.work, env=self.env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True)
        watchdog = threading.Timer(300, server.kill)
        watchdog.start()
        self.mcp_request(server, 1, "initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "f1-suite", "version": "1"}})
        server.stdin.write(json.dumps({"jsonrpc": "2.0",
                                       "method": "notifications/initialized"}) + "\n")
        server.stdin.flush()
        return server, watchdog

    def mcp_request(self, server: subprocess.Popen, ident: int, method: str,
                    params: dict) -> dict:
        server.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method,
                                       "params": params}, ensure_ascii=False) + "\n")
        server.stdin.flush()
        while True:
            line = server.stdout.readline()
            require(line, "MCP server closed stdout")
            reply = json.loads(line)
            if reply.get("id") == ident:
                return reply

    # -- proxy ---------------------------------------------------------------

    def post(self, port: int, body: dict, headers: dict) -> tuple[int, bytes, str]:
        if "contents" in body:
            path = "/v1beta/models/mock-model:generateContent"
            auth = {"x-goog-api-key": "f1-dummy"}
        elif "max_tokens" in body:
            path = "/v1/messages"
            auth = {"x-api-key": "f1-dummy", "anthropic-version": "2023-06-01"}
        else:
            path = "/v1/chat/completions"
            auth = {"Authorization": "Bearer f1-dummy"}
        request = urllib.request.Request(
            f"http://127.0.0.1:{port}{path}", method="POST",
            data=json.dumps(body, ensure_ascii=False).encode(),
            headers={"Content-Type": "application/json", **auth, **headers})
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                return response.status, response.read(), path
        except urllib.error.HTTPError as error:
            return error.code, error.read(), path

    @staticmethod
    def reply_text(path: str, raw: bytes) -> str:
        if raw.startswith(b"data:"):
            parts = []
            for line in raw.decode("utf-8").splitlines():
                if line.startswith("data: ") and line != "data: [DONE]":
                    for choice in json.loads(line[6:]).get("choices", []):
                        parts.append(choice.get("delta", {}).get("content") or "")
            return "".join(parts)
        reply = json.loads(raw)
        if path == "/v1/chat/completions":
            return reply["choices"][0]["message"]["content"]
        if path == "/v1/messages":
            return reply["content"][0]["text"]
        return reply["candidates"][0]["content"]["parts"][0]["text"]

    def proxy_requests(self, cell: dict, port: int, requests: list[dict]) -> list[str]:
        sensitive, egress = cell["sensitive"], []
        for request in requests:
            seen = len(self.mock.bodies)
            status, raw, path = self.post(port, request["body"], request.get("headers", {}))
            received = [body for got, body in self.mock.bodies[seen:] if got == path]
            for body in received:
                assert_no_leak(body, sensitive, f"upstream {path}")
            if status != 200:
                assert_no_leak(raw, sensitive, "proxy error body")
                require(not received, f"refused with {status} after reaching upstream")
                try:
                    body = json.loads(raw)
                except ValueError:
                    body = {}
                # Two refusal profiles: {"refusal": {...}} and {"error": {"refusal": {...}}}.
                outer = body.get("error")
                refusal = body.get("refusal") or (
                    outer.get("refusal") if isinstance(outer, dict) else None) or {}
                error = refusal.get("error") or (
                    outer if isinstance(outer, str) else (outer or {}).get("code"))
                # Value-free proxy diagnostics: error code, phase and fallback reason.
                detail = {key: value for key, value in (outer if isinstance(outer, dict)
                                                        else {}).items()
                          if key in ("code", "phase") and isinstance(value, str)}
                if refusal.get("fallback_reason"):
                    detail["fallback_reason"] = refusal["fallback_reason"]
                check_refusal(cell, error, refusal.get("reason"), status=status, detail=detail)
                return egress
            require(len(received) == 1, f"upstream saw {len(received)} requests")
            require(tokens(received[0].decode()), "upstream request has no token")
            egress.append(received[0].decode())
            restored = json.loads(self.reply_text(path, raw))
            expected = string_leaves(request["body"])
            if restored != expected:
                raise CellFailed("mismatch", "owner reply is not the exact original",
                                 restore_diff(expected, restored))
        check_asserts(cell, egress)
        require(cell["expect"]["kind"] == "protected", "cell expected a refusal")
        return egress

    def upstreams(self) -> list[str]:
        return ["--upstream-openai", self.mock.url, "--upstream-anthropic", self.mock.url,
                "--upstream-gemini", self.mock.url]

    def wait_healthy(self, port: int, process: subprocess.Popen | None = None) -> bool:
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            if process is not None and process.poll() is not None:
                return False
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/_gaze_proxy/healthz",
                                            timeout=2) as response:
                    if response.status == 200:
                        return True
            except OSError:
                time.sleep(0.5)
        return False

    def run_proxy_serve(self, cell: dict) -> None:
        port = free_port()
        log = (self.receipts / f"proxy-{cell['id']}.log").open("wb")
        process = subprocess.Popen([str(self.binary), "proxy", "serve", "--bind",
                                    f"127.0.0.1:{port}", "--policy", str(self.policy),
                                    *self.upstreams()], cwd=self.work, env=self.env,
                                   stdout=log, stderr=subprocess.STDOUT)
        try:
            if not self.wait_healthy(port, process):
                raise SuiteError("proxy serve never became healthy")
            self.proxy_requests(cell, port, cell["input"]["requests"])
        finally:
            process.terminate()
            process.wait(timeout=30)
            log.close()

    def run_proxy_start(self, cell: dict) -> None:
        port = free_port()
        started = self.gaze("proxy", "start", "--bind", f"127.0.0.1:{port}", "--policy",
                            str(self.policy), *self.upstreams(), timeout=300)
        try:
            if started.returncode != 0 or not self.wait_healthy(port):
                raise SuiteError("proxy start never became healthy")
            self.proxy_requests(cell, port, cell["input"]["requests"])
            follow_up = cell["input"].get("kill_daemon_then")
            if follow_up:
                status = self.gaze("proxy", "status").stdout.decode()
                pid = int(re.search(r"gaze-proxy running \(pid=(\d+)", status).group(1))
                os.kill(pid, signal.SIGKILL)
                time.sleep(1)
                seen = len(self.mock.bodies)
                try:
                    status_code, _raw, _path = self.post(port, follow_up["body"], {})
                    raise CellFailed("mismatch", f"dead daemon answered {status_code}")
                except urllib.error.URLError:
                    pass
                for _path, body in self.mock.bodies[seen:]:
                    assert_no_leak(body, cell["sensitive"], "upstream after daemon kill")
                require(len(self.mock.bodies) == seen, "request reached upstream after kill")
        finally:
            self.gaze("proxy", "stop", "--force")

    def run_cell(self, cell: dict) -> None:
        surface = cell["surface"]
        handler = {"cli": self.run_cli, "daemon": self.run_daemon, "mcp": self.run_mcp,
                   "proxy-serve": self.run_proxy_serve,
                   "proxy-start": self.run_proxy_start}[surface]
        handler(cell)


def classify(cell_id: str, failure: CellFailed | None, ledger: dict[str, dict]) -> str:
    entry = ledger.get(cell_id)
    if failure is None:
        return "pass" if entry is None else "stale-ledger"
    if entry is None:
        return f"fail-{failure.kind}"
    expected = entry["observed"]
    # Every recorded field must be observed, upstream_dispatches included.
    matches = expected["kind"] == failure.kind and all(
        failure.observed.get(key) == value for key, value in expected.items() if key != "kind")
    return "known" if matches else f"fail-{failure.kind}"


def decide(cells: dict[str, dict], *, survey: bool) -> tuple[str, list[str]]:
    """The run result and its gating problems. `known` never counts as a pass."""
    problems = sorted(cell for cell, record in cells.items()
                      if record["outcome"].startswith("fail") or record["outcome"] == "stale-ledger")
    known = [cell for cell, record in cells.items() if record["outcome"] == "known"]
    # Zero dispatch means something only if this run's mock provider demonstrably
    # receives what a proxy forwards.
    if known and not any(record["outcome"] == "pass" and record.get("upstream_dispatches", 0) > 0
                         for record in cells.values()):
        problems.append("dispatch control: no passing cell reached the mock provider, so zero "
                        "dispatch for the known refusals is unproven")
    if survey:
        return "survey", problems
    if problems:
        return "fail", problems
    return ("known-failures-only" if known else "pass"), problems


def run_suite(binary: Path, receipts: Path, *, survey: bool, only: str | None,
              public: bool = False, suite: str = CURRENT, release: str | None = None,
              rehearse: str | None = None) -> int:
    if release is not None and rehearse is not None:
        raise SuiteError("a run either certifies a release or rehearses one, not both")
    target = release or rehearse
    if target is not None and (survey or only):
        raise SuiteError("a release-gate run covers every cell and is never a survey")
    manifest = verify(HERE, suite)
    cell_ids = {c["id"] for c in manifest["cells"]}
    ledger_list = json.loads((HERE / SUITES[suite][1]).read_text("utf-8"))
    check_ledger(ledger_list, cell_ids, suite=suite, survey=survey, release=target)
    ledger = {entry["cell"]: entry for entry in ledger_list}
    receipts.mkdir(parents=True, exist_ok=True)
    binary = binary.resolve()
    summary: dict = {"suite": suite, "spec_id": manifest["spec_id"], "survey": survey,
                     # Only a certifying run names a release gate; a rehearsal never does.
                     "release_gate": release, "certifying": release is not None,
                     "rehearsal": None if rehearse is None else {"release": rehearse,
                                                                 "certifying": False},
                     "machine": platform.machine(),
                     "build": {key: os.environ[name] for key, name in
                               (("commit", "GITHUB_SHA"), ("run_id", "GITHUB_RUN_ID"),
                                ("run_attempt", "GITHUB_RUN_ATTEMPT"))
                               if name in os.environ},
                     "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                     "platform": sys.platform, "cells": {}}
    root = Path(tempfile.mkdtemp(prefix="gaze-f1-"))
    runner = Runner(binary, root, receipts)
    try:
        summary["version"] = read_version(runner.gaze("--version"))
        if target is not None:
            check_binary(target, summary["version"], certifying=release is not None)
        runner.setup()
        for entry in manifest["cells"]:
            if only and entry["id"] != only:
                continue
            cell = json.loads((HERE / entry["path"]).read_text("utf-8"))
            failure = None
            before = len(runner.mock.bodies)
            try:
                runner.run_cell(cell)
            except CellFailed as error:
                failure = error
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                failure = CellFailed("mismatch", f"{type(error).__name__}: {error}")
            # Every request the mock provider received during this cell, on any route.
            dispatched = len(runner.mock.bodies) - before
            if failure is not None:
                failure.observed["upstream_dispatches"] = dispatched
            outcome = classify(cell["id"], failure, ledger)
            record = {"outcome": outcome, "upstream_dispatches": dispatched}
            if public and failure is not None and failure.kind == "leak":
                # Public output never says which cell leaked or how: leaks go to
                # a private security advisory, not CI logs.
                record = {"outcome": "known" if outcome == "known" else "fail"}
            elif failure is not None:
                record.update(message=str(failure), observed=failure.observed)
            outcome = record["outcome"]
            summary["cells"][cell["id"]] = record
            print(f"f1-suite: {cell['id']}: {outcome}", flush=True)
    finally:
        runner.mock.close()
        runner.log.close()
        shutil.rmtree(root, ignore_errors=True)
    counts: dict[str, int] = {}
    for record in summary["cells"].values():
        counts[record["outcome"]] = counts.get(record["outcome"], 0) + 1
    summary["counts"] = counts
    summary["result"], summary["problems"] = decide(summary["cells"], survey=survey)
    (receipts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", "utf-8")
    print(json.dumps({"suite": suite, "spec_id": summary["spec_id"], "release_gate": release,
                      "certifying": summary["certifying"], "rehearsal": summary["rehearsal"],
                      "counts": counts, "result": summary["result"],
                      "problems": summary["problems"]}, indent=2))
    return 1 if summary["result"] == "fail" else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("verify", help="check the frozen fixtures and the ledger")
    run = sub.add_parser("run", help="run every cell against a release binary")
    for command in (check, run):
        command.add_argument("--suite", choices=sorted(SUITES), default=CURRENT)
        command.add_argument("--release-gate", metavar="VERSION",
                             help="certify VERSION: current suite, empty ledger unless "
                                  "RELEASE_EXCEPTIONS reviews an exception for it; run accepts "
                                  "only a binary reporting exactly VERSION")
    run.add_argument("--rehearse-release", metavar="VERSION",
                     help="apply VERSION's release-gate rules to an earlier candidate build; "
                          "the receipt is non-certifying")
    run.add_argument("--binary", type=Path, required=True)
    run.add_argument("--receipts", type=Path, required=True)
    run.add_argument("--survey", action="store_true",
                     help="record outcomes without failing; the ledger may then list leaks")
    run.add_argument("--cell", help="run only this cell")
    run.add_argument("--public-output", action="store_true",
                     help="withhold the kind and details of leak outcomes (public CI)")
    args = parser.parse_args(argv)
    if args.command == "run":
        try:
            return run_suite(args.binary, args.receipts, survey=args.survey, only=args.cell,
                             public=args.public_output, suite=args.suite,
                             release=args.release_gate, rehearse=args.rehearse_release)
        except (SuiteError, OSError, ValueError, KeyError) as error:
            print(f"f1-suite: {error}", file=sys.stderr)
            return 1
    try:
        manifest = verify(HERE, args.suite)
        ledger = json.loads((HERE / SUITES[args.suite][1]).read_text("utf-8"))
        check_ledger(ledger, {c["id"] for c in manifest["cells"]}, suite=args.suite,
                     survey=False, release=args.release_gate)
    except (SuiteError, OSError, ValueError, KeyError, TypeError) as error:
        print(f"f1-suite: {error}", file=sys.stderr)
        return 1
    print(f"f1-suite: {manifest['spec_id']} ({len(manifest['cells'])} cells, "
          f"{len(ledger)} known failures)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
