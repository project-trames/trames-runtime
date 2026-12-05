# JIT v2 M3: shared execution foundation

2026-12-05 (Asia/Shanghai), based on runtime `5037267f`, nightly-2026-10-16.
**M3 is in progress, not accepted.** This checkpoint implements and tests the
shared execution core. It does not switch the shipped Android backend, change
Apple's interpreter selection, or replace the outstanding M2 gzip result.

## Implemented

- Hardware Views of the same VM acquire the same Arena and RX code cache.
  A weak VM index is consulted only when a worker changes address spaces. Arena
  mutation and publication use object locks on cold paths; no lock, counter or
  additional barrier is emitted for an ordinary guest load/store. Frozen View
  mapping changes still use the existing joined coordinator boundary.
- Cooperative and bounded/deadline translations use distinct caches. Each
  worker retains its own 64 KiB IBTC and an Arc to the exact code generation
  referenced by its table. Entry, direct targets and recovery tables remain
  alive across another worker's pool reset. Published RX pages are never patched.
- Fetch/compile happens outside the publication lock. Publication checks the
  generation acquired **before fetching**; invalidated batches retry instead of
  inserting old instructions into a new pool. Duplicate concurrent compilation
  converges on the existing published block. The 32 MiB limit applies to each
  execution-mode pool; simultaneous diagnostic/cooperative pools and pinned old
  generations can exceed that active-pool size.
- Host-borrow faults on resident bindings return `HardwareWait` through the
  existing engine/scheduler interface. Each blocked worker gets its own one-shot
  token. Completion wakes outside the storage gate; cancellation, nested borrows
  and completion/registration races retain the original storage lifetime.
- Another worker can repair a fault before the faulting worker reaches Rust.
  An already active binding now counts as repaired, avoiding an unnecessary
  checked instruction (especially an accidental software exclusive reservation).
- Baseline scalar `LDXR/LDAXR/STXR/STLXR`, `LDAR/STLR`, `CLREX`, and host-supported
  LSE scalar CAS and read/modify/write operations execute natively. Byte, halfword,
  word and doubleword widths retain guest alignment, SP/ZR and cold-register
  semantics. LSE admission uses the host's advertised capability.
- A native LL/SC window must reach SC through straight-line supported integer
  instructions in the same fetched block. Resident operands have only ALU address
  translation between LL and SC. Cold registers retain the normal ABI spills.
  Windows requiring helper/interpreter/control-flow exits stay checked through
  their SC/CLREX, preventing a retry loop that loses every host reservation.
  Entry/leave clear the host monitor; Rust never lends a reservation to a guest.
- Installing a software reservation on existing Fastmem storage revokes **all
  physical aliases** under its gate. Its monitored page remains checked; later
  projection consults the original page's reservation metadata. Ordinary native
  stores can no longer silently bypass that monitor.
- Checked writes that change instruction identity reset both shared mode caches
  and request existing worker stop flags. Peers leave old direct links at their
  safepoint. Fault stubs retain the original instruction word: recovery must not
  decode bytes that another worker has just rewritten at that guest PC.
- Startup probes the exact shared alias and revoke syscalls once. Failure leaves
  Arena creation disabled and execution on the existing checked memory path.
  Android uses the existing `SYS_mremap` implementation, with no new syscall ABI.

## Validation

Matching-ISA AArch64 Linux VM, actual host page size 4 KiB:

- JIT: **30 unit tests + 35 differential tests passed**.
- Hardware memory: **35 passed, 2 existing timing tests ignored**.
- Fastmem storage: **4 passed**, including 1,000 wait-registration/completion
  races, retained-alias drop exclusion, zeroed slab reuse and 256 MiB VMA bound.
- **1,000 four-worker cohorts**, each worker doing 1,000 native acquire/release
  LL/SC increments: all final counts exact, zero checked instructions in these
  native loops. Code/Arena identity is shared and IBTC addresses are distinct.
- **1,000 peer SMC invalidations** stop an executing old linked loop.
- **1,000 joined fork/COW, read-only downgrade, unmap/remap epochs** preserve the
  child snapshot, reject the protected write and expose zeroes after remapping.
- Separate native LSE contention, checked-monitor/native-store exclusion,
  two-worker borrow wakeup, LL/SC fallback progress, stale-publication rejection
  and recovery-word regressions pass.
- Linux and Android-target Clippy, all targets, both JIT features, `--no-deps -D
  warnings` passed. Android check is a cross-build, not device execution.

Apple host: **28 adapter differential tests passed**; hardware memory **33
passed, 2 existing timing tests ignored**. Apple Clippy and iOS-target checks
passed. Runtime execution-boundary and third-party-notice checks passed.
The unchanged Apple results are reused after the final Linux-only recovery and
publication edits. No broad unrelated CPU/network/graphics acceptance was rerun.

## Four-worker measurement

[`performance.json`](jit-v2-m3-shared-20261205/performance.json) contains 32 fresh
processes per case. Each process pins four workers to Linux CPUs 0–3, runs seven
samples per worker, discards the first, and alternates native/JIT order. The
comparison uses the **same assembled guest/native words**, replacing final RET
with SVC. Ratios compare summed warm worker times; final results are checked.

| New shared-memory case | Median JIT / native |
| --- | ---: |
| `guarded`: load/increment/store, disjoint 64-byte cells on one shared page | 0.847× |
| `readonly`: shared read-only page, load/accumulate | 1.006× |

These cases meet 1.30× locally. They are **new memory-loop benchmarks**, not a
rerun of the old 14.8× cold-register case, a complete application result, or an
Android result. Sub-native ratios are sensitive to code layout; no general
speedup over native is claimed. Cold-register and gzip M2 gates remain open.

Reproduce on four available AArch64 Linux CPUs:

```sh
cargo test -p trames-jit-v2 --features native-aarch64 -- --test-threads=1
cargo build --release -p trames-jit-v2 --features native-aarch64 --example m3-bench
python3 scripts/benchmark-jit-v2-shared.py /path/to/release/examples/m3-bench /tmp/m3.json
```

## Remaining M3 work

- Paired LL/SC and CASP currently use the reference implementation. Cross-block
  or helper-containing LL/SC windows also remain checked.
- SMC coverage here is checked RWX writes plus shared stop/generation invalidation.
  Full physical code-page tracking, writable aliases/external publisher
  notifications and page-targeted invalidation remain to be completed. RWX data
  stores still take the checked path; this is not the complete RFC PROT_READ /
  write-fault / retranslation protocol for arbitrary aliases.
- HardwareWait testing covers resident alias revocation. First-touch contention
  still uses the original region/export ownership boundary; it has not been
  replaced with a general asynchronous page-export protocol.
- Real 16 KiB mixed-permission MMU execution, Android SELinux W^X, ART chaining,
  on-device SCS and a denied `SYS_mremap` environment remain unverified. No `adb`
  executable was available in the current command environment. Existing Linux
  x18/BTI tests and Android cross-builds do not establish these device results.
- Full Session consistency and the gVisor acceptance subset have not been run
  against JIT v2. They, the remaining SMC work and the physical Android tests are
  required before marking M3 complete or proceeding to product cutover.

Raw logs and source hashes are retained alongside the sample JSON.

## Subsequent physical-device evidence

The focused 4 KiB moto X40 checkpoint now passes native tests and an isolated
non-debuggable App-UID Session/gzip smoke. See [physical Android validation](jit-v2-android-device-20261205.md)
for exact scope, source composition and outstanding gates. Earlier statements
about unavailable devices describe this report's original checkpoint.
