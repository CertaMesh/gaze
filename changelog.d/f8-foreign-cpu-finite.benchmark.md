- The F8 foreign CPU quiet check now fails a receipt whose record holds a missing,
  non-finite or negative time or CPU value. A NaN made the coverage and window
  comparisons false, so a malformed record could pass as quiet.
- The record's workload end must fall after the preflight and no later than the
  last sample; a negative or early end skipped the coverage check.
- A negative preflight start fails the record; it could stretch the preflight
  window and dilute foreign CPU below the threshold.
