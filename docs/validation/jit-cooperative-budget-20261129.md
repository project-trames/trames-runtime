# JIT cooperative budgets and optional diagnostics — 2026-11-29

[Owner amendment](../roadmap/jit-cooperative-amendment-20261129.md) /
[ordered complete goal](../roadmap/acceleration-rounds-20261129.md).

This round completes the Phase 2.2 count-policy amendment. Matched gzip takes
**43.46% / 46.74% less time** than resident-ABI baseline `0aa4fc9e`, reaching
**3.117x / 3.009x native**. The overall **1.30x gate remains NOT met**; this does
not complete JIT Phases 3–4, the interpreter plan or thunk/Vulkan plan.

## Delivered policy

- Ordinary unbounded Session workers request cooperative complete blocks. A
  short tail after progress yields for fresh credit and never compiles a budget
  prefix. The poll quantum increases from 16,384 to 65,536. Unused credit is
  refunded at the existing worker boundary, with no VM checkpoint or new actor.
- A positive entry smaller than one block can run at most 63 extra instructions;
  zero budget does not run. All host credit deductions, including accepted HLTs,
  saturate so a subsequent NativeCall cannot underflow. Ptrace single stepping
  and explicit hard-budget/test APIs retain exact instruction retirement.
  CPU PC, fault cause, registers and delayed memory writeback remain precise.
- Emitted resident block/memory diagnostics default off. Cold compilation omits
  the scalar three-word / memory four-word update. The typed memory helper's
  statistics variant is selected before entry; guest instructions/accesses do
  not check a statistics flag. `statistics_enabled()` reports availability;
  memory/link diagnostic getters return zero when disabled. Cold compiler and
  typed-window/boundary bookkeeping remain outside ordinary native loops.
- Exact stepping retains at most 256 inactive prefix owners by key/page identity.
  Reuse revokes old edges, assigns a fresh generation, revalidates the existing
  page token and keeps RX ownership; no republish, unmap or data-TLB invalidation
  occurs on a hit. Code changes recompile correctly. No guest bytes are changed.
- Android reads `[flags]` from the existing environment manifest and applies the
  backend options at cold session setup. Flags survive clone/exec. CPU probes
  explicitly opt into counters instead of enabling them for product execution.
  Common engine hooks have static default implementations; Apple/interpreter
  graphs gain no JIT dependency or ordinary memory check.

```toml
[flags]
jit_stats = false
jit_cooperative = true
```

`TRAMES_JIT_STATS=1` / `0` is a cold host override for environment statistics.
`jit_cooperative=false` selects precise scheduling; debugger/hard-limit precision
wins even when cooperative mode is enabled. Configuration takes effect when the
environment starts. Embedders can select diagnostics with `Engine::set_statistics`
and task options with `Cpu::set_execution_options`. Direct bounded `run` /
`run_parallel` remains the explicit exact acceptance API.

## Validation

- Linux AArch64: **102 unit passes / 4 existing explicit manual audits ignored**,
  **159 differential passes**, strict all-target JIT and common engine/session/
  distro Clippy. Generic interpreter fallback is compiled out in the native build.
- Added acceptance covers emitted counter absence, repeated non-divisible
  cooperative quanta with no prefix/node growth, exact-prefix RX/TLB reuse,
  modified-code rejection, bounded prefix storage/fresh generations, flag
  inheritance, and complete CPU/memory/fault state with statistics disabled.
- Apple default JIT/interpreter: **154 differential passes**, strict JIT/common
  Clippy and **10 environment tests**. Linux config roundtrip also passes.
- Original interpreter worker conformance passes five focused cases: repeated
  polls, concurrent non-divisible hard quota, credit reclamation, NativeCall
  protection/fallback refunds and cancellation/teardown of endless workers.
- Android AArch64: JIT all-target and complete Core all-target checks pass.
  Core startup CPU probe passes on Linux. The first Core cross-check lacked
  NDK ranlib; retry with explicit `llvm-ranlib` passes. Existing vendor/Vulkan
  warnings are outside the modified sources.
- iOS AArch64 CPU check and execution/project boundaries pass. Shared Memory
  implementation and dependency manifests are unchanged, so prior Memory checks are reused.

