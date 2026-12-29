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

## Values that only a field name identifies

Some rules need a label beside a value. `gaze clean`, the proxy and MCP [read a
string value with its field
name](../explanation/detection/outcomes.md#string-values-and-their-field-names).
In these positions they do not, so a value that only its label identifies can
reach the model. A value that a rule detects without a label is still protected
when it is written without JSON escapes.

- The label is not the nearest key, and the nearest key is not one of the
  listed qualifiers.
- The label belongs to a table header or a separate name field, not to the value.
- The value is itself an object key.
- The text holding the document is not one strict JSON document, such as a log
  line with JSON in it, JSON Lines, `data:` lines of an event stream, or an object
  that repeats a key. Escapes stay undecoded there.
- The value shares its string with a token issued earlier in the session.
- The value stands inside longer text, split by an escaped invisible character,
  and is not an email address, an access token or a checksummed number.
- The value is a schema `minimum`, `maximum`, `default` or `example`.

A password hash or GitHub token that directly follows a backslash, as in a Windows
path, is not recognized either, in plain text or in a decoded value.

Numbers are read with their field name too. `gaze clean` reads only plain digits;
the proxy also reads integers written with a sign, a zero fraction or an exponent.
MCP refuses numbers a tool does not
declare and does not inspect the ones it does, so a tool must not declare a field
that can hold personal data.

## Scoped workflow exception for 1.0.0

The key in the first case belongs to a caller's `customer` object, not to a
provider envelope. The three tool names are caller-chosen string **values**:
one OpenAI `function.name` and two Anthropic-style `tool_use.name` values.
Recognizing those positions does not authenticate the name or rule out a
private identifier. No structural exemption applies during detection.

By default the [workflow replay](../../scripts/verification/check_json_tool_replay.py)
fails all broken cases. Only `check RESPONSES --exceptions-for 1.0.0` can
report the nine listed cases as `KNOWN`. Each must have the reviewed raw byte
range, manifest class, and exact replacement token. Replacing only that token
with its source bytes in a diagnostic copy must satisfy the workflow check;
the actual output still has to restore exactly. A fixed cell is `STALE` and
fails until its exception is removed. A missing cell, changed failure, broken
`null` literal, or failed sensitive-number refusal control still fails. This
checks replay evidence, not the running binary's release identity.

The separate [critical-offset regression
gate](../../scripts/bench/json_structure_census.py) compares the same offsets
on the base and candidate: pre-existing failures do not fail that gate **if
they add no new critical bytes**. A regression-gate pass is not a zero-failure
workflow result. This list does not waive exposure, restore, or gain checks.
