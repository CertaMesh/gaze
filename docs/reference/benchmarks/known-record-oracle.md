# Known-record oracle arm

This is a **separate upper-bound experiment**, not the Gaze benchmark headline.
The harness gives Gaze each document's selected gold values before detection,
as if an adopter already knew the customer or order record. Real apps may know
less. The ordinary no-record benchmark continues to use its existing request
shape and is measured separately under both scored-label contracts.

## Shipping-default gate

The final run used #718 source `d9ba943d` with main `767de0a7`, each side's
own `gaze setup` policy (identical SHA-256 `f909a23a`), corpus SHA-256
`916c6379`, and all five layers under both scored-label contracts. Its
caller-known records supplied **no match-kind overrides**, so this is the
product's shipped configuration. The
[gate](known-record-shipping-gate.json), [v2 arm](known-record-shipping-v2.json),
[v1 arm](known-record-shipping-v1.json), and main's no-record
[v2](known-record-shipping-main-v2.json) and
[v1](known-record-shipping-main-v1.json) scorecards contain only aggregate
counts. The gate includes every observed class × match-kind row by layer.

| Layer | v2 leaked bytes, no record → shipped defaults | v1 leaked bytes, no record → shipped defaults | False-positive byte change |
| --- | ---: | ---: | ---: |
| C | 7,475 → 4,738 | 13,423 → 10,686 | +84 |
| A | 4,922 → 2,291 | 4,922 → 2,291 | −96 |
| D | 0 → 0 | 0 → 0 | +190 |
| R | 234 → 6 | 234 → 6 | +84 |
| K | 484 → 16 | 484 → 16 | −4 |

**Gate PASS under v2 and v1:** leaked bytes fall by 6,064 and false positives
rise by 258. No layer's leaks or refusals rise. All 7,016 documents in each
arm and contract restore exactly and have valid manifests. Without a record,
the candidate's full baseline scorecard equals main's byte for byte in every
layer under both contracts. The layer D +190 benign bytes are exactly
credit-card/exact +99, phone/exact +69, and IBAN/exact +22, all explicit
counterweights. Phone and card are narrow user-approved exceptions to the
usual layer D veto; IBAN was already exempt.

Eligible leaked bytes fall from 6,774 to 1,203 (82.24%). The preregistered
90–100% prediction applied to eligible exact-value spans with record matching
enabled and is **not met by the shipped defaults**. Turning exact address
parts and exact single names off leaves some record values exposed unless an
ordinary detector finds them or an adopter opts in. (Exact single names were
later restored by ordered match kinds; see below.) This is a deliberate
precision choice after the layer D audit, with follow-up work to measure
narrower versions. These results are an upper bound for an adopter who
already knows the selected record values, not context-free performance.

Generator v6 adds paired term-normalization controls, including gold spans
that retain the original non-ASCII source bytes. The v5 attribution JSON below
remains a historical snapshot under its original specification. It is not a v6
measurement; any new v6 comparison requires fresh captures on both sides.

Generator v7 rebuilds the unlisted-name control and adds one. Rare declared
names that are not ordinary words (`Maren`, `Tamsin`) now appear in their
declared spelling, each paired with a superstring twin (`Marenhaus`) that must
stay raw. A new `control_uncorroborated_word_name` control declares given names
that are also ordinary English words (`Summer`, `Dawn`); both the uncorroborated
name and its ordinary-word twin are expected raw. That word list is generated
from external sources, not from these cells: SSA given names that ranked in any
year's top 1,000, intersected with lowercase SCOWL en_US words
([generator](../../../scripts/fetch/build_record_common_name_words.py)). The
other 80 v5 pairs and all term-normalization pairs keep their bytes.

The K gate treats `control_uncorroborated_word_name` as a benign counterweight
with a veto: any false-positive rise in that bucket fails the K gate, whatever
the net bytes elsewhere. A matcher that protected every declared word-name would
otherwise trade its new false positives against leaks removed on the rare-name
cells.

