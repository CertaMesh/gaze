"""The release smoke step's bounded wait for its own uploaded artifact."""

import importlib.util
import json
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

_path = Path(__file__).resolve().parents[1] / "release" / "wait_for_artifact.py"
_spec = importlib.util.spec_from_file_location("wait_for_artifact", _path)
waiter = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(waiter)

DIGEST = "sha256:" + "ab" * 32
GOOD = {"id": 7, "name": "gaze-x86_64-linux-gnu", "expired": False, "digest": DIGEST,
        "workflow_run": {"id": 42}}


class Server:
    """Answers each GET with the next (status, body) in `replies`; the last repeats."""

    def __init__(self, replies, trickle=0.0):
        self.replies, self.calls = list(replies), 0
        server = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                status, body = server.replies[min(server.calls, len(server.replies) - 1)]
                server.calls += 1
                raw = body if isinstance(body, bytes) else json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                if not trickle:
                    self.wfile.write(raw)
                    return
                # A valid body sent slowly: every read succeeds within the socket timeout.
                for byte in raw:
                    try:
                        self.wfile.write(bytes([byte]))
                        self.wfile.flush()
                    except OSError:
                        return
                    time.sleep(trickle)

            def log_message(self, *_):
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        # A trickling handler may outlive the client; do not join it on close.
        self.http.daemon_threads, self.http.block_on_close = True, False
        self.url = f"http://127.0.0.1:{self.http.server_address[1]}"
        threading.Thread(target=self.http.serve_forever, daemon=True).start()

    def close(self):
        self.http.shutdown()
        self.http.server_close()


class Wait(unittest.TestCase):
    def run_wait(self, replies, timeout=5.0, artifact_id="7", trickle=0.0):
        server = Server(replies, trickle)
        waiter.POLL_SECONDS = 0.05
        started = time.monotonic()
        try:
            code = waiter.main(["--api-url", server.url, "--repository", "o/r", "--run-id", "42",
                                "--artifact-id", artifact_id, "--name", GOOD["name"],
                                "--digest", "ab" * 32, "--timeout", str(timeout)])
            self.elapsed = time.monotonic() - started
        finally:
            server.close()
        return code, server.calls

    def test_absent_then_present_succeeds(self):
        code, calls = self.run_wait([(404, {}), (404, {}), (200, GOOD)])
        self.assertEqual((code, calls), (0, 3))

    def test_slow_valid_response_fails_at_the_bound(self):
        code, _ = self.run_wait([(200, GOOD)], timeout=0.5, trickle=0.05)
        self.assertEqual(code, 1)
        self.assertLess(self.elapsed, 1.0)

    def test_valid_response_after_the_deadline_is_rejected(self):
        ticks = iter([0.0, 0.0, 61.0])
        original = waiter.fetch
        waiter.fetch = lambda url, timeout: dict(GOOD)
        try:
            with self.assertRaisesRegex(waiter.Fatal, "within 60"):
                waiter.wait(url="u", artifact_id=7, run_id=42, name=GOOD["name"],
                            digest=DIGEST, timeout=60, clock=lambda: next(ticks),
                            sleep=lambda _: None)
            ticks = iter([0.0, 0.0, 59.0])
            self.assertEqual(waiter.wait(url="u", artifact_id=7, run_id=42, name=GOOD["name"],
                                         digest=DIGEST, timeout=60, clock=lambda: next(ticks),
                                         sleep=lambda _: None), 1)
        finally:
            waiter.fetch = original

    def test_permanently_absent_times_out_within_bound(self):
        started = time.monotonic()
        code, calls = self.run_wait([(404, {})], timeout=0.5)
        self.assertEqual(code, 1)
        self.assertGreater(calls, 1)
        self.assertLess(time.monotonic() - started, 2.0)

    def test_other_id_run_name_or_digest_fails(self):
        for change in ({"id": 8}, {"workflow_run": {"id": 41}}, {"name": "other"},
                       {"digest": "sha256:" + "cd" * 32}, {"expired": True}):
            with self.subTest(change=change):
                self.assertEqual(self.run_wait([(200, {**GOOD, **change})])[0], 1)

    def test_fatal_responses_fail_without_retry(self):
        for reply in ((401, {}), (403, {}), (429, {}), (500, {}), (200, b"not json"),
                      (200, [1, 2])):
            with self.subTest(reply=reply[0]):
                self.assertEqual(self.run_wait([reply]), (1, 1))

    def test_malformed_arguments_fail(self):
        self.assertEqual(self.run_wait([(200, GOOD)], artifact_id="7/../x")[0], 1)


if __name__ == "__main__":
    unittest.main()