## Matched gzip performance

Existing Mac AArch64 Linux VM, 4 KiB Linux pages, 6 vCPU / 8 GiB. Timing children
inherit virtual CPU 2; physical placement/frequency are uncontrolled. All compile
and test jobs finished before measurement. Same BusyBox, loader, timer, fixture
and inputs as the earlier receipt; every child exits zero, output length and
SHA-256 agree. Native before/after brackets two old and two candidate lanes.
Four samples per case/lane discard the first, leaving six timed samples per
family/case. Timers include fork/exec, gzip, file I/O and wait, excluding setup
and PTY polling. This is Linux-native versus Linux-hosted product JIT, not an
Android app-UID or Darwin-native run. No phone/emulator/APK operation occurs.

| Input bytes | Native ms | Baseline ms | Candidate ms | Candidate/native | Elapsed reduction |
|---:|---:|---:|---:|---:|---:|
| 919304 | 34.590 | 190.676 | 107.804 | 3.117x | 43.46% |
| 3677216 | 130.764 | 738.774 | 393.452 | 3.009x | 46.74% |

The measured change combines cooperative credit/prefix behavior, the larger
quantum and disabled diagnostics. It is not attributed entirely to one cause.

## Optional diagnostic cost

Same candidate ELF, alternating statistics off/on process order over four cycles,
with 12 post-warmup samples per family/case. Scheduling policy/quantum stay equal.
All outputs match. Enabling diagnostics adds about **5.9%** on these workloads.

| Input copies | Statistics off ms | Statistics on ms | Added elapsed time |
|---:|---:|---:|---:|
| 1 | 105.736 | 111.962 | 5.89% |
| 4 | 395.267 | 418.644 | 5.91% |

## Whole microbenchmark gate

Eight alternating native/old/new process cycles, five samples after a 250 ms
warmup per cell. Native uses the frozen baseline micro ELF to retain its exact
loop layout. Timed candidate records explicitly say `statistics=false`; their
zero memory diagnostic fields mean unavailable, not no accesses. A separate
untimed diagnostic-on matrix verifies all exact memory totals, state/output and
zero-fallback assertions. Ratios are medians of eight process medians.

| Workload | serial | private | guarded | readonly |
|---|---:|---:|---:|---:|
| integer-33 | 1.004x | 1.000x | 1.001x | 0.999x |
| memory-hot | 3.495x | 3.495x | 214.658x | 250.547x |
| memory-two-blocks | 1.006x | 1.006x | 413.579x | 475.833x |
| memory-stream-512k | 1.111x | 1.138x | 217.332x | 251.171x |

The checker returns **1: NOT met (4 pass / 8 fail)**. Pure-loop candidate timings
are essentially unchanged versus the matched resident baseline; shared helper
modes improve only slightly. The Native memory-hot comparator still varies
across cohorts even with a frozen ELF, so no alignment cause is declared proven.
Phase 3 owns regions, memory grouping/index loans and controlled layout; Phase 4
owns shared-page inline region gates and bounded leases.

## Remaining overhead and plan differences

Single-block budgeting still emits SUB/TBNZ (two flag-preserving words). Removing
forward-block counting and approximating backedges/exits belongs to the next
region phase. Legacy no-epoch frame code retains its control/accounting ABI;
normal Memory/View execution uses the resident compiler. The current source
already protected canonical hot links from prefix targets, contrary to that
part of the amended root-cause text; prefix publication/TLB churn was still real.
No baseline count of 100,000 remap calls is claimed from these measurements.

The prefix cache adds bounded code/decoded-owner storage and a cold BTree lookup
for exact stepping; misses/eviction still perform normal W^X publication/retirement.
Quantum growth can delay control observation by one larger scheduling interval;
finite limits remain precise and the targeted cancellation test passes. Flags
are read at setup, with a cached option comparison at slice entry; no getenv,
permission check, lock, fence or statistics branch is added per guest instruction.
Full GPR/vector Rust helper preservation is unchanged and still dominates shared
writable modes. These costs stay recorded for the following phases.

[Raw checks, samples, hashes and diagnostic ablation](receipts/jit-cooperative-20261129/manifest.json).
Frozen ELFs remain local to avoid adding binaries to the repository.
