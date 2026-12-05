# JIT v2 native execution / private Fastmem checkpoint

Date: 2026-12-05 (Asia/Hong_Kong).

This is the first M1 implementation checkpoint for
[jit-v2](../architecture/jit-v2.md), **not completion of M1–M4 or an Android
production/performance acceptance**. The old JIT and product backend selection
remain in place.

## Implemented

- Independent `trames-jit-v2` workspace member, with no dependency on the old
  JIT. `native-aarch64` emits executable code only on AArch64 Linux/Android.
  Apple/iOS and other ISAs compile the interpreter adapter.
- One `repr(C, align(64))` Context and one assembly entry/exit ABI: 25 resident
  registers including guest SP, seven cold guest registers, no allocation of
  platform x18. Entry/exit save AAPCS64 callee-saved registers and contain CFI.
- Integer encoding allowlist and register-field rewriting, SP/XZR distinction,
  three-source cold-register handling, PC-relative constants, direct SVC exits,
  TLS/TLS2 virtualization, conditional/direct/indirect control-flow exits.
  Unknown encodings, HLT/native-call signatures and unsupported memory/system/
  vector operations use the original interpreter's single instruction boundary.
- Baseline scalar FP and selected vector-only operations with lazy FP activation
  once per block. Pure integer entries do not touch the FP/NEON bank. Original
  guest FPCR bits and sticky FPSR bits survive hosts that ignore those bits;
  host FPCR/FPSR and d8–d15 are restored on exit.
- Strict anonymous W^X code chunks with the RFC's 768KiB code / 256KiB adjacent
  link-area geometry. Independent host pages change RW to RX once; published
  pages never become writable. The 32MiB pool bounds retained cache generations;
  executing blocks pin their code with Arc. The adjacent link area is reserved
  but links are not installed yet.
- 16GiB private Fastmem arena with 64KiB guards, a process-wide 128GiB VA budget,
  and host-granule-aware projections of the original protected CpuMemory RAM.
  Scalar unsigned-immediate and unscaled loads/stores use flag-preserving
  UBFX/CBNZ/UBFX/ADD plus a native access. Consecutive accesses sharing an
  unchanged base reuse x30 as the host base; later accesses need only the native
  memory instruction (plus cold-register transfers, when needed).
- A separate per-code-page recovery index with compact sorted per-block fault
  tables in `trames-memory`. No per-instruction insertion into the legacy 1M
  fixup table. The existing signal chain recovers only hardware memory faults
  at registered instruction PCs and in registered data ranges. The handler
  performs atomic/table reads and context edits only, never allocation, locks,
  mremap, callbacks or unwind.
- Precise run/run_parallel, precise scheduled execution and requested stepping
  use the reference engine. Non-precise execution has bounded block dispatch,
  assignment-specific interrupt tokens and deadline checks at Rust boundaries.
  Old interrupt handles cannot affect the next worker assignment.

## Memory and unsafe contract

Generated loads/stores use raw machine accesses to the original guest bytes;
they do not form Rust byte references, copy guest RAM, acquire stripe locks or
insert data-memory barriers. This follows the owner's explicit instruction to
use controlled unsafe/assembly where it keeps the hot path direct.

For this checkpoint, native projections use the existing **private protected
CpuMemory export**. The complete host granule must have readable contiguous
exports and the requested write grant. Holes, write-only mappings, unsuitable
16KiB groups, backed/COW/unprepared pages and guarded shared Views fall back to
the canonical memory operation. Writes to executable pages are not exported.

Each native entry ends its projection before another CpuMemory operation,
fallback, source fetch, syscall or callback. Revoke replaces the alias with
PROT_NONE; if replacement fails, the entire reservation is unmapped before
releasing page-writer leases. This also occurs on unwinding via the arena owner.
There is no persistent software lease over a fork or mapping change.

Signal-table owners remain alive through every executing `Arc<Block>`. Each
published code page has one table owner; registration retires before code VA is
unmapped/reused. Thus an interrupted exact registered PC pins the immutable
table the handler reads. This is an unsafe ownership contract, not a lock or
allocation in the signal handler.

