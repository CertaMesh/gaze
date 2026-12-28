#!/usr/bin/env python3
"""DELIBERATE BUGS. NEVER MERGE THIS BRANCH.

Fixed hand-mutation set for the slow-test rewrite experiment (#1047). The bug strings are
copied from scripts/ci/invisible_separator_mutation_probe.py at a49fd45, chosen before the new
tests existed.

  hand_mutants.py list               print every mutant name, one per line
  hand_mutants.py check              every mutation site occurs exactly once
  hand_mutants.py apply <name>       write that one bug into the working tree
"""
import json, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

NORMALIZE = "crates/gaze-types/src/normalize.rs"
REGEX = "crates/gaze-recognizers/src/regex.rs"
SOURCE_REGEX = "crates/gaze-recognizers/src/source_regex.rs"
VETO = "crates/gaze/src/validator_veto.rs"
PAYMENT = "crates/gaze-types/src/payment_card.rs"

CODEPOINTS = (0xAD, 0x34F, 0x61C, 0x115F, 0x17B4, 0x180E, 0x200B, 0x200C,
              0x200D, 0x202A, 0x2060, 0x3164, 0xFE0F, 0xFEFF, 0xFFA0,
              0xFFF0, 0x1BCA0, 0x1D173, 0xE0067)

MUTANTS = []
_head = "fn is_default_ignorable(ch: char) -> bool {"
for cp in CODEPOINTS:
    MUTANTS.append((f"mapping_{cp:x}", NORMALIZE, _head,
                    _head + f"\n    if ch == '\\u{{{cp:x}}}' {{ return false; }}"))
MUTANTS += [
    ("source_boundaries", REGEX,
     "let additional = self.scanned_spans_in_view(input, source_spans, Some(regex));",
     "let additional = self.scanned_spans_in_view(input, source_spans, None);"),
    ("inner_gap_skip", SOURCE_REGEX, r'r"(?:{}(?u:\u{{2060}})*)"', r'r"{}"'),
    ("card_window_source_gaps", PAYMENT, "if source_gap {", "if false && source_gap {"),
    ("luhn_enclosing_union", VETO, "cards.contains(&candidate.span)", "!cards.is_empty()"),
    ("luhn_union_preference", REGEX, "|| preserves_card_union\n", "|| false && preserves_card_union\n"),
    ("recorded_card_layout", REGEX, "|| preserves_recorded_card_layout",
     "|| false && preserves_recorded_card_layout"),
    ("hard_boundary_preference", REGEX, "let valid = !scan.rejected", "let valid = false && !scan.rejected"),
]



def main():
    command = sys.argv[1]
    if command == "list":
        print(json.dumps([name for name, *_ in MUTANTS]))
        return
    if command == "check":
        bad = [name for name, path, before, _ in MUTANTS if (ROOT / path).read_text().count(before) != 1]
        print(f"{len(MUTANTS)} mutants, bad sites: {bad}")
        sys.exit(1 if bad else 0)
    if command == "apply":
        name = sys.argv[2]
        (_, path, before, after), = [m for m in MUTANTS if m[0] == name]
        file = ROOT / path
        source = file.read_text()
        assert source.count(before) == 1, name
        file.write_text(source.replace(before, after, 1))
        print(f"applied {name} to {path}")
        return
    sys.exit(f"unknown command {command}")


if __name__ == "__main__":
    main()
