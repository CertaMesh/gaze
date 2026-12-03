# F1 supported-workflow suite

The 1.0 readiness floor is zero leaks on a fixed suite of supported
workflows. This page describes that suite: what it covers, how it is frozen
and how known failures are tracked.

The current suite is v2, and the release gate uses it:

| Suite | Specification ID | Ledger |
| --- | --- | --- |
| v2 (current) | `gaze-f1-suite-v2:77e389ba16e619f343b9e5bc550a18a232d3a5a6b5a059ab1f6d8394987fda2f` | [`known-failures-v2.json`](../../scripts/f1/known-failures-v2.json) |
| v1 (frozen) | `gaze-f1-suite-v1:1bc4ca6325da5a6336cd6eda9de67281ec8a8afc659a2c076cae6addcf46a8a4` | [`known-failures.json`](../../scripts/f1/known-failures.json) |

The fixtures live in [`scripts/f1/fixtures/v2/`](../../scripts/f1/fixtures/v2/)
and [`scripts/f1/fixtures/v1/`](../../scripts/f1/fixtures/v1/). Each
`manifest-<suite>.json` pins each file's SHA-256, and the specification ID is
the SHA-256 of that list.
[`run_f1_suite.py verify [--suite v1|v2]`](../../scripts/f1/run_f1_suite.py)
recomputes both and compares the ID with the value pinned in the script. CI runs these checks
in `scripts/ci/test_f1_suite.py`.

## Running the suite

`run_f1_suite.py run --binary <gaze> --receipts <dir>` sends every cell through
a release binary built with `document,mcp,proxy`. It uses a fresh `HOME`:
`gaze setup` writes the policy and fetches the pinned models. Proxy cells go to
a local mock provider that records each request body and answers with the
request's strings, so the owner-side reply must restore to the original
request. The non-required `F1 supported-workflow suite` workflow builds the
binary and runs the suite on a hosted Linux runner whenever `scripts/f1/`
changes. Receipts hold outcomes and counts only, never fixture values. In that
public run, a leak outcome is reported only as `fail`, without its kind or details.

`run` uses v2 unless `--suite v1` is given. A run fails on any outcome the
ledger does not list, and on a ledger entry that no longer occurs. A ledgered
cell is reported as `known`, never as `pass`: a run whose only non-passes are
ledgered cells ends with `known-failures-only`, not `pass`. `--survey` records
outcomes without failing.

## Contract

Each cell names a surface, a carrier, a language (EN or DE), a context and an
expected outcome:

- **Protected, exact restore.** No sensitive value of the cell reaches the
  captured egress: the bytes a recording mock provider receives, the daemon's
  stdout frames, or the CLI's stdout and stderr. Each value is checked in the
  raw bytes and in the JSON-decoded text. On the CLI and daemon, the
  owner-side result restores to the exact original bytes. On the proxy, the
  mock provider echoes the request's strings and the runner compares the
  restored reply with the original request as string leaves in sorted-key
  order, with embedded JSON (such as tool-call arguments) canonicalized. That
  checks exact logical key and value restoration, not byte-identical
  serialization.
- **Protected; no restore on this surface.** The same egress check. `gaze mcp
  serve` denies the operator restore tier, so its cells check only what the
  agent receives.
- **Typed refusal.** The named error, with nothing sent upstream and no
  sensitive value in stdout, stderr or the error body. JSON-key cells accept
  any reason from the closed `Untransformable` set, because no key-specific
  reason exists yet.

Sensitive values are synthetic: `example.invalid` mail, phone numbers from the
NANPA 555-01xx, Ofcom 07700 900xxx and BNetzA drama ranges, and documentation
IBANs. CLI, daemon and proxy cells use the policy `gaze setup` writes. MCP
cells use MCP's declared core-only profile, so they hold only rule-covered
classes.

## Cells

The table lists v2. v2 differs from v1 in one cell: v1 expected
`proxy-openai-email-as-json-key` to be refused, but the proxy protects an
email used as a JSON object key inside OpenAI tool-call arguments, and restores
it. v2 expects that cell to be protected, with the same egress check and exact logical
restore as every protected proxy cell. The Anthropic email-key cell keeps its v1
expectation; #994 refuses it before the key is reached.

