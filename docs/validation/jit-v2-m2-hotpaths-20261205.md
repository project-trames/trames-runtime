# JIT v2 M2: slab residency, immediate edges and measured hot paths

2026-12-05 (Asia/Hong_Kong). Builds use nightly-2026-10-16; the working parent
is `3bec0ac7`, following the residency checkpoint `8200106e`.

The 3,677,216-byte gzip workload now takes **207.748 ms / 1.694× native**,
compared with 233.957 ms / 1.869× at the previous checkpoint. This batch fixes
the audited ownership/allocation issues and implements the proposed local
optimizations. **The ≤1.35× gzip gate and full M2 acceptance remain unmet.**
No deployed backend is switched.

## Allocation and revocation

Canonical RAM now uses 1MiB slabs, divided into actual host granules. Each Arena
places granules at their guest-window offsets, so random first-touch order does
not permanently give every alias a different, noncontiguous backing offset.
A new COW incarnation can start a new slab for that window. Slabs are retained
only by physical owners; the window index is weak. Freed granules are discarded
without splitting the slab VMA and are zero on reuse. Ordinary generated memory
accesses acquire no allocator lock and update no allocation metadata.

On the 4KiB AArch64 Linux host, a regression allocates and aliases 256MiB in a
permuted order: **65,536 canonical granules plus their aliases add 517 VMAs**
after all projections. This is a full-population measurement, not a bound for
arbitrarily sparse permissions or a 16KiB Android device result. An earlier
sequential test added 515 VMAs. Slot reuse and final physical-owner reclamation
are separately verified.

A gate now retains an independent Alias record until retirement finishes.
Locking only FastmemMapping::drop would be insufficient: a borrower could take
the lock after Arc's strong count became zero but before Drop acquired it.
The retained record lets that borrower revoke the still-present alias. Drop
holds the same gate while replacing the alias with PROT_NONE, then removes the
record. No owner cycle is introduced. A deterministic test holds the gate,
lets the last mapping Arc reach zero, and verifies host-borrow revocation before
allowing Drop to continue.

## Linking and code proofs

- IBTC entries survive ordinary batch appends. Publication pins the old generation
  until it can compare the resulting generation, clearing the table only when
  rotation occurred (including publication failure). Existing explicit cache
  invalidation still clears it.
- Known in-range static targets use immediate B/BL or conditional branches.
  Relocation happens before RX publication; published code is never patched.
  Calls preserve their original return-landing address. Unknown/out-of-range
  targets retain RW slots. Conditional AL/NV cases have explicit coverage.
- Self-loops can carry the existing x30 base proof. The normal entry establishes
  it, and only a loop whose emitted body still proves that exact base can branch
  past the preheader. Other incoming edges and fault resumes use the normal
  entry. A loaded pointer that overwrites its own base fails this proof. This is
  local address-proof reuse, with no revived loop register promotion or trace IR.
- Profiling exposed repeated whole-cache byte checks: hardware View mode had
  disabled ordinary code-page identity proofs even when the page had never been
  exported to hardware. Such ordinary read-only storage now retains its original
  byte observer; real HardwareStorage, external storage, writable code and
  userfault boundaries retain their restrictions. A test exports and modifies
  a previously proved ordinary code page and verifies that the old code is not
  reused. Mapping mode alone no longer decides physical byte ownership.

## Profile-guided instruction coverage

The optional `profile-fallbacks` feature records attempted fallback steps by
PC/opcode and emits Linux perf map symbols. It is absent from the timed build.
The profile covers the **complete application fixture**, including startup,
input preparation, eight gzip runs, SHA256 and stat; it is not a gzip-only
retirement counter.

The first histogram had 77,868 attempted fallbacks. DC ZVA accounted for about
67%; long multiplies about 24%, followed by GPR DUP and vector zero initialization.
Coverage now includes validated signed/unsigned long and high multiplies,
DUP-from-GPR, common MOVI-zero forms and the fixed guest DCZID value. Reserved
multiply selector combinations are exhaustively rejected; ignored high-multiply
Ra bits are normalized before host execution.

