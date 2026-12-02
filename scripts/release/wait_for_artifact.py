#!/usr/bin/env python3
"""Wait until a just-uploaded artifact of this run is visible in the REST API.

The release smoke step downloads the artifact its upload step returned, by ID.
Right after finalization that download has failed to find the artifact. This
wait polls the artifact's public metadata, read-only and without credentials,
until it reports this run, name and digest. It is a mitigation, not a cure:
REST visibility does not prove the download action's own inventory is ready,
and a later download failure stays fatal.

Exit 0 when the artifact is visible and matches. Exit 1 on a timeout, a
mismatched run, name or digest, an expired artifact, or any response other
than 200 or 404 (including 401, 403 and 429), or malformed data. One
wall-clock bound (a SIGALRM timer, so Linux and macOS only) covers every
request and read, and a response that arrives after it is rejected.

Usage: python3 -I wait_for_artifact.py --api-url URL --repository OWNER/NAME
         --run-id N --artifact-id N --name NAME --digest sha256:HEX [--timeout 60]
"""

from __future__ import annotations

import argparse
import json
import math
import re
import signal
import sys
import time
import urllib.error
import urllib.request

POLL_SECONDS = 2.0
REQUEST_SECONDS = 10.0


class Fatal(Exception):
    pass


def fetch(url: str, timeout: float) -> dict | None:
    """The artifact's metadata, or None while it is not visible yet (404)."""
    request = urllib.request.Request(url, headers={
        "Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "gaze-release-wait"})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            if response.status != 200:
                raise Fatal(f"unexpected HTTP {response.status}")
            raw = response.read()
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise Fatal(f"HTTP {error.code}") from None
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        raise Fatal(f"request failed: {type(error).__name__}") from None
    try:
        data = json.loads(raw)
    except ValueError:
        raise Fatal("malformed JSON") from None
    if not isinstance(data, dict):
        raise Fatal("malformed metadata")
    return data


def check(data: dict, *, artifact_id: int, run_id: int, name: str, digest: str) -> None:
    run = data.get("workflow_run")
    if data.get("id") != artifact_id:
        raise Fatal("metadata names another artifact ID")
    if not isinstance(run, dict) or run.get("id") != run_id:
        raise Fatal("artifact belongs to another run")
    if data.get("name") != name:
        raise Fatal("artifact has another name")
    if data.get("expired") is not False:
        raise Fatal("artifact is expired or its state is unknown")
    if data.get("digest") != digest:
        raise Fatal("artifact digest differs from the upload")


def wait(*, url: str, artifact_id: int, run_id: int, name: str, digest: str,
         timeout: float, clock=time.monotonic, sleep=time.sleep) -> int:
    deadline = clock() + timeout
    attempts = 0
    while True:
        remaining = deadline - clock()
        if remaining <= 0:
            raise Fatal(f"artifact not visible after {timeout:g} s ({attempts} requests)")
        attempts += 1
        data = fetch(url, min(REQUEST_SECONDS, remaining))
        if clock() > deadline:
            # A response that arrives after the bound is not accepted, even a valid one.
            raise Fatal(f"artifact not visible within {timeout:g} s ({attempts} requests)")
        if data is not None:
            check(data, artifact_id=artifact_id, run_id=run_id, name=name, digest=digest)
            return attempts
        remaining = deadline - clock()
        if remaining > 0:
            sleep(min(POLL_SECONDS, remaining))


def bounded(timeout: float, operation):
    """Run `operation` under a real-time alarm, so no blocking read can outlast the
    bound. A socket timeout limits each read, not a whole slowly-sent response."""
    if not math.isfinite(timeout) or timeout <= 0:
        raise Fatal("timeout must be a positive number of seconds")

    def expire(_signum, _frame):
        raise Fatal(f"wall-clock bound of {timeout:g} s exceeded")

    previous = signal.signal(signal.SIGALRM, expire)
    signal.setitimer(signal.ITIMER_REAL, timeout)
    try:
        return operation()
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    parser.add_argument("--api-url", required=True)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--artifact-id", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--timeout", type=float, default=60.0)
    args = parser.parse_args(argv)
    try:
        if not re.fullmatch(r"[1-9][0-9]*", args.artifact_id) or \
                not re.fullmatch(r"[1-9][0-9]*", args.run_id):
            raise Fatal("artifact and run IDs must be positive integers")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.repository):
            raise Fatal("repository must be OWNER/NAME")
        digest = args.digest if args.digest.startswith("sha256:") else f"sha256:{args.digest}"
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise Fatal("digest must be a SHA-256")
        url = (f"{args.api_url.rstrip('/')}/repos/{args.repository}"
               f"/actions/artifacts/{args.artifact_id}")
        attempts = bounded(args.timeout, lambda: wait(
            url=url, artifact_id=int(args.artifact_id), run_id=int(args.run_id),
            name=args.name, digest=digest, timeout=args.timeout))
    except Fatal as error:
        print(f"wait-for-artifact: {error}", file=sys.stderr)
        return 1
    print(f"wait-for-artifact: artifact {args.artifact_id} visible after {attempts} request(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
