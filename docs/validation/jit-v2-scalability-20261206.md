# JIT v2: VM lifetime, multicore entry and architectural cold paths

2026-12-06, Asia/Hong_Kong. Base Runtime `faf96483`; paired product `49219925`.
The owner requested the P0/P1/P2 scalability and ISA/cache-maintenance repairs
following the [first completed SIMD runs](jit-v2-linux-geekbench-20261205.md).

## Changes

- VM ownership follows the original `Memory` and its execution snapshots through
  `ExecutionState`. Fork starts a new backend. Idle worker engines hold a weak VM,
  release shared Arena/Cache references at `finish_execution`, and retain only
  weak source-page identities plus proof values. Live Memory keeps its code and
  warm IBTC across assignments; exited Memory releases the 16 GiB reservation,
  resident bindings and code cache even with twelve dormant Engines retained.
- Entry reads the normal-lifetime constant membase without the Arena mutex.
  Its relaxed atomic becomes zero only on the existing kernel-revocation failure
  retirement path. VM mapping/joined-write tokens skip unchanged `Arena::sync`
  outside the mutation lock. Projection and actual mapping changes still take
  that existing object lock. No new coordinator or service thread is added.
- Read-to-write admission of the same canonical allocation upgrades protection
  in place. The initial concurrent stress exposed the previous transient
  PROT_NONE window during replacement; the repaired 1000-cohort test passes
  with zero interpreter fallbacks.
- Fetch/translation recognizes a bounded LL/SC superblock through up to sixteen
  following instructions. Conditional branches may leave the window; ordinary
  integer/memory instructions may remain before its paired SC. Unsupported
  helpers and branches into the window retain software monitor handling.
  Four workers exercise a conditional window with stack spills and zero fallback.
- LDXP/LDAXP/STXP/STLXP and host-supported LSE CASP preserve cold GPRs, SP bases,
  aliases, status registers, alignment and recovery. Common operand maps emit
  directly; scarce/noncontiguous CASP operands use a 64-byte frame restored on
  success and fault. Hardware-mode checked atomics and acquire/release use
  actual canonical raw ARM operands under the existing region ownership, with
  no guest slice and no `begin_host_access` alias revocation. Dirty publication
  and software reservation invalidation retain their existing protocol.
- Fault repair projects `context.fault_address - membase`. A first unaligned Q
  load across two unprojected pages takes exactly two faults/projections and no
  fallback; a repeat takes none. Integer LDR/LDRSW and SIMD S/D/Q literal loads
  compute their signed PC-relative address at translation and preserve precise
  state/faults; in-arena constants emit no dynamic address-range check.
- RAS sentinel return restores its frame and checks stop/IBTC inside assembly,
  preserving guest NZCV and live FP state. Rust, generated lookup and sentinel
  all hash `((pc >> 2) ^ (pc >> 14)) & 4095`. Warm post-syscall return completes
  in one native entry. Shared active readers use a separate read/write index;
  they do not acquire or wait for the publication pool. Persistent NEXT keeps
  existing code proofs instead of triggering global revalidation.
- Native RCpc/RCpc2, FlagM/FlagM2 and CSSC use the host capability gate. MOPS,
  CMPBR, HBC and LSE128 stay out of advertised native features until complete
  lowering exists. Auxv and cpuinfo still share the same profile.
- After translation checking, IC IVAU increments an address-space-local IC epoch
  and invokes its backend invalidation hook. Both native caches retire and
  running workers receive their existing stop request. A real shared RW/RX
  backing regression writes new code through RW, performs IC on RX and observes
  the replacement instruction. IC does not disturb unrelated immutable VMs.

## Validation

Matching-ISA Linux AArch64, six vCPUs / 8 GiB, 4 KiB host pages:
**50 native unit + 50 differential + 394 memory tests pass**. Apple passes
**43 JIT differential + 384 memory tests**. Scoped JIT/memory Clippy passes
on both platforms with `-D warnings`; Android AArch64 native/profile check
passes. Existing three ignored memory tests and one large alias teardown test
retain their normal ignore status. Other CPU/network/graphics acceptance is
unchanged and not repeated.

Tests include frozen SIMD/scalar corpora; pair and literal register/fault state;
optional RCpc/flags/CSSC aliases; 1000 concurrent LL/SC cohorts; fork/protect/unmap
and SMC stress; twelve dead VMs with live worker engines; a warm live VM across
finish/reentry; unchanged sync while its mutation lock is deliberately held;
active lookup while the pool is deliberately held; alias-preserving checked
atomics; actual second-page faults; RAS sentinel after syscall; and RW/RX IC.

## Benchmark

The same unmodified Geekbench 6.7.1 Preview / Debian 13 fixture, six CPUs / 4 GiB
profile and ordinary release are used. The previous complete run is **1260 /
2187**, **10m24.803s**. The existing same-VM native reference is **3963 / 14324**,
**3m53.956s**, on Ubuntu and a different reported memory profile; it remains an
informative reference, not a strict same-environment performance gate.

The new full run is pending. Profiling and syscall tracing are disabled.
No score or speedup is inferred from passing tests. Actual Android and 16 KiB
host-page device performance remain separate gates.

The [receipt](jit-v2-scalability-20261206/receipt.json) contains source hashes,
scoped result counts and compressed validation transcripts. Benchmark result
claim credentials must be removed before retaining its logs.
