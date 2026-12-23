"""Check clean JSON usability on the pinned generated workflow cases.

    python scripts/verification/check_json_tool_replay.py requests > requests.jsonl
    GAZE_BENCH_POLICY=... clean_for_bench --config policy-file < requests.jsonl > responses.jsonl
    python scripts/verification/check_json_tool_replay.py check responses.jsonl

Offline check of actual producer responses; exits nonzero on any missing or broken case.
`check --exceptions-for 1.0.0` accepts only the reviewed over-masking outcomes below.
This offline workflow check does not certify a producer, release, or absence of exposure.
"""
import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bench"))
import agentic_layers


CASES = {
    "A-cnpj-000-coverage_json": "schema key",
    "A-customer_id-000-structured_openai_tool_call": "OpenAI selector",
    "A-customer_id-004-structured_api_body": "quantity",
    "D-boundary-customer_id-000-serialized_depth1_unicode_escape": "nested arguments",
    "D-customer_id-000-recordids_public_json_grouped": "public arguments",
    "D-customer_id-000-recordids_syntax_json_null": "null literal",
    "D-customer_id-004-recordids_public_json_numeric": "public arguments",
    "D-prose-id-en-de_uncued_employee_id_compact_selector_name-0": "tool selector",
    "D-prose-id-en-de_uncued_employee_id_hyphen_selector_name-1": "tool selector",
    "D-record_id-007-recordids_syntax_json_null": "turn number",
    "A-record_id-001-structured_numeric_label": "private number",
}

# Exact raw byte intervals and deterministic fixture-session tokens from the baseline replay.
# A manifest match alone is insufficient: undoing just this substitution must repair the workflow.
EXCEPTIONS_1_0_0 = {
    "A-cnpj-000-coverage_json": (15, 52, "organization", "<648906ab:Organization_1>"),
    "A-customer_id-000-structured_openai_tool_call": (87, 100, "custom:username", "<4f3c5512:Custom:username_1>"),
    "A-customer_id-004-structured_api_body": (167, 172, "custom:postal_code", "<7870652a:Custom:postal_code_1>"),
    "D-boundary-customer_id-000-serialized_depth1_unicode_escape": (54, 62, "custom:license_plate", "<48e43230:Custom:license_plate_1>"),
    "D-customer_id-000-recordids_public_json_grouped": (54, 59, "custom:postal_code", "<3e779d9d:Custom:postal_code_1>"),
    "D-customer_id-004-recordids_public_json_numeric": (50, 56, "custom:building_number", "<83245ee8:Custom:building_number_1>"),
    "D-prose-id-en-de_uncued_employee_id_compact_selector_name-0": (27, 35, "custom:license_plate", "<d5ba4e9f:Custom:license_plate_1>"),
    "D-prose-id-en-de_uncued_employee_id_hyphen_selector_name-1": (33, 38, "custom:postal_code", "<773f23d7:Custom:postal_code_1>"),
    "D-record_id-007-recordids_syntax_json_null": (63, 64, "custom:building_number", "<63f89537:Custom:building_number_1>"),
}


def outcome(kind, raw, response):
    if kind == "private number":
        return (response.get("pipeline_error_code") == "untransformable_json_number_no_text_only_path"
                and response.get("evidence_complete") is True
                and response.get("refusal_evidence") == [{"raw_start": 12, "raw_end": 18,
                    "outcome": "confirmed_untransformable", "reason": "json_number_no_text_only_path"}]
                and "clean_text" not in response)
    if response["restore"]["exact"] is not True:
        return False
    clean = json.loads(response["clean_text"])
    match kind:
        case "schema key":
            return clean["customer"].keys() == raw["customer"].keys()
        case "OpenAI selector":
            function = clean["tool_calls"][0]["function"]
            original = raw["tool_calls"][0]["function"]
            args = json.loads(function["arguments"])
            expected = json.loads(original["arguments"])
            return (function["name"] == original["name"] and isinstance(args, dict)
                    and args.keys() == expected.keys() and isinstance(args["customerId"], str)
                    and type(args["days"]) is int and args["days"] == expected["days"])
        case "quantity":
            return type(clean["items"][0]["qty"]) is int and clean["items"][0]["qty"] == raw["items"][0]["qty"]
        case "nested arguments":
            return json.loads(clean["payload"])["arguments"] == json.loads(raw["payload"])["arguments"]
        case "public arguments" | "tool selector" | "null literal" | "turn number":
            # These generated tool calls contain only public data. Compare types as well as values.
            return json.dumps(clean, sort_keys=True) == json.dumps(raw, sort_keys=True)
    raise ValueError(kind)


def verdict(uid, text, response, version):
    suffix = uid.removeprefix("agentic-test-")
    kind = CASES[suffix]
    exception = EXCEPTIONS_1_0_0.get(suffix) if version == "1.0.0" else None
    raw = json.loads(text)
    try:
        if outcome(kind, raw, response):
            return "STALE" if exception else "PASS"
    except (KeyError, TypeError, IndexError, ValueError):
        pass
    if exception:
        start, end, label, token = exception
        try:
            span, = (s for s in response["manifest_spans"] if
                     (s["raw_start"], s["raw_end"], s["class"]) == (start, end, label))
            clean = response["clean_text"].encode()
            left, right = span["clean_start"], span["clean_end"]
            if 0 <= left < right <= len(clean) and clean[left:right] == token.encode():
                repaired = clean[:left] + text.encode()[start:end] + clean[right:]
                if outcome(kind, raw, dict(response, clean_text=repaired.decode())):
                    return "KNOWN"
        except (KeyError, TypeError, IndexError, ValueError):
            pass
    return "FAIL"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("requests")
    check = commands.add_parser("check")
    check.add_argument("responses", type=Path)
    check.add_argument("--exceptions-for", choices=["1.0.0"])
    args = parser.parse_args()
    kinds = {f"agentic-test-{suffix}": kind for suffix, kind in CASES.items()}
    docs = {row.uid: row.to_document() for row in agentic_layers.generate(agentic_layers.PUBLISHED_PARTITION)
            if row.uid in kinds}
    if docs.keys() != kinds.keys():
        parser.error("generated population does not contain every replay case")
    if args.command == "requests":
        for uid, doc in docs.items():
            print(json.dumps({"fixture_id": uid, "text": doc.text, "locale_chain": doc.locale_chain}))
        return 0
    rows = list(map(json.loads, args.responses.read_text().splitlines()))
    if len(rows) != len(docs) or {row["fixture_id"] for row in rows} != docs.keys():
        parser.error("expected one response for each replay case")
    failures = 0
    for row in rows:
        uid = row["fixture_id"]
        status = verdict(uid, docs[uid].text, row, args.exceptions_for)
        print(f"{status} {uid}: {kinds[uid]}")
        failures += status not in ("PASS", "KNOWN")
    return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())
