- `gaze clean`, `gaze eval`, `gaze daemon` and `gaze index` refuse an OpenAI
  Privacy Filter checkpoint that does not match the pinned bundle digest, with
  `ModelIntegrityMismatch` (exit `3`), before they start `opf`. Previously only
  `gaze setup --safety-net opf` checked it, and any checkpoint loaded at
  runtime. `scripts/fetch/fetch-openai-privacy-filter.sh` now downloads the
  checkpoint from a pinned Hugging Face revision.
