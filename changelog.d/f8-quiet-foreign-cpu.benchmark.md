- The F8 laptop envelope now judges a quiet host by measured foreign CPU instead
  of load1. A 30 s preflight is checked on its own. Contiguous samples then cover
  the whole run, cold starts included, and foreign CPU must average under 2.0
  cores in every 30 s window, weighted by time. A coverage gap, a stalled or
  failed sampler, or a failed process census fails the receipt. macOS load1 also
  counts disk-waiting threads, so the old rule rejected the bench Mac with nothing
  else running. The server envelope keeps its load1 rule. The foreign build and
  benchmark check now also catches builds started by the harness's own shell.
  Budgets are unchanged.
