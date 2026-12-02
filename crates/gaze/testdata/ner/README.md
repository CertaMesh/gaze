# Gaze NER testdata

This directory holds **test fixtures** for the NER load contract (`NerRecognizer::load_with_options`).
No real model weights live here and none ever should. The canonical adopter
contracts live in `crates/gaze-recognizers/assets/ner/`, and the runtime weights are fetched
out-of-repo via `scripts/fetch/fetch-ner-model.sh`.

## What's in here

- `SHA256SUMS.example` — mirrors the production SHA256SUMS shape with four
  placeholder hashes. Unit tests that build a temp model dir copy this
  file, write matching (fake) artifact bytes, and then exercise the
  checksum / missing-artifact fail-closed paths without any model.
- `labels.example.json` — schema-only label map for integration tests that
  verify `labels.json` parsing. The adopter-facing label contract lives at
  `crates/gaze-recognizers/assets/ner/labels.davlan-mbert.json`. `DATE` and `O` map to `"drop"` by
  default (the sentinel that causes the NER recognizer to silently skip those
  spans).
- Production `config.json` may include `"backend": "ort"` (or another
  supported driver name in the future). Loading reads that
  field to choose the runtime backend while keeping the pipeline API
  unchanged.

## Load-contract and real-model tests

The unit tests under `crates/gaze-recognizers/src/ner/` cover load-contract
failure modes without a real model. The workspace has no real-model
span-correctness test today: the former
`cargo test -p gaze -- --ignored ner_span_correctness` command names a
package that is published as `gaze-pii` and a test that no longer exists.

To put the pinned artifact on disk for manual checks:

1. Run `scripts/fetch/fetch-ner-model.sh` once to populate
   `${XDG_DATA_HOME:-~/.local/share}/gaze/models/davlan-mbert-ner-hrl/`.
2. Export `GAZE_NER_MODEL_DIR` pointing at that directory.

Tests gated by `#[ignore]` or the `GAZE_NER_MODEL_DIR` env var never run
in CI. They are operator-invoked smoke tests for a specific artifact
version.
