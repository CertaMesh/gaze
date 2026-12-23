# Daemon v2: complete text inventories

The opt-in `text-blocks-v1` profile protects one complete outgoing text inventory
atomically. Existing legacy and version 1 operations keep their wire format and
sequential behavior. A session accepts one protocol version for its lifetime.

A `clean_blocks` request reuses the committed result of a block whose exact
bytes and request `context` are unchanged since the session's last successful
clean, if nothing staged since then can reach that block. Reach covers a newly
propagating repeat value that the production sweep matches anywhere in the
block, and a newly minted token that occurs in the block's raw or cleaned text.
A new token without `<...>` delimiters disables reuse for that check. Every other
block runs the full pipeline. The response is byte for byte what cleaning every
block would return; only `cache_hit` differs.

`cache_hit: true` means no detector or safety net ran for that block in any pass
of the request. Reuse is off for `resync` and for a request that adds or changes
no block. The daemon also rescans all blocks with the OpenAI Privacy Filter or
`--safety-net-registry`: an external command or checkpoint can change between
requests.

With `--audit-db`, the daemon writes each reused block's redaction decisions
and safety-net reports with fresh timestamps in the same transaction as the
new blocks. An audit write failure still aborts the whole request.

If the results, redaction rows and safety-net reports don't fit alongside the
raw blocks under `session_cache_bytes`, the daemon keeps the raw blocks for
hash-only requests and rescans them next time. Retained results also count
against `global_v2_state_bytes`, leaving less room for new input.
Near that limit a reused block can be charged slightly less than a fresh clean
of it, so a request that a full clean would refuse with `CacheCapacity` may
succeed. Capacity refusals at the limit are outside the identity guarantee;
results that are returned are identical.

## Open and identity

Start a daemon with its normal policy and model configuration. Send one JSON
object per line:

```json
{"version":2,"op":"open","request_id":"opening-a","session_id":"conversation-a","cache":"blocks","framing_profile":"text-blocks-v1","projection_id":"projection-v1"}
```

The reply contains `version`, `op`, `request_id`, `session_id`, `daemon_epoch`,
`session_epoch`, `pipeline_id`, `framing_profile`, `projection_id`,
`conversation_revision`, `manifest_generation`, `next_request_seq`,
`capabilities: ["block-cache-v1"]`, and `limits`. Initial counters are 0, 0, and 1.
Epochs are unpredictable instance identifiers. The pipeline identity binds the
immutable loaded assembly; restart or reconfiguration requires a fresh namespace.

The caller owns a versioned projection that extracts **every** provider-visible
text leaf in its protection contract and reinserts every returned leaf. Every
block is an original complete UTF-8 Text input with no field name or role-specific
interpretation. JSON-looking text still uses the Text pipeline. IDs never select
policy. A projection or profile change requires a new session and full upload.

Session, request, block, and projection IDs contain 1–128 printable ASCII bytes.
Use opaque IDs without owner data or filenames. The profile is exactly
`text-blocks-v1`. Unknown fields and duplicate protocol keys are rejected. Context
retains its existing strict parser. Counters are JSON integers no larger than
9,007,199,254,740,991.

## Clean and resync

Every post-open operation supplies `version: 2`, `op`, `session_id`, `request_id`,
`request_seq`, and all five immutable identity fields from open: `daemon_epoch`,
`session_epoch`, `pipeline_id`, `framing_profile`, and `projection_id`.

`clean_blocks` additionally requires `expected_conversation_revision`,
`expected_manifest_generation`, and `blocks`. Each block has a unique `id`, a
lowercase 64-character `sha256` of its exact decoded UTF-8 bytes, and optionally
`text`. Empty text is valid. Omitted text must match retained bytes for that ID
and digest in this session. The array is the complete ordered inventory;
omitting a former block deletes its active payload while preserving restore
mappings. No cross-session lookup or deduplication is performed.

