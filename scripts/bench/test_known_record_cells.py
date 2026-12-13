#!/usr/bin/env python3
"""Model-free tests for the known-record match-kind cells."""

import dataclasses
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import agentic_layers as agentic
import known_record_cells as cells


REPO_ROOT = Path(__file__).resolve().parents[2]

# A generator change must bump GENERATOR_VERSION and this hash together.
PINNED_CORPUS_SHA256 = "b6876e99a34c116fe49f81fa460462902d15ca808a49819bc9263bda173b3dc2"
PAIRS = 138


def recorder_kind(text: str, raw: str) -> str:
    """#718's round-3 recorder rule (known_record_attribution.match_group_and_kind):
    unfolded text against the raw record value."""
    canonical = " ".join(raw.split())
    collapsed = " ".join(text.split())
    if text == raw:
        return "exact"
    if collapsed == canonical:
        return "whitespace_flexible"
    if text.casefold() == canonical.casefold():
        return "case_folded"
    return "whitespace_case_folded"


def is_drama_number(value: str) -> bool:
    """BNetzA Mitteilung 148/2021: +49 171 39200 00 to 99."""
    digits = "".join(ch for ch in value if ch.isdigit())
    return len(digits) == 12 and digits.startswith("4917139200")


def target_text(cell: cells.Cell, target: cells.Target) -> str:
    return cell.text.encode("utf-8")[target.start : target.end].decode("utf-8")


def pair_of(pairs, variant: str, index: int = 0) -> cells.Pair:
    return [p for p in pairs if p.positive.variant == variant][index]


class KnownRecordCellTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.pairs = cells.generate()
        cls.all_cells = cells.cells(cls.pairs)

    def test_every_bucket_variant_and_surface_has_a_pair(self) -> None:
        present = {(p.positive.bucket, p.positive.variant, p.positive.surface) for p in self.pairs}
        expected = {
            (bucket, variant, surface)
            for bucket, variants in cells.VARIANTS.items()
            for variant in variants
            for surface in cells.surfaces_for(variant)
        }
        self.assertEqual(present, expected)
        self.assertEqual(len(self.pairs), PAIRS)
        self.assertEqual({b for b, _, _ in present}, set(cells.MatchKind) | set(cells.ControlKind))
        for pair in self.pairs:
            self.assertIs(pair.positive.role, cells.Role.POSITIVE)
            self.assertIs(pair.counterweight.role, cells.Role.COUNTERWEIGHT)

    def test_term_normalization_controls_have_precision_twins(self) -> None:
        pairs = [p for p in self.pairs if p.positive.variant.startswith("term_")]
        self.assertEqual(len(pairs), 32)
        for pair in pairs:
            positive, twin = pair.positive, pair.counterweight
            self.assertEqual(positive.measured_kind(), "exact")
            self.assertEqual(positive.record, twin.record)
            self.assertEqual(positive.targets[0].attribution, ("custom:passport", "exact"))
            self.assertTrue(positive.targets[0].expect_match)
            self.assertFalse(twin.targets[0].expect_match)
            self.assertEqual(cells.model_matches(twin.text, twin.record), [])
            self.assertFalse(twin.gold)
            raw = positive.record[0].raw
            self.assertNotEqual(raw, cells.gaze_fold(raw))
            self.assertIn(cells.gaze_fold(raw), cells.gaze_fold(positive.text))
            if positive.variant.endswith("_source"):
                target = positive.targets[0]
                self.assertEqual(target_text(positive, target), raw)
                self.assertEqual(positive.gold[0].value, raw)

    def test_preexisting_v5_pairs_keep_identical_bytes_kinds_and_buckets(self) -> None:
        import hashlib
        # v7 rebuilt the unlisted-name pairs and added the word-name control;
        # v8 added the field-name control; every other v5 pair keeps its bytes.
        legacy = [
            p for p in self.pairs
            if not p.positive.variant.startswith("term_")
            and p.positive.bucket is not cells.ControlKind.CASE_VARIED_WORD_NAME
            and p.positive.variant not in {"unlisted_alone", "word_name_alone", "unlisted_field"}
        ]
        self.assertEqual(len(legacy), 80)
        self.assertEqual(
            hashlib.sha256(cells.corpus_bytes(legacy)).hexdigest(),
            "ca48f27477840342ab189b2e6461e2ebb8f420802d8150ab7a9c52f85ea8290a",
        )
        for pair in legacy:
            positive = pair.positive
            self.assertEqual(positive.measured_kind(), positive.targets[0].attribution[1])
            expected = positive.probe_kind.value if positive.probe_kind else cells.CONTROL_MEASURED_KIND[positive.control_kind]
            self.assertEqual(positive.measured_kind(), expected)

    def test_v7_pairs_keep_identical_bytes(self) -> None:
        import hashlib
        v7 = [p for p in self.pairs[:122] if p.positive.variant != "unlisted_field"]
        self.assertEqual(len(v7), 120)
        self.assertEqual(
            hashlib.sha256(cells.corpus_bytes(v7)).hexdigest(),
            "9b2534a956edccb5d761db52d5eb6324c33b466576a436131eac27db3b4ab2d0",
        )

    def test_generation_is_deterministic_and_pinned(self) -> None:
        import hashlib
        self.assertEqual(hashlib.sha256(cells.corpus_bytes(self.pairs[:122])).hexdigest(),
                         "61a56f5ea2c7cf920500aa587c84adb2cb1c4029c6ca7bcc90d7f167f4c78dc1")
        again = cells.generate()
        self.assertEqual(cells.corpus_bytes(again), cells.corpus_bytes(self.pairs))
        manifest = cells.manifest(self.pairs)
        self.assertEqual(manifest["corpus_sha256"], PINNED_CORPUS_SHA256)
        self.assertEqual(manifest["generator_version"], cells.GENERATOR_VERSION)

    def test_gold_is_byte_exact_and_bounds_every_positive_target(self) -> None:
        for cell in self.all_cells:
            encoded = cell.text.encode("utf-8")
            for gold in cell.gold:
                self.assertEqual(encoded[gold.start : gold.end].decode("utf-8"), gold.value, cell.uid)
            if cell.role is cells.Role.POSITIVE:
                for target in cell.targets:
                    self.assertIn(target.start, {g.start for g in cell.gold}, cell.uid)
                    self.assertIn(target.end, {g.end for g in cell.gold}, cell.uid)

    def test_counterweights_carry_no_gold_and_count_as_decoys(self) -> None:
        for pair in self.pairs:
            document = pair.counterweight.to_document()
            self.assertEqual(document.spans, ())
            self.assertEqual(document.source_dataset, cells.SOURCE_COUNTERWEIGHT)
            self.assertIsNotNone(document.negative_category)
            self.assertTrue(pair.positive.to_document().spans)

    def test_gold_labels_are_scored_under_both_contracts(self) -> None:
        for contract in ("v1", "v2"):
            documents, contexts = cells.documents(REPO_ROOT, contract, self.pairs)
            self.assertEqual(len(documents), 2 * PAIRS)
            self.assertEqual(set(contexts), {d.uid for d in documents})
            for document in documents:
                self.assertEqual(document.excluded_spans, (), document.uid)

    def test_pairs_share_a_derived_descriptor(self) -> None:
        for pair in self.pairs:
            self.assertEqual(pair.positive.descriptor(), pair.counterweight.descriptor(), pair.positive.uid)
            self.assertEqual(pair.positive.record, pair.counterweight.record)

    def test_mapping_swap_fails_generation(self) -> None:
        # Same variant, other surface; same surface, other variant; probe and control.
        swaps = [
            (pair_of(self.pairs, "iban_double_space", 0), pair_of(self.pairs, "iban_double_space", 1)),
            (pair_of(self.pairs, "name_lower_double_space"), pair_of(self.pairs, "name_upper_double_space")),
            (pair_of(self.pairs, "listed_adjacent_peer"), pair_of(self.pairs, "listed_surname_comma")),
            (pair_of(self.pairs, "steuer_id_double_space"), pair_of(self.pairs, "steuer_id_nbsp")),
        ]
        for left, right in swaps:
            swapped = [
                cells.Pair(left.positive, right.counterweight),
                cells.Pair(right.positive, left.counterweight),
            ]
            with self.assertRaisesRegex(cells.CellError, "differ in shape or position"):
                cells.check(swapped)

    def test_every_probe_measures_its_declared_kind(self) -> None:
        measured: dict[object, set[str]] = {}
        for pair in self.pairs:
            positive = pair.positive
            kind = positive.measured_kind()
            if positive.probe_kind is not None:
                self.assertEqual(kind, positive.probe_kind.value, positive.uid)
            else:
                self.assertEqual(kind, cells.CONTROL_MEASURED_KIND[positive.control_kind], positive.uid)
            measured.setdefault(positive.bucket, set()).add(kind)
        for kind in cells.MatchKind:
            self.assertEqual(measured[kind], {kind.value})

    def test_a_probe_that_gaze_folds_to_exact_fails_generation(self) -> None:
        pair = pair_of(self.pairs, "steuer_id_double_space")
        folded = dataclasses.replace(pair.positive, text=pair.positive.text.replace("  ", cells.NBSP))
        self.assertEqual(folded.measured_kind(), "exact")
        with self.assertRaisesRegex(cells.CellError, "measures exact, bucket whitespace_flexible"):
            cells._check_bucket(folded)

    def test_gaze_fold_matches_normalize_rs(self) -> None:
        self.assertEqual(cells.gaze_fold("12 345 678 901"), "12 345 678 901")
        self.assertEqual(cells.gaze_fold("ＡＢ１２"), "AB12")
        self.assertEqual(cells.gaze_fold("a\n\tb"), "a\n\tb")
        self.assertEqual(cells.matcher_kind("12 345", "custom:steuer_id", "12 345"), "exact")
        self.assertEqual(cells.matcher_kind("12  345", "custom:steuer_id", "12 345"), "whitespace_flexible")
        self.assertEqual(cells.matcher_kind("ANNA WEBER", "Name", "Anna Weber"), "case_folded")
        self.assertEqual(cells.matcher_kind("ANNA  WEBER", "Name", "Anna Weber"), "whitespace_case_folded")

    def test_canonical_record_control_shows_the_recorder_divergence(self) -> None:
        pair = pair_of(self.pairs, "name_record_irregular")
        (target,) = pair.positive.primary_targets()
        raw = pair.positive.record[target.slot].raw
        self.assertEqual(pair.positive.measured_kind(), "exact")
        self.assertEqual(recorder_kind(target_text(pair.positive, target), raw), "whitespace_flexible")

    def test_record_model_matches_each_positive_target_through_one_slot(self) -> None:
        for pair in self.pairs:
            positive = pair.positive
            matches = cells.model_matches(positive.text, positive.record)
            for target in positive.targets:
                hits = [m for m in matches if m[1] < target.end and target.start < m[2]]
                if target.expect_match:
                    self.assertEqual(hits, [(target.slot, target.start, target.end)], positive.uid)
                else:
                    self.assertEqual(hits, [], positive.uid)

    def test_only_mutual_word_counterweights_can_match_record_values(self) -> None:
        for pair in self.pairs:
            twin = pair.counterweight
            mutual = twin.bucket is cells.ControlKind.CASE_VARIED_WORD_NAME and twin.record[0].raw == "Will"
            expected = [(t.slot, t.start, t.end) for t in twin.targets] if mutual else []
            self.assertEqual(cells.model_matches(twin.text, twin.record), expected, twin.uid)
            if mutual:
                self.assertEqual([target_text(twin, t).lower() for t in twin.targets], ["will", "park"])
                self.assertEqual(twin.to_document().spans, ())

    def test_word_name_case_matrix_is_independent_on_each_surface(self) -> None:
        for surface in cells.SURFACES:
            cases = [p.positive for p in self.pairs if p.positive.surface == surface
                     and p.positive.bucket is cells.ControlKind.CASE_VARIED_WORD_NAME]
            self.assertEqual(len({c.record for c in cases}), 1)
            self.assertEqual({tuple(g.value != f.raw for g, f in zip(c.gold, c.record, strict=True)) for c in cases},
                             {(False, False), (True, False), (False, True), (True, True)})

    def test_name_controls_follow_the_common_name_dictionaries(self) -> None:
        for name in (*cells.UNLISTED_NAMES, *cells.FIELD_NAMES, *cells.FIELD_NAME_TWINS.values()):
            self.assertNotIn(name.casefold(), cells.COMMON_NAMES)
        for name in (*cells.WORD_NAMES, *cells.LISTED_COMMON_NAMES):
            self.assertIn(name.casefold(), cells.COMMON_NAMES)
        rare = pair_of(self.pairs, "unlisted_alone").positive
        self.assertEqual(len(cells.model_matches(rare.text, rare.record)), 1)
        field = pair_of(self.pairs, "unlisted_field").positive
        self.assertIn(f'contact="{field.record[0].raw}"', field.text.replace('": "', '="'))
        self.assertEqual(len(cells.model_matches(field.text, field.record)), 1)
        word = pair_of(self.pairs, "word_name_alone").positive
        self.assertEqual(cells.model_matches(word.text, word.record), [])

    def test_word_veto_rejects_one_benign_byte_even_when_total_leaks_fall(self) -> None:
        from tempfile import TemporaryDirectory
        with TemporaryDirectory() as tmp:
            base, candidate = (Path(tmp) / side for side in ("base", "candidate"))
            for side in (base, candidate):
                for profile in cells.CAPTURE_PROFILES:
                    directory = side if profile == "default" else side / profile
                    directory.mkdir()
                    for version in (1, 2):
                        per_cell = {p.counterweight.cell: {"documents": 1, "utf8_bytes": {"pii": 0, "false_positive": 0}}
                                    for p in self.pairs}
                        if (side, profile, version) == (candidate, "core", 2):
                            lure = pair_of(self.pairs, "case_both", 1).counterweight
                            per_cell[lure.cell]["utf8_bytes"]["false_positive"] = 1
                        card = {"arm": {"layer": "K", "profile": profile, "generator": cells.manifest(self.pairs)},
                                "scoring": {"scored_label_contract": {"version": version}},
                                "runs": [{"metrics": {"utf8_bytes": {"leaked": 20 if side == base else 0}}, "per_cell": per_cell}]}
                        (directory / f"scorecard-v{version}.json").write_text(json.dumps(card))
            self.assertEqual([(r['profile'], r['contract'], r['bucket']) for r in cells.word_veto(base, candidate) if r['veto']],
                             [("core", 2, "control_case_varied_word_name")])
            del card["runs"][0]["per_cell"][lure.cell]
            (candidate / "core" / "scorecard-v2.json").write_text(json.dumps(card))
            with self.assertRaises(KeyError):
                cells.word_veto(base, candidate)

    def test_corroborated_lure_fails_generation(self) -> None:
        twin = pair_of(self.pairs, "listed_adjacent_peer").counterweight
        surname = twin.record[1].raw
        end = len(twin.text.encode("utf-8")[: twin.targets[0].end].decode("utf-8"))
        corroborated = dataclasses.replace(twin, text=twin.text[:end] + " " + surname + twin.text[end:])
        with self.assertRaisesRegex(cells.CellError, "match is True, expected False"):
            cells._check_cell(corroborated)

    def test_listed_name_needs_corroboration_regardless_of_case(self) -> None:
        record = (cells.RecordField("Name", "Mark"), cells.RecordField("Name", "Okafor"))
        self.assertEqual(cells.model_matches("Mark the date.", record), [])
        self.assertEqual(cells.model_matches("mark Okafor", record), [(0, 0, 4), (1, 5, 11)])
        self.assertEqual(cells.model_matches("Mark Okafor", record), [(0, 0, 4), (1, 5, 11)])
        full = (cells.RecordField("Name", "Mark"), cells.RecordField("Name", "Mark Okafor"))
        self.assertEqual(cells.model_matches("Mark Okafor left. Hi Mark, ok", full), [(0, 21, 25), (1, 0, 11)])
        self.assertEqual(cells.model_matches("Mark Okafor left. So Mark, ok", full), [(1, 0, 11)])

    def test_record_value_floor_refuses_a_short_letter_value(self) -> None:
        self.assertFalse(cells.accepted_record_value("Al"))
        self.assertFalse(cells.accepted_record_value("123"))
        self.assertTrue(cells.accepted_record_value("NL91 ABNA 0417 1643 00"))
        self.assertTrue(cells.accepted_record_value("Ivy"))
        pair = pair_of(self.pairs, "iban_double_space")
        refused = dataclasses.replace(pair.positive, record=(cells.RecordField("custom:iban", "AB"),))
        with self.assertRaisesRegex(cells.CellError, "refuses a record value"):
            cells._check_cell(refused)

    def test_records_are_unique_synthetic_and_valid(self) -> None:
        validators = {"custom:credit_card": agentic.luhn_valid}
        for cell in self.all_cells:
            values = [(f.class_name, " ".join(f.raw.split()).casefold()) for f in cell.record]
            self.assertEqual(len(values), len(set(values)), cell.uid)
            context = json.loads(cell.context_json())
            self.assertEqual(len(context["record"]), len(cell.record))
            for field in cell.record:
                compact = field.raw.replace(" ", "")
                if field.class_name == "custom:phone":
                    self.assertTrue(is_drama_number(field.raw), field.raw)
                if field.class_name == "custom:iban":
                    self.assertTrue(agentic.iban_valid(compact), field.raw)
                if field.class_name in validators:
                    self.assertTrue(validators[field.class_name](compact), field.raw)
                if field.class_name == "custom:national_id":
                    self.assertTrue(agentic.bsn_valid(compact) or agentic.nhs_valid(compact), field.raw)
                if field.class_name == "custom:steuer_id":
                    self.assertEqual(agentic.steuer_id_check_digit(compact[:10]), compact[10], field.raw)

    def test_identifiers_come_from_documented_test_sets(self) -> None:
        seen: dict[str, set[str]] = {}
        for cell in self.all_cells:
            for field in cell.record:
                compact = field.raw.replace(" ", "")
                cls = field.class_name
                if cls == "custom:credit_card":
                    self.assertIn(compact, cells.TEST_CARD_PANS)
                elif cls == "custom:iban":
                    self.assertIn(compact, cells.EXAMPLE_IBANS)
                elif cls == "custom:steuer_id":
                    # Test IdNr: leading 0 never occurs in production, so the
                    # issued-form validator rejects it.
                    self.assertTrue(compact.startswith(cells.STEUER_TEST_PREFIX), field.raw)
                    self.assertFalse(agentic.steuer_id_valid(compact), field.raw)
                    counts = sorted(compact[:10].count(d) for d in set(compact[:10]))
                    self.assertEqual(counts[-1], 2, field.raw)
                elif cls == "custom:national_id" and len(compact) == 9:
                    self.assertIn(compact, cells.TEST_BSNS)
                elif cls == "custom:national_id":
                    self.assertTrue(compact.startswith(cells.NHS_TEST_PREFIX), field.raw)
                elif cls == "custom:phone":
                    self.assertTrue(is_drama_number(field.raw), field.raw)
                seen.setdefault(cls, set()).add(compact)
        for cls in ("custom:credit_card", "custom:iban", "custom:steuer_id", "custom:national_id", "custom:phone"):
            self.assertIn(cls, seen)

    def test_phone_records_and_lures_are_bnetza_drama_numbers(self) -> None:
        phones = [cell for cell in self.all_cells if cell.record[0].class_name == "custom:phone"]
        self.assertEqual(len(phones), 8)
        for cell in phones:
            self.assertTrue(is_drama_number(cell.record[0].raw), cell.uid)
            for target in cell.targets:
                self.assertTrue(is_drama_number(target_text(cell, target)), cell.uid)
        self.assertFalse(is_drama_number("+49 1555 0112233"))
        self.assertFalse(is_drama_number("+49 171 3920100"))

    def test_every_identifier_lure_fails_its_checksum(self) -> None:
        checks = {
            "custom:credit_card": agentic.luhn_valid,
            "custom:iban": agentic.iban_valid,
            "custom:steuer_id": lambda v: agentic.steuer_id_check_digit(v[:10]) == v[10],
            "custom:national_id": lambda v: agentic.bsn_valid(v) if len(v) == 9 else agentic.nhs_valid(v),
        }
        lures = 0
        for pair in self.pairs:
            twin = pair.counterweight
            (field,) = twin.record[:1]
            check = checks.get(field.class_name)
            if check is None:
                continue
            lure = "".join(ch for ch in target_text(twin, twin.targets[0]) if not ch.isspace())
            self.assertTrue(check(field.raw.replace(" ", "")), twin.uid)
            self.assertFalse(check(lure), twin.uid)
            lures += 1
        self.assertGreater(lures, 20)

    def test_nhs_numbers_stay_in_the_reserved_test_range(self) -> None:
        nhs = [cell for cell in self.all_cells if cell.variant.startswith("nhs")]
        self.assertEqual(len(nhs), 8)
        for cell in nhs:
            (field,) = cell.record
            self.assertTrue(field.raw.startswith(cells.NHS_TEST_PREFIX), field.raw)
            self.assertTrue(agentic.nhs_valid(field.raw.replace(" ", "")), field.raw)
            for target in cell.targets:
                digits = "".join(ch for ch in target_text(cell, target) if ch.isdigit())
                self.assertEqual(len(digits), 10, cell.uid)
                self.assertTrue(digits.startswith(cells.NHS_TEST_PREFIX), cell.uid)

    def test_single_line_surfaces_carry_no_line_break(self) -> None:
        for cell in self.all_cells:
            if cell.surface == "tool_json":
                json.loads(cell.text)
            if cell.surface in cells.SINGLE_LINE_SURFACES:
                self.assertNotIn("\n", cell.text)
            self.assertEqual(cells.surface_of(cell.text), cell.surface)


