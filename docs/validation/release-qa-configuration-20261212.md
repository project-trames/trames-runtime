# Release QA P0 cold configuration compatibility (2026-12-12)

Ordinary environment configuration and global CLI defaults now ignore unknown
retired/future fields, including nested tables. Known values, version/identity,
resource ranges, network modes and supported sysctl keys retain validation.
Host `Authorization`, `Grant`, and host-owned shares remain strict; ignoring an
unknown environment field cannot grant native host access. Explicit config-set
field names remain strict, avoiding accidental edits to nonexistent settings.

The old profile fixture is `tests/acceptance/fixtures/legacy-profile.toml`.
Regression checks direct parsing and inherited defaults, unchanged current
execution flags when removed JIT switches occur, invalid known values and malformed
TOML, and strict host grants. Unsupported old switch names are discarded; they do
not select an old execution architecture. This replaces the previous test policy
that rejected every unknown field, following the new P0 upgrade requirement.

Physical native distro unit tests: Apple 66 passed; Linux amd64 66 passed;
Windows amd64 64 passed, all zero failed. Evidence logs and SHA-256 are in the
adjacent evidence archive. No new synchronization/runtime execution path or new
platform dependency is introduced. This is cold model compatibility evidence,
not a claim that a previous-version app install/UI upgrade journey was executed.
Android/iPad device execution is deferred at the owner's request for this task.