These are deliberately private M1 lifetimes. They do **not** establish the M3
shared-hardware `HardwareStorage`/`HardwareWait` protocol. No claim is made that
shared workloads already use native Fastmem or satisfy the throughput target.

## Validation

Matching-ISA execution: existing Lima ARM64 Linux VM, kernel
`7.0.0-44-generic`, 4KiB host pages, pinned `nightly-2026-10-16`.

- Linux: `cargo check`, Clippy with `--all-targets -- -D warnings`, and native
  Debug/Release differential tests passed. The core Release run had four unit
  tests and ten integration tests; the final FP change additionally passed
  three affected FP/host-state tests, including two new tests.
- The existing scalar corpus supplies **102,472 execution rows + 9,095 rejected
  rows = 111,567 cases**. These compare all GPRs, SP, PC, NZCV, vectors, FPCR,
  FPSR, TLS/TLS2, exit kind and fault retirement against the interpreter.
  Unsupported classes still use interpreter fallback; this is semantic
  coverage, not a claim that every corpus row is natively translated.
- Additional cases cover cold/resident aliases, SP/XZR, flags, BLR x30 source
  ordering, branch conditions, HLT/fault prefixes, code rewrites, retired
  interrupt tokens, memory bytes, TBI, high-address fallback, unaligned/cross-page
  accesses, guard faults and failed stores on materialized/read-only pages.
- A route assertion on the 4KiB Linux host confirms a populated ordinary store
  and load actually project and retire in native code, with zero interpreter
  retirement for those instructions.
- Linux memory regressions: one new compact-recovery test, 38 MMU tests
  (including unrelated-host-fault subprocesses), and two legacy native-code
  registry tests passed.
- macOS AArch64: Clippy and the ten-test interpreter-adapter integration suite
  passed with all features. Native-only corpus/route tests explicitly skip here;
  this is not native JIT execution on Apple.
- Apple memory regressions: 36 MMU tests and two legacy native-code registry
  tests passed, including the existing host-signal forwarding subprocesses.
- `cargo check -p trames-jit-v2 --all-features --target aarch64-apple-ios` and
  `--target aarch64-linux-android` passed. Android cross compilation is not
  Android execution or SELinux/ART/16KiB acceptance.
- Runtime execution-boundary checks and generated dependency-notice checks
  passed after adding the new first-party crate to their inventories.

## Remaining gates and design corrections

- Full differential category reuse beyond the scalar corpus, Android device
  testing, and native Linux 16KiB execution remain outstanding.
- The cache is still engine-local. Every dispatch checks source bytes, ends
  private aliases and returns through Rust. Do not benchmark this checkpoint as
  the M2 fast execution loop or claim any native-ratio target is met.
- M2 still needs persistent admissible entry loans, RW link slots, RAS, IBTC,
  generated backedge/indirect safepoints and Linux stack/mmap VA configuration.
  M3 needs VM-shared code/arena ownership, shared page revoke/borrow waits,
  atomic/LL-SC and SMC protocols, and active-VM VA budgeting.
- Arena creation failure currently uses the interpreter; per-page projection
  failure executes that instruction canonically. The RFC's mremap startup probe,
  adaptive VA geometry and separate minimal Soft-TLB tier are not implemented.
- RAS implementation must save host LR in a bounded, aligned host frame at
  nested calls and restore/pop it on return. `blr` overwrites LR; the draft's
  bare `blr/ret` sequence plus an unused stack sentinel is not sufficient.
- `ldp` of two fields cannot by itself pair concurrent tag/target updates.
  The revised RFC selects a worker-private 64KiB IBTC, updated only by its
  owner outside generated execution, avoiding shared-table synchronization.
- Fastmem immediate guard sizing must include 16-byte vector offsets (up to
  65,520 bytes), not only the scalar maximum cited in the draft. The existing
  64KiB guard has room for that operand, but native vector memory remains pending.

M4 product cutover and removal of the old backend must wait for these gates.

The subsequent [review follow-up](jit-v2-review-20261205.md) adds BTI enforcement,
packed page publication and host-page recovery indexing; the measurements above
describe the original bootstrap, not that follow-up.