Generator v8 captures layer K under two profiles and adds one control. The
`default` profile is the gate policy that `gaze setup` writes, with NER and the
Nym safety net. The `core` profile is the declared MCP protection profile:
bundled `core` rules with no NER or safety net (`CORE_PROFILE_POLICY` in the
cell generator). Under it, the record matcher and the core rules are the only
cover for a declared value, so the default profile's NER cannot hide a record
regression. The new `control_exact_unlisted_field_name` control declares a
coined single name (`Qorvex`, `Zentha`), which is in neither common-name list,
as the whole value of a `contact` field in `tool_json` and `log_kv`. Its
counterweight puts a superstring (`Qorvexline`) under the same key, and that
value must stay raw. The other 120 v7 pairs keep their bytes.

Generator v9 appends 16 pairs. For each surface it holds the declared names
fixed and changes the spelling of neither name, the matched name only, its
peer only, or both. Gold marks the two caller names, including a Unicode
peer (`Groß` / `GROSS`). The counterweights have no gold. In particular, with
`Will` and `Park` declared, “We will park here after lunch” names nobody:
both words are matcher lures and every tokenized byte is a false positive.
Report the `control_case_varied_word_name` counterweights alongside the v7
word-name controls; any increase in their false positives vetoes the gate
within that profile and scored-label contract. No exception offsets it with
recall elsewhere. The original 122 pairs retain their v8 digest and labels.
Run `python scripts/bench/known_record_cells.py word-veto --base BASE_K --candidate CANDIDATE_K`
on the two K capture directories. This checks only the word-name veto, not the full gate.

The K gate compares each profile separately, under every gated scored-label
contract. The no-regression clauses hold in each profile on its own: leaked
bytes and refusals do not rise, exact-restore and valid-manifest counts do not
fall, false-positive bytes added stay below leaked bytes removed, and the
word-name veto applies. The caller-known phone and card exemption applies in
each profile the same way. The improvement clause (some leaked bytes fall) is
met when either profile's leaked bytes fall, because a matcher change can be
visible only under `core`, where NER does not cover the declared value. A gain
in one profile never offsets a regression in the other.

## v5 all-on attribution

The full v5 producer and layer K measured each class and match kind at source
`52049550`, with the oracle kinds deliberately enabled. Both scored-label
contracts used policy SHA-256 `f909a23a`, corpus SHA-256 `916c6379`, and the
same machine. These are **all-on attribution results**, not the final product
defaults. The committed aggregate scorecards are
[`v2`](known-record-attribution-v5-v2.json),
[`v1`](known-record-attribution-v5-v1.json), and the
[class × kind gain table](known-record-attribution-v5-gain.json). No raw record
values or document text are stored in these files.

| Layer | v2 leaked bytes, no record → all-on | v1 leaked bytes, no record → all-on | False-positive byte change |
| --- | ---: | ---: | ---: |
| C | 7,475 → 4,297 | 13,423 → 10,251 | +142 |
| A | 4,119 → 1,488 | 4,119 → 1,488 | −96 |
| D | 0 → 0 | 0 → 0 | +264 |
| R | 234 → 6 | 234 → 6 | +98 |
| K | 484 → 0 | 484 → 0 | +23 |

Total leaked bytes fall by 6,521 under v2 and 6,515 under v1. Total false
positives rise by 431 bytes. Eligible leaked bytes fall from 6,117 to 86.
No document is refused; all 6,854 documents restore exactly and have valid
manifests in each arm and contract. The name-multi rows had 1,399 exact,
24 case-folded, 14 combined whitespace/case, and five flexible-whitespace
positive inputs. Exact, case-folded and combined whitespace/case full names
show positive net gains under both contracts; flexible whitespace recovers no
gold bytes. The 14 and 24 positive counts limit confidence in the two variant
estimates.

The defaults turned exact address parts and exact single names off because their
layer D benign counterweights rose by 29 and 45 bytes. Exact single names are
now protected again through ordered match kinds: an exact occurrence satisfies
`case_folded`. The benign cost moved to an explicit rule instead of letter
case: declared names on the generated English name∩word list need
corroboration in every case. Address parts stay off. The all-on arm recovered
337 and 123 gold bytes from those kinds, respectively, so turning them off
leaves those leaks for ordinary detectors or an explicit adopter opt-in.
Exact declared phone and credit-card values remain on by user decision, despite
69 and 99 added layer D benign bytes. This exception applies only to the
caller-known-record oracle; ordinary recognizer rules keep the usual D veto.
The shipping-default gate above reruns both contracts with the product's
default kinds and main no-record baselines.

