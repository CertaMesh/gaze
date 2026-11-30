- **Breaking:** `gaze_recognizers::NerDetector` no longer implements
  `gaze_types::Detector`, so the legacy NER path that panicked on a backend
  failure and ignored the score threshold is gone. `NerDetector::load`,
  `load_with_options`, `locale` and `backend_kind` are no longer public.
  Register `NerRecognizer` instead; it owns the threshold and returns backend
  failures as typed errors. NER detection output is unchanged.
