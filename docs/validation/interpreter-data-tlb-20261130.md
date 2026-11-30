# Interpreter Phase 1: software data page loans — 2026-11-30

Baseline Runtime `cc7a3203`. This delivers Phase 1 implementation; the full
interpreter and ordered acceleration goals remain open.

## Implementation

The existing interpreter now borrows anonymous RAM through a platform-independent
`CpuMemory::interpreter_page` contract. It does not generate code or allocate
executable memory. Serial Memory exports are unstable across checked helpers;
frozen private Views can retain resident pointers throughout a slice. Read and
write admission uses the original rights, charge, COW and private-epoch proof.
File-backed pages, live EOF, shared bytes, hardware aliases, userfaults and
executable writes keep canonical access. Writable unmaterialized zero-page read
loans are unstable: materialization can replace their static ZERO pointer even
when a subsequent write export is declined under pressure.

A worker cache lazily owns 512 read and 512 write rows, with provenance-preserving
biased pointers, tagged-address stripping and page-contained width checks. Rows
clear in O(touched slots) at slice exit, callback/exclusive boundaries and unwind.
The allocation is approximately 18KiB per admitted worker (16KiB rows plus a
2KiB touched-slot vector), retained between slices. Local ownership uses `Rc`,
avoiding atomic reference counts. The private cache's Send proof requires an
inactive uniquely owned cache at thread handoff; clone starts empty, and slice
guards cannot escape execution. No new lock, fence, coordinator or thread exists.

Ten fixed-width single and six paired handlers per memory provider tail-jump to
the canonical cold path on a miss. Stores on admitted non-executable RAM do not
query instruction identity. Effective address, destination and base writeback
remain precise on a fault. PRFM becomes Nop after reserved-encoding validation.
The environment flag `interpreter_data_tlb` defaults true and reaches both direct
interpreter and composed JIT options, Android and iPad manifest loading.

Two admission modes are part of the derived code-page key, so guarded or disabled
entries decode to the original checked handlers. Frozen providers remember the
last declined export page per direction; this caches eligibility, never guest
bytes or permission/EOF/access results. Actual accesses still use canonical RAM
ownership. This reduced the first readonly regression but did not eliminate it.

## Validation

- Apple and Linux: 64 interpreter unit tests, two register-state tests, and two
  256KiB-stack six-million-transition tests pass (arithmetic and memory tails).
- Existing randomized/exact-budget comparisons remain unchanged. Added width,
  tagged-address and flag on/off comparisons cover budget 1 through 32; cache
  mode changes, declined shared RW admission, loan unwind/thread handoff and zero
  materialization have focused regressions.
- Memory suites pass on both hosts; the final three software-export tests pass
  with default and Linux native-code composition. Existing EOF, self-modifying
  code and exclusive-monitor tests remain in the differential suites.
- Apple 154 and Linux native-code 159 JIT differential cases pass. Strict
  interpreter/memory Clippy, iOS and Android interpreter checks, iPad FFI check,
  flag serialization and execution-boundary audit pass.
- Final exact benchmark binaries each contain 32 frameless fast-memory
  specializations (Memory and View): no stack access in the first eight
  instructions and no ordinary BL/BLR anywhere in those bodies. Both long-run
  tail tests pass. The checked cold handlers may have frames.

The plan suggested publishing an additional serial revision at export. The
successful canonical store already publishes it; the extra publication failed
the unchanged exact-budget oracle (revision 7 versus 6 at budget 1), so it was
removed. Fast stores coalesce serial revisions within a slice. No observer can
inspect that exclusively borrowed Memory during execution; exclusive/fallback
boundaries discard loans before establishing new monitor tokens. Frozen Views
retain the original whole-page dirty/monitor publication at admission.

## Measurements and remaining overhead

Four alternating baseline/candidate processes per host, native runs bracketing
the cohort, 250ms warmup and five samples per micro cell. Linux uses virtual CPU
2; Apple has no core affinity. Physical core/frequency are uncontrolled. Both
cohorts use frozen binaries and no overlapping builders. Results are elapsed
speedups (baseline/candidate); values below one are regressions.

| Workload / mode | Linux speedup | Apple speedup |
|---|---:|---:|
| hot / serial | 1.702x | 3.103x |
| hot / private | 2.417x | 3.903x |
| two blocks / serial | 1.615x | 4.047x |
| two blocks / private | 2.431x | 4.666x |
| stream / serial | 1.740x | 1.645x |
| stream / private | 2.370x | 2.378x |
| guarded memory range | 0.860–0.954x | 0.917–0.965x |
| readonly memory range | 0.835–0.841x | 0.842–0.905x |
| integer, all modes | 0.731–0.749x | 0.753–0.766x |

The 5–8x-native memory target fails: admitted Linux cases remain 39.5–77.6x
native and Apple 17.4–69.4x; checked modes are still slower. The old large
decoded entries, per-instruction PC/budget/slot checks, dynamic register roles
and memory-dispatch table remain. The new table/decline routes and code layout
also have real cost; integer elapsed increases 33.5–36.8% on Linux and
30.5–32.9% on Apple. The exact attribution between layout and dispatch is not
isolated. Phase 2 must measure against these negative results, not hide them.

| Gzip input | Native ms | Baseline ms | Candidate ms | Speedup | Candidate/native |
|---:|---:|---:|---:|---:|---:|
| 919304B | 35.451 | 1332.119 | 785.460 | 1.696x | 22.156x |
| 3677216B | 137.487 | 5308.551 | 3116.438 | 1.703x | 22.667x |

These are Linux-hosted, interpreter-only Android product harness executions,
not phone/iPad hardware. Four alternating processes per variant each retain
three post-startup samples per case. All outputs match bytes and SHA-256. Python,
GCC, CoreMark and physical iPad acceptance are outstanding; gzip alone does not
establish the full 2.0–3.5x application goal.

Final host-cost code-section growth is 42,408B Apple / 44,048B Linux, below the
64KiB phase cap. Fast handlers alone occupy 22,812B / 22,736B across both
providers; the earlier aspirational 20KiB-per-provider total tail budget is not
established by this measurement. No Cartesian product of addressing/op widths
was added. Cold allocation, Rc clone/drop and O(touched) reset are per slice;
declined/admission work remains visible in checked-mode results.

The first development cohort's readonly slowdown was larger (roughly 1.5x
elapsed); its raw data and intermediate source are kept separately. A partial
cohort started during linking was discarded and rerun after all builders exited.
Neither is mixed with the accepted final measurements. See the
[receipt manifest](receipts/interpreter-data-tlb-20261130/manifest.json) for raw
samples, commands, check logs, source hashes and final frameless audits. Frozen
ELFs remain at `target/local-ci/io/interpreter-p1-20261130`.
