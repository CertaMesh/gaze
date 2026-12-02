#!/usr/bin/env python3
"""Frozen F1 supported-workflow suite: integrity and known-failure ledger.

The 1.0 readiness floor (F1) is zero leaks on a fixed suite of supported
workflows. Each cell in fixtures/v1/ names a surface (CLI, daemon, proxy,
MCP), a carrier, a language and the expected outcome: protected with exact
owner restore, or a typed refusal with nothing sent upstream.

The fixtures are frozen. manifest-v1.json pins every file's SHA-256, and the
spec ID is the digest of that list, so any edit, addition or removal changes
the ID and fails `verify`. A changed suite is a new version (fixtures/v2,
manifest-v2.json, a new spec ID); v1 is never edited or tuned against.

known-failures.json is the ledger of cells that fail today. It sits outside
the hash: fixing a product bug removes an entry without changing the spec.
Every entry names a public GitHub issue. Only fail-closed outcomes (a typed
refusal, nothing upstream) may be ledgered on gating runs; a leak may be
ledgered only for a survey run. The 1.0 release gate requires an empty ledger.

Usage: python3 -I scripts/f1/run_f1_suite.py verify [--release-gate]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCHEMA_VERSION = 1
SPEC_PREFIX = "gaze-f1-suite-v1:"
# Pinned on purpose: a fixture edit must fail here, not silently re-pin.
SPEC_ID_V1 = (
    "gaze-f1-suite-v1:1bc4ca6325da5a6336cd6eda9de67281ec8a8afc659a2c076cae6addcf46a8a4"
)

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


def spec_id(cells: list[dict]) -> str:
    return SPEC_PREFIX + digest({"schema_version": SCHEMA_VERSION, "cells": cells})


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


def verify(root: Path, pinned: str = SPEC_ID_V1) -> dict:
    manifest = json.loads((root / "manifest-v1.json").read_text("utf-8"))
    if manifest.get("schema_version") != SCHEMA_VERSION:
        raise SuiteError("manifest schema_version is not 1")
    listed = {entry["path"] for entry in manifest["cells"]}
    present = {f"fixtures/v1/{p.name}" for p in (root / "fixtures/v1").iterdir()}
    if present != listed:
        raise SuiteError(f"fixtures differ from the manifest: unlisted {sorted(present - listed)}, "
                         f"missing {sorted(listed - present)}")
    for entry in manifest["cells"]:
        raw = (root / entry["path"]).read_bytes()
        if hashlib.sha256(raw).hexdigest() != entry["sha256"]:
            raise SuiteError(f"{entry['path']}: SHA-256 differs from the frozen manifest")
        check_cell(json.loads(raw), entry["id"])
    computed = spec_id(manifest["cells"])
    if computed != manifest["spec_id"]:
        raise SuiteError(f"manifest spec_id {manifest['spec_id']} is not its digest {computed}")
    if computed != pinned:
        raise SuiteError(f"spec ID {computed} differs from the pinned {pinned}")
    return manifest


def check_ledger(ledger: list[dict], cell_ids: set[str], *, survey: bool,
                 release_gate: bool) -> None:
    if release_gate and ledger:
        raise SuiteError(f"release gate needs an empty ledger; {len(ledger)} entries remain")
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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("verify", help="check the frozen fixtures and the ledger")
    check.add_argument("--release-gate", action="store_true",
                       help="also require an empty known-failure ledger (the 1.0 floor)")
    args = parser.parse_args(argv)
    try:
        manifest = verify(HERE)
        ledger = json.loads((HERE / "known-failures.json").read_text("utf-8"))
        check_ledger(ledger, {c["id"] for c in manifest["cells"]}, survey=False,
                     release_gate=args.release_gate)
    except (SuiteError, OSError, ValueError, KeyError) as error:
        print(f"f1-suite: {error}", file=sys.stderr)
        return 1
    print(f"f1-suite: {manifest['spec_id']} ({len(manifest['cells'])} cells, "
          f"{len(ledger)} known failures)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
