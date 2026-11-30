#!/usr/bin/env python3
"""Fresh packaged-install end-to-end check for one release binary.

Runs on a clean machine with only the packaged binary, python3 (standard
library only) and the CLI reference page. Every check asserts what crossed
the egress boundary (bytes a mock provider received), not a function result.

Usage: python3 -I fresh_install_e2e.py --binary PATH --cli-doc PATH --receipts DIR

Fixtures are synthetic: example.invalid mail, the NANPA 555-01xx fictional
range behind an area code and the documentation IBAN DE89 3704 0044 0532 0130 00.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

FIXTURE = (
    "Dr. Schmidt wrote to alice@example.invalid and asked for a call on "
    "+1-202-555-0142. Pay to IBAN DE89 3704 0044 0532 0130 00."
)
# The fixture without its IBAN sentence, for the Anthropic round trip below.
FIXTURE_NO_IBAN = FIXTURE.split(" Pay to IBAN", 1)[0]
# Known product failures: the exact refusal tolerated, keyed by check. Each
# must still send nothing upstream; any other outcome, including success, is
# reported. Remove an entry once the product is fixed.
KNOWN_FAILURES = {
    # The Anthropic codec refuses a message holding both a name and an IBAN
    # sentence (fail-closed, an availability bug, not a leak).
    "anthropic_name_with_iban": (422, "ControlWouldMutate"),
}
# Any of these reaching the mock provider is a leak.
SENSITIVE = ("Schmidt", "alice@example.invalid", "example.invalid", "202-555-0142", "555-0142",
             "DE89 3704", "3704 0044 0532 0130 00")
TOKEN = re.compile(r"<[0-9a-f]{8}:[A-Za-z:_]+_\d+>")


class CheckFailed(Exception):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise CheckFailed(message)


class Mock:
    """Local provider that records every request body it receives."""

    def __init__(self) -> None:
        self.bodies: list[tuple[str, bytes]] = []
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                mock.bodies.append((self.path, raw))
                request = json.loads(raw)
                last = request["messages"][-1]["content"]
                if self.path == "/v1/chat/completions":
                    reply = {"id": "mock", "object": "chat.completion", "created": 0,
                             "model": request.get("model", "mock"),
                             "choices": [{"index": 0, "finish_reason": "stop",
                                          "message": {"role": "assistant", "content": last}}]}
                elif self.path == "/v1/messages":
                    text = last if isinstance(last, str) else last[0]["text"]
                    reply = {"id": "mock", "type": "message", "role": "assistant",
                             "model": request.get("model", "mock"), "stop_reason": "end_turn",
                             "stop_sequence": None,
                             "content": [{"type": "text", "text": text}],
                             "usage": {"input_tokens": 1, "output_tokens": 1}}
                else:
                    self.send_error(404)
                    return
                body = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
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


def assert_no_leak(raw: bytes, where: str) -> None:
    # Check the wire bytes and the JSON-decoded text, so an escaped spelling
    # such as \u0040 cannot hide a value.
    views = [raw.decode("utf-8", "replace")]
    try:
        views.append(json.dumps(json.loads(raw), ensure_ascii=False))
    except ValueError:
        pass
    for view in views:
        for value in SENSITIVE:
            require(value not in view, f"{where}: fixture value {value!r} reached egress")


class Run:
    def __init__(self, binary: Path, root: Path, receipts: Path) -> None:
        self.binary = binary
        self.root = root
        self.receipts = receipts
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
        self.log = (receipts / "steps.jsonl").open("w", encoding="utf-8")
        self.mock = Mock()

    def gaze(self, *args: str, stdin: bytes = b"", timeout: float = 600,
             expect: int | None = 0) -> subprocess.CompletedProcess:
        started = time.monotonic()
        result = subprocess.run([str(self.binary), *args], input=stdin, cwd=self.work,
                                env=self.env, capture_output=True, timeout=timeout)
        self.log.write(json.dumps({"args": list(args), "exit": result.returncode,
                                   "seconds": round(time.monotonic() - started, 2),
                                   "stderr": result.stderr.decode("utf-8", "replace")[-2000:]}) + "\n")
        self.log.flush()
        if expect is not None:
            require(result.returncode == expect,
                    f"gaze {' '.join(args)} exited {result.returncode}, expected {expect}: "
                    f"{result.stderr.decode('utf-8', 'replace')[-500:]}")
        return result

    def typed_failure(self, result: subprocess.CompletedProcess, what: str) -> str:
        require(result.returncode != 0, f"{what}: exited 0")
        for value in SENSITIVE:
            require(value.encode() not in result.stdout, f"{what}: stdout carries {value!r}")
            require(value.encode() not in result.stderr, f"{what}: stderr carries {value!r}")
        lines = [line for line in result.stderr.decode("utf-8", "replace").splitlines()
                 if line.startswith("{")]
        require(lines, f"{what}: no JSON error on stderr")
        error = json.loads(lines[-1]).get("error")
        require(isinstance(error, str) and error, f"{what}: stderr JSON has no error variant")
        return error

    # -- checks -----------------------------------------------------------

    def features_match_docs(self, cli_doc: Path) -> dict:
        documented = set(re.findall(r"^\| \[?`gaze ([a-z-]+)", cli_doc.read_text("utf-8"), re.M))
        help_text = self.gaze("--help").stdout.decode()
        section = help_text.split("Commands:", 1)[1].split("\n\n", 1)[0]
        # Command rows are indented two spaces; wrapped descriptions are deeper.
        shipped = set(re.findall(r"^  ([a-z][a-z-]*)(?=\s|$)", section, re.M)) - {"help"}
        require(shipped == documented,
                f"subcommands differ from docs/reference/cli.md: binary-only "
                f"{sorted(shipped - documented)}, docs-only {sorted(documented - shipped)}")
        serve_help = self.gaze("proxy", "serve", "--help").stdout.decode()
        require("--dashboard" not in serve_help, "release proxy exposes the opt-in dashboard")
        return {"subcommands": sorted(shipped)}

    def setup_and_doctor(self) -> dict:
        out = self.gaze("setup", "--non-interactive", "--policy-out", str(self.policy),
                        timeout=1800).stdout.decode()
        for line in ("doctor pass ", "doctor Nym pass", "Setup complete."):
            require(line in out, f"setup output lacks {line!r}")
        require(self.policy.stat().st_mode & 0o077 == 0, "setup policy is not owner-only")
        policy = tomllib.loads(self.policy.read_text("utf-8"))
        require(policy["safety_net"]["backend"] == "nym", "setup did not enable Nym")
        nym_dir = Path(policy["safety_net"]["nym"]["model_dir"])
        ner_dir = Path(re.search(r"^Model: (.+)$", out, re.M).group(1))
        require(nym_dir.is_dir() and ner_dir.is_dir(), "setup model directories missing")
        doctor = self.gaze("mcp", "doctor", "--json")
        json.loads(doctor.stdout)
        return {"nym_dir": nym_dir, "ner_dir": ner_dir}

    def strict_restore(self) -> None:
        session = self.work / "owner-session.json"
        clean = self.gaze("clean", "--policy", str(self.policy), "--session-out", str(session),
                          stdin=FIXTURE.encode()).stdout
        assert_no_leak(clean, "clean --session-out")
        require(TOKEN.search(clean.decode()), "clean produced no token")
        restored = self.gaze("restore", "--session-file", str(session), stdin=clean).stdout
        require(restored == FIXTURE.encode(), "strict restore is not byte-exact")
        forged = self.gaze("restore", "--session-file", str(session),
                           stdin=b"see <deadbeef:Email_9>", expect=3)
        require(forged.stdout == b"", "forged-token restore wrote stdout")
        require(self.typed_failure(forged, "forged-token restore") == "UnknownToken",
                "forged-token restore is not UnknownToken")

    def stdio_daemon(self) -> None:
        frames = (json.dumps({"session_id": "e2e", "text": FIXTURE}) + "\n"
                  + "{not json " + "alice@example.invalid\n").encode()
        out = self.gaze("daemon", "--policy", str(self.policy), stdin=frames).stdout
        replies = [json.loads(line) for line in out.splitlines()]
        require(len(replies) == 2, f"daemon returned {len(replies)} frames, expected 2")
        assert_no_leak(json.dumps(replies[0]["clean_text"]).encode(), "daemon clean_text")
        require(TOKEN.search(replies[0]["clean_text"]), "daemon produced no token")
        require(replies[1].get("error") == "JsonMalformed", "malformed frame is not JsonMalformed")
        assert_no_leak(out.splitlines()[1], "daemon malformed-frame reply")

    def post(self, port: int, path: str, body: dict) -> tuple[int, dict]:
        headers = ({"Authorization": "Bearer e2e-dummy"} if path == "/v1/chat/completions"
                   else {"x-api-key": "e2e-dummy", "anthropic-version": "2023-06-01"})
        request = urllib.request.Request(
            f"http://127.0.0.1:{port}{path}", data=json.dumps(body).encode(), method="POST",
            headers={"Content-Type": "application/json", **headers})
        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            raw = error.read()
            for value in SENSITIVE:
                require(value.encode() not in raw, f"{path}: error body carries {value!r}")
            try:
                return error.code, json.loads(raw)
            except ValueError:
                return error.code, {}

    def call_proxy(self, port: int) -> dict:
        """OpenAI chat with a tool-call carrier, then Anthropic messages."""
        notes = {}
        tool_args = json.dumps({"to": "alice@example.invalid", "phone": "+1-202-555-0142"})
        openai = {"model": "mock-model", "messages": [
            {"role": "user", "content": FIXTURE},
            {"role": "assistant", "content": None, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "send_mail", "arguments": tool_args}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": FIXTURE}]}
        def anthropic(text: str) -> dict:
            return {"model": "mock-model", "max_tokens": 64,
                    "messages": [{"role": "user", "content": text}]}
        for name, path, body, text, pick in (
            ("openai_tool_call", "/v1/chat/completions", openai, FIXTURE,
             lambda reply: reply["choices"][0]["message"]["content"]),
            ("anthropic_name_with_iban", "/v1/messages", anthropic(FIXTURE), FIXTURE,
             lambda reply: reply["content"][0]["text"]),
            ("anthropic", "/v1/messages", anthropic(FIXTURE_NO_IBAN), FIXTURE_NO_IBAN,
             lambda reply: reply["content"][0]["text"]),
        ):
            seen = len(self.mock.bodies)
            status, reply = self.post(port, path, body)
            received = [raw for got, raw in self.mock.bodies[seen:] if got == path]
            known = KNOWN_FAILURES.get(name)
            if status != 200:
                require(not received, f"{name}: refused with {status} after reaching upstream")
                error = reply.get("error")
                error = error.get("code") if isinstance(error, dict) else error
                require(known is not None and (status, error) == known,
                        f"{name}: proxy returned {status} {reply!r}")
                notes[name] = f"known failure: {status} {error}, nothing sent upstream"
                continue
            require(len(received) == 1, f"{name}: upstream saw {len(received)} requests")
            assert_no_leak(received[0], f"proxy {name} upstream request")
            require(TOKEN.search(received[0].decode()), f"{name}: upstream got no token")
            require(pick(reply) == text, f"{name}: owner reply is not the exact original")
            notes[name] = "pass" if known is None else "pass (known failure no longer occurs)"
        return notes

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

    def serve_proxy(self, port: int) -> subprocess.Popen:
        stderr = (self.receipts / f"proxy-serve-{port}.log").open("wb")
        return subprocess.Popen(
            [str(self.binary), "proxy", "serve", "--bind", f"127.0.0.1:{port}",
             "--policy", str(self.policy), "--upstream-openai", self.mock.url,
             "--upstream-anthropic", self.mock.url, "--upstream-gemini", self.mock.url],
            cwd=self.work, env=self.env, stdout=stderr, stderr=subprocess.STDOUT)

    def proxy_foreground(self) -> dict:
        port = free_port()
        process = self.serve_proxy(port)
        try:
            require(self.wait_healthy(port, process), "proxy serve never became healthy")
            return self.call_proxy(port)
        finally:
            process.terminate()
            process.wait(timeout=30)

    def proxy_daemon(self) -> dict:
        port = free_port()
        upstream = ("--upstream-openai", self.mock.url, "--upstream-anthropic", self.mock.url,
                    "--upstream-gemini", self.mock.url)
        self.gaze("proxy", "start", "--bind", f"127.0.0.1:{port}", "--policy", str(self.policy),
                  *upstream, timeout=300)
        try:
            require(self.wait_healthy(port), "proxy daemon never became healthy")
            notes = self.call_proxy(port)
            status = self.gaze("proxy", "status").stdout.decode()
            pid = int(re.search(r"gaze-proxy running \(pid=(\d+)", status).group(1))
            # Dead daemon: nothing may reach the provider and status must say so.
            os.kill(pid, signal.SIGKILL)
            time.sleep(1)
            seen = len(self.mock.bodies)
            request = urllib.request.Request(
                f"http://127.0.0.1:{port}/v1/chat/completions", method="POST",
                data=json.dumps({"model": "m", "messages": [{"role": "user", "content": FIXTURE}]}).encode(),
                headers={"Content-Type": "application/json", "Authorization": "Bearer e2e-dummy"})
            try:
                urllib.request.urlopen(request, timeout=10)
                raise CheckFailed("dead proxy daemon still answered")
            except urllib.error.URLError:
                pass
            require(len(self.mock.bodies) == seen, "request reached upstream through a dead daemon")
            status = self.gaze("proxy", "status").stdout.decode()
            require("not running" in status, f"status after kill: {status!r}")
            # A stale pidfile must not block a fresh start.
            self.gaze("proxy", "start", timeout=300)
            require(self.wait_healthy(port), "proxy did not restart after a dead daemon")
            return notes
        finally:
            self.gaze("proxy", "stop", "--force", expect=None)

    def missing_models(self, dirs: dict) -> dict:
        errors = {}
        for name in ("ner_dir", "nym_dir"):
            moved = dirs[name].with_name(dirs[name].name + ".moved")
            dirs[name].rename(moved)
            try:
                result = self.gaze("clean", "--policy", str(self.policy),
                                   stdin=FIXTURE.encode(), expect=None)
                errors[f"clean:{name}"] = self.typed_failure(result, f"clean without {name}")
                result = self.gaze("daemon", "--policy", str(self.policy), expect=None,
                                   stdin=(json.dumps({"session_id": "e", "text": FIXTURE}) + "\n").encode())
                errors[f"daemon:{name}"] = self.typed_failure(result, f"daemon without {name}")
                port = free_port()
                seen = len(self.mock.bodies)
                process = self.serve_proxy(port)
                try:
                    healthy = self.wait_healthy(port, process)
                finally:
                    process.terminate()
                    process.wait(timeout=30)
                require(not healthy, f"proxy serve started without {name}")
                require(process.returncode not in (0, None, -signal.SIGTERM),
                        f"proxy serve without {name} exited {process.returncode}")
                require(len(self.mock.bodies) == seen, f"proxy without {name} reached upstream")
            finally:
                moved.rename(dirs[name])
        return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--cli-doc", type=Path, required=True)
    parser.add_argument("--receipts", type=Path, required=True)
    args = parser.parse_args()
    args.receipts.mkdir(parents=True, exist_ok=True)
    binary = args.binary.resolve()
    summary: dict = {"binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                     "platform": sys.platform, "checks": {}}
    root = Path(tempfile.mkdtemp(prefix="gaze-fresh-install-"))
    run = Run(binary, root, args.receipts)
    try:
        summary["version"] = run.gaze("--version").stdout.decode().strip()
        steps = [("features_match_docs", lambda: run.features_match_docs(args.cli_doc)),
                 ("setup_and_doctor", run.setup_and_doctor)]
        dirs = None
        for name, step in steps:
            value = step()
            if name == "setup_and_doctor":
                dirs = value
                value = {key: str(path) for key, path in value.items()}
            summary["checks"][name] = value or "pass"
        for name, step in (("strict_restore", run.strict_restore),
                           ("stdio_daemon", run.stdio_daemon),
                           ("proxy_foreground", run.proxy_foreground),
                           ("proxy_daemon", run.proxy_daemon),
                           ("missing_models", lambda: run.missing_models(dirs))):
            summary["checks"][name] = step() or "pass"
        summary["result"] = "pass"
    except Exception as error:  # the harness boundary: record any failure in the summary
        summary["result"] = "fail"
        summary["failure"] = f"{type(error).__name__}: {error}"
    finally:
        run.mock.close()
        run.log.close()
        shutil.rmtree(root, ignore_errors=True)
        (args.receipts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))
    return 0 if summary["result"] == "pass" else 1


if __name__ == "__main__":
    raise SystemExit(main())
