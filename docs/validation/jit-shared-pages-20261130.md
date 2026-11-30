# JIT Phase 4: shared RAM and bounded region leases — 2026-11-30

This continues Runtime `ba12cce7` and the previously uncommitted Phase 4 work.
The full acceleration sequence continues after this phase. Implementation,
functional acceptance and the 1.30x performance objective have separate status.

## Implemented

- Frozen Views can export resident, non-executable, non-backed ordinary RAM
  with the existing 64-byte ownership mask. Physical bytes stay inside their
  original RAM owner; no Rust reference to concurrent guest bytes is created.
- Pinned blocks and regions have out-of-line shared-row streams. Ordinary
  private hits retain their original stream. One-bit LSE acquisition/release
  excludes native slices through the canonical `held` word. A failed OR owns
  nothing and never clears an incumbent's bit. Cross-region accesses retain
  the canonical checked path. Ordered, atomic, exclusive and hardware-provider
  operations keep their existing typed implementations.
- First monitor initialization revokes write admission. A generated writer
  rechecks that state after acquiring its region, so cached exports cannot
  bypass newly established software exclusive reservations. Dirty membership
  is admitted once, and cached writers publish the final data version on
  eviction/slice exit rather than performing a per-store version RMW.
- Affine loops can borrow at most four physical pages for at most 256 guest
  iterations per batch. Duplicate/aliased ranges merge before physical-identity
  ordering. RAII releases all masks before a checked fault retry or unwind;
  completed iterations and stores are never replayed.
- Only original registered RAM ranges can recover generated faults. Heap
  allocations register once on native admission, while mapped RAM owners
  register their allocation and retire it before freeing its bytes.
- Environment flags `jit_shared_memory` and `jit_shared_batches` default true,
  reach the product CPU options, and are selected outside generated hot paths.
  Shared rows allocate 64 KiB only when a worker needs them; private-only
  workers and disabled configurations retain no shared-row allocation.

## Validation

- Linux AArch64: 136 native unit tests and 159 differential tests pass. The
  differential invocation explicitly sets `TRAMES_JIT_STATS=1` because its
  existing diagnostic assertions require those counters. Default production
  and timed benchmarks keep emitted statistics disabled.
- Final release affine regression: six pass, one manual timing case ignored.
  Linux memory: 301 unit tests, two metadata-allocation and four translation
  integration tests pass; three existing manual cases ignored.
- Apple: 297 memory unit tests and 154 CPU differential tests pass. Strict
  all-target memory/JIT Clippy passes, as does Linux release JIT Clippy.
  Android AArch64 JIT check and iOS interpreter check pass. The iOS dependency
  tree and execution-boundary audit retain interpreter-only composition.
- Six shared-region cases pass under ThreadSanitizer with an instrumented
  standard library and the established C compiler-builtins configuration.
  They cover incumbent ownership, monitor revocation, opposing/aliased batch
  order, unwind cleanup and admission boundaries. Generated inline accesses
  are deliberately disabled in TSan builds; ordinary native regression tests
  exercise their fault recovery and ABI. This is not instrumentation of every
  generated instruction.

## Measurements and remaining work

Matched measurements compare the frozen Phase 3 follow-up ELFs with this phase,
with statistics off, unchanged gzip fixtures and fixed virtual CPU 2. Eight
alternating micro cycles use 250ms warmup and five samples per cell. The native
processes bracket both JIT variants. Gzip retains four samples per process,
discards startup, and brackets two processes per JIT variant with native runs.
All gzip output lengths and SHA-256 values match. This is Linux-hosted execution,
not a physical iPad/Android measurement; physical core/frequency are uncontrolled.

| Memory workload | Serial / private vs native | Guarded vs native | Readonly vs native |
|---|---:|---:|---:|
| hot | 3.499x / 3.499x | 4.381x | 4.525x |
| two blocks | 1.006x / 1.006x | 2.832x | 2.911x |
| stream 512KiB | 1.064x / 1.092x | 2.401x | 2.401x |

Shared modes reduce elapsed time by 97.99–99.40% against their matched baseline.
Serial/private memory changes range from -0.14% to +0.27% elapsed reduction,
without a meaningful change to the prior gap. The 1.30x gate remains **4 pass /
8 fail**, not accepted.

| Gzip input | Native ms | Baseline ms | Candidate ms | Candidate/native | Time reduction |
|---:|---:|---:|---:|---:|---:|
| 919304B | 35.278 | 113.792 | 112.672 | 3.194x | 0.98% |
| 3677216B | 134.470 | 392.325 | 376.953 | 2.803x | 3.92% |

Raw samples, failed setup logs, passing checks, benchmark script and source/ELF
hashes are in the [receipt manifest](receipts/jit-shared-pages-20261130/manifest.json).
Frozen ELFs remain under `target/local-ci/io/phase4-20261130`. Functional tests
assert zero generic fallback, and the native configuration retains no generic
interpreter stepping path.

The bounded lease currently accelerates admitted affine loops. General CFG
regions use per-access shared rows; their multi-block batch leases remain a
follow-up. The 256-iteration bound is structural, not a guaranteed sub-microsecond
wall-clock hold time. Span admission still attempts the original private export
before shared admission: abstract providers can support spans without exposing
the separate scalar-page capability, so that capability cannot safely skip it.
Shared scalar hits still pay TLB/region ownership costs and cross-64B operands
retain the checked path. None of these mechanisms alone establishes 1.30x.

The first sanitizer attempt with instrumented Rust compiler-builtins crashed
inside `__tsan::Initialize` before `--list` could run. GDB identified recursive
atomic builtins during sanitizer setup. Reusing the repository's
`compiler-builtins-c` setup resolved it. The VM disk also filled during an
initial build; only this phase's failed caches were removed, and subsequent
builds used the shared volume. These are separate failed setup receipts, not
passing test runs.