Optional `context` applies to the whole batch. Send it on every request that needs
it; omission removes the request context. A present `null` is invalid. Previously
matched manifest knowledge remains available for restore and repeat protection.

The daemon stages one session transaction, cleans every original block in order,
and repeats the full ordered pass whenever mappings, evidence, counters, or
source spelling change. It returns only after a complete stable pass. A late
rule declaration can therefore protect earlier blocks in the same request.
Eight unsuccessful stabilization passes refuse the whole transaction.

Before publication, the daemon validates and locks the staged session commit.
With `--audit-db`, it writes the final pass's redaction metadata and safety-net
reports in one SQLite transaction. Only after that transaction commits does it
publish the prepared session and block inventory. An audit error rolls back all
rows and leaves counters, manifest, inventory, and the request sequence unchanged;
the exact request can be retried. Session publication cannot fail after the audit
commit. A process crash between the durable audit commit and memory publication
can leave rows for a lost in-memory session; a restart invalidates that session's
epoch and requires a new namespace.

A clean reply carries the common identity envelope and counters, plus exactly
one result per requested block in order. Each result contains `id`, `sha256`,
`clean_text`, `manifest`, `tokens`, `cache_hit`, and `validated_generation`.
Manifest spans retain v1 byte coordinates. Token metadata contains class, token,
and family, never raw values. A successful clean increments the conversation
revision; semantic manifest generation increments once if the transaction changed
manifest state. The operation consumes one sequence.

`resync` uses the same common request fields, `blocks`, and optional `context`.
It **forbids** expected revision/generation fields and requires every raw body.
It cleans against the actual current manifest, without rewinding uncertain
operations. Its success has the clean schema with `op: "resync"`.

Buffer and validate the entire reply, including identities, counters, order,
hashes, and spans, then replace the complete outgoing projection atomically.
Never combine old and new responses. Never split an oversized outgoing inventory
into independently committed requests. A compacted history is a new complete
inventory that must receive its own full clean before dispatch.

## Restore and close

`restore` requires common fields, `minimum_manifest_generation`, and `text`.
It forbids blocks, context, and expected revision fields. The minimum generation
may be older than current but never newer. Restore uses the originating retained
namespace and strict source spelling. Unknown tokens refuse. Its reply has the
common envelope and restored `text`, with unchanged conversation and manifest
counters and the next sequence. Restored owner text must stay outside the cloud
projection. Deletion and compaction do not discard old restore mappings.

`close` requires only common fields. Its reply has the common envelope, unchanged
conversation and manifest counters, and the next sequence. Close drops the live
manifest and raw blocks. A value-free close tombstone supports exact retries for
60 seconds, with an oldest-first process cap of 1,000 tombstones. It cannot close
a newly opened namespace with the same caller ID.

## Recovery and refusals

Serialize exchanges; allow one outstanding operation per conversation. Retain
exact pending frame bytes, including whitespace, until the outcome is known.

An exact live open retry returns its original opening reply without resetting
state. Other opens for that caller ID return `SessionExists`. The last successful
operation retains one bounded receipt. Exact retries return its original bytes;
changed bytes or request ID at that retained sequence return `RequestConflict`.
Receipt loss does not reset the sequence high-water mark. Stale/future sequences
and stale clean counters return `CacheConflict`. A receipt cannot bypass fresh
model admission when the daemon lacks a model-health identity; resync at the
reported next sequence instead.

Errors have `version: 2`, `session_id: null`, `error`, and fixed value-free
`detail`. Syntactically valid bounded `request_id` and `request_seq` are echoed
when available. A `current` object is included only for matching live epochs and
contains the immutable identities, current counters, and next sequence. Wrong
epochs reveal no newer session metadata. No error contains text, context, block
IDs, hashes, token mappings, or partial output.

