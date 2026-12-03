import json

import pytest

from check_json_tool_replay import outcome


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
