# JIT Phase 2: resident register ABI — 2026-11-29

[Owner plan](../roadmap/jit-1.30x-owner-plan-20261129.md) /
[implementation ledger](../roadmap/jit-1.30x-implementation-20261129.md).

Phase 2's ABI implementation and functional/platform checks are complete.
**The full 1.30x performance budget is NOT met.** Matched gzip shows no clear
incremental speedup; shared writable helper modes regress. Phases 3–4 remain
required. This receipt uses the existing Mac Linux VM; no phone, emulator, APK
installation or Geekbench run occurs.

## Implementation

The fixed owner map keeps 24 guest GPR/SP values in host registers and the eight
cold GPRs in the frame's first aligned 64-byte cache line. Only host x16/x17/x30
are scratch; x18 is untouched and real host SP stays aligned and balanced.
The shared scalar lowering trait chooses physical operands at compilation;
there is no new runtime decoder/check. Guest v0–v31 use identity host registers
once activated, and NZCV remains live across blocks and ordinary memory probes.
Block budgets use non-setting SUB/TBNZ with exact cold debit restoration; public
unsigned budgets above i64::MAX are safely chunked. Memory base/destination
writeback follows successful native access. The owner's amended AND/ADD page
range sequence is retained.

The outer 160-byte AAPCS64 trampoline saves x19–x30 and d8–d15. Each Rust memory
helper saves/reloads all active full-width q0–q31, including high halves of
v8–v15; every helper/native return restores host FPCR/FPSR first. Callback noise
cannot pollute guest state. Canonical CPU bank pointers refresh after the last
CPU access. A separate persistent Session slot uses RAII borrowed-pointer erasure
on return/unwind, with only compile-time layout/debug-only exclusivity checks.

Native links, dual branches and the third IBTC ABI class share the resident map.
Pure scalar/SVC C fast entries and syscall tails remain. No-epoch embeddings and
closed native LL/SC windows/MOPS retain their original typed boundaries;
non-window exclusives use their original native callback/reservation token
inside the resident ABI. Generic interpreter fallback remains compiled out.

Architectural hot-register/NZCV spills at block boundaries are removed. Exact
exported diagnostics still use three metadata instructions per scalar block or
four per memory-containing block, with no per-access hot counter store. Literal
zero total boundary loads/stores is not claimed. Region aggregation is deferred
to Phase 3; shared-page raw region leases to Phase 4. Shared Memory code and
feature manifests are unchanged; prior shared Memory checks are reused.

## Resolved application-only regression

The first actual gzip run exposed a legacy runner cold continuation that accepted
any `unified` target, including the incompatible resident entry. It entered that
entry with a legacy frame and faulted during its IBTC lookup. The cold runner now
requires its own ABI, just like native links; non-window LL/SC lowering also stays
within the resident ABI. Two focused regressions cover mixed ABI cold successors
and exclusive-load → branch → RET execution. Frozen failed logs/GDB registers
are retained separately and are not mixed into successful timings.

## Validation

- Linux AArch64: strict all-target Clippy, **97 passed / 4 existing manual audits
  ignored**, and **158 passed** differential tests.
- Canary-wrapped actual native entry checks all host x19–x29, d8–d15 and unchanged
  x18 on normal, budget, epoch and fault exits. Full-width vectors with nonzero
  high halves survive a real Rust backing callback that deliberately destroys
  v0–v31. Host FPCR/FPSR, exact faults/retirement, cold operand pressure, persistent
  slot/unwind cleanup and huge budgets are covered.
- Existing all-16 NZCV combinations with budgets 1–25/64, cross-page/permission
  faults and delayed writeback pass using the new ABI. New codegen checks verify
  in-place hot scalar words, no boundary NZCV traffic and SUB/TBNZ guards.
- Android AArch64 all-target JIT cross-check and actual Android Core startup CPU
  probe pass. The probe/application runs on Linux, not in an Android app UID.
- Apple default: **153 passed** differential tests, strict all-target Clippy and
  iOS CPU facade check. The default iPad all-features normal dependency graph has
  the interpreter and no JIT. Later native-only fixes are excluded from Apple;
  its unchanged passing checks are reused.

## Matched real application performance

Same VM/fixtures/timer/inputs as Phase 1. Timing children inherit virtual CPU 2;
physical placement/frequency are uncontrolled. No background build/test runs
occurred during sampling. Native before/after brackets two Phase 1 and two
Phase 2 lanes; four samples per case/lane discard the first, giving six timed
samples per family/case. Timer includes fork/exec, gzip, file I/O and wait, and
excludes fixture setup/PTY polling. Every child exit, output length and SHA-256
matches. The frozen Phase 1 comparator is `336f85dd`'s measured OR variant;
current Phase 2 includes the later same-word-count AND amendment.

| Input bytes | Native ms | Phase 1 ms | Phase 2 ms | Phase 2/native | Elapsed change vs Phase 1 |
|---:|---:|---:|---:|---:|---:|
| 919304 | 35.646 | 194.331 | 191.134 | 5.362x | -1.65% |
| 3677216 | 135.090 | 757.330 | 761.137 | 5.634x | +0.50% |

These changes are small and inconsistent across input sizes; they do not
establish an application speedup. The new ABI alone does not meet 1.30x.

## Full microbenchmark matrix

Eight alternating native/Phase 1/Phase 2 process cycles, five samples after a
250 ms warmup per cell. Ratios are medians of eight process medians. All output,
architectural state, exact memory counts and zero-fallback assertions pass.

| Workload | serial | private | guarded | readonly |
|---|---:|---:|---:|---:|
| integer-33 | 1.007x | 1.002x | 1.002x | 1.006x |
| memory-hot | 1.775x | 1.774x | 111.423x | 129.660x |
| memory-two-blocks | 1.006x | 1.006x | 418.453x | 490.755x |
| memory-stream-512k | 1.067x | 1.099x | 209.819x | 249.820x |

The offline memory checker returns **1: NOT met (4 pass / 8 fail)**. Private
memory timings are essentially unchanged against the matched Phase 1 lane.
Writable shared helper modes are **15–38% slower** than that comparator. Full
canonical register-bank preservation across every helper adds work; assigning
the entire regression to one instruction cost would require cycle profiling.
Phase 4 must remove those per-access callbacks without weakening the canonical
region/concurrency contract.

`memory-hot` is still bimodal/layout-sensitive: both JIT versions are unchanged
against each other, while this cohort's native timing differs from the earlier
receipt. The lower ratio versus the old published 3.46x is not credited to Phase 2
or presented as proof of the proposed alignment cause.

The next planned stage is bounded CFG regions, same-base memory groups, bounded
indexed loans and controlled alignment experiments. Actual spans/TLB/metadata
costs must be measured; no predicted 1.30x speedup is accepted as evidence.

[Raw samples, source/binary hashes, checks and resolved crash](receipts/jit-phase2-20261129/manifest.json).
ELFs remain in the local measurement directory to avoid committing binaries.
