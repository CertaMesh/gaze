- The F8 envelope harness now judges a quiet host by the CPU that other
  processes actually used between probes (under 1.5 cores), plus a load1 guard
  of 3.0 after subtracting the daemon's own share. The previous load1-only rule
  (under 2.0) failed receipts on the bench Mac with nothing else running,
  because macOS load1 also counts disk-waiting threads and the idle machine
  already sits near 2.0. Budgets are unchanged.
