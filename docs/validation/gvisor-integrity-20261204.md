# gVisor completeness and syscall entry audit, 2026-12-04

This is a source/artifact audit, not a new guest conformance run. No test ran on
the shared PVE server. Video work remains paused. Shared harness fixes are on
Runtime main; amd64 entry counts refer to the independent research worktree.

## What the retained suite contains

Pinned gVisor revision: `89cacadae21eca4270a8f7c79281d0426d33ac5f`.
The retained `gvisor-expanded-20261117` export passes the new offline audit:

| Scope | Count/result |
| --- | ---: |
| Historical candidate C++ targets | 263 |
| Selected and built targets | 258 |
| Binary SHA-256 matches | 258/258 |
| Required helpers present | 9/9 |
| Inventory groups with enabled cases | 254 |
| Enabled / upstream disabled cases | 14,530 / 28 |
| Selection integrity errors | 0 |
| Historical graph blockers | 5 |

The graph, build record and inventory have identical selected group sets.
The four zero-enabled groups (`32bit`, `socketopt`, `time`, `vsyscall`) remain
in the inventory; they do not disappear from the build denominator.
The original helper hashes and build exit status were not recorded. Current
helper hashes are captured, but cannot prove their original identities.

Three historical blockers (`fpsig_mut`, `fpstate_stop`, `arch_prctl`) have no
ARM64 source selection. `prctl` lacks the original Go `test_app` runfile.
The historical `rseq` blocker is stale relative to the current graph builder,
which now supports its freestanding helper; that does not add a newly built
or executed rseq group to the old 258-target export.

The [2026-11-23 full-run record](gvisor-full-20261123.md) reports 13,965/13,965
native-passing ARM64 cases passing on Mac HVF and the interpreter after recorded
follow-ups. Native initial outcomes also include 36 failures, 4 timeouts and
525 skips. The fixed selection used documented execution profiles. These are
historical results, not a current amd64 acceptance or proof of every Linux ABI.
The former `target/gvisor-full-20261123` Mac raw-results directory is absent
locally at this audit; the historical Mac XML was not re-audited here.

## Current entry coverage

Source audit: AArch64 main `a8aa43bd4bb9da3a492b46865dcc797320b33de9` and research
`064ef47c` (the latter also contains the paused guest video build change).
The research source hashes, entry locations and missing numbers are retained in
[the entry inventory](syscall-entries-20261204.json).

| Guest ABI | Fixed number inventory | Entries found | No entry found |
| --- | ---: | ---: | ---: |
| AArch64 | 318 | 278 | 40 |
| amd64 | 375 | 231 | 144 |

AArch64 uses the repository's Linux v6.12 inventory. amd64 uses the recorded
Linux UAPI `unistd_64.h` hash (includes legacy x86-only numbers through `mseal`,
462); the denominators are different. AArch64 has the same entry count on both
audited revisions. Its count includes the retained `restart_syscall` path.
All counts include partial support, conditional handlers and restricted flags.
They do **not** establish 278 or 231 fully implemented syscalls. A reliable
complete/partial/fixed-return semantic classification remains outstanding.

The old product audit's 261/318 summary is stale. Its script assumes the former
literal `match number` dispatchers and omits worker/dynamic routes. The new
read-only auditor records its scope and source anchors; it does not issue
arbitrary zero-argument probes or infer semantics from errno values.

There are **75 same-named calls** with an AArch64 entry but no amd64 entry.
Priority groups include `openat2`, positioned vector I/O, legacy AIO, SysV IPC,
POSIX message queues, scheduling, `process_vm_*`, `setns`, newer mount APIs,
`userfaultfd`, `perf_event_open`, BPF and Landlock. Wire layouts, flags and
ownership must be checked before adapting each entry; name matching alone is
not sufficient to reuse an ABI.

## Changes and verification

- Expanded preparation now fails on a failed build, missing selected binary or
  missing runfile, even if stale executables still exist. Helpers are hashed.
- Inventory verifies selected graph/build/case sets and helper integrity.
- The offline auditor separates selected-artifact completeness from graph
  blockers and preserves limitations of legacy evidence.
- Regression tests exercise stale files after a failed build, missing targets
  and helpers, changed helper hashes, duplicate cases, zero-enabled groups,
  legacy records, and the inventory CLI failure status.

All **32 harness tests passed** with `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest
discover -s tests/gvisor -p '*_test.py'`. Offline integrity reports are retained in
[the artifact audit](gvisor-artifacts-20261204.json). No production Rust, Apple
or Linux backend code changed, so previous platform build results are reused.

Next: parameterize the ARM64-only graph/CMake/ELF checks for amd64, build on the
development machine, then establish the matching native/KVM case inventory.
Audit the prctl helper and rerun the now-supported rseq group. Full native tests
need a disposable isolated Linux environment; a shared PVE service host is not
the default place to launch the privileged suite without that fixture.
