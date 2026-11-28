# Native JIT generic-fallback removal — 2026-11-28

The Linux/Android ARM64 native configuration no longer compiles the generic
one-instruction interpreter entry or its interpreter Engine. Every cold cache
lookup produces existing native code, a typed operation/boundary or the original
instruction-fault descriptor. `Cache::execute` and its helpers return
`Result<Executed, CpuFault>`; there is no optional result requesting fallback.

Original guest text, generated arithmetic/memory words, CPU/FP/register storage,
Memory/View permissions and COW, reservation tokens and execution-epoch handling
retain their existing ownership. No new native hot preflight, feature probe,
software extension bank, fence, lock or service thread is introduced. Existing
pure-interpreter builds are selected by compilation, including unsupported hosts;
iPad continues to depend only on the non-JIT interpreter. JIT still reuses shared
CPU storage and non-executing helpers from `trames-interpreter`.

## Closing the remaining encoding space

Before replacing the old final fallback, the original reference was exercised
for **all 1,191,182,336 complete words** outside the earlier owned categories and
already translated direct branches. Each returns its original exact-PC/word
instruction fault with unchanged whole architectural state. The test preserves
sentinel GPR/vector/TLS/NZCV/FPSR state and forbids data access; the normal selector
check also exercises cached reference decoding. The optimized complete-word
check was explicitly executed, not merely listed as an ignored test.

The scope is primary groups 0/1/2/3 and remaining control bytes
`55/56/57/76/77/f6/f7`. The independent **1,163,264-selector LLVM 23** audit uses
architectural regions rather than production ownership predicates. Baseline
FP/AdvSIMD decoding recognizes only UDF in this scope. A separate scalable model
recognizes SVE/SME allocations, which the current CPU profile does not advertise
or execute. These words are not all architecturally unallocated. Arm's
[encoding index](https://fooptrvoid.github.io/arm-mra-2024-12-isa-a64/encodingindex.html)
provides the primary allocation context. LLVM allocation is an independent
cross-check, not a claim of host capability or complete scalable-state support.

## Execution and compile-time evidence

- **4,719** frozen words check cold/warm negative-cache lookup, epochs and legacy
  embeddings, budget boundaries, page/fetch traces, code replacement and removal
  of execute permission. Decoder-page tracing catches the old interpreter entry
  even when a fault retires zero instructions. The same test really fails on the
  unchanged baseline after successful compilation.
- **639** dirty-GPR/vector, checked-memory callback and budget programs retain
  whole-state and exact fault-prefix retirement across three memory modes.
  Separate page-edge, zero-budget, 130-node eviction and exact reservation-token
  tests retain original boundaries without interpreting an unknown instruction.
- Native Debug and Release each pass **47 unit + 154 integration (201)** checks.
  The complete remaining-word audit is an additional explicit optimized pass.
  Previously verified unchanged complete-system/load-store and LUT long checks
  are reused; the default suite's three ignored long audits are not represented
  as three new executions in this batch.
- Emitted optimized LLVM IR contains both concrete Memory/View run entries and
  **zero** interpreter execution references in the native module. Its pure
  interpreter positive control contains both entries and **four** execution
  references. This checks the JIT module, not every interpreter symbol linked by
  explicit reference/probe tests.
- Actual public native Engine layout changes **304 → 192 bytes**; CPU remains
  **1,008 bytes**. A native-only literal construction also makes an interpreter
  Engine field a compile error. This is static object size, not process RSS or
  an application speed measurement.
- Six old/current raw machine-code cohorts are byte-for-byte identical: scalar
  **838**, vector **1,094**, control **2,816**, system **2,700**, LUT **576**, and
  **4,107** memory metadata entries including **3,506** published fragments.
  Frame/Block/Node and operand layouts remain unchanged. No timing or KVM-parity
  claim follows from code identity; prior short-loop timing variance stays open.

## Platforms and reproduction

Linux pure-interpreter configuration and Apple fallback each pass **149** JIT
integration checks. Scoped native/Apple/amd64 strict Clippy passes. The shared
interpreter and host-compute sources are unchanged from the previous green
Runtime; their earlier checks are reused. Owner CPU manifests/lock and every
Runtime manifest match the frozen iPad isolation provenance, so that unchanged
non-JIT dependency graph and iOS interpreter build are reused. No owner iPad
tracked file, lock or Runtime pin is modified.

Android core passes JIT **12** / default **1** on Linux and Apple, scoped strict
lint, feature isolation and notice checks. Its explicit opt-in CPU probe adds
**780** boundary/model programs with dirty integer/FP prefixes, precise faults,
whole state, unchanged guest text and zero fallback decode/retirement. JNI schema
1, 40-byte result and flags are unchanged. SDK/NDK/JDK/APK/device work stays on
Windows; actual app-UID/ART/large-page and positive extension hardware acceptance
remain separate milestones.

Reproduce the normal suite with `cargo test -p trames-jit --features
native-aarch64 --locked`; run the full reference closure with the same command
plus `--release complete_remaining_words -- --ignored --nocapture`.
`scripts/audit-jit-no-fallback.py` uses the existing Rust LLVM 23 library on Linux
and emits the independent fixture/oracle. Emit native and pure IR with
`cargo rustc -p trames-jit --release --locked --lib --features native-aarch64 --
--emit=llvm-ir` and the `--no-default-features` variant, then run
`scripts/check-jit-execution-ir.py MODE FILE --output REPORT` on both modules.
The [receipt](jit-no-fallback-20261128/receipt.json) freezes exact commands, source
and artifact hashes, full-word scope, baseline failure, code streams and results.
