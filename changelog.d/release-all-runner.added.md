- `scripts/release/release_all.py` runs every release benchmark on the exact
  release candidate and gates it against the previous release. `plan --check`
  refuses a dirty tree, a different `HEAD` or a changed pinned input. `run`
  writes a receipt per step and resumes only verified steps. `gate` exits 0
  only when every gating row passes, and never counts a missing or failed
  benchmark as a pass. The release docs now state that the candidate is
  captured fresh, while past releases and competitors are admitted only by
  verified full-key reuse.