Guest DC ZVA clears its architectural 64-byte aligned block with four registered
native store pairs, independent of the host DCZID block size. Alignment keeps all
four stores inside one guest page. No guest vector register or NZCV is changed.
The instruction-coverage diagnostic reduced attempted fallbacks to **2,250
(97.1% fewer)**. Remaining samples include PAC/BTI hints and exclusive operations;
they have not been blindly forwarded to the host.

A software CPU-clock perf sample then identified byte-cache validation and native
gzip blocks at guest PCs `0x4006ff70` / `0x4006ffa0`. Disassembly shows a multi-block
two-pointer comparison using cold x14/x15 and pre-indexed loads. These are not a
single invariant-base self-loop. The profile does not substantiate a guaranteed
1.2–1.35× result from local base hoisting. Raw [histograms](jit-v2-m2-hotpaths-20261205/fallback-summary.json)
and [perf report](jit-v2-m2-hotpaths-20261205/perf-report.txt) are retained; these
are diagnostic intermediate builds, before the final ordinary-code proof fix.

## Final measurements

After builds finished, native → JIT → native gzip cohorts ran sequentially on
virtual CPU 2 of the same AArch64 Linux VM. Discard the first of four samples per
input in each cohort; compare three JIT samples with six native samples. The
255.076ms large-input outlier remains in the raw data. Physical host-core affinity
and Android-device performance are not established.

| Input bytes | Native warm median | JIT warm median | JIT/native |
| --- | ---: | ---: | ---: |
| 919,304 | 31.529 ms | 58.112 ms | 1.843× |
| 3,677,216 | 122.668 ms | 207.748 ms | **1.694×** |

All eight gzip executions exited zero; both output sizes and SHA256 values match
the native cohorts and previous checkpoints. The transcript reaches
`HOST_COST_DONE`. See [gzip summary](jit-v2-m2-hotpaths-20261205/gzip-summary.json)
and [complete application transcript](jit-v2-m2-hotpaths-20261205/gzip-final.json).

Same-instruction microbenchmarks ran 32 fresh sequential processes per case,
with six warm iterations per process and alternating native/JIT order:

| Case | Native median | JIT median | JIT/native |
| --- | ---: | ---: | ---: |
| Scalar | 13.530 ms | 13.944 ms | 1.031× |
| Repeated load/inc/store | 41.096 ms | 37.555 ms | 0.914× |
| Cold GPR loop | 13.664 ms | 38.649 ms | **2.829×** |
| Pointer chase | 66.739 ms | 131.542 ms | **1.971×** |

The memory case is slower than the previous 33.610ms JIT result; local branch
and proof transformations do not improve every layout. Cold GPR and pointer
cases remain failed gates. See [all samples](jit-v2-m2-hotpaths-20261205/samples.jsonl)
and [summary](jit-v2-m2-hotpaths-20261205/summary.json).

## Validation and reproduction

- Linux: 20 JIT unit and 34 differential tests passed, including direct conditional
  edges, cache rotation, carried-base proofs, code ownership transitions,
  zero-block faults, vector initialization and multiply selectors.
- Memory on Linux: 35 hardware tests (2 timing diagnostics ignored), 8 instruction
  tests and 3 Fastmem slab/revocation tests passed. Apple: 33 hardware tests
  (same 2 ignored), 7 instruction tests and 27 JIT adapter tests passed.
- JIT all-target Clippy passed on Linux/Apple with diagnostics enabled. Android
  JIT/tests and iOS JIT cross-checks passed. Runtime boundaries and notice checks
  passed. No Android 4/16KiB hardware or full M3 acceptance is claimed.

Use the same fixture and commands as the [original checkpoint](jit-v2-m2-20261205.md#reproduction-and-provenance),
and run native tests serially to stay inside their shared VA quota. Enable
`trames-jit/profile-fallbacks` only in the disposable application's diagnostic
build. Its stderr has `JIT2_FALLBACK PC WORD COUNT` lines; its generated symbols
are in `/tmp/perf-PID.map`. The software perf run required root inside the test
VM; no perf sysctl setting was changed. Final timing explicitly disables the
feature. This directory retains source/harness fingerprints, binary hashes,
raw cohorts and the Linux validation/build log.
