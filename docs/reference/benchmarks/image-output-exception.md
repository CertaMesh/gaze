# Benchmark exception for PNG and JPG output

PNG and JPG output now contains only reversible tokens and whitespace, as
[PDF output](pdf-output-exception.md) already does. Two checks of the
[benchmark gain gate](../../../AGENTS.md#benchmark-gain-gate), rule 3, fail for
this change: net bytes and the credit guard. The project accepts these two
failures for this change only, measured on the image test set described in the
[benchmark guide](../../../scripts/bench/README.md#pdf-and-image-document-output).
The rules and thresholds stay the same for every other change. This is a separate
decision, not a use of the gate's rule 8 or of the PDF exception.

## Why the two checks fail

Gaze replaces recognized values in an image with their usual tokens and all other
text with document-text tokens. Nearly all harmless text in an image is therefore
masked by design, and the gate counts it as false-positive bytes: they rise from
907 (CLI) and 1,012 (MCP) to 71,043.

- **Net bytes** requires fewer added false-positive bytes than removed leaked
  bytes. A document holds more ordinary text than personal data, so hiding all of
  it cannot meet this check.
- **Credit guard** allows no rise in false-positive bytes on harmless lookalikes,
  such as order numbers shaped like card numbers. In an image they are ordinary
  text and are masked with the rest.

Neither failure comes from a recognizer. The document pipeline recognizes the same
spans on both sides, and every added byte comes from masking the remaining text.
Over MCP, `main` also ran the host's own recognizers over the extracted text,
which found 690 more spans in the 2,235 images. This change covers those values
with document-text tokens, so they stay hidden and restorable but lose their own
class.

## Measured results

Base is `main` at `cb0509cb`; the change was measured at `77eb2ead`. Both sides
ran once on the same Mac, on 4,462 synthetic cases: 2,235 PNG images and 2,227
PDFs. The SHA-256 of the test set starts with `6ebd9fc306286bd9`, that of the
drawn images with `0e6b1c08ea7e0dd1`.

Gaze reads images by OCR, which misreads some characters. The labels fit only the
original text, so the byte score covers the 1,437 images that OCR read exactly. It
misread the other 798: 2 pages, 361 in layer A, 270 in D and 165 in R. Those
images still take part in every check listed below the tables.

Scored-label contracts v2 and v1 give the same numbers here.

| Path | Layer | Leaked bytes | False-positive bytes | Exact restores |
| --- | --- | ---: | ---: | ---: |
| CLI | Pages | 63 → 0 | 19 → 1,008 | 0 → 22 of 22 |
| CLI | A | 8,472 → 0 | 233 → 23,148 | 0 → 582 of 582 |
| CLI | D | 0 → 0 | 471 → 33,938 | 0 → 591 of 591 |
| CLI | R | 7,840 → 0 | 184 → 12,949 | 0 → 242 of 242 |
| **CLI** | **Total** | **16,375 → 0** | **907 → 71,043** | **0 → 1,437** |
| MCP | Pages | 53 → 0 | 19 → 1,008 | 20 → 22 of 22 |
| MCP | A | 4,007 → 0 | 237 → 23,148 | 582 → 582 of 582 |
| MCP | D | 0 → 0 | 568 → 33,938 | 591 → 591 of 591 |
| MCP | R | 5,928 → 0 | 188 → 12,949 | 242 → 242 of 242 |
| **MCP** | **Total** | **9,988 → 0** | **1,012 → 71,043** | **1,435 → 1,437** |

The table counts all labelled bytes. The gate does not credit 63 of them on each
path, because they belong to checksum-invalid values without a cue. Its own
decrease is 16,312 bytes for the CLI and 9,925 for MCP. The base restores no image
through the CLI because it writes no session file for images.

False-positive bytes per lookalike family of the credit guard, the same for the
CLI and MCP:

| Family | Credited label | Base | This change |
| --- | --- | ---: | ---: |
| `ref_number_9` | BSN | 0 | 164 |
| `ref_number_10` | NHSNUMBER | 0 | 43 |
| `ref_number_11` | CPF, TAXNUM | 0 | 168 |
| `ref_number_16` | CREDITCARDNUMBER | 0 | 188 |
| `card_twin_order` | CREDITCARDNUMBER | 0 | 49 |
| `card_twin_reader_serial` | CREDITCARDNUMBER | 0 | 59 |
| `card_twin_timestamp_log` | CREDITCARDNUMBER | 0 | 53 |
| `gov_twin_tax_eleven` | TAXNUM | 0 | 46 |
| `gov_near_tax_eleven` | TAXNUM | 0 | 80 |
| `gov_twin_tax_grouped` | TAXNUM | 14 | 60 |
| `gov_near_tax_grouped` | TAXNUM | 14 | 89 |
| **Total** | | **28** | **999** |

OCR read only 1 of the 3 `ref_number_10` images exactly. Four guard families have
no scored case, so they are not measured:

- `card_twin_transaction_json` has one image, which OCR misread.
- `invisible_card_twin`, `invisible_tax_twin` and `card_twin_grouped_ref_csv`
  are not in the test set, for the reasons given in the
  [PDF exception](pdf-output-exception.md#measured-results).

Every other check passed on both paths and under both contracts. These cover all
2,235 images, including the misread ones:

- Neither side refused an image. With this change, every image restores exactly
  with a valid manifest.
- No extracted text is visible in the new image output, and nothing the base hid
  is now uncovered.
- All 2,227 PDFs and all 44 text, JSON, session-file and daemon controls give the
  same results on both sides.

## Text results are unchanged

The regular benchmark, layers C, A, D and R, ran once on each side with the same
policy, seed and Mac. The benchmark program does not include the document code, so
both builds are byte-identical, and so are all 50,887 observation records. Under
scored-label contracts v2 and v1, every layer total is equal, including refusals,
and so are all 15 credit guard families. The gate therefore reports no gain for
text input, as expected when nothing changes.

## Limits

- The exception does not cover a third failed check, another input type, or a
  later change to image output.
- OCR read about two thirds of the images exactly. The byte score does not show
  how well Gaze recognizes misread values. They are hidden either way, but a
  misread value may carry a document-text token instead of its own class.
- Restoring returns the text that OCR read, including its mistakes. Text that OCR
  missed is in neither the output nor the session.
- JPG files use the same code path as PNG and were not measured separately.
- The test images are short, synthetic and cleanly drawn. The totals do not show
  how much ordinary text a real document holds, or how Gaze reads photographs.
- The measurement starts a fresh MCP host for each document.
- Agents cannot read the ordinary text of an image. The
  [document guide](../../how-to/document/ingest-documents.md) explains how the
  owner restores it.
