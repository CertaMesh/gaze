# Gaze benchmark scripts

The one canonical local regression entry point is:

```bash
scripts/bench/run_no_opf_benchmark.py
```

The other files in this directory are scorer, producer, or specialized research
components. They are not alternate release-regression entry points.

For pipeline costs across revisions, see [Performance attribution](perf-attribution.md).
The guide covers frozen and shipped policies, recognizer counters, and the quiet-host gate.

## Setup and profiles

Create the locked Python environment once:

```bash
uv sync --project scripts/bench --locked
```

Use `quick` while developing. It takes a seeded, deterministic stratified
sample through `gaze_bench_score.stratified_sample`:

```bash
uv run --project scripts/bench python scripts/bench/run_no_opf_benchmark.py \
  quick --seed 20260710 --no-download
```

Use `full` for a local release candidate. It evaluates every English/German
document selected from the pinned Dataiku test split and all 1,024 committed A4
negative fixtures. `--release` builds both the detector and validator-recall
probe with optimized release profiles:

```bash
uv run --project scripts/bench python scripts/bench/run_no_opf_benchmark.py \
  full --release --no-cache --seed 20260710 --no-download \
  --compare-baseline target/bench-data/no-opf/baseline.json
```

Omit `--no-download` on the first run to fetch and SHA-256 verify the pinned
Dataiku Parquet file. Both profiles use only `rule-floor-extended` and
`pass2-ner`; `pass2-ner` (rules plus Davlan NER, no safety net) is the production
arm. The opt-in `full-stack-nym-resolve` and `full-stack-opf-resolve` arms run
through `openpii_gaze_bench.py` or `dataiku_en_de_gaze_bench.py --config`, not
this runner. `full-stack-nym-redact` runs the same Nym model under
`SafetyNetMode::Redact`; it is not a shipped default, and exists because the
shipped Nym arm resolves every suspect on this corpus, so a change to what
redaction writes is only measurable here. `marker_ab.py` is the document-level
A/B built on it. The runner removes OPF environment variables and
passes no OPF command, checkpoint, or daemon socket, even if the invoking shell
defines them.

The `clean_for_bench` producer derives a repeatable session prefix from each
fixture ID by default. Set `GAZE_BENCH_RANDOM_SESSION=1` when measuring the
effect of fresh random prefixes; record that setting with the scorecard.

Before release, measure the current and previous release on the same immutable
benchmark specification. Additional history backfills are non-blocking and off
the PR critical path. Never compare across specifications. Capture each release
once with `rescore_past_release.py --agentic-layers`, then pass its scorecard to
`render_agentic_adjacency_doc.py --record <file>` (repeat `--record` for each
release). That command writes the committed measurement ledger and its table
in `docs/reference/benchmarks/README.md`; `--check` verifies both in CI.

Planning estimates on a modern laptop are roughly 2–10 minutes for the default
256-document quick profile and 30–120 minutes per measured full repetition.
Thermals, CPU runtime, and filesystem cache state can move those estimates
substantially; A6 records the authoritative observed runtime.

## Outcome counters

