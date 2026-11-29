# JIT Phase 1: persistent Session, bias TLB and native links — 2026-11-29

[Owner plan](../roadmap/jit-1.30x-owner-plan-20261129.md) / [implementation ledger](../roadmap/jit-1.30x-implementation-20261129.md).

This receipt describes checkpoint `336f85dd` (the OR-of-endpoints variant).
The [in-place AND/ADD follow-up](jit-bias-mask-20261129.md) supersedes that
sequence; the raw timing samples below retain their original code identity.

Phase 1 is implemented and functionally validated. The complete **1.30x budget remains NOT met**; Phases 2–4 remain open. No phone, emulator, APK or Geekbench score is involved.

## Delivered behavior

The worker retains one typed heap frame and two 512-slot, 16-byte bias tables. A slice RAII loan clears only filled rows at SVC, invalidation, retries, unwind and final return. The typed frame drops owned fault storage and erases CPU/provider/epoch pointers between uses. Layout and exclusive-slot assertions are compile-time/debug-only. Single scalar/SVC C fast entries remain available.

Ordinary byte probes use nine flag-preserving lookup instructions at this ABI, followed by the guest memory instruction; x26 pinning in Phase 2 removes the table-pointer load. Stores add one table-select ADD. Wider accesses check both endpoints with ADD/OR before the existing shift/CBNZ. Pair/ordered/atomic/structure instructions add the effective alias address before issuing their original hardware opcode. Constant struct/stack offsets use one ADD/SUB where encodable. No hot per-access counter store or branch around an inline slow stub remains. Exact accounting uses one register ADD per retired memory-containing block and cold prefix accounting.

Separate conditional exits retain both outcomes without loading/comparing 64-bit guest PCs on the normal linked path. The indirect target cache admits only canonical, identity-checked full entries of the same native ABI. Source generations and swap-removal backreferences revoke incoming edges in time proportional to the related edges before RX ownership is released. Packed quiescent W^X allocation is reused.

Integer and NEON blocks share the product frame and native links. FP scope activation is lazy; generated code restores host FPCR/FPSR before **every** Rust helper and every native return, and resumes the original guest environment without adopting provider FP noise. Full-width guest vector bindings survive helper transitions. x18 is untouched; the 16-byte outer host frame and existing helper stack frames remain balanced.

## Corrections to the input

The proposed adjacent-page hash proof is false: `0x1ffff000` and `0x20000000` both select slot 256. A page-tail delta against the next page can wrap into a false hit. OR-ing start and end deltas prevents it without changing NZCV or adding a second branch; byte accesses retain their shorter path. A controlled-alias native test catches silent reads through this wrong tag, including TBI addresses and 2/4/8/16-byte operands. Write-only aliases never create read/RMW permission; they remain on the canonical checked store path.

Filled-row retirement is O(filled slots), not O(1). Arbitrary paths require per-block memory accounting, so literal zero hot accounting instructions is not claimed. IBTC also rejects a null entry when a malformed guest BR names its MAX sentinel. Predicted admission rates, the proposed memory-hot alignment cause and blanket TSan cleanliness are hypotheses, not acceptance evidence.

## Validation

- Linux AArch64: strict all-target Clippy, **89 passed / 4 ignored** unit tests and **158 passed** differential tests. The ignored cases are the existing explicit full-word/manual audits.
- New acceptance covers TLB collisions/rights/cleanup, nested retry/unwind, persistent frame reuse/pointer erasure, all 16 NZCV combinations and budgets 1–25/64, dual-arm/indirect alternation and targeted eviction, MAX BR misses, and NEON → integer cross-page helper → NEON transitions with nonzero vector high halves and exact host FP state after every short return. Debug-only slot assertions were exercised separately.
- Android AArch64: all-target native JIT cross-check; real Android Core startup CPU probe passes. Its old address-reuse diagnostic assertion was removed because the new bias path supersedes that lowering; state/output, exact memory counts, hardware hits and zero-fallback checks remain.
- Apple default interpreter: **153 passed** differential tests and strict all-target Clippy. A pre-existing default-feature test compilation error was fixed by gating its native-only API assertion. iOS AArch64 interpreter check and project/execution boundaries pass. Subsequent native-only edits are fully excluded from Apple builds; dependency manifests and shared Memory source are unchanged, so prior Apple/Linux Memory checks are reused.

## Matched real application acceptance

Existing Mac ARM64 Linux VM, 4 KiB pages, 6 vCPU / 8 GiB; all guest/native timing children inherit virtual CPU 2. Physical CPU placement/frequency are not pinned. This compares Linux-native and Linux-hosted JIT on the same Mac, not Darwin-native ELF execution. No background compilation ran during the measured cohort.

Same BusyBox, musl loader, static timer and exact inputs as the earlier checkpoint. Each lane takes four samples per case and discards its first; native before/after bracket two old and two candidate lanes, providing six timed samples per family/case. The application timer includes fork/exec, gzip, file I/O and wait, excluding fixture creation/PTY polling. Every child exit, output byte count and SHA-256 match. Production binaries have no profiling instrumentation. Generic interpreter fallback is compiled out, not merely unsampled.

| Input bytes | Native ms | Old JIT ms | Phase 1 ms | JIT / native | Elapsed reduction |
|---:|---:|---:|---:|---:|---:|
| 919304 | 36.412 | 502.647 | 197.127 | 5.414x | 60.78% |
| 3677216 | 134.797 | 1860.763 | 740.459 | 5.493x | 60.21% |

Interim bias-only and dual/IBTC receipts are included to separate those checkpoints; they are not mixed into final medians. FP/frame unification is a correctness/ABI foundation here, not a separately demonstrated incremental speedup.

## Whole microbenchmark matrix

Eight alternating process cycles of native/old/candidate; each cell warms 250 ms and records five samples. Ratios use the median of eight process medians. Same fixture words, output/state and zero-fallback assertions apply.

| Workload | serial | private | guarded | readonly |
|---|---:|---:|---:|---:|
| integer-33 | 1.003x | 1.000x | 0.998x | 1.004x |
| memory-hot | 3.461x | 3.460x | 157.226x | 209.122x |
| memory-two-blocks | 1.006x | 1.020x | 308.043x | 413.038x |
| memory-stream-512k | 1.069x | 1.092x | 155.365x | 211.358x |

The offline 1.30x memory checker returns **1: NOT met (4 pass, 8 fail)**. Repeated-address loops and writable shared-View modes remain outside budget. `readonly` is the historical two-View mode; its benchmark data is writable. No alignment cause or 1.30x compliance is inferred from these timings.

Next is Phase 2: pinned GPR/vector/NZCV state and flag-preserving budget guards. Its design must preserve exact memory diagnostics when x24 becomes the budget register. Region/bounded-span work and shared-page raw region loans stay in Phases 3–4.

Raw samples, hashes, scripts and compressed checks: [receipt](receipts/jit-phase1-20261129/manifest.json). ELF binaries remain in the local measurement directory rather than the repository.
