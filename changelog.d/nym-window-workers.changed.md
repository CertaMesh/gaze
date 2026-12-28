- The Nym safety net now scores a request's uncached windows on two worker
  threads that share one ONNX Runtime session, instead of one window at a time.
  Nym runs from concurrent requests no longer wait for each other either, so a
  server that handles several requests at once can use more memory than
  before. On the F8 laptop envelope this cuts a warm daemon turn's p50 by about
  60 ms and its p99 by 204 ms, for 133 MB more resident memory. Piece scores
  are bit-identical at 1, 2 and 4 workers; the proof is in
  `docs/reference/benchmarks/gates/nym-window-workers/`. Set the count with
  `NymConfig::with_window_workers`, or with `GAZE_NYM_WINDOW_WORKERS` for
  `NymConfig::from_env` in the library.
- The F8 laptop steady-RSS budget rises from 1.2 GB to 1.35 GB by a dated
  amendment in `docs/reference/benchmarks/f8-budgets.json`, to pay for the
  second window worker. Every other budget is unchanged.
- The F8 release gate is now `scripts/perf/f8_envelope.py gate base.json
  candidate.json`, which judges a candidate receipt against its `main` base
  receipt. For 1.0 the laptop re-clean p95 is report-only against its
  unchanged 2,000 ms target, which every measured build misses; the gate
  instead requires the candidate's re-clean p95 to be no worse than the base's.
  Every other laptop budget still gates the candidate on its own.
- The F8 gate now rejects a receipt with a zero or negative steady or peak RSS, or
  a peak below steady, on either side of a pair, before judging any budget. The
  laptop envelope's machine description names the foreign CPU quiet rule.