New error variants are `BlockMissing`, `HashMismatch`, `CacheConflict`,
`RequestConflict`, `CacheCapacity`, and `CacheConvergence`. `Untransformable`
adds a closed `reason`, such as `json_number_no_text_only_path`, and never the
value or its field path. `SafetyNetFallback` adds a closed
`safety_net_fallback_*` `reason`, such as
`safety_net_fallback_residual_suspect`. Validation and capacity failures consume no sequence and publish no staged manifest or inventory.
After refusal, correct the request using a new request ID at the unconsumed
sequence. After an uncertain clean, retry the exact frame first. If its receipt
is unavailable, resync all original bodies at `current.next_request_seq` without
revision preconditions. Lost restore replies follow the same receipt rule; run a
new strict restore at the current sequence if necessary.

Restart, eviction, missing sessions, and wrong epochs mean the old namespace is
unavailable. Open a fresh session and upload original owner-side raw leaves.
Never use old cleaned tokens as raw history, import old results, downgrade to v1,
or dispatch after an uncertain outcome.

## Limits and memory

| Resource | Default ceiling |
| --- | ---: |
| Shared transport frame and packed queue | 160 MiB each |
| V2 encoded request or response, excluding LF | 64 MiB |
| Decoded raw text per block | 10 MiB |
| Complete active raw inventory | 32 MiB |
| Active blocks | 4,096 |
| Per-session cache allocation | 32 MiB |
| Per-session manifest allocation | 32 MiB |
| Global manifest allocation | 128 MiB |
| Aggregate v2 state and staging allocation | 256 MiB |
| Stabilization passes | 8 |

The shared reader preserves delimiter, CRLF, EOF, backpressure, and overflow
behavior. A transport overflow is terminal. A v2 application-cap refusal is
nonterminal. The 10 MiB decoded block ceiling is new v2 enforcement; v1 retains
its prior acceptance, including escaped frames between 64 and 160 MiB.

Hash-only retained bodies count toward the complete inventory limits. Old and
staged state coexist and count toward allocation budgets, as do response and
receipt buffers. Tighter allocation limits can refuse below the advertised raw
ceilings. Responses are completely serialized and checked before commit; no
partial output is dispatchable. Session-cap and idle eviction discard the whole
namespace. Defaults remain 1,000 sessions, 3,600 seconds session idle, and 1,800
seconds process idle.

Raw state stays in process memory and is never persisted by this protocol.
Allocation release does not guarantee physical zeroization or prevent swap/core
dumps. Resident models, pipeline work buffers, transport/wire buffers, and the
runtime are separate resources; the v2 state budget is not a total RSS limit.
Stdio remains a trusted-owner boundary. Session IDs are not authentication.

## Owner-declared private parts

Negotiate `framing_profile: "private-parts-v1"` at `open`, before sending text.
Check the profile in the reply. Do not downgrade after refusal. Only the owner
that builds the complete projection may supply declarations, never the model.
The profile is bound to the session; its envelopes, sequence, commit, retry and
owner-only restore rules are otherwise those of v2 above.

For `clean_blocks` and `resync`, send **all** raw block bodies and a required
`private_parts` array (use `[]` for no declarations). For example:

```json
{"class":"name","join":"concat","pieces":[{"block_id":"prefix","start":5,"end":11},{"block_id":"suffix","start":0,"end":2}]}
```

One array entry declares one private value in logical order. Each extent is a
half-open byte range in the **original decoded UTF-8** of the named block. Use
`concat`, `space` or `newline` to describe the logical join. An inserted separator
has no source bytes. Protection does not depend on recognizing the joined value:
every nonempty extent needs a reversible token. An existing detector token can
cover a whole extent; ambiguous overlaps refuse. An empty extent yields no token.
Only canonical built-in and shipped class names are accepted. No new rule source
is inferred from a fragment, and independent blocks are never implicitly joined.

The profile allows at most 16 groups, 256 pieces and 64 KiB of source text per
group, 1 MiB of encoded declaration array and 2 MiB of decoded block text per
inventory. Hash-only requests are not supported. A failed request releases no
blocks, consumes no sequence, and commits no mappings. A successful response
restores the decoded text and preserves inventory order; it does not reproduce
JSON escape spellings. This contract does not hold back separate operations.