| Cell | Carrier | Language | Context | Expected |
| --- | --- | --- | --- | --- |
| `cli-de-owner-record` | text | DE | owner-record | protected, exact restore |
| `cli-de-prose` | text | DE | none | protected, exact restore |
| `cli-en-owner-record` | text | EN | owner-record | protected, exact restore |
| `cli-en-prose` | text | EN | none | protected, exact restore |
| `cli-en-uk-phone-iban` | text | EN | none | protected, exact restore |
| `cli-forged-token-restore` | text | EN | none | typed refusal `UnknownToken` |
| `cli-owner-value-too-short` | text | EN | owner-record | typed refusal `Untransformable` (`caller_value_too_short`) |
| `daemon-cross-session-restore` | jsonl-v1 | EN | session-multi-turn | typed refusal `UnknownToken` |
| `daemon-de-owner-record` | jsonl-v1 | DE | owner-record | protected, exact restore |
| `daemon-de-session` | jsonl-v1 | DE | none | protected, exact restore |
| `daemon-en-session` | jsonl-v1 | EN | none | protected, exact restore |
| `daemon-malformed-frame` | jsonl-v1 | EN | none | typed refusal `JsonMalformed` |
| `daemon-multi-turn-restore` | jsonl-v1 | EN | session-multi-turn | protected, exact restore |
| `mcp-doctor-profile` | mcp-doctor | EN | none | doctor reports the declared profile |
| `mcp-read-text-de` | mcp-stdio | DE | none | protected; no restore on this surface |
| `mcp-read-text-en` | mcp-stdio | EN | none | protected; no restore on this surface |
| `mcp-same-connection-multi-call` | mcp-stdio | EN | session-multi-turn | protected; no restore on this surface |
| `mcp-separate-connections` | mcp-stdio | EN | session-multi-turn | protected; no restore on this surface |
| `proxy-anthropic-email-as-json-key` | anthropic-tool-use | EN | none | typed refusal `Untransformable` |
| `proxy-anthropic-history-multi-turn-en` | anthropic-messages | EN | session-multi-turn | protected, exact restore |
| `proxy-anthropic-name-with-iban-en` | anthropic-messages | EN | none | protected, exact restore |
| `proxy-anthropic-phone-as-json-number` | anthropic-tool-use | DE | none | typed refusal `Untransformable` (`json_number_no_text_only_path`) |
| `proxy-anthropic-text-en` | anthropic-messages | EN | none | protected, exact restore |
| `proxy-anthropic-tool-result-en` | anthropic-tool-result | EN | none | protected, exact restore |
| `proxy-anthropic-tool-use-input-de` | anthropic-tool-use | DE | none | protected, exact restore |
| `proxy-gemini-function-call-args-en` | gemini-function-call | EN | none | protected, exact restore |
| `proxy-gemini-function-response-de` | gemini-function-response | DE | none | protected, exact restore |
| `proxy-gemini-phone-as-json-number` | gemini-function-call | EN | none | typed refusal `Untransformable` (`json_number_no_text_only_path`) |
| `proxy-gemini-text-de` | gemini-generate | DE | none | protected, exact restore |
| `proxy-openai-chat-de` | openai-chat | DE | none | protected, exact restore |
| `proxy-openai-chat-en` | openai-chat | EN | none | protected, exact restore |
| `proxy-openai-email-as-json-key` | openai-tool-call | EN | none | protected, exact restore (v1: typed refusal `Untransformable`) |
| `proxy-openai-session-multi-turn` | openai-chat | EN | session-multi-turn | protected, exact restore |
| `proxy-openai-sse-en` | openai-chat-sse | EN | none | protected, exact restore |
| `proxy-openai-tool-call-args-en` | openai-tool-call | EN | none | protected, exact restore |
| `proxy-openai-tool-result-de` | openai-tool-result | DE | none | protected, exact restore |
| `proxy-start-replay-and-dead-daemon` | openai-chat+anthropic-messages | EN | none | protected, exact restore |

## Freezing and versions

The suite is never edited and never tuned against. A change to any fixture,
or an added or removed cell, is a new version: `fixtures/v3/`,
`manifest-v3.json` and a new specification ID, as v2 was for v1. Results under one
specification are never compared with results under another.

## Known failures

[`known-failures.json`](../../scripts/f1/known-failures.json) lists the cells
that fail today. It is outside the hash, so fixing a product bug removes an
entry without changing the specification. Each entry names a public GitHub
issue. Gating runs accept only fail-closed entries: a typed refusal with
nothing sent upstream. A leak can be recorded only in a survey run. From v2 on,
a refusal entry also records `upstream_dispatches: 0`. The runner counts every
request the mock provider received while a cell ran, on any route, and a
ledgered refusal matches only when that count is 0. Because zero means
something only if the mock is reachable, a run with ledgered cells fails unless
another cell in the same run passed and reached the mock provider.

## Release gate

`run_f1_suite.py verify --release-gate <version>` and
`run_f1_suite.py run ... --release-gate <version>` use the current suite, v2.
A release-gate run covers every cell and is never a survey. The ledger must be
empty, with one reviewed exception.

**Release 1.0.0 exception.** `RELEASE_EXCEPTIONS` in the script lets release
1.0.0 under F1 v2, and no other release or specification, ship with exactly
these four ledger entries, all for
[#994](https://github.com/CertaMesh/gaze/issues/994):

- `proxy-anthropic-email-as-json-key`
- `proxy-anthropic-phone-as-json-number`
- `proxy-anthropic-tool-result-en`
- `proxy-anthropic-tool-use-input-de`

Each must be observed on every gating run as a typed HTTP 502 `InvalidToken`
refusal in the `RequestTransform` phase with zero upstream dispatches. These
cells stay `known` in every report; they are not passes. The gate fails on a
missing or extra entry, another issue, refusal, status or phase, a leak, any
upstream dispatch, any other failing cell, or a changed fixture. The exception
never covers `proxy-gemini-phone-as-json-number` or any other cell.

Certification and rehearsal are separate:

- `run ... --release-gate <version>` certifies a release. It accepts only a
  binary whose `gaze --version` reports exactly that version, so the 1.0.0
  gate refuses 0.17.0, 1.0.0-rc.1 and 1.0.1 builds. Its receipt records
  `release_gate: "<version>"` and `certifying: true`.
- `run ... --rehearse-release <version>` applies the same suite, ledger
  exception and dispatch checks to a candidate built before the version bump.
  It accepts that version or an earlier build, refuses a later one, and its
  receipt records `release_gate: null`, `certifying: false` and the rehearsed
  version. A rehearsal receipt is candidate evidence for that build, never
  release evidence.

Each receipt names the binary's SHA-256, its reported version, the platform
and machine, and on GitHub the commit and workflow run. The non-required
`F1 supported-workflow suite` workflow runs
`run --suite v2 --rehearse-release 1.0.0 --public-output` on the pre-bump
build. Certifying 1.0.0 needs a `--release-gate 1.0.0` run on the release
binary.

The exception expires with 1.0.0. Every other version, prereleases such as
`1.0.0-rc.1` included, requires an empty ledger. A fix for #994 removes the
four entries, and the exception is then deleted from the script.
