"""Check clean JSON usability on the pinned generated workflow cases.

    python scripts/bench/check_json_tool_replay.py requests > requests.jsonl
    GAZE_BENCH_POLICY=... clean_for_bench --config policy-file < requests.jsonl > responses.jsonl
    python scripts/bench/check_json_tool_replay.py check responses.jsonl

Offline check of actual producer responses; exits nonzero on any missing or broken case.
"""
import argparse
import json
from pathlib import Path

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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("requests")
    commands.add_parser("check").add_argument("responses", type=Path)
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
        try:
            passed = outcome(kinds[uid], json.loads(docs[uid].text), row)
        except (KeyError, TypeError, IndexError, ValueError):
            passed = False
        print(f"{'PASS' if passed else 'FAIL'} {uid}: {kinds[uid]}")
        failures += not passed
    return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())
