- The Nym safety net now scores a request's uncached windows on two worker
  threads that share one ONNX Runtime session, instead of one window at a time.
  On the F8 laptop envelope this cuts a warm daemon turn's p50 by about 60 ms
  and p99 by about 290 ms, for about 80 MB more resident memory. Piece scores
  and daemon output are bit-identical for any worker count; the proof is in
  `docs/reference/benchmarks/gates/nym-window-workers/`. Set the count with
  `NymConfig::with_window_workers`, or with `GAZE_NYM_WINDOW_WORKERS` for
  `NymConfig::from_env` in the library.
- The F8 laptop steady-RSS budget rises from 1.2 GB to 1.35 GB by a dated
  amendment in `docs/reference/benchmarks/f8-budgets.json`, to pay for the
  second window worker. Every other budget is unchanged.
