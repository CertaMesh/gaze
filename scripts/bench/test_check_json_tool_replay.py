import json
import subprocess
import sys
from collections import Counter
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))
from check_json_tool_replay import outcome, verdict


def tool_call(arguments):
    return {"tool_calls": [{"function": {"name": "lookup", "arguments": json.dumps(arguments)}}]}


@pytest.mark.parametrize(("arguments", "expected"), [
    ({}, False),
    ({"customerId": "token", "days": True}, False),
    ({"customerId": "token", "days": 2}, False),
    ({"customerId": "token", "days": 1}, True),
])
def test_openai_call_preserves_public_arguments_while_private_value_can_change(arguments, expected):
    raw = tool_call({"customerId": "synthetic-id", "days": 1})
    response = {"restore": {"exact": True}, "clean_text": json.dumps(tool_call(arguments))}
    assert outcome("OpenAI selector", raw, response) is expected


def test_exact_versioned_overmask_is_known_only_while_it_is_the_workflow_failure():
    uid = "agentic-test-D-prose-id-en-de_uncued_employee_id_compact_selector_name-0"
    raw = '{"type":"tool_use","name":"STAFF883","input":{"verbose":false}}'
    token = "<d5ba4e9f:Custom:license_plate_1>"
    clean = raw.replace("STAFF883", token)
    row = {"clean_text": clean, "restore": {"exact": True}, "manifest_spans": [
        {"raw_start": 27, "raw_end": 35, "clean_start": 27, "clean_end": 27 + len(token),
         "class": "custom:license_plate"}]}
    assert verdict(uid, raw, row, "1.0.0") == "KNOWN"
    assert verdict(uid, raw, row, None) == "FAIL"
    assert verdict(uid, raw, dict(row, clean_text=clean.replace("false", "true")), "1.0.0") == "FAIL"
    assert verdict(uid, raw, dict(row, restore={"exact": False}), "1.0.0") == "FAIL"
    assert verdict(uid, raw, dict(row, clean_text=raw), "1.0.0") == "STALE"


@pytest.mark.parametrize(("flags", "code", "counts"), [
    ([], 1, {"PASS": 2, "FAIL": 9}),
    (["--exceptions-for", "1.0.0"], 0, {"PASS": 2, "KNOWN": 9}),
], ids=["strict-2-pass-9-fail", "1.0.0-2-pass-9-known"])
def test_saved_producer_responses(flags, code, counts):
    verification = Path(__file__).resolve().parents[1] / "verification"
    result = subprocess.run([sys.executable, verification / "check_json_tool_replay.py", "check",
                             verification / "fixtures/json-tool-replay.jsonl", *flags],
                            text=True, capture_output=True)
    assert result.returncode == code, result.stderr
    assert Counter(line.split()[0] for line in result.stdout.splitlines()) == counts
