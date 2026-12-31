# Benchmark exception for PDF output

PDF output now contains only reversible tokens and whitespace. Two checks of the
[benchmark gain gate](../../../AGENTS.md#benchmark-gain-gate), rule 3, fail for
this change: net bytes and the credit guard. The project accepts these two
failures for this change only, measured on the PDF test set described in the
[benchmark guide](../../../scripts/bench/README.md#pdf-and-image-document-output). The
rules and thresholds stay the same for every other change. This is a separate
decision, not a use of the gate's rule 8.

## Why the two checks fail

Gaze replaces recognized values in a PDF with their usual tokens and all other
text with document-text tokens. Nearly all harmless text in a PDF is therefore
masked by design, and the gate counts it as false-positive bytes: they rise from
1,197 (CLI) and 1,592 (MCP) to 113,401.

- **Net bytes** requires fewer added false-positive bytes than removed leaked
  bytes. A document holds more ordinary text than personal data, so hiding all of
  it cannot meet this check.
- **Credit guard** allows no rise in false-positive bytes on harmless lookalikes,
  such as order numbers shaped like card numbers. In a PDF they are ordinary text
  and are masked with the rest.

Neither failure comes from a recognizer. The document pipeline recognizes the same
spans on both sides, and every added byte comes from masking the remaining PDF
text. Over MCP, `main` also ran the host's own recognizers over the PDF text,
which found 699 more spans. This change covers those values with document-text
tokens, so they stay hidden and restorable but lose their own class.

## Measured results

Base is `main` at `333a3977`. Both sides ran once on the same Mac, on 2,242
synthetic cases: 2,227 PDFs and 15 images. The SHA-256 of the test set starts with
`89b2898b70db4f39`. The benchmark guide now describes a later, larger test set
with more images. Scored-label contracts v2 and v1 give
the same numbers here.

| Path | Layer | Leaked bytes | False-positive bytes | Exact restores |
| --- | --- | ---: | ---: | ---: |
| CLI | Pages | 119 → 0 | 10 → 1,602 | 0 → 16 of 16 |
| CLI | A | 20,822 → 0 | 354 → 35,939 | 0 → 943 of 943 |
| CLI | D | 0 → 0 | 569 → 53,906 | 0 → 861 of 861 |
| CLI | R | 14,980 → 0 | 264 → 21,954 | 0 → 407 of 407 |
| **CLI** | **Total** | **35,921 → 0** | **1,197 → 113,401** | **0 → 2,227** |
| MCP | Pages | 109 → 0 | 10 → 1,602 | 14 → 16 of 16 |
| MCP | A | 15,495 → 0 | 366 → 35,939 | 943 → 943 of 943 |
| MCP | D | 0 → 0 | 948 → 53,906 | 861 → 861 of 861 |
| MCP | R | 12,838 → 0 | 268 → 21,954 | 407 → 407 of 407 |
| **MCP** | **Total** | **28,442 → 0** | **1,592 → 113,401** | **2,225 → 2,227** |

The table counts all labelled bytes. The gate does not credit 63 of them on each
path, because they belong to checksum-invalid values without a cue. Its own
decrease is 35,858 bytes for the CLI and 28,379 for MCP. The base restores no PDF
through the CLI because it writes no session file for PDFs.

False-positive bytes per lookalike family of the credit guard, the same for the
CLI and MCP:

| Family | Credited label | Base | This change |
| --- | --- | ---: | ---: |
| `ref_number_9` | BSN | 0 | 164 |
| `ref_number_10` | NHSNUMBER | 0 | 151 |
| `ref_number_11` | CPF, TAXNUM | 0 | 168 |
| `ref_number_16` | CREDITCARDNUMBER | 0 | 188 |
| `card_twin_order` | CREDITCARDNUMBER | 0 | 49 |
| `card_twin_reader_serial` | CREDITCARDNUMBER | 0 | 59 |
| `card_twin_timestamp_log` | CREDITCARDNUMBER | 0 | 53 |
| `card_twin_transaction_json` | CREDITCARDNUMBER | 0 | 43 |
| `gov_twin_tax_eleven` | TAXNUM | 0 | 46 |
| `gov_near_tax_eleven` | TAXNUM | 0 | 80 |
| `gov_twin_tax_grouped` | TAXNUM | 14 | 60 |
| `gov_near_tax_grouped` | TAXNUM | 14 | 89 |
| **Total** | | **28** | **1,150** |

Three guard families have no case in this test set, so they are not measured:

- `invisible_card_twin` and `invisible_tax_twin` use separators that a standard
  PDF font cannot show.
- `card_twin_grouped_ref_csv` records end in a line break, which PDF text
  extraction removes.

Every other check passed on both paths and under both contracts:

- Neither side refused a document, and no exact restore or valid manifest was lost.
- No source text is visible in the new PDF output.
- All 15 images and all 44 text, JSON, session-file and daemon controls give the
  same results on both sides.

## Text results are unchanged

The regular benchmark, layers C, A, D and R, ran once on each side with the same
policy, seed and Mac. All 46,813 records are identical apart from timings. Under
scored-label contracts v2 and v1, every layer total is equal, including refusals,
and so are all 15 credit guard families. The gate therefore reports no gain for
text input, as expected when nothing changes.

## Limits

- The exception does not cover a third failed check, another input type, or a
  later change to PDF output.
- The test documents are short and synthetic. The totals do not show how much
  ordinary text a real document holds.
- The measurement starts a fresh MCP host for each document. It does not show
  that one server can read several PDFs.
- The measurement does not cover one text repair. Gaze closes gaps beside `@` and
  inside email domains in document text, on both sides. The test set skips a
  record when this repair would change its source text and takes the next record
  of the same cell. The rule reads only the source text. It replaces 22 records,
  and the [benchmark guide](../../../scripts/bench/README.md#pdf-and-image-document-output)
  lists each replacement:
  - `agentic-test-A-prosecred-password_en-password_0-1`
  - `agentic-test-R-prosecred-password_en-password_repeat_0-1`
  - `agentic-test-A-chat-name-<en|de>-after_handle-0-<shape>`, 18 records with
    the shapes `single_lower`, `single_title`, `word_lower`, `word_title`,
    `pair_lower`, `pair_mixed`, `established_single_lower`,
    `established_pair_lower` and `established_pair_mixed`
  - `agentic-test-D-chat-name-<en|de>-after_handle-0-ordinary`, 2 records
- Agents cannot read the ordinary text of a PDF. The
  [document guide](../../how-to/document/ingest-documents.md) explains how the
  owner restores it.
