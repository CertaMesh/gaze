- The F8 envelope harness now judges a quiet host by the CPU the host spent
  outside the harness's own process tree, averaged over 30 s windows (under 2.0
  cores), instead of load1 under 2.0. macOS load1 also counts disk-waiting
  threads, so the old rule failed receipts on the bench Mac with nothing else
  running. load1 is still recorded for diagnosis. Budgets are unchanged.
