- Daemon v2 now reuses unaffected history with `--audit-db` when a block is
  added or changed. Reused blocks still get fresh audit rows. The daemon
  rescans history with the OpenAI Privacy Filter or `--safety-net-registry`,
  or when results and audit metadata exceed the session cache budget.
