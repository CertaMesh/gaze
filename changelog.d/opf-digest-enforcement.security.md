- `gaze clean`, `gaze eval`, `gaze daemon` and `gaze index` refuse an OpenAI
  Privacy Filter checkpoint that does not match the pinned bundle digest
  before they start `opf`; `gaze clean` reports `ModelIntegrityMismatch`
  (exit `3`). Previously only
  `gaze setup --safety-net opf` checked it, and any checkpoint loaded at
  runtime. `scripts/fetch/fetch-openai-privacy-filter.sh` now downloads the
  checkpoint from a pinned Hugging Face revision.
- Builds with `safety-net-openai` no longer run a fine-tuned or converted OPF
  checkpoint from the command line, and the CLI has no option to accept another
  digest. Library callers can pass their own checkpoint's digest to
  `SubprocessOpenAiFilterConfig::with_expected_checkpoint_bundle_sha256`.