### Release evidence for this new profile

The following three checks are **all required**. They apply only to introducing
`private-parts-v1`. The MCP Resolve/Strict dispatch change separately requires
actual-model gain evidence on the shipped surfaces and the full base/candidate
C/A/D/R gates under both scored-label contracts.

1. On one immutable specification, compare full C/A/D/R for the exact base and
   integrated candidate under v2 and v1 separately. Require no layer regression
   in exposure, false positives, refusals, manifest validity or exact restore.
   Compare individual source offsets too: no newly exposed span or critical
   false positive. Identical existing-profile observations suffice.
2. Before capture, register and hash the inputs, independent owner gold, source
   offsets, session setup and release boundaries. Require 24/24 valid operations
   (A8/D8/R8 across EN and DE), exact restore, valid manifests, public twins and
   structure intact. Require 6/6 malformed operations to refuse without payload
   and with no partial state on retry. Capture payloads, errors, logs and streams
   at their untrusted boundaries. Check ownership by source position: a public
   twin and an authorized owner restore are not disclosures.
3. Require 24 successful matched pairs on the same candidate binary, policy,
   initial logical state, inventories and gold. Both arms negotiate `private-parts-v1`:
   `empty` sends `private_parts: []`; `declared` sends the registered declarations
   (also empty for benign controls). Only this pair measures declaration gain.
   Keep the `text-blocks-v1` arm (`compatibility`) separate: it omits the field
   and has different reuse and restore checks. Publish per-case exposed and
   false-positive offsets, disposition, manifest validity, exact restore and
   observed release sinks. Total exposed private bytes must strictly fall on the
   paired successes. Neither compatibility nor the six refusal cases earn gain
   credit. Base support for the new profile is N/A.

#### Registered operation inputs (v1)

The [fixture inventory](../../scripts/bench/fixtures/private-parts-v1.jsonl)
fixes all 30 attempts. Each row has a [SHA-256 commitment](../../scripts/bench/fixtures/private-parts-v1.sha256.json).
The [offline driver](../../scripts/bench/private_parts_fixtures.py) reproduces
those commitments. Run it with Python only; it does not start Gaze or produce
observations. Pin all three files and this contract at the reviewed revision.
If an input changes after measurement, register a new suite version.

Start each row and arm in a fresh owner session. Use `projection_id: fixture-v1`
and no caller `context`. If the row has `setup`, clean that email as the whole
`b0` block with no declarations (empty array on the new profile), then strictly
restore its token to verify the initial mapping. Bind `$issued` to that actual
token in its originating session. The other history rows reuse a private email
fragment in both public and declared positions on the next turn. Setup and
restore operations do not count as attempts.

`inventory` removes the brackets in `gold` and records the marked UTF-8 byte
positions. Unmarked positions, including identical public spellings, must stay
unchanged. `clean_frame` builds the ordered wire inventory and declarations
from the separate `pieces` indices; give it the session's last success envelope.
Retain both the registered logical digest and each bound request's byte digest.
Session-dependent token lengths and epochs need not match across arms.

For each success, feed `clean_offsets` the complete ordered blocks, the observed
owner restores in order and the separately restored token mappings. It compares
clean-text and manifest byte ranges against source positions. It does not observe
the transport. Inspect the full response envelope and token metadata separately;
record projected payload, errors, stdout (including partial or extra frames),
stderr and any configured log sink at release. Owner-only restore replies stay
on the trusted side. A missing sink observation leaves boundary evidence open.

For each `F` row, apply `fault` to its `retry` case on the new profile. Retain
the exact encoded line: parsing the duplicate-key frame before writing it would
erase the fault. Require the registered error with no value or partial payload.
Retry the unmodified case with a new request ID and original sequence. Compare
its counters, token allocation and strict restore membership with a fresh control
that never received the bad frame, allowing for different session prefixes.
Report the six outcomes separately from the 24 paired clean operations.
