# JIT v2 M2: persistent Fastmem and cooperative edges

2026-12-05 (Asia/Hong_Kong), following runtime `2fc87cd3`.

Follow-up: [slab ownership, immediate links and profiled hot paths](jit-v2-m2-hotpaths-20261205.md).
The measurements below remain this historical checkpoint.

The 3,677,216-byte gzip workload now takes **233.957 ms / 1.869× native**, down
from the prior checkpoint's 5,201.117 ms / 42.076×. Outputs remain identical.
This fixes the Arena lifecycle regression; it does **not** pass the full M2
performance gate (gzip ≤1.35× and all microbenchmarks ≤1.25×).

## Changes

- Failed legacy projections release only writers acquired for that attempt;
  a kernel projection failure revokes its own granule. Unrelated hot mappings
  survive. Only an unrecoverable kernel revocation failure destroys the arena.
- Production Views opt into the existing HardwareStorage ownership model.
  Anonymous pages transfer once into canonical shared host storage; generated
  instructions address aliases of those same bytes. View aliases survive
  syscall returns, checked fallback and scheduling boundaries. Custom providers
  that expose only entry-scoped CPU loans keep that original lifetime contract.
- The View mapping journal/COW version invalidates changed bindings; a worker
  changing address space releases its old bindings. A host byte borrow revokes
  aliases of its physical host granule synchronously through the existing
  HardwareStorage gate. The next access rearms that granule. Ordinary raw CPU
  accesses use the original memory model and do not acquire this mutex or
  perform extra byte publication. Canonical owners outlive their aliases.
- Fresh anonymous 16KiB groups share one allocation and borrow gate across their
  four guest subpages. Mixed permissions or incompatible existing allocations
  use checked access for that granule. No actual 16KiB kernel/device validation
  is claimed here; the execution host has 4KiB pages.
- Present instruction epochs permit linking. Cold dispatcher/fallback boundaries
  compare their actual values; entry validation still verifies code identities
  and bytes. Dynamic-code rewrite and linked-loop regressions cover this path.
- Normal cooperative compilation omits retirement updates and budget/deadline
  reads. Its safepoint is exactly `ldr w17,[x28,#stop_flag]; cbnz w17,yield`.
  An assignment-owned Arc holds the worker Context and separate atomic stop
  field. Other threads access only the latter. Cooperative instruction counts
  are zero (unavailable); finite-budget or explicitly deadline-constrained
  development runs retain the separate counted mode. Precise execution remains
  the reference interpreter. Asynchronous exit is exercised with a real native
  infinite loop; this change adds no timer or service thread and does not claim
  new scheduler fairness/timer delivery coverage.
- `loop_registers.rs` and its special loop promotion are removed.
- SIMD pairs and multiple-structure LD1/ST1/LD2/ST2/LD3/ST3/LD4/ST4 now execute
  natively, including register wrapping and post-index updates. Tests exposed
  partial multi-register stores on a later-page abort. Transfers crossing a
  guest page use checked execution before any element commits; ordinary
  page-contained transfers execute the original native instruction. NZCV,
  registers, FP state, memory and failed writeback are compared with the reference.

## Results

All timed runs were sequential, after builds completed, on the same AArch64
Linux VM. Native gzip cohorts bracket the JIT run; all are pinned to virtual
CPU 2. Discard the first of four samples per input per cohort. Native medians
combine the remaining six samples; JIT medians use the remaining three.
Physical core affinity and Android device performance are not established.
The unchanged real application harness exercises Session, VFS, PTY and process
execution; no deployed product backend was switched.

| Input bytes | Native median | JIT median | JIT/native |
| --- | ---: | ---: | ---: |
| 919,304 | 31.306 ms | 68.704 ms | 2.195× |
| 3,677,216 | 125.174 ms | 233.957 ms | **1.869×** |

All eight gzip processes exited zero. Output sizes are 517,581 and 2,070,447
bytes; their SHA256 values match both native cohorts and the previous checkpoint.
The PTY reaches `HOST_COST_DONE`. See the [derived gzip results](jit-v2-m2-residency-20261205/gzip-summary.json)
and [full transcript](jit-v2-m2-residency-20261205/gzip-final.json).

Same-instruction microbenchmarks use 32 fresh processes per case, six warm
iterations per process, alternating native/JIT ordering and virtual CPU 2:

| Case | Native median | JIT median | JIT/native |
| --- | ---: | ---: | ---: |
| Scalar | 13.680 ms | 13.883 ms | 1.015× |
| Repeated load/inc/store | 41.681 ms | 33.610 ms | 0.806× |
| Cold GPR loop, promotion removed | 13.824 ms | 39.183 ms | **2.834×** |
| Pointer chase | 67.119 ms | 134.825 ms | **2.009×** |

Pointer chase did not materially improve after removing accounting; its earlier
2× result cannot be attributed to accounting alone. The memory result below 1×
is specific to this emitted layout and VM, not a general speedup claim. Cold GPR
and pointer cases remain failed gates. [All samples](jit-v2-m2-residency-20261205/samples.jsonl)
and [metadata/summary](jit-v2-m2-residency-20261205/summary.json) are retained.

## Validation and reproduction

- AArch64 Linux: 18 JIT unit tests and 31 differential tests passed, including
  the existing scalar encoding corpus, COW, engine address-space reuse, dynamic
  epochs, local projection failure, host-borrow rearming and vector faults.
- Linux memory: 35 hardware tests and one Fastmem recovery test passed; two
  timing-only diagnostics remain ignored. Apple memory: 33 hardware tests passed,
  with the same two diagnostics ignored.
- Apple JIT adapter: 26 differential tests passed. JIT all-target Clippy passed
  on Linux and Apple. Android JIT/tests and iOS JIT cross-checks passed.
- The real Linux application release build, Runtime execution-boundary checks
  and third-party notices check passed. Android device execution, shared M3
  acceptance and full M2 performance acceptance remain outstanding.

Use the commands and fixture in the [original checkpoint](jit-v2-m2-20261205.md#reproduction-and-provenance).
Run native tests serially (`-- --test-threads=1`) because their independent
arenas share the process VA quota. Run the microbenchmark runner under
`taskset -c 2`. This directory retains the harness source archive, source hashes,
binary hashes, native cohorts and Linux test log for this measurement.
