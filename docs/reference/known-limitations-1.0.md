# 1.0 known limitations

## JSON and tool calls supplied as text can be over-masked

When the setup profile cleans a complete JSON document as text, it can tokenize
public data as if it were private. The nine synthetic cases below restored exactly
in the baseline replay, but their **clean** output was not usable as intended.
They returned output, not a typed refusal. Do not dispatch that output without
checking that it parses, names a registered tool, and preserves the arguments
your application requires. This replay did not send requests to a provider.

| Affected clean output | Replay case (omit common prefix `agentic-test-`) |
| --- | --- |
| Required object key renamed | `A-cnpj-000-coverage_json` |
| Integer quantity replaced by an unquoted token; invalid JSON | `A-customer_id-004-structured_api_body` |
| Integer turn number replaced by an unquoted token; invalid JSON | `D-record_id-007-recordids_syntax_json_null` |
| OpenAI function name changed | `A-customer_id-000-structured_openai_tool_call` |
| Tool name changed | `D-prose-id-en-de_uncued_employee_id_compact_selector_name-0` |
| Tool name changed | `D-prose-id-en-de_uncued_employee_id_hyphen_selector_name-1` |
| Reference changed inside serialized arguments | `D-boundary-customer_id-000-serialized_depth1_unicode_escape` |
| Public order reference changed | `D-customer_id-000-recordids_public_json_grouped` |
| Public build reference changed | `D-customer_id-004-recordids_public_json_numeric` |

There is no caller or policy declaration that marks a selector or argument
namespace public on this text path. Caller `fields` provide provenance, not
permission to expose values. A `column` rule applies to structured library
input, not JSON supplied as text. Proxy `restore_tools` authorizes restoration
at a named sink; it does not exempt request bytes from detection. Do not turn
off a class or preserve an entire namespace to work around these cases: the
same shapes can hold private data. See the [policy reference](policy.md).

The [workflow replay](../../scripts/bench/check_json_tool_replay.py) reports
these as failures, not exceptions. The separate [critical-offset regression
gate](../../scripts/bench/json_structure_census.py) compares the same offsets
on the base and candidate: pre-existing failures do not fail that gate **if
they add no new critical bytes**. A regression-gate pass is not a zero-failure
workflow result. This list does not waive exposure, restore, or gain checks.
