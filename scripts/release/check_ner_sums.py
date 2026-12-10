#!/usr/bin/env python3
"""Check a generated `SHA256SUMS.ner` against the NER pin compiled into Gaze.

The release workflow downloads the Davlan NER files from Hugging Face and hashes
them into the `SHA256SUMS.ner` release asset. This check fails the release unless
that file is byte-identical to `DAVLAN_NER_SHA256SUMS` in
`crates/gaze-recognizers/src/ner/pinned.rs`, the text `gaze setup` verifies.

It also checks that the pinned text hashes to `DAVLAN_NER_BUNDLE_SHA256`, and
that `scripts/fetch/fetch-ner-model.sh`, which the workflow reads the repository
and revision from, names the same repository and revision as `pinned.rs`.

Usage: check_ner_sums.py SUMS_FILE [--pinned PATH] [--fetch-script PATH]
Exit 0 on a match, 1 on any mismatch, 2 when an input cannot be read.
"""

import argparse
import hashlib
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PINNED = ROOT / "crates/gaze-recognizers/src/ner/pinned.rs"
FETCH_SCRIPT = ROOT / "scripts/fetch/fetch-ner-model.sh"


class PinError(Exception):
    """An input could not be read or parsed."""


def _const_str(source, name):
    match = re.search(rf'pub const {name}: &str =\s*"([^"]*)";', source)
    if not match:
        raise PinError(f"{name} not found")
    return match.group(1)


def pinned_sums(source):
    """Return the text of `DAVLAN_NER_SHA256SUMS` from the `concat!` in pinned.rs."""
    match = re.search(
        r"pub const DAVLAN_NER_SHA256SUMS: &str = concat!\((.*?)\);", source, re.S
    )
    if not match:
        raise PinError("DAVLAN_NER_SHA256SUMS not found")
    parts = re.findall(r'"((?:[^"\\]|\\.)*)"', match.group(1))
    if not parts:
        raise PinError("DAVLAN_NER_SHA256SUMS is empty")
    text = ""
    for part in parts:
        if re.search(r"\\(?!n)", part):
            raise PinError("unexpected escape in DAVLAN_NER_SHA256SUMS")
        text += part.replace("\\n", "\n")
    return text


def _shell_var(source, name):
    match = re.search(rf'^{name}="([^"]*)"$', source, re.M)
    if not match:
        raise PinError(f"{name} not found in fetch script")
    return match.group(1)


def problems(sums, pinned_source, fetch_source):
    """Return every mismatch as a list of messages; empty means the asset matches."""
    expected = pinned_sums(pinned_source)
    found = []
    bundle = _const_str(pinned_source, "DAVLAN_NER_BUNDLE_SHA256")
    actual_bundle = hashlib.sha256(expected.encode()).hexdigest()
    if actual_bundle != bundle:
        found.append(
            f"pinned.rs is inconsistent: DAVLAN_NER_SHA256SUMS hashes to {actual_bundle}, "
            f"DAVLAN_NER_BUNDLE_SHA256 is {bundle}"
        )
    for shell_name, const_name in (
        ("HF_REPO", "DAVLAN_NER_HF_REPO"),
        ("HF_COMMIT_SHA", "DAVLAN_NER_HF_COMMIT"),
    ):
        shell_value = _shell_var(fetch_source, shell_name)
        const_value = _const_str(pinned_source, const_name)
        if shell_value != const_value:
            found.append(
                f"fetch-ner-model.sh {shell_name}={shell_value} differs from "
                f"pinned.rs {const_name}={const_value}"
            )
    if sums != expected.encode():
        expected_lines = expected.splitlines()
        actual_lines = sums.decode("utf-8", "replace").splitlines()
        found.append("SHA256SUMS.ner differs from DAVLAN_NER_SHA256SUMS")
        for line in actual_lines:
            if line not in expected_lines:
                found.append(f"  unexpected: {line}")
        for line in expected_lines:
            if line not in actual_lines:
                found.append(f"  missing:    {line}")
        if not sums.endswith(b"\n") or sums.count(b"\n") != expected.count("\n"):
            found.append("  line endings or line count differ")
    return found


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("sums_file", type=Path)
    parser.add_argument("--pinned", type=Path, default=PINNED)
    parser.add_argument("--fetch-script", type=Path, default=FETCH_SCRIPT)
    args = parser.parse_args(argv)
    try:
        sums = args.sums_file.read_bytes()
        found = problems(
            sums,
            args.pinned.read_text(encoding="utf-8"),
            args.fetch_script.read_text(encoding="utf-8"),
        )
    except (OSError, UnicodeDecodeError, PinError) as err:
        print(f"check_ner_sums: {err}", file=sys.stderr)
        return 2
    if found:
        print("check_ner_sums: mismatch", file=sys.stderr)
        for line in found:
            print(line, file=sys.stderr)
        return 1
    print(f"check_ner_sums: {args.sums_file} matches the compiled Davlan NER pin")
    return 0


if __name__ == "__main__":
    sys.exit(main())