class ProofArmTests(unittest.TestCase):
    def test_arm_contexts_state_defaults_and_add_only_probe_kinds(self) -> None:
        for cell in cells.cells(cells.generate()):
            off = json.loads(cells.arm_context(cell, False))["record_match_kinds"]
            on = json.loads(cells.arm_context(cell, True))["record_match_kinds"]
            self.assertEqual(set(off), set(on))
            for group, kinds in on.items():
                self.assertEqual(off[group], list(cells.DEFAULT_MATCH_KINDS[group]))
                self.assertEqual(len(kinds), len(set(kinds)))
                added = set(kinds) - set(off[group])
                probes = set(cells.PROBE_KINDS_BY_GROUP.get(group, ("whitespace_flexible",)))
                self.assertEqual(added, probes - set(off[group]))
            if any(field.class_name == "Name" and len(field.raw.split()) > 1 for field in cell.record):
                self.assertEqual(set(on["name_multi"]) - set(off["name_multi"]), {"whitespace_flexible"})

    def test_kind_switch_detects_an_ignored_override(self) -> None:
        a = {"x": {"final_protection_trace": [{"raw_start": 0, "raw_end": 4}]}}
        b = {"x": {"final_protection_trace": []}}
        self.assertFalse(cells.kind_switch_effective(a, a))
        self.assertTrue(cells.kind_switch_effective(a, b))


