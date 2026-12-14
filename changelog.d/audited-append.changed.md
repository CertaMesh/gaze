- Daemon v2 now reuses unaffected history with `--audit-db` when a block is
  added or changed. Reused blocks still get fresh audit rows. Retained results
  count toward the same memory budget as in sessions without auditing.
