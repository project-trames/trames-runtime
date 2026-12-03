# Retire superseded anonymous admission candidates

Post-integration review found that mapping refresh could prune a Frame while the
new incremental-admission queue still retained its Weak control block. Repeated
reach/unmap cycles after shared admission could accumulate this metadata until
another backend preparation or Snapshot drop. The public mapping/reclaim sequence
in the regression test reproduces the stale entry on 61452de8.

A joined mapping refresh already invalidates backend admission, so the next full
scan supersedes these candidates. Refresh now clears them through its exclusive
mutable borrow; it adds no mutex acquisition or ordinary-access synchronization.
No guest bytes, permissions, instruction handlers or execution-budget logic change.

Apple and Linux pass all-feature memory suites (372/376 unit tests, 3 ignored,
plus 7 integration tests) and default-feature suites. The final regression and
strict all-target/all-feature Clippy pass after selecting exclusive get_mut access.
iOS device/simulator checks pass. Existing interpreter and application results
are reused: the frozen performance cohort in the parent report measures
61452de8, before this cold metadata cleanup. No new application speedup is claimed
for this follow-up and the benchmark binary was not rebuilt for it.

[Logs and the reproduced failure](interpreter-admission-refresh-20261204/manifest.json)
retain the verification evidence. The tested parent commit remains in history.