class VariantTallyTests(unittest.TestCase):
    def test_tally_splits_recovered_gold_and_added_false_positives(self) -> None:
        pairs = cells.generate()
        pair = pair_of(pairs, "unlisted_alone")
        tally = cells.VariantTally.create(pairs)
        positive, twin = pair.positive.to_document(), pair.counterweight.to_document()
        empty = {"final_protection_trace": []}

        def protect(cell: cells.Cell) -> dict[str, object]:
            target = cell.targets[0]
            return {"final_protection_trace": [{"raw_start": target.start, "raw_end": target.end, "class": "Name"}]}

        for document in (positive, twin):
            tally.record_baseline(document, empty)
        tally.record_candidate(positive, protect(pair.positive))
        tally.record_candidate(twin, protect(pair.counterweight))
        rows = {row["role"]: row for row in tally.result()["rows"]}
        width = pair.positive.targets[0].end - pair.positive.targets[0].start
        self.assertEqual(rows["positive"]["type"], "control")
        self.assertEqual(rows["positive"]["bucket"], cells.ControlKind.EXACT_UNLISTED_NAME.value)
        self.assertEqual(rows["positive"]["gold_recovered_bytes"], width)
        self.assertEqual(rows["positive"]["false_positive_added_bytes"], 0)
        self.assertEqual(rows["counterweight"]["gold_recovered_bytes"], 0)
        twin_width = pair.counterweight.targets[0].end - pair.counterweight.targets[0].start
        self.assertEqual(rows["counterweight"]["false_positive_added_bytes"], twin_width)
        self.assertEqual(rows["counterweight"]["target_protected_bytes"], twin_width)

    def test_unpaired_baseline_fails_closed(self) -> None:
        pairs = cells.generate()
        tally = cells.VariantTally.create(pairs)
        tally.record_baseline(pairs[0].positive.to_document(), {"final_protection_trace": []})
        with self.assertRaises(cells.CellError):
            tally.result()


if __name__ == "__main__":
    unittest.main()
