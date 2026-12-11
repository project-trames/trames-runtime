# v6 execution boundary checks

2026-12-11. Running the Mac release-boundary wrapper exposed two stale checks:
workers now call `execute_deferred`, and shared amd64 tables retain canonical
Memory owners. The guard still expected the old worker entry and an MMU crate
with no Memory dependency. Production execution did not fail these checks.

The updated guard requires both complete/deferred syscall entry adapters to
call one `execute_user` body. It verifies the amd64 architecture closure contains
only execution, canonical memory, platform and shared storage crates. Linux
syscall dispatch and product backends remain excluded. Windows' actual three
workspace members and WHPX/Linux/kernel dependencies are checked explicitly.
Child guards use the current Python executable for Windows portability.

`check-execution-boundaries.py` passes in the common Runtime, Mac workspace and
native Windows workspace. Existing source-only completion, original-provider,
host-wait and no-host-CPU-loop checks remain enabled. Windows' offline first
attempt lacked unrelated target-platform crates required by Cargo metadata;
allowing normal locked downloads completed the all-platform graph check.
No production Rust or dependency version changed, so the accepted native and
cross-host tests are reused. Product runtime-version metadata is aligned in the
paired product commits; it is not evidence of a new performance gain.

[Hashed check logs](v6-boundary-checks-20261211/checks.sha256).