## Earlier runs

**Historical diagnostic only:** the runs below used a benchmark producer that
registered placeholder record slots once. It did not apply each request's
`record_match_kinds`, and it gave multi-token names single-name defaults.
These numbers do not measure the shipped product configuration and cannot
support a merge decision. A fresh current-main v5 run with layer K will replace
them. Gaze normalizes NBSP and NNBSP to ordinary spaces before detection, so
those characters in text are exact matches after normalization, not evidence
for `whitespace_flexible`.

The preregistered prediction was that record context would protect 90–100% of
baseline leaked bytes within eligible exact-value gold spans. Round 2 at
measured source commit `7d72b6d1` protects **99.16%** overall: 6,513 eligible
leaked bytes fall to 55 under both contracts. C protects 3,599 of 3,648
(98.66%), A protects all 2,631, and R protects 228 of 234 (97.44%). D has no
eligible gold and includes 210 explicit benign record counterweights.

| Layer | Eligible leaked bytes, base → record | Headline leaked bytes v2, base → record | Headline leaked bytes v1, base → record | False-positive bytes, base → record |
| --- | ---: | ---: | ---: | ---: |
| C, primary corpus | 3,648 → 49 | 8,602 → 4,987 | 14,789 → 11,185 | 27,316 → 27,425 |
| A, generated identifiers | 2,631 → 0 | 4,119 → 1,488 | 4,119 → 1,488 | 881 → 785 |
| D, benign lookalikes | none | 0 → 0 | 0 → 0 | 5,201 → 5,510 |
| R, repeated values | 234 → 6 | 234 → 6 | 234 → 6 | 419 → 433 |

No document was refused. All 6,370 documents restored exactly and had valid
manifests in each arm and contract. Total false-positive bytes rise by 336:
C +109, A -96, D +309, R +14. Total headline leaked bytes fall by 6,474
under v2 and 6,463 under v1. The D rise is a precision cost to review before
shipping. The oracle counted common-word record values and raw text hits per
layer: C 33/25, A 7/7, D 5/0, R 13/45. A hit count is not a tokenization
count; corroboration can leave an occurrence raw.

The ordinary no-record scorecards are byte-identical to the fresh base in
every layer under v2 and v1: leaked and false-positive bytes, refusals, exact
restores, and valid manifests all match. The strict gain command exits `1`
because it requires an improvement, which this opt-in arm cannot produce
without a record. The base is #712 head `4d9007d2`, whose tree is identical
to merged main `d2c7c0f4`. Both sides generated setup policy SHA-256
`f909a23a` and used corpus SHA-256 `916c6379`, seed `20260710`, the same
host, and separate worktrees and build targets. Other CPU and benchmark work
overlapped this run, so its latency is not an isolated measurement.

The round-1 arm at `1703143b` protected 99.40% of 8,147 eligible
leaked bytes. Round 2 starts from #712's stronger baseline, leaving 6,513
eligible leaked bytes, so these percentages should not be compared as a
like-for-like change in recall. The first full arm at `d6636bc6`
protected 95.37% overall but missed the prediction's lower bound in A
(89.38%, with 342 residual `TAXNUM` bytes). The round-1 parser refused
noncanonical spacing, weak values, and common-word single-token names.
Round 2 canonicalizes spacing and accepts common-word names with
corroboration. The remaining 55 eligible leaked bytes are a known gap, not a
claim of complete protection.

The full arm uses the primary document corpus, generated identifiers,
lookalikes, and repeated-value documents. It pairs record values with
negative documents and adds explicit benign counterweights for homonyms,
nearby digit strings, and partial address text. The harness stores only
aggregate counts; neither context values nor document text are committed.
It records leaked and false-positive UTF-8 bytes, refusals, exact restore,
valid-manifest counts, and common-word hit counts under both scored-label
contracts. The reproducible harness is
[`known_record_arm.py`](../../../scripts/bench/known_record_arm.py); the full
aggregate results are [`v2`](known-record-oracle-v2.json) and
[`v1`](known-record-oracle-v1.json). Later documentation and aggregate-only
commits do not change detection code from the measured source commit.