`outcome_counters.py report` derives a sidecar report from an observation
record under one contract: refused operations by kind and reason, refusals of
documents without scored gold, confirmed versus possibly-sensitive
(`custom:family:<name>`) protection, false positives by document and by value,
and how much non-PII content stays usable. Scorecards are untouched, so every
existing number stays byte-identical: certification binds a capture to its
replay byte for byte, and `gaze_bench_score.py` is digest-pinned by the
published competitor rows. The field table is in the
[benchmark reference](../../docs/reference/benchmarks/README.md#outcome-counters).

```bash
uv run --project scripts/bench python scripts/bench/outcome_counters.py report \
  target/bench-data/no-opf/full/observations-v1.jsonl.gz \
  --scored-labels docs/reference/benchmarks/scored-labels-v4.json \
  --output target/bench-data/no-opf/full/outcome-counters-v4.json
```

The bench wire codes for refusals are `untransformable_<reason>` and
`possibly_sensitive_refused`. The scorer's closed `pipeline_error_code` set
admits them together with the first emitter, which changes detection and so
comes with a measured benchmark that re-pins the competitor rows.

Prove the committed v0.17.0 record still rescores to its committed v1-v4
scorecards and pin its run and A/D/R layer counters (CI runs the same check in
`test_outcome_counters.py`):

```bash
uv run --project scripts/bench python scripts/bench/outcome_counters.py prove \
  docs/reference/benchmarks/observations-v0.17.0.jsonl.gz \
  --release v0.17.0 --check docs/reference/benchmarks/outcome-counters-v0.17.0.json
```

## JSON structure census

`json_structure_census.py` maps every false-positive byte of a record to the
innermost JSON or log position it lands in and to the recognizers that
detected it. Positions are keys, numbers, `true`/`false`/`null`, tool
selectors, tool arguments, ordinary string values, syntax and log keys; a
protected range that cuts an escape sequence in two also counts. Every
position except an ordinary string value or prose is critical: a change there
can break parsing, typing or tool dispatch (F2). Serialized JSON inside a
string is decoded with a byte map, so nested positions map back to source
bytes. Tool selectors come from a declared list of provider envelopes, never
from a generic key such as `name` alone. Only rebuildable texts are read; the
metadata-only holdout is reported as unreadable bytes. The report also gives
the gold bytes a blanket learned-detector veto per position would expose; for
unreadable documents it gives only an upper bound. It reads one config (the
production config unless `--config` names another) and fails when that
config's population is incomplete. JSON it cannot verify stays a plain
string: quoted JSON inside a log value, serialized JSON that does not start
its string, lone surrogate escapes and duplicate keys. Those cases can only
undercount critical bytes.

```bash
uv run --project scripts/bench python scripts/bench/json_structure_census.py report \
  target/bench-data/gate-base/full/observations-v1.jsonl.gz --output target/gate/census-base.json
uv run --project scripts/bench python scripts/bench/json_structure_census.py gate \
  target/gate/census-base.json target/gate/census-candidate.json
```

`gate` fails on any critical false-positive byte the candidate adds at a
document offset where the base had none. It is a diagnostic beside the gain
gate, not a replacement for it.

## Report-only metrics and held-out panels

The gain gate scores protected bytes. `report_metrics.py` reads the same
record and reports what byte totals hide, per layer:

- Exact-span precision and recall, on raw gold and on gold whose adjacent
  parts of one type are merged across spaces, tabs or dots.
- Exposure: each gold span is fully hidden, partially exposed or completely
  missed, judged on its letters and digits, with the residue characters left.
- Type agreement: of the fully hidden spans whose label has a Gaze class, the
  share an overlapping prediction types correctly. `TYPE_CLASSES` and
  `UNTYPED` rule on every label; an unruled label stops the report.
- Harmless masking: recorded decoys a prediction touches, and benign
  documents (layer D and the hard negatives) with any masking.

```bash
uv run --project scripts/bench python scripts/bench/report_metrics.py \
  target/bench-data/gate-candidate/full/observations-v1.jsonl.gz \
  --dataset target/bench-data/dataiku-en-de/test.parquet --output target/gate/metrics.json
```

Without `--dataset` the metadata-only holdout documents are counted as unread.

### How many documents did Gaze protect completely?

The [v0.17.0 candidate scorecard](../../docs/reference/benchmarks/scorecard-v0.17.0-scored-labels-v4.json.gz)
reports zero leaked bytes in 1,956 of 2,910 holdout documents (67.2%). That
includes 1,024 deliberately harmless controls. Even a detector that found
nothing would pass the leak check on every control.

Here is the same `policy-file` run on layer C under contract v4, split by
what each input tests. This counts every scored byte, including punctuation,
unlike the letter-and-digit exposure metric above.

| Question | Result |
| --- | ---: |
| Did Gaze protect every marked byte in documents with marked data? | 932 of 1,886 (49.4%) |
| Did Gaze avoid masking scored text in the harmless controls? | 703 of 1,024 (68.7%) |

To reproduce this split, use the [saved observations](../../docs/reference/benchmarks/observations-v0.17.0.jsonl.gz)
named by the scorecard. Count controls by `negative_category`, not by absence
of in-contract labels. Here every other document had scored data, so subtract
1,024 from both 1,956 and 2,910. Of the controls, 321 had false positives.
All 2,910 observations were present and restored exactly with valid manifests,
including the 954 with exposed bytes. Keep refusals, missing or invalid results
and unmarked non-controls separate from successes in other runs.

### Held-out panels

`heldout_panels.py` runs a `gaze` binary and policy over two public corpora
the project never tunes on and scores them with the same metrics:

- [PrivacyBench+](https://huggingface.co/datasets/Tracer-ML/PrivacyBench-Plus)
  by Tracer, human-annotated English workplace text, CC BY 4.0. It is a
  modified copy of [PrivacyBench](https://huggingface.co/datasets/TonicAI/Privacy-Bench)
  v2.5 by TonicAI, CC BY 4.0. Only the two companies Tracer recommends for
  evaluation are read. Spans Tracer marked unresolved and its indirect
  identifiers are neutral.
- [GraSCCo_PII v2](https://doi.org/10.5281/zenodo.15747389), German clinical
  case reports, CC BY 4.0, the whole corpus. Labels Gaze does not target
  (`GRASCCO_NEUTRAL`) are neutral.

```bash
uv run --project scripts/bench python scripts/bench/heldout_panels.py \
  --binary target/release/gaze --policy target/gate/policy.toml --output target/gate/panels.json
```

Data is downloaded at run time from a pinned revision and SHA-256, verified
before it is read and cached in `target/heldout-panels/`; nothing is
committed. Each document runs in its own daemon session. The report carries
both corpora's attribution.

Each panel's label-scope map is frozen in `heldout_panels.py`: a gold label
without a ruling stops the run. The `DISPUTED` ledger there records where a
panel's annotation policy differs from Gaze's contract, such as GraSCCo ward
and room codes labelled `ID`, and the standalone places and brand uses that
PrivacyBench+ leaves unlabelled. The report lists what each entry covers beside
the as-annotated scores, which the ledger never changes, and for GraSCCo also
the exposure with disputed gold treated as neutral.

Neither script enters the gain gate or the capture: each writes only its own
report, and no capture or gate module imports them, so neither joins the
capture closure or changes a layer sub-specification. Like every non-test
module under `scripts/bench/`, they still change the full benchmark
specification ID. Do not tune a rule against a panel; a tuned panel is no
longer held out.

## Scored-label contracts

A scored-label contract says which corpus labels count as gold PII. Without
`--scored-labels` the runner uses contract **v1**, which scores every corpus
label, so every row measured before contracts existed stays reproducible.

Capture once without `--scored-labels`; every contract uses the same record.
The runner rejects contract-specific captures unless `--cross-check` explicitly
requests an independent equivalence check.

```bash
uv run --project scripts/bench python scripts/bench/rescore.py \
  target/bench-data/no-opf/full/observations-v1.jsonl.gz \
  --scored-labels docs/reference/benchmarks/scored-labels-v2.json \
  --output target/bench-data/no-opf/full/scorecard-v2.json
```

[`scored-labels-v2.json`](../../docs/reference/benchmarks/scored-labels-v2.json)
rules on every corpus label with a reason and a `settled`/`pending` ruling. v2
historically put the credential labels `PASSWORD` and `SECURITYTOKEN` out of
contract. That scope is immutable for reproducibility but was superseded by
v4 on 2026-10-09. An
out-of-contract span is removed from gold, and the bytes only it covers are
ignored, so they count as neither leaked nor false positive. Whether the
pipeline still protected them is reported per run under
`excluded_label_coverage`. A corpus label the contract does not list fails
closed.

[`scored-labels-v3.json`](../../docs/reference/benchmarks/scored-labels-v3.json)
keeps v2's labels and adds a `gold_gap` block, a diagnostic that reports
unlabelled byte-identical repeats of a gold value in the same document as
`metrics.gold_gap.gold_gap_protected_bytes` beside the unchanged v2 numbers.
Every `gold_gap` setting has one supported value and every scored label must be
ruled on once (in `compatible_labels` or `not_creditable`); anything else fails
closed, and v1/v2 never run the step. To compare contracts on the same saved
predictions without re-running a model, to draw or render the audit sample,
and to score the audit once every entry has a verdict:

```bash
python scripts/bench/gold_gap_evidence.py replay --trace <trace.jsonl>
python scripts/bench/gold_gap_evidence.py sample --trace <trace.jsonl>
python scripts/bench/gold_gap_evidence.py sheet  --trace <trace.jsonl>  # local only
python scripts/bench/gold_gap_evidence.py accept  # exits 1 if the audit fails
```

[`scored-labels-v4.json`](../../docs/reference/benchmarks/scored-labels-v4.json)
is the headline contract. It keeps v3's gold-gap semantics, scores `PASSWORD`
and `SECURITYTOKEN`, and gives credential prediction classes ordinary
false-positive accounting. v3, v2 and v1 remain unchanged historical views.

`accept` first checks every verdict against the judges recorded in the sample
and the tiebreak results in `fixtures/gold-gap-tiebreak-v3.json`, written by
`gold_gap_tiebreak.py`. The tiebreak's inputs quote document text and live in
the private audit archive, not in this repo:

```bash
python scripts/bench/gold_gap_tiebreak.py --archive <audit archive> --payloads-only <out.json>
```

v2 also lists `neutral_prediction_classes` (`custom:password`,
`custom:security_token`, `custom:secret`). A prediction of one of those classes
still counts as protection where it covers scored gold; its other bytes are
ignored instead of counted as false positive, and are reported per run under
`neutral_prediction_utf8_bytes_outside_scored_gold`.

Every run writes `observations-v1.jsonl.gz` beside `scorecard-v4.json` and pins
its SHA-256 in `scorecard.observation_record`. The gzip JSONL header contains
one canonical descriptor per document: layer, gold byte offsets and class,
validator offsets, and corpus and generator identity. A digest binds the A/D/R
document IDs and gold spans to the generator version and corpus SHA-256.
Observation rows contain only the layer, config, document ID, and response:
protected byte offsets, class, source IDs, action, refusal and restore facts.
For v3, the response records which gold span matches a trimmed prediction and
whether the word boundary passes. Neither header nor rows contain document or
protected values. Rows omit run-dependent timing; the header keeps the original
scorecard timing. A re-score needs no corpus, binary or model:

### Capture reuse and timing

The runner stores the value-free header and separate C/A/D/R observation files
under an exact content key in the shared checkout's `target/bench-data/cache/`.
The key binds actual detector and validator binary hashes, policy bytes and
referenced files, complete model trees (including hidden files), corpus and
generator identity, layer specification, seed, sampled IDs, contracts, the
per-layer sub-specifications (which bind the capture harness closure), record
schema, capture protocol and response validation, declared build/runtime
environment (including locale), Python runtime and package contents, OS build,
hardware and native libraries.
Environment values are hashed rather than copied into evidence.

The key deliberately omits the Git revision, source tree hashes, Cargo inputs
and documentation. A commit that changes none of the keyed inputs hits when its
producer build is byte-identical; release builds are meant to be reproducible
(#926), and a non-reproducible build only misses. Examples are
documentation, known-record tools and other harness files outside the capture
closure. A Cargo or crate change that alters detection changes the executable's
bytes and misses. The dirty-source check still bypasses reuse.

The key's `binary_sha256` must equal the capture-time digest in the record.
Unbound historical records and records bound to another executable cannot enter
this cache or produce a hit.

A hit verifies the complete key, every part hash, the header's key and binary
bindings, and the reconstructed record hash before re-scoring. A missing or invalid part
causes a fresh capture; the runner never substitutes a nearby key or combines
partial hits. It builds or checks both native binaries before lookup so the
key identifies actual artifacts. A hit skips model loading, validator execution
and detection. Inputs are checked again before accepting a replay or publishing
a fresh capture. Inputs that change during capture cause refusal.

`scorecard.capture_cache` pins the key and links to `run-evidence.json`. That
sidecar records this execution's hit/miss, key, reason and wall/CPU stage times.
On a hit from the same specification and source, the original scorecard,
timestamp, source provenance and observation bytes stay unchanged, so it
reproduces the fresh scorecard byte for byte. A hit from another commit runs
`scorecard_record.rebind_reuse` before replay. That step requires equal
sub-specifications and the same executable SHA-256. It then binds the record
header to the executing full specification, the executing source and its
producer build receipt. It records the captured specification ID, source, build
receipt and record SHA-256 in `capture_reuse`; that block is informational and
no admission step reads it. Observations and the capture
timestamp stay unchanged. `rescore_past_release.py` rebinds the harness revision
the same way and leaves the release subject unchanged. The original
`cache_replay: false` describes the captured measurement; it does not describe
the current execution. Use the linked evidence to distinguish fresh execution
from reuse. Older cache entries without the complete bound key remain ineligible.

Dirty sources, `--skip-build`, performance gating, random-session mode and
unresolved native inputs bypass reuse. External safety-net execution, loader
injection, external Python import roots and external ORT overrides also bypass it. Hashing the complete
build/runtime environment and runtime deliberately permits conservative misses. Use
`--no-cache` for fresh measurements or `--cache-dir` for another cache root.
A release candidate is always captured fresh with `--no-cache`: the release
renderer cannot validate the linked local run evidence and refuses a reusable
scorecard for the candidate row. Past releases and competitors are admitted
only by verified reuse whose full key matches; a miss recomputes and never
falls back. `scripts/release/release_all.py` runs the release this way.

Each runner execution writes `run-evidence.json`, including on failure. It
reports build wall/CPU, native startup/model-load, detection and restore by
layer/config/repetition, parent scoring time, replay scoring by contract, and
artifact writing/compression. Native CPU uses the producer process clock;
parent scoring excludes transport waits. Mechanism recording writes
`mechanism-evidence.json` beside its candidate run with total arm-processing
and per-contract replay timings. Spans are inclusive; do not sum nested spans.
Native phase measurements include warmups and all attempted documents. Cache
hits have no detection or model-load samples because those stages did not run.
Missing native telemetry is reported as unavailable, never as zero CPU.

The small committed fixture can prove all four layers without models:

```bash
cargo build --locked -p gaze-recognizers --example clean_for_bench
PYTHONDONTWRITEBYTECODE=1 uv run --project scripts/bench --python 3.13 python -m pytest -q scripts/bench/test_capture_reuse.py
```

Observation replay uses at most four workers by default while retaining the
recorded layer/config order, so serialized scorecards remain byte-identical.
Set `--score-jobs 1` on the runner or `--jobs 1` on `rescore.py` for the serial
reference path; positive values set an explicit bound.

```bash
uv run --project scripts/bench python scripts/bench/rescore.py \
  target/bench-data/no-opf/observations-v1.jsonl.gz \
  --scored-labels docs/reference/benchmarks/scored-labels-v3.json \
  --expected-sha256 HASH_FROM_SCORECARD \
  --output target/bench-data/no-opf/scorecard-v3.json
```

Omit `--scored-labels` for v1. Use `--agentic-scored-labels` to change the
generated layer contract too; otherwise replay uses the layer contract pinned
inside the record. The same scoring accumulators compute the new scorecard.
`mechanism_arms.py record` accepts only `--base` and `--candidate` runner
directories, one capture each. It re-scores both records under every contract
and validates both gated contracts with the mechanism policy delta.
New captures bind the executable SHA-256 before measurement and refuse to write
if the executable changes during capture. New mechanism gain evidence requires
both records to bind the same digest as `--binary`. Historical records without
this binding remain replayable; their binary identity is attested, not verified.
The v0.15.1 records remain committed as replay proof. Starting with v0.16.0,
upload release records as assets on the matching GitHub release, using
`observations-vX.Y.Z.jsonl.gz` and, when generated layers are measured,
`observations-vX.Y.Z-agentic.jsonl.gz`. Pin each asset's filename, SHA-256,
byte size, and release URL in `docs/reference/benchmarks/release-history.json`.
Download from that release and verify byte size and SHA-256 before re-scoring.

The committed v0.15.1 C record proves exact v1/v2 replay except timing and
valid v3 scoring. `observations-v0.15.1-agentic.jsonl.gz` also replays A/D/R:

```bash
uv run --project scripts/bench python scripts/bench/verify_record_scorecards.py \
  docs/reference/benchmarks/observations-v0.15.1.jsonl.gz \
  --v1 docs/reference/benchmarks/scorecard-v0.15.1.json.gz \
  --v2 docs/reference/benchmarks/scorecard-v0.15.1-scored-labels-v2.json.gz \
  --v2-contract docs/reference/benchmarks/scored-labels-v2.json \
  --v3-contract docs/reference/benchmarks/scored-labels-v3.json
```

A record captured later with today's harness (v0.15.0 and v0.14.0, captured
2026-09-27 with `rescore_past_release.py`) is checked with `--capture`, which
compares dataset identity and every run field except timing against the
release's committed scorecards. A field the harness computes may be skipped
by name, and the result reports whether it differed:

```bash
uv run --project scripts/bench python scripts/bench/verify_record_scorecards.py \
  docs/reference/benchmarks/observations-v0.15.0.jsonl.gz \
  --v1 docs/reference/benchmarks/scorecard-v0.15.0.json.gz \
  --v2 docs/reference/benchmarks/scorecard-v0.15.0-scored-labels-v2.json.gz \
  --v2-contract docs/reference/benchmarks/scored-labels-v2.json \
  --v3-contract docs/reference/benchmarks/scored-labels-v3.json \
  --capture --ignore-run-field validator_recall_by_label
```

The scorecard records the contract under `scoring.scored_label_contract`: its
id, version, file SHA-256, excluded labels, scored and excluded gold counts, and
`scored_gold_digest` over every scored `(document, start, end, label)`. The
comparator refuses to compare scorecards measured under different contracts,
and the benchmark document labels every non-v1 row with its contract version.
Its release trend line joins only rows measured under the latest row's
contract (same version and file SHA-256) and says how many rows it left out.

Each appended history row records its `shipped_default_arm`, since the default
changes between releases. Rows committed before that field existed resolve
through a version-keyed legacy map in `render_benchmark_doc.py` (`v0.14.0`
shipped `full-stack-kiji-resolve`); an unmapped row without the field is
refused rather than re-labelled with today's default.

### New exposure report

`agentic_layers.py gate` adds `leak_diff` to its JSON receipt and a new-exposure
table to its Markdown summary. It uses the observation records referenced by
both scorecards. If the records are stored elsewhere, supply `--base-record`
and `--candidate-record`; their hashes must match the scorecard references.
Missing, unreadable, or invalid optional records produce a value-free
`unavailable:` diagnostic. The gate keeps its comparison verdict, receipt, and
exit code. The initial gate call in frozen comparisons also uses the explicit
record paths. Required record replay and artifact-admission checks remain mandatory.

The report counts all ground-truth PII bytes, independently of the scored-label
contract. A byte protected by the base and exposed by the candidate counts as
`new_exposed_bytes`, even when other gains improve the net result.
`newly_protected_bytes` counts the reverse transition. `net_leaked_bytes` is new
exposure minus new protection, so a positive number means more leakage.
The report has schema version 1 and does not change the gate's verdict rules.

Layer totals count each byte once. Class rows deduplicate within each gold
class, so overlapping classes must not be summed into a layer total.
A prediction-class change that preserves protection exposes no bytes.
Refusals return no content and count as protecting the document; the report
includes refusal counts, and the gate's existing refusal checks still apply.

The JSON includes at most 20 new-exposure spans, in deterministic layer,
document, class, and offset order. Each span contains only a document ID,
half-open UTF-8 byte offsets, and its gold class. It never copies protected
values. The total span count remains available when the list is truncated.

The standalone command needs no capture, model, binary, or original text:

```bash
uv run --project scripts/bench python scripts/bench/leak_diff.py \
  --base-record target/gate/base/observations-v1.jsonl.gz \
  --candidate-record target/gate/candidate/observations-v1.jsonl.gz \
  --config policy-file --output target/gate/new-exposure.json
```

`--span-limit` controls the standalone sample size. Mismatched corpus digests,
gold inventories, layer identities, or observed populations refuse a report.
The committed [example report](fixtures/leak-diff-example.json) comes from the
v0.17 GLiNER mechanism records, with their hashes pinned in the report.
`test_leak_diff.py` reproduces its bytes without another benchmark capture.

## Structured-input slice

`structured_slice.py` reads one value-free record and reports the generator
v26 `structured_*` cells per layer and shape. It counts false positives by
document, by decoy value and by byte, and counts gold values protected whole.
It also counts covered JSON/CSV syntax bytes, JSON type changes and usable
payloads. A usable payload is not refused, has no non-gold byte covered and
changes no JSON type. Refusals are kept apart, with a refused gold bytes
column beside leaked; the scorer gate counts refused gold as leaked. The
command needs no capture, model or binary:

```bash
uv run --project scripts/bench python scripts/bench/structured_slice.py \
  target/gate/candidate/observations-v1.jsonl.gz --config policy-file --markdown
```

A record from an older generator or a different corpus is refused.
`test_structured_input_cells.py` pins the counts on synthetic observations.

## PDF and image document output

`pdf_document_layer.py` measures what an agent sees after Gaze reads a PDF or a
PNG, through `gaze document clean` and through the MCP `gaze_read_file`
dispatch. It renders one record of every agentic cell a standard PDF font can
show, and adds letters, invoices, several pages, scanned pages and literal token
spellings. Every one-page text PDF is also drawn as a 200 dpi picture with the
PDF library, and 15 pictures reuse the lines of the committed test image. The
corpus is synthetic and pinned by hash, and `gate` requires the same drawn
pictures on both sides.

`gate --surface pdf` or `--surface png` names the input type a change is about.
The gate scores that type and requires identical results for the other one. Text,
JSON, `--session-out` and daemon input is cleaned and restored on both sides,
and those results must be identical too. The candidate must also restore the
base's session files, so capture the base first and pass it with `--base`.

Gaze reads a picture by OCR, which misreads some characters. The labels fit only
the original text, so the byte score covers the pictures that OCR read exactly.
`misread_cases` counts the others per layer. If OCR misreads every picture of a
`ref_number` family, `gate` stops, because the credit guard cannot be checked.
Misread pictures still take part in every case check: no visible text, no
refusal, no lost coverage, an exact restore and a valid manifest. The byte score
does not show how well Gaze recognizes misread values. JPEG files use the same
code path as PNG and are not measured separately.

Two limits apply to both sides. Each document gets a fresh MCP host, because
older revisions fail on the second PDF in a process. The results therefore do not
show how one server handles several PDFs; `one_server_reads_several_pdfs` in
`crates/gaze-document/tests/mcp_stdio.rs` covers that. Gaze also closes gaps beside `@`
and inside email domains in every document, as a repair for scanned addresses. The
measurement does not cover that repair: `printable()` skips a record when the
repair would change its source text, and the next record of the same cell takes
its place. The rule reads only the source text, never a side's output, and the
corpus hash fixes the choice for both sides. It replaces these 22 records:

```text
agentic-test-A-prosecred-password_en-password_0-1 -> agentic-test-A-prosecred-password_en-password_0-2
agentic-test-R-prosecred-password_en-password_repeat_0-1 -> agentic-test-R-prosecred-password_en-password_repeat_0-2
agentic-test-A-chat-name-en-after_handle-0-single_lower -> agentic-test-A-chat-name-en-after_handle-1-single_lower
agentic-test-A-chat-name-en-after_handle-0-single_title -> agentic-test-A-chat-name-en-after_handle-1-single_title
agentic-test-A-chat-name-en-after_handle-0-word_lower -> agentic-test-A-chat-name-en-after_handle-1-word_lower
agentic-test-A-chat-name-en-after_handle-0-word_title -> agentic-test-A-chat-name-en-after_handle-1-word_title
agentic-test-A-chat-name-en-after_handle-0-pair_lower -> agentic-test-A-chat-name-en-after_handle-1-pair_lower
agentic-test-A-chat-name-en-after_handle-0-pair_mixed -> agentic-test-A-chat-name-en-after_handle-1-pair_mixed
agentic-test-A-chat-name-en-after_handle-0-established_single_lower -> agentic-test-A-chat-name-en-after_handle-1-established_single_lower
agentic-test-A-chat-name-en-after_handle-0-established_pair_lower -> agentic-test-A-chat-name-en-after_handle-1-established_pair_lower
agentic-test-A-chat-name-en-after_handle-0-established_pair_mixed -> agentic-test-A-chat-name-en-after_handle-1-established_pair_mixed
agentic-test-D-chat-name-en-after_handle-0-ordinary -> agentic-test-D-chat-name-en-after_handle-1-ordinary
agentic-test-A-chat-name-de-after_handle-0-single_lower -> agentic-test-A-chat-name-de-after_handle-1-single_lower
agentic-test-A-chat-name-de-after_handle-0-single_title -> agentic-test-A-chat-name-de-after_handle-1-single_title
agentic-test-A-chat-name-de-after_handle-0-word_lower -> agentic-test-A-chat-name-de-after_handle-1-word_lower
agentic-test-A-chat-name-de-after_handle-0-word_title -> agentic-test-A-chat-name-de-after_handle-1-word_title
agentic-test-A-chat-name-de-after_handle-0-pair_lower -> agentic-test-A-chat-name-de-after_handle-1-pair_lower
agentic-test-A-chat-name-de-after_handle-0-pair_mixed -> agentic-test-A-chat-name-de-after_handle-1-pair_mixed
agentic-test-A-chat-name-de-after_handle-0-established_single_lower -> agentic-test-A-chat-name-de-after_handle-1-established_single_lower
agentic-test-A-chat-name-de-after_handle-0-established_pair_lower -> agentic-test-A-chat-name-de-after_handle-1-established_pair_lower
agentic-test-A-chat-name-de-after_handle-0-established_pair_mixed -> agentic-test-A-chat-name-de-after_handle-1-established_pair_mixed
agentic-test-D-chat-name-de-after_handle-0-ordinary -> agentic-test-D-chat-name-de-after_handle-1-ordinary
```

```bash
B=scripts/bench/pdf_document_layer.py
uv run --project scripts/bench python $B build --runtime-root <checkout> --output target/pdf-<side>
uv run --project scripts/bench python $B capture --build target/pdf-<side> \
  --pdfium <libpdfium> --output target/pdf-<side>.json
uv run --project scripts/bench python $B gate target/pdf-base.json target/pdf-candidate.json \
  --surface <pdf|png> --output target/pdf-gate.json
```

Run `build` and `capture` once per side on the same machine, always with the
candidate's copy of the script. `gate` uses the rule gate's own decision code,
with the pages layer in place of layer C. Every corpus label is in both
contracts, so v2 and v1 count the same bytes here. The records are short, so
these totals say nothing about the share of ordinary prose in real documents.

The changes that hide all ordinary text of PDFs and of images each fail two checks
of the gate. The [PDF output exception](../../docs/reference/benchmarks/pdf-output-exception.md)
and the [image output exception](../../docs/reference/benchmarks/image-output-exception.md)
state the reason, the measured bytes and the limits.

## Required local models

The runner validates the model bundle before it builds or starts a benchmark
cell. Missing or mismatched bytes are typed, actionable failures; no cell is
silently skipped.

| Model | Default location | Pin source | Validation |
| --- | --- | --- | --- |
| Davlan multilingual BERT NER (production pass2 ONNX) | `~/.local/share/gaze/models/davlan-mbert-ner-hrl` | `[pass2_ner]` in `scripts/bench/no_opf_models.toml` | pinned `SHA256SUMS` digest, exact seven-artifact manifest and eight-file bundle surface, then every artifact digest |

Override the location with `--model-dir`. The runner rejects
symlinks in validated bundle material. Davlan's canonical bundle contains exactly
`model.onnx`, `tokenizer.json`, `config.json`, `tokenizer_config.json`,
`special_tokens_map.json`, `vocab.txt`, `labels.json`, and `SHA256SUMS`. Its
production provenance is repository
`onnx-community/bert-base-multilingual-cased-ner-hrl-ONNX`, commit
`cfe67b1c1c4c91c1b26ac192955fc0971e62d8c8`, and canonical manifest digest
`7b0b9d0d200bf7f3a39654257f8723998316600852edff8404834eb7edfc5c16`.
The manifest must list exactly the seven runtime artifacts and match that digest;
the directory may contain no other files, directories, or symlinks. Missing
artifacts, Transformers or safetensors weights, cache metadata, and all other
extras fail closed.

This production ONNX pass2 pin is intentionally separate from
`crates/gaze-recognizers/benches/ner_models.toml`. That file remains the research
Transformers model matrix and is not the Davlan source of truth for the canonical
no-OPF runner.

At scorer initialization, stable provenance IDs are loaded from every committed
`crates/gaze-recognizers/embedded/*.toml` recognizer and from the model IDs in
`scripts/bench/no_opf_models.toml`. That file's `[builtin_source_ids]` declaration
adds built-in producer IDs only from committed ground truth; tests require every
declared ID to appear as a string literal in the read-only `gaze-recognizers`
sources. Its id-only `pinned_rule_*` tables add rulepack IDs registered ahead of
the detection change that ships them, so that change and its base measure under
one specification; the vocabulary is unchanged once the rule lands. Runtime
producer assertions never extend this vocabulary. An exact,
case-sensitive vocabulary match may skip only the protected-content reproduction
check; source-ID grammar, ordering, non-empty, and uniqueness validation still
apply. Missing, unreadable, malformed, or empty committed vocabulary inputs abort
scoring with a typed error.

## Outputs and verdicts

Generated artifacts are under ignored `target/bench-data/no-opf/<profile>/`:

| Artifact | Purpose |
| --- | --- |
| `scorecard-v4.json` | full schema-v4 scorecard, runner provenance, and identified scored/failed-closed populations per cell |
| `summary.md` | concise human-readable result, including side-by-side validator-backed and shape-only recall |
| `diagnostics.json` | per-language, per-label, validator-split, and per-negative-category diagnostics |
| `regression-status.json` | baseline-relative integer-count ratchet verdict |
| `release-readiness-status.json` | candidate-only absolute correctness verdict |
| `performance-status.json` | separately configured p95 `clean_ms` comparison |

The scorecard's `layers` block holds the generated agentic layers A
(identifiers in agentic surfaces), D (benign lookalikes) and R (the
repeat-value slice with its decoys), scored as separate
cells from `agentic_layers.py` under
`docs/reference/benchmarks/scored-labels-agentic.json`; `summary.md` appends
their totals and coverage grid. `--no-agentic-layers` skips them. The layers,
the held-out protocol and the rule gate (`agentic_layers.py gate`) are described
in [Agentic layers and the rule gate](../../docs/reference/benchmarks/README.md#agentic-layers-and-the-rule-gate).
Regression and release readiness below read layer C (`runs[]`) only.

`known_record_cells.py` generates layer K for the separate known-record oracle
arm only, never the main scorecard. Each probe pair gives a record that differs
from the text only in the way one match kind is for (`whitespace_flexible`,
`whitespace_case_folded`, `corroborated_single`), next to a benign twin with the
same record and shape. Kinds are derived after Gaze's own folding, which turns
NBSP-class separators into spaces before detection, so an NBSP copy is an exact
match. Such pairs, and the other pairs that exercise no probe kind, are typed
controls in their own buckets. Generator version 6 adds thirty-two normalization
control pairs across all four surfaces: fullwidth characters, interior ZWSP,
nonbreaking hyphens, and Unicode space separators in the declared record.
Half use the equivalent ASCII text to isolate private-term preparation.
The other half keep the same non-ASCII spelling in record and text, with gold
spans covering the original UTF-8 bytes. Every pair has a one-digit-off public
fixture reference as its benign twin. The pinned v6 corpus hash is
`ead514a882f8a19dfac18a7f94cbf706eaeee32e78cd2d54342b84a515246b56`.
Generator version 7 rebuilds the unlisted-name control with rare declared names
and superstring twins, and adds `control_uncorroborated_word_name` for given
names that are also ordinary words. It has 120 pairs; the pinned v7 corpus hash
is `9b2534a956edccb5d761db52d5eb6324c33b466576a436131eac27db3b4ab2d0`.
Generator version 8 adds `control_exact_unlisted_field_name` (coined declared
names as whole `contact` field values, with superstring twins) and the `core`
capture profile (bundled `core`, no NER or safety net). The capture writes the
core profile's record and scorecards to `<output>/core`. It has 122 pairs; the
pinned v8 corpus hash is
`61a56f5ea2c7cf920500aa587c84adb2cb1c4029c6ca7bcc90d7f167f4c78dc1`.
Generator version 9 keeps those 122 pairs byte-for-byte and appends 16
case-varied name/peer positives with no-gold twins. The two words in
“we will park here” are both eligible record hits, but neither is PII.
The pinned 138-pair corpus hash is
`b6876e99a34c116fe49f81fa460462902d15ca808a49819bc9263bda173b3dc2`.
The model-free tests pin all pre-existing v5 pairs byte for byte, including
their match kinds and buckets. Keep historical v5 results under their original
specification; compare each implementation against the same v6 cells.
The committed v5 history and attribution JSON are historical snapshots, not v6
measurements. Re-record both implementations with the v6 inputs before
displaying a new comparison. This input-only change publishes no v6 result. `python3 scripts/bench/known_record_cells.py`
prints the pinned manifest. `... known_record_cells.py prove --binary <clean_for_bench>
--policy <policy> --model-dir <ner> --contract v2 --cross-check --output <json>` scores layer K
three ways (no record, record with the default kinds, record with the probe kinds
on) and reports bytes per bucket. Its `kind_switch_effective` is false when the
binary ignores the per-request `record_match_kinds`.

The PR #724 proof used the Known-Record producer at #718 commit
`2be21a54ec925e13d5e8fec64182bfbe21cd703c`, whose `clean_for_bench` had SHA-256
`3f33b3528c705b97a3fa489fde12b98b96d253a30d3d311d73921ec8c7dd16cc`. It was built
on aarch64-apple-darwin with Homebrew cargo and rustc 1.95.0 (`59807616e`), which
ignore the repository's `rust-toolchain.toml` pin. Two separate builds from the
same checkout path produced that hash. From a detached checkout of that commit, run:

```bash
CARGO_TARGET_DIR="$PWD/target" /opt/homebrew/bin/cargo build -q -p gaze-recognizers --example clean_for_bench --features safety-net-nym --release
```

The hash depends on the checkout path and toolchain; a rustup 1.96 build
differs. Compare the proof's `binary_sha256` field rather than expecting a
byte-identical build elsewhere.

The aggregate-only oracle drivers `known_record_arm.py` and
`known_record_cells.py prove` require `--cross-check`. They retain their legacy
contract-specific experiment paths and cannot supply record-once gain evidence.
`known_record_arm.py --shipping-defaults --cross-check` scores the product's
default match kinds without per-request overrides. Its
`--baseline-only --binary-source-commit <main-sha>` mode uses main's own producer
and setup policy without a record. `known_record_shipping_gate.py` checks
retained five-layer reports, compares the full
no-record baseline scorecards to main, and reports per-class, per-match-kind
attribution. The committed [shipping result](../../docs/reference/benchmarks/known-record-oracle.md#shipping-default-gate)
shows the exact commands' aggregate outputs.

Regression and release readiness are deliberately independent. Regression uses
integer counts with zero tolerance and fails closed on missing, empty, invalid,
or population-mismatched candidates. Release readiness requires every candidate
cell to have no pipeline, restore, manifest, telemetry-agreement, or strict
rejection failures. The production candidate cell must additionally have no
leaked labeled bytes, uncovered entities, unscanned documents, residual suspects,
or redact actions. A full command exits nonzero for either correctness failure.

Every cell records sorted `scored_population.document_ids` and
`failed_closed_population.document_ids` plus a SHA-256 digest over each list.
Failed-closed entries also name the synthetic document ID, closed failure reason,
and closed stage; their reason/stage counts must reconcile exactly to the
failed-closed total. Regression comparison requires scored-set identity before
emitting any metric or per-label delta. A mismatch names the IDs added to and
removed from the scored set even when cardinality and gold counts are unchanged.

Schema v4 also carries additive validator diagnostics. The project-owned
`scripts/bench/validator_recall_probe` links the production `ValidatorKind`
implementations, runs the same rule floor with validators intact and with only
the validator fields removed in memory, and emits offsets/classes rather than
matched values. Each scored cell reports `validator_recall_by_label` with
side-by-side `validator_backed_recall` and `shape_only_recall`. The dataset block
reports a full available-population `validator_gold_census` with validator pass
and fail counts. Labels without an applicable validator say `not_applicable` and
use null pass/fail and recall fields, so not-applicable cannot be confused with a
measured zero. A document the pipeline refuses with a typed untransformable
error emits no output, so the probe reports no predictions for it: a refusal
never earns diagnostic recall, and the benchmark producer reports the refusal
itself as typed refusal evidence.

These fields define schema v4. Older schema-v3 artifacts remain readable for
diagnostic replay and their aggregate evidence is not rewritten. Because v3
does not identify each cell's scored set, however, it cannot pass the current
like-for-like population or per-label evaluability gates and cannot serve as a
v4 comparison baseline. Generate a v4 baseline with the current harness before
using those gates.

A quick result is always marked not release-ready because it samples the
population. Quick exits successfully when that incompleteness is its only
readiness failure, but any observed correctness failure still exits nonzero.

Performance compares `timing.clean_ms.p95` with
`--performance-tolerance-percent` and is informational by default. Add
`--performance-gating` only for an explicitly reviewed performance gate.
Warmup count, measured-repetition count, every discarded warmup sample and its
outcome, and external process/model cold-start-to-first-validated-response are
recorded in `runner_provenance`. Warmups are timing-only: their pipeline and
correctness outcomes never abort or contribute to the scorecard. Each document is
counted exactly once in the scored pass. Cold start is separate from Rust response
timing.

## Baseline acceptance

Baseline replacement has three guards: a full profile, an exact review
confirmation, and a release-ready candidate. Replacing an existing file also
requires a regression-clean comparison against that same file.

```bash
uv run --project scripts/bench python scripts/bench/run_no_opf_benchmark.py \
  full --no-download \
  --compare-baseline target/bench-data/no-opf/baseline.json \
  --accept-baseline target/bench-data/no-opf/baseline.json \
  --accept-baseline-confirm I_HAVE_REVIEWED_FULL_RESULTS
```

Review `scorecard-v4.json`, all three status files, and `diagnostics.json`
before using that command. Quick results and failed candidates can never
replace a baseline.

To initialize a baseline only when the target does not yet exist, omit
`--compare-baseline` but keep the full profile and exact confirmation. The
runner refuses to overwrite an existing file through this initialization path.

## Publishing a release scorecard

Every release measures its own tree and updates the single benchmark document.
After a full run on the release commit:

```bash
python3 scripts/bench/bench_json.py compress \
  target/bench-data/no-opf/full/scorecard-v4.json \
  docs/reference/benchmarks/scorecard-vX.Y.Z.json.gz
uv run --project scripts/bench python scripts/bench/render_benchmark_doc.py \
  --scorecard docs/reference/benchmarks/scorecard-vX.Y.Z.json.gz \
  --version vX.Y.Z \
  --machine "<CPU, cores, RAM, OS and build>" \
  --append-history
```

`render_benchmark_doc.py` appends one release-keyed row to
`docs/reference/benchmarks/release-history.json` and re-renders the generated
sections of `docs/reference/benchmarks/README.md` (headline table, charts,
history). `--machine` is required: the scorecard schema does not capture the
host, so it is the one hand-carried reproducibility field. A scorecard produced
from a dirty tree is refused.

Provenance a released row cannot omit — the corpus `sha256` and its per-component
digests, the evaluated population, and every pinned model bundle — is validated
on the way in and again when the history file is loaded. A missing one is a hard
error, never an `n/a` cell: a published number that names no evidence is worse
than no row at all. The renderer contract tests bind that shape to a real
harness scorecard committed at `scripts/bench/fixtures/real-scorecard-v4.json`
(see `fixtures/make_real_scorecard_fixture.py` for its provenance and how to
re-derive it after a schema change).

`--check` re-renders from the history file and fails if the committed document
has drifted. It is stdlib-only and needs no corpus, model, or network, so it
runs on every pull request in `.github/workflows/docs.yml`:

```bash
python3 scripts/bench/render_benchmark_doc.py --check
```

The same run writes five dataset panels through `readme_byte_panels.py`.
`readme-byte-panels.json` pins tagged Gaze receipts; `comparison.json` and
`their-benchmarks.json` retain competitor byte counts. Each panel uses byte-micro
F2, `5*TP/(5*TP+4*FN+FP)`, with leaked bytes beneath each bar. The renderer writes
light and dark SVGs under `docs/assets/benchmarks/` and an evidence table with
refusals and leaked-on-all-processed bytes. `--check` fails on drift or when the
panel set omits the latest measured release from any dataset.

`readme_byte_measurements.py` captures each signed tag's binary once per dataset,
using its own setup policy, then replays the private record for scoring. Its
aggregate receipt records commands, hardware, binary and policy digests, model
manifests, input hashes, and record hashes. External document text and prediction
spans stay private. The current panel refresh covers only v0.16.0 and v0.17.0.
The v0.16 baseline reuses its retained byte counts with their original provenance.
`readme_byte_panels.py --reuse-v016` derives those receipts without inference.
Pre-receipt competitors keep †; unmeasured tools have no bar or N/A slot.
Historical character scores remain in `release-char-level.json` and its evidence.

## Policy-matrix enumerations (base binary vs head binary)

Three model-free scripts drive two `gaze daemon` binaries over the #3708 IBAN
document set (`iban_trailing_word_enumeration.documents()`, 55,536 synthetic
documents) and compare the two per document. Each records both binaries'
SHA-256 and refuses identical builds; run them against immutable copies.

- `iban_trailing_word_enumeration.py` — the IBAN-plus-trailing-word contract:
  per-document IBAN view and raw residue under the bundled locale packs.
- `family_action_policy_matrix.py` — ten arms (five payment-family policies
  x two locales); every changed document must be `family-derived` or
  `family-residual`, `lost_bytes` must be 0.
- `family_action_full_matrix.py` — every `Action` value on every axis the
  family derivation reads: `custom:iban` x `custom:credit_card` in
  {tokenize, redact, generalize, format_preserve, preserve, unset}, default in
  {tokenize, redact, preserve}, family rule in {none, preserve, tokenize},
  two locales: 648 arms on the family-capable subset plus a seeded 1%
  control. Scores the bytes that leave the process (IBAN 4-grams surviving
  after every replacement shape is blanked), never manifest arithmetic, and
  fails on any document whose head leak exceeds its base leak. Every changed
  document is written per arm with its transition to a gzip JSONL next to the
  report. This is the acceptance bar for any change to how a policy action is
  chosen: a rank-monotone derivation is not a byte-monotone one (review of
  PR #624 found 872 regressed documents behind a `redact` arm the ten-arm
  matrix did not have).
- `policy_regex_collision_matrix.py` — the policy REGEX custom-recognizer
  family contract: four regex rules (an equal-precedence tie
  family, a precedence family, a `mandatory_anchor` family, an `email`-class
  rule beside the bundled `email.global`) under collision {on, off} x member
  action {tokenize, redact, preserve} x default {tokenize, preserve} x
  bundles {none, core+locale-de, core+locale-en}: 36 arms over a synthetic
  set plus the pinned Dataiku en/de holdout (`--holdout`). Scores per expected
  span the manifest bytes AND whether the raw value survives in the clean
  text; `lost_bytes` and `lost_values` must be 0, every collision-off and
  preserve-member arm must be byte-identical (pins that the fix moved no
  conflict winner), and every changed document must be `family-derived` or
  `family-strictest-member`.

All seven daemon enumeration runners use `checked_daemon_batch.py`. A batch
must exit successfully and return exactly one shaped success per request ID;
refusals, missing responses and malformed output fail the measurement. Valid
out-of-order responses are joined by ID. The bounded transport requires POSIX
pipes and uses LF framing, preserving Unicode line separators inside JSON.

The [checked-batch replay receipts](fixtures/checked-daemon-batch-evidence.json)
pin historical binary builds, input sources, replay counts and test results.
`replay_enumeration_proof.py` keeps today's scorer and checked transport while
loading a hash-verified historical IBAN input generator. Its arguments are
`SCRIPT INPUT_COMMIT INPUT_SHA256 BASE_BINARY HEAD_BINARY OUTPUT`, followed by
the script's optional arguments. The receipts retain an independent discrepancy
in the published PR #624 review result without rewriting its provenance.
The [historical review annotation](../../docs/reference/benchmarks/family-action-review-history.md)
keeps the superseded published total beside both replay results.

Collateral random-prefix, corpus-parity, containment and residual-count claims
cannot be reproduced by these scripts alone: their exact one-off counting
harnesses or input/policy receipts are not pinned beside the claims. The
inventory records these limits; their existing published provenance is retained.

## Model-free verification

Normal CI runs only the locked Python tests:

```bash
uv run --project scripts/bench python -m unittest discover -s scripts/bench
```

CI does not download models or run either benchmark profile. The authoritative
full model run and baseline/error-bucket analysis belong to A6.

## Freeze the benchmark specification

`benchmark_spec.py` resolves a portable manifest whose `gaze-benchmark-v1:<sha256>`
ID hashes the measuring inputs. It binds the full corpus digest, generated
corpus and generator version, seed, scored-label contracts, measuring source
bytes, the effective source-ID vocabulary used by response validation, record
schemas, canonical document descriptors, measuring runtime, and execution protocol.
`benchmark-protocol.json` declares that protocol. The
[initial full-population manifest](../../docs/reference/benchmarks/specifications/ae74d9a02195d3c60b5fe8bc8b0eb984e6926f390fad0ad624958e86577d9edb.json)
is preserved under its content hash. The
[previous admission specification](../../docs/reference/benchmarks/specifications/d0010b6f71ecd9481700895eb439448fc166a76f9a6c31168f2b746125fdb2f0.json)
binds the effective validation vocabulary and executing-source admission checks.
The [qualified-runtime specification](../../docs/reference/benchmarks/specifications/d19a7b56c45899d1d91fe470db0f1e0de8b31540c7ede989ed53105d61a9bdf1.json)
also binds the qualified runtime and canonical document descriptors.
The [capture-reuse specification](../../docs/reference/benchmarks/specifications/0635170f7142114d6b666e65945a194c0041cfa61e685dfee6f6c3c9bc56900b.json)
binds native-capture reuse admission. The
[bounded-reuse specification](../../docs/reference/benchmarks/specifications/5b09cd287f0453aadc605a8136219378b56bacdfe4eb57a49bc01b53d9c785be.json)
also includes the bounded inference-equivalence and key-mutation tools in the
measuring source closure. The
[refusal contract specification](../../docs/reference/benchmarks/specifications/8ac741d84038b62a6e7fe6d89fd47195d44eb66d954ceb9bee4ada41070c0742.json)
also binds complete typed refusal evidence from pinned producers and the versioned refusal gate.
The [pipeline-producer specification](../../docs/reference/benchmarks/specifications/c34bc8b6e52ecf1aabf37041d901742a508a506e68ba0e9789ba00f67b3770e2.json)
pins the pipeline's typed refusal producer, `gaze-pipeline-typed-refusal-v1`.
The [field-labelled record-ID specification](../../docs/reference/benchmarks/specifications/46e98b98074e3ae9735fbd6b46990ed6f34b39ec01346e56f6d15fac64599ce1.json)
differs from it only in the validation vocabulary, which adds the field-labelled
record-ID rules `customer_id.field`, `employee_id.field` and `record_id.field`.
The [generator v31 specification](../../docs/reference/benchmarks/specifications/f40ee93555008dd3c722e80f72112da50f21415a5bdbad7ed0d7973860f32068.json)
adds generator v31's prose credential cells.
The [JSON structure census specification](../../docs/reference/benchmarks/specifications/009210b045af6d35139d7f8a5961316d852c136335641ddd5dae6ed55ffc9f10.json)
differs from it only by adding `json_structure_census.py` to the measuring closure.
The [known-record v7 specification](../../docs/reference/benchmarks/specifications/50cbff0d4b72e27443a0821d24f3e52abfe10f76e1461120e06c84df3460b71f.json)
differs from the JSON structure census one only in the `known_record_cells.py` and
`known_record_arm.py` digests: known-record cell generator v7, which reads
the generated English name-word dictionary. That dictionary is a crate asset,
not a harness input; the pinned v7 corpus hash, not the specification, detects
any change to it.
The [capture-closure specification](../../docs/reference/benchmarks/specifications/0ab3d4fd1c56b40e6248fd718aa4838327dc551c50351cacb80a1b116855cbf0.json)
adds `capture_closure`, which makes per-layer sub-specifications possible (see below).
The [comma-address specification](../../docs/reference/benchmarks/specifications/bf210cfc9d84d50a740b0536992466edd593237ab61b548d9207ce03892aa609.json) adds comma-separated address and benign table cells.
The [prose record-ID specification](../../docs/reference/benchmarks/specifications/b75c0525a54b518f896f859c850f5ef075fa7455002529e4cc93e0911e2c1a12.json) adds generator v33's prose ID cells and pins their rule IDs. Identical values appear as personal logins, release tags and software counters.
The [core-profile specification](../../docs/reference/benchmarks/specifications/6f19bc591b57cc328a818d609eb8e250002cf8627cde2f2d2fcd951f929438bb.json)
differs from it only in the `known_record_cells.py` digest: cell
generator v8, which defines the `core` capture profile policy. The per-profile
capture loop lives in `scripts/ci/known_record_normalization_capture.py`,
which the specification does not cover; each K `capture.json` pins it in
`arm.harness`.
The [panel specification](../../docs/reference/benchmarks/specifications/84c078c16b5fe64ec8cd6f3a2357bdb29bb049302d3dad1737a5a421fd79ee9e.json) adds the report-only `report_metrics.py` and `heldout_panels.py` digests. Neither script changes a capture or layer sub-specification.
The [identity-checker specification](../../docs/reference/benchmarks/specifications/6f2f8158ea957b4a6c7c6eec45abd0f0b9a02747e2e9b1afb8e4b6b944aaf2a6.json) changes only the identity checker relative to the panel specification. A missing clean timing excludes the pair from latency, not from identity comparisons.
The [K v9 specification](../../docs/reference/benchmarks/specifications/e0a171dc1281049687dd0c12ce9c9cacc76500b9671dfde98ce67da6a10f2dfd.json) changes only `known_record_cells.py` for K v9. C/A/D/R capture inputs and layer IDs are unchanged.
The [Linux reuse specification](../../docs/reference/benchmarks/specifications/10370312be79e9cac1520f1dd6df77023f18b0e0de45a878d383d703d6930cc0.json) updates Linux cache resolution and cache diagnostics. The changed capture code gives C/A/D/R new layer IDs without changing their populations.
The [built-in rule certification specification](../../docs/reference/benchmarks/specifications/f18c03a980243ab1a107d3c772c29c14a03157ce9c224f72028f99b717f91e53.json) adds certification for isolated built-in rule changes measured against the exact main predecessor. Only the certifier digest changes; all four layer IDs bind it.
The [Darwin inventory specification](../../docs/reference/benchmarks/specifications/db362ba5e402ff9ae9b9025df7333063fad6b1a3ba0240e263404986b7a24ad8.json) adds a fresh-capture Darwin inventory for the [same populations](../../docs/reference/benchmarks/specifications/531d32da294d111ccf38e192d3c8bfce8027559051acde546cf848c192a24911.json). The opt-in inventory resolves Mach-O imports under every reachable run-path context for each executable. It does not observe dyld loading these images or qualify a capture for cache reuse.
The [v35 harness](../../docs/reference/benchmarks/specifications/8ebecde1bcf20d995a78ce02eb9853797eca95b37506ef176e9aff497f07bd68.json) combines the filelock update with the declarations-only comparison in the [offline private-parts driver](private_parts_fixtures.py). The C/A/D/R capture does not use that driver.
The [v36 specification](../../docs/reference/benchmarks/specifications/81bfe8f3ac2eb77c3ee342253d0d658bb86cc5a958a37f5a37d3c39beb2451e4.json) adds credential disclosures and counterweights to that harness.
The [v37 specification](../../docs/reference/benchmarks/specifications/d42c890b848d1e4a12072ecece18326617b9091d3e4e0c6f4d765c9b167b118e.json) adds the [German clinical cells](../../docs/reference/benchmarks/specifications/3eb677f82ed077611f6d13d26035623e8670a8b09f11636bcd31a76c7f6e7c48.json). Both sides use all families. The comparison applies only to the combined change.
The [PDF output specification](../../docs/reference/benchmarks/specifications/9456bac8c272120a7df042ad1e1c33cde5b006d65e6b7c65e48d53f7dfaaf24d.json) only adds the `pdf_document_layer.py` digest. That script is outside the capture closure, so all four layer IDs are unchanged.
The [separator specification](../../docs/reference/benchmarks/specifications/54c9ed7a553a06e1c88389a396df8a90d4c67a0f29a9e681bd3e5bdec3d20447.json) adds 4,074 escaped separator records per partition, with separate HTML templates for dev and test, to the PDF output specification. The [v37-pinned PDF specification](../../docs/reference/benchmarks/specifications/66835f6125e3dd0339c93354bb86eb448c027104bcd390ec923b3567cc68f6b6.json) pins the PDF corpus and its non-PDF controls to the generator v37 records, so the new cells leave the PDF layer unchanged; all four layer IDs are unchanged. See the [two v37 parents](../../docs/reference/benchmarks/README.md#escaped-identifier-separators-generator-v38).
The [compiler identity specification](../../docs/reference/benchmarks/specifications/e69d2a576acf21f0a0a45ee7e4f4da03ce7260968eff05b70727a72392387772.json) adds the [compiler identity checks](../../docs/reference/benchmarks/specifications/9a60a71863c84a6353fa255e86b91445256c40978681e8cf4d2cdcf419039031.json) to that harness. The populations and scoring contracts stay the same.
The [current specification](../../docs/reference/benchmarks/specifications/c9f8440f9fc36c1ee4b40bd2dee866f175e34d4b264b2fc811c24a6b00be5461.json) changes only the `pdf_document_layer.py` digest: the script now also scores image output. All four layer IDs are unchanged.
Previous manifests retain their original identities.
Preserve old manifests when the specification changes. Binary, policy, models, host,
and measured Git revision remain subject provenance. Changing those subject
inputs does not itself change the benchmark specification.

Resolve the manifest without running detection:

```bash
uv run --project scripts/bench python scripts/bench/benchmark_spec.py \
  --dataset target/bench-data/dataiku-en-de/test.parquet \
  --seed 20260710 --output target/benchmark-spec.json
```

Both capture drivers attach this manifest to new scorecards. Observation
headers bind its ID; re-scoring preserves it.

### Per-layer sub-specifications

`capture_closure` lists the harness files that can reach the C/A/D/R layers:
the static import closure of the capture, replay, gate and certification entry
points (`run_no_opf_benchmark.py`, `rescore.py`, `rescore_past_release.py`,
`agentic_layers.py` and `benchmark_certification.py`), plus every benchmark JSON
file, `pyproject.toml` and `uv.lock`. Imports inside functions count. The
resolver refuses imports it cannot follow: relative imports, imports of a bench
subpackage, and runtime loaders such as `importlib.import_module` or
`spec_from_file_location`. The one `exec` in the closure,
`dictionary_sequence_generators.py`, runs retained sources pinned by SHA-256.
`benchmark_spec.layer_specs()` derives one `gaze-benchmark-layer-v1:<sha256>`
sub-specification per layer from the manifest. Each one binds the shared
measuring semantics: seed, record schemas, protocol, validation vocabulary,
measuring runtime, scored-label contracts and the closure's file digests. It also
binds that layer's own inputs: the corpus digest for C; for A, D and R the
generator manifest and generated-label contract. Every layer binds its own
canonical population.
Harness files outside the closure, such as the known-record K and B tools, change
the full ID but no sub-specification. The generator cell modules stay in the
closure because the gate imports constants from them, so a cell change still
changes every sub-specification. Manifests without `capture_closure` bind every
harness file. Today every consumer compares the full per-layer map; the split
lets reports say which layer an input change reaches.

New captures record `runner_provenance.machine`: digests of the OS build and the
CPU identity (`sw_vers` and `sysctl` on macOS, `lscpu` without clock speeds on
Linux). The gate treats it as part of the comparison identity, so base and
candidate captured on different machines, or a new capture against one that
predates the field, report `not_comparable` with `capture_machine`. Any single
machine qualifies, including an orb that captures both sides; the shared bench
Mac lease only reserves that Mac.

`agentic_layers.py gate` requires equal sub-specifications for every measured
layer and refuses a difference with `benchmark_spec_mismatch`. Full IDs may
differ only outside the closure. Certification and history admission still
require the executing full specification. Legacy records
remain readable with their original metrics, but an unproven specification
cannot certify a candidate or become a row under the current specification.
Archived comparisons between legacy artifacts remain available for their
original ledgers. They do not establish current-specification evidence.

### Qualified scoring runtime

The qualified measuring runtime is CPython 3.13 with Unicode 15.1.0 and
`pyarrow==23.0.1` from `uv.lock`. Use the prepared Anvil environment or
`uv run --project scripts/bench --python 3.13`. The manifest binds the Python
implementation, major.minor version, Unicode table version, and installed
PyArrow version. Patch releases do not change this runtime identity.
Resolution, both capture drivers, record writing, replay, and admission refuse
runtime drift with a value-free error. Detector and model runtimes remain
subject provenance.

The scorer and replay use CPython's `re`, `unicodedata`, string classification,
JSON, TOML, byte encoding, hashing, and numeric/statistics behavior. Unicode
categories and names affect word-boundary gold-gap credit. The canonical corpus
loader additionally uses PyArrow's parquet reader. Other imports in this path
handle collections, process scheduling, files, or subject execution. They add
no separately versioned scoring dependency. Locale and time affect provenance,
not gold or predictions. Locked package bytes alone do not bind these stdlib
semantics; the measuring runtime identity supplies that binding.

### Measuring input boundaries

The full C/A/D/R path reads these measuring inputs. `benchmark_spec.py` binds
them before certification and history admission.

| Reader | Runtime input | Binding |
| --- | --- | --- |
| `dataiku_en_de_gaze_bench.load_documents` | Pinned Dataiku parquet | Verified dataset hash and composite corpus digest |
| `run_no_opf_benchmark.load_negative_documents` | Committed negative JSONL | Composite corpus digest and full document inventory |
| `agentic_layers.prepare` | Generator Python, cue vocabulary JSON, generated-label contract | Source hashes, vocabulary file hash, generated corpus digest, and contract hash |
| `gaze_bench_score.load_committed_source_id_vocabulary` | Embedded recognizer IDs, collision families, builtin IDs, and model IDs in TOML | Sorted effective vocabulary from the same loader |
| `scorecard_record` | Trace-lineage vocabulary JSON and record schema | File hash and readable schema versions |
| Scorer and replay | Scored-label contracts, Python modules, `pyproject.toml`, `uv.lock`, and qualified runtime | Contract and source hashes, runtime identity checked against the executing process |
| Capture drivers | `benchmark-protocol.json` and execution parameters | Protocol fields, profile, seed, warmups, repetitions, and producer capture mode |
| Canonical document inventory | Gold spans and labels, UTF-8 lengths, layer, language, region, source, negative category, and cell | Per-layer descriptor digests resolved from canonical inputs and verified on every record |

Binary and validator executables, policies, policy dependency files, model
checksum manifests, model bundles, and observation-environment values are subject
inputs. Their identities belong to capture provenance and the comparison gate.
The TOML vocabulary above is a measuring input even when declared next to a
subject model or detector. Changes to other detector TOML fields do not change
the specification.

Retained records, scorecards, cache entries, policy deltas, and execution receipts
are evidence inputs. Admission verifies their pins and semantic bindings.
The optional dictionary-sequence extension has its own retained generator
identity and is outside this full C/A/D/R certification protocol.

## Certify the integrated candidate

`benchmark_certification.py` checks a manifest against an explicit candidate
commit and required mechanism list. It verifies pinned files, the complete
C/A/D/R document inventories, both v2 and v1 replays, gate results, mechanism
policy deltas, and the same integrated candidate binary for every mechanism.
Before replay, the checker resolves the full specification from the executing
checkout and canonical corpus. Changed source files, added or removed files,
changed vocabulary, or a different protocol refuse with `harness_spec_mismatch`.
Admission compares each base and candidate record with the canonical descriptor
digests. Self-consistent edits to gold or metadata cannot retain certification.
Both producers persist a capture discriminator in the record header and original
scorecard. Only `canonical-once` with the original v1 corpus contract and the
committed generated contract can certify gain or mechanism pairs. Independent
`--cross-check` captures refuse, including those captured under v1.
The checker reconstructs both contract scorecards and gates those reconstructed
objects. Supplied cards must match every reconstructed field, including policy
dependencies and model bundles.

The canonical Dataiku holdout must be readable. If it lives outside the default
harness cache, pass `--dataset /path/to/test.parquet` to certification or history.
Admission reads the corpus without running detection or downloading data.

A sampled population, missing contract, stale candidate, missing mechanism,
or failed gate refuses certification. This command does not schedule merges
or admit incremental evaluation.

The JSON manifest has this structure. Replace every placeholder with measured
evidence. All file pins are relative to the manifest directory and contain
`file` and `sha256` fields. A scorecard pin hashes its stored bytes, including
compression when present.

```json
{
  "schema_version": 1,
  "kind": "full-benchmark-certification",
  "candidate": "<exact integrated commit>",
  "benchmark_spec": "<resolved manifest object>",
  "gain": {
    "base": {"capture": "<pin>", "record": "<pin>", "contracts": {"1": "<pin>", "2": "<pin>"}},
    "candidate": {"capture": "<pin>", "record": "<pin>", "contracts": {"1": "<pin>", "2": "<pin>"}}
  },
  "mechanisms": {
    "<required mechanism>": {
      "base": {"capture": "<pin>", "record": "<pin>", "contracts": {"1": "<pin>", "2": "<pin>"}},
      "candidate": {"capture": "<pin>", "record": "<pin>", "contracts": {"1": "<pin>", "2": "<pin>"}},
      "policy_delta": "<pin>"
    }
  }
}
```

```bash
uv run --project scripts/bench python scripts/bench/benchmark_certification.py \
  target/certification.json --candidate "$(git rev-parse HEAD)" \
  --required-mechanism nym-safety-net
```

Repeat `--required-mechanism` for every policy delta required by the change.
Declare that list during review; the checker requires exactly those entries.
The `capture` pin names the original runner scorecard. Its execution sidecar
is verified before either contract replay is admitted. A pass binds the exact integrated commit and the certification manifest hash.
The full release benchmark remains a separate release requirement.

## Resume release history off the PR path

`benchmark_history.py` writes a plan and an independent ledger under an explicit
output directory. It leaves all committed per-version history ledgers intact.
The default selection is the current and previous release. `--older` adds
optional older subjects. An older failure records `unavailable` and cannot
block a complete required pair. This is an explicit batch command; it does
not install a background scheduler. Every displayed available row is revalidated
on resume, including retained optional releases outside the selected jobs. Hash
checks and replay reconstruct their metrics without executing optional backfills.
Invalid artifacts or removed plan entries render unavailable. Only current and
previous determine `required_complete`.

The plan contains the resolved `benchmark_spec` object, `current` and `previous`
version strings, and a `releases` array. Each release has these fields:

- `version`: the displayed release, such as `v0.18.0`.
- `args`: an argument array for `rescore_past_release.py`, including
  `--release-root`, `--build`, `--binary-profile`, `--configs`,
  `--agentic-layers`, and the subject's policy and model options. Do not include
  output, sampling, or independent contract-capture flags.
- `subject`: the pinned `revision`, `binary_sha256`, `policy_sha256`, and
  `model_bundles` array from the intended subject. These fields must equal the
  captured provenance. They prevent a resumed job from accepting another
  subject at the same local paths.

[`generator-v29.json`](../../docs/reference/benchmarks/history-plans/generator-v29.json)
is the combined plan for structured input (v26), invisible separators (v27/v28)
and issuer credentials (v29). It pins v0.17.0 and v0.16.0 with their tag
revisions, policy hashes and model bundles. Copy each release policy to
`target/history-releases/policy-<version>.toml` and check out each tag at
`target/history-releases/<version>`. Each `binary_sha256` is pinned from a
producer build of its tag with `CARGO_TARGET_DIR` unset; that build is the
`subject_build.build` receipt, and no measurement is admitted against an
unpinned or different binary. The measured result is
[`history-generator-v29`](../../docs/reference/benchmarks/history-generator-v29/history.md). Re-resolve `benchmark_spec` after any harness
change and assert the recomputed object equals the committed plan's spec.
A history dry run alone does not establish that equality. The combined corpus
is not comparable to the standalone detection branches' earlier captures.

[`generator-v30.json`](../../docs/reference/benchmarks/history-plans/generator-v30.json)
keeps those subjects and arguments on the v30 specification, whose invisible
card twins carry no phone-shaped group. The `gaze setup` policy of v0.16.0 did
not yet bundle `secrets`; rebuild each release policy from its tag's setup
template and check its pinned hash. The measured result is
[`history-generator-v30`](../../docs/reference/benchmarks/history-generator-v30/history.md).

First inspect the plan without inference. Then execute only missing jobs:

```bash
uv run --project scripts/bench python scripts/bench/benchmark_history.py \
  target/history-plan.json --output target/history-current-spec
uv run --project scripts/bench python scripts/bench/benchmark_history.py \
  target/history-plan.json --output target/history-current-spec --execute
# Run older backfills separately, outside the PR critical path.
uv run --project scripts/bench python scripts/bench/benchmark_history.py \
  target/history-plan.json --output target/history-current-spec --execute --older
```

Each release is captured once. Every contract comes from that record. Resume
verifies the saved artifact hashes, record population, specification, and subject
pin before skipping a completed job. It binds the original capture and both
contract scorecards to that record, then reconstructs their metrics and provenance.
A mixed set from different subjects stays unavailable on first admission and resume. A changed specification requires another
output directory. `history.json` retains original evidence hashes;
`history.md` renders measured and unavailable rows through the history renderer.
Only a complete current/previous pair under one specification satisfies the
synchronous history requirement. Optional older rows keep their original
specification and provenance. Never copy their metrics into a new specification.


### Response-validation adapters

Every capture writes `response_validation` in the observation header and original
scorecard. The observation cache key includes the same adapter. It records the
manifest actions and composite source-ID mode used to accept responses.
Certification requires the current adapter for every gain and mechanism arm.
Missing or incompatible adapters refuse with `response_validation_mismatch`.

`rescore_past_release.py --manifest-actions tokenize` supports the manifest
protocol shipped by v0.14.0. It cannot certify an integrated candidate. History
jobs must declare `response_validation` explicitly for each release, alongside
`subject` and `args`. `benchmark_spec.RELEASE_PROTOCOLS` lists the supported
release protocols: v0.14.0 uses `LEGACY_VALIDATION`; v0.15.0, v0.15.1, v0.16.0,
v0.17.0, and v0.18.0 use `CURRENT_VALIDATION`. Unknown releases refuse until their
protocol is registered. Current and previous releases each use their own declared
protocol. History rows retain and display the verified adapter on resume.

The CLI audit covers `--manifest-actions`, `--cross-check`, `--scored-labels`,
and `--agentic-scored-labels` in the full capture drivers. The generated-only
`agentic_layers.py measure` driver also records `--split-composite-source-ids`.
Its `--vocabulary-root` selects the release vocabulary whose commit is recorded
as `binary_commit`; generated-only evidence cannot certify a full population.
Other CLI options select inputs, populations, execution budgets, or outputs.

Run the synthetic runner regressions without a benchmark capture:

```sh
anvil run -- uv run --project scripts/bench python -m pytest scripts/bench/test_benchmark_admission.py -q
```

After committing the changes, run the admission mutations:

```sh
anvil run -- uv run --project scripts/bench python scripts/ci/check_benchmark_admission_mutations.py
```

Each mutation removes one binding and requires an executed assertion failure.
`target/mutation-admission-receipts.json` pins the committed baseline and every
mutation log. No detector benchmark runs during these checks.


### Source qualification and retained response evidence

Certification and current-spec history require a producer-owned `subject_build`
receipt for every arm, including uncached captures. The normal current runner
builds its subject. The release driver uses `--build --release-root <checkout>`;
Cargo's returned executable is measured, including when a Cargo configuration
changes the target directory. The receipt binds its SHA-256, profile, configs
and explicitly requested Cargo features
to the clean source revision checked before and after the build. Admission checks
those fields against both the original record and the capture.

Current and past-release builds share the config requirements in
`subject_build.py`. The measured checkout must declare each requested config in
its example source and every required feature in its own Cargo manifest.
The v0.14.0 Kiji arm requests `safety-net-kiji`; the v0.15.0 through v0.17.0
`policy-file` arms request `safety-net-nym`. Nym and OPF diagnostic arms request
their respective features too. No feature is inferred from the current checkout
when building an older release. Receipts missing the feature list, or declaring
a list inconsistent with their configs, require recapture. Cache identity also
includes the requested features. These are explicit feature flags; Cargo's
default and transitive features remain defined by the pinned target manifest.

`--skip-build`, release `--binary`, and generated-only external binaries remain
exploratory captures. They cannot certify or enter current-spec history.
An explicit `CARGO_TARGET_DIR` also prevents source qualification and cache reuse.
A filename, a binary digest and a checkout revision alone do not qualify a build.
Cached observations retain their original receipt; a hit must match the freshly
built executable and pass admission again.

Records retain numeric manifest bounds and canonical classes, without text or
replacement values. Replay checks manifest/trace agreement under the declared
adapter and rejects contradictory runner options. Relabelling a legacy record
cannot turn a response the current validator refuses into admissible evidence.
Records with adapter declarations but without this evidence require recapture.

For a compiler comparison, use one clean measuring checkout and one isolated
subject checkout per compiler. Run `rescore_past_release.py` with `--build
--binary-profile release --no-cache --agentic-layers --configs policy-file`
and each subject's setup policy. Set `RUSTUP_TOOLCHAIN` to the subject pin and
`RUSTC` and `RUSTDOC` to its absolute `rustup which` paths. Add
`--identity-key-file <private-file>` on both sides, using the same 32 random
bytes. Do not commit the key. This mode builds the validator from the subject,
not the measuring checkout. It writes `full-response-identity.json` alongside
the ordinary observations. Compare the entire `layers` objects for equality
under the same registered specification. They commit to each full response,
including refusals, before compaction. Only numeric `timing.clean_ms`,
`timing.restore_ms`, `timing.post_policy_scan_ms` and `timing.total_ms` are
normalized; arrays retain order and null remains distinct from absence. The
receipt also binds each side's tools, executables and observation file. Replay
each observation file under v1 and v2; equal totals alone do not prove identity.

The existing committed v0.14.0, v0.15.0, v0.15.1, v0.16.0 and v0.17.0 ledger rows
have no specification identity. Their historical metrics and provenance remain
intact; none qualifies for current-spec comparison. All five need a `--build`
recapture under the current specification to become available there. Keep
`--manifest-actions tokenize` and `LEGACY_VALIDATION` for v0.14.0; use the current
adapter for v0.15.0 through v0.17.0. No old receipt is inferred or backfilled from
a binary path. Resumed current-spec jobs that lack qualified evidence render
`unavailable`; optional older recaptures stay off the PR critical path.

### Model-free test build guard

Pytest installs an audit hook for registered Cargo proxies and toolchain paths.
An inherited `PYTHONPATH` installs the same hook through `sitecustomize` in
Python children and grandchildren. Cargo and `rustup run ... cargo` PATH shims
also deny build, test, check, run and unknown commands in shell children.
Only metadata, new, version and help are allowed. The producer regressions use
synthetic tools, including the actual validator, current runner, historical
dataiku, openpii and safety-net helper calls; they start no native build.

This protects against misplaced build mocks, not hostile code. A child that
strips the guard environment or disables Python startup with `-I` or `-S` loses
the audit hook; PATH shims still apply if retained. Arbitrary native launchers,
absolute tools launched from non-Python children, renamed/copied tools and
separately created minimal environments are outside this guard. Synthetic Cargo
fixtures outside registered proxy/toolchain locations are intentionally allowed.
The legacy standalone dataset helpers produce no qualified build receipt and
cannot certify through current capture admission.


## Reuse a past-release capture

`rescore_past_release.py --build --release-tag v0.17.0 --configs policy-file
--policy <policy> --binary-profile release` can reuse an exact native capture.
The tag must resolve to the measured checkout. The producer rebuilds or checks
its binary through Cargo and verifies its receipt before looking up observations.
A hit runs neither the subject nor the detached validator. Every model file,
policy dependency, corpus, runtime closure, binary, feature set, specification,
and execution parameter must match. Use `--cache-dir` to choose the private
cache, or `--no-cache` to require execution.

Source inspection finds the supported producer on v0.15.0, v0.15.1, v0.16.0,
and v0.17.0. This is source eligibility, not native qualification of those releases.
v0.14.0 has no `policy-file` producer. Config-specific model defaults, external
binaries, missing tags, dirty inputs, unsupported runtime closures, and legacy
records without a complete key remain uncacheable. Other configurations can
still execute fresh through the existing driver.

Keep `release-capture-key.json`, `run-evidence.json`, the original capture
scorecard, and its observation record together. These private files bind the
original measurement revision and time. Renderers admit replay only after
checking those bindings and reconstructing the metrics. Release admission requires
a full C/A/D/R population from a canonical capture. Derived contract
scorecards use the original capture's execution evidence. Publication does not
re-inventory the publication checkout or restamp a measurement. Freeze the
measurement checkout before generating publication changes in another checkout.
Never manufacture a key for a legacy record.

Run source-only admission mutation probes after committing:

```bash
uv run --project scripts/bench --python 3.13 --group comparison-test \
  python scripts/ci/check_past_capture_mutations.py
```

Native qualification is scheduled separately on the benchmark machine. From a
clean measuring checkout, with a prepared tagged release checkout and that
release's own setup policy, run the same arguments twice with separate outputs:

```bash
uv run --project scripts/bench --python 3.13 python scripts/bench/rescore_past_release.py \
  --release-root "$RELEASE_ROOT" --release-tag v0.17.0 --build \
  --binary-profile release --configs policy-file --policy "$RELEASE_POLICY" \
  --agentic-layers --dataset "$BENCH_DATASET" --warmups 1 \
  --cache-dir target/release-reuse-cache --output target/release-fresh/capture.json
uv run --project scripts/bench --python 3.13 python scripts/bench/rescore_past_release.py \
  --release-root "$RELEASE_ROOT" --release-tag v0.17.0 --build \
  --binary-profile release --configs policy-file --policy "$RELEASE_POLICY" \
  --agentic-layers --dataset "$BENCH_DATASET" --warmups 1 \
  --cache-dir target/release-reuse-cache --output target/release-hit/capture.json
cmp target/release-fresh/capture.json target/release-hit/capture.json
cmp target/release-fresh/observations-v1.jsonl.gz target/release-hit/observations-v1.jsonl.gz
```

Require `run-evidence.json` to show `miss` then `hit`. A disabled inventory is
an unqualified result. Trace native process launches during the second invocation
to confirm it executes neither `clean_for_bench` nor the validator probe.
Repeat with the previous release's tag and policy under the same specification.
This source change does not claim those native qualifications have run.
