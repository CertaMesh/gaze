- `scripts/release/release_all.py` runs every release benchmark on the exact
  release candidate and gates it against the previous release. `plan --check`
  refuses a dirty tree, a different `HEAD` or a changed pinned input. `run`
  writes a receipt per step, bound to the plan's identity (candidate,
  previous release and pinned inputs), and resumes only verified steps of the
  same plan. `gate` exits 0 only when every gating row passes, never counts a
  missing or failed benchmark as a pass, never reads another plan's
  receipts, and requires every upstream output a verdict depends on to still
  match what that verdict ran on. A run or a refused recheck replaces any
  earlier decision files. The release docs now state that the candidate is
  captured fresh, while past releases and competitors are admitted only by
  verified full-key reuse.
