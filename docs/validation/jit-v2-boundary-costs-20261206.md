# JIT v2: coalesced preemption, persistent proofs and range retirement

2026-12-06, Asia/Hong_Kong. Base Runtime `5c90ae22`, product `8540fd93`.
This repairs the paths measured in [the seven score regressions](jit-v2-score-regressions-20261206.md).

## Changes

The original queue mutex now owns the deadline armed by the embedding wait.
Planning first consumes eligible idle capacity and already requested returns.
Only a newly required earlier deadline notifies HostWait; ordinary rebinds,
unchanged future timers/protocol deadlines and idle capacity send no redundant
socket wake. The owner services demand and replaces the armed deadline under the
same publication lock. Existing 250 µs fairness, affinity, maintenance and real
deadlines remain; generated stop checks stay LDR/CBNZ without a clock/counter.

The worker retains instruction identity, numeric epochs and code generation
across returns. Stable persistent scopes skip whole-pool validation. A source
publication revision enrolls new/changed records while preserving proven pages;
genuinely unobserved hardware code is checked separately. One differential
regression exposed this distinction: HardwareStorage can be host-written outside
an ordinary byte observer. First executable storage migration now withdraws its
old proof through the VM-local IC epoch; later raw host rewrites remain detected
by the unproven-source path. This does not impose a data-store counter or disable
normal linking. Proof state retains no strong VM or guest RAM ownership.

Host page size uses OnceLock. Arena residency uses BTreeMap; overlapping changed
intervals merge at host-granule boundaries before range lookup. A journal that
has expired or describes full fork/COW replacement retains the original complete
metadata comparison. Only actual invalidations retire bindings. Vm::sync repeats
its version test after acquiring the Arena mutex.

FastmemMapping retires contiguous aliases with one range mmap(PROT_NONE).
Canonical gates are deduplicated and locked in a common order across VMs. They
remain held through physical retirement so host borrows cannot miss a still-live
alias. Canonical storage remains retained until completion. Retired handles
cannot reactivate or revoke a subsequently reused address. Slab-slot discard
still follows its original ownership boundary; no guest permission or COW rule
is relaxed.

## Validation

Linux AArch64: **57 native JIT + 52 differential + 396 memory tests pass**.
The existing normally ignored 512 MiB teardown test is also run explicitly and
passes: the complete range retires in **one mmap**, without VMA expansion.
The three normal memory ignores remain unchanged. Apple passes **44 JIT
differential + 384 memory + 3 queue-planner tests**. Scoped JIT/Memory/Session
Clippy with `-D warnings` passes on Apple and Linux; Android AArch64 native/profile
check also passes. All **6 integrated Session preemption tests pass** with the
final backend. Exact source hashes and transcripts are in the
[receipt](jit-v2-boundary-costs-20261206/receipt.json). Unrelated CPU/network/graphics acceptance is not repeated.

New regressions include 1000 rebinds with idle capacity or an unchanged armed
timer and zero duplicate wake requests; actual oversubscribed spinners on one,
two and six slots; nanosleep waking while every slot is busy; 100 assignment
returns with only one whole-pool validation; a new code generation forcing a
fresh proof; two raw hardware instruction rewrites after observer withdrawal;
seventeen changed granules among sixty-four resident ones with exactly two
retirement ranges; shared physical gates in opposite VM target orders; six
synchronizers executing only one Arena sync; and stale handles retained across
alias retirement and target reuse. Existing concurrent LL/SC, host-borrow, SMC,
fork/protect/unmap and original instruction/fault-state tests remain included.

## Performance

The same ordinary release / Geekbench 6.7.1 Preview fixture will run all 32
workloads with profiling, syscall tracing, concurrent builds and debugger
attachments disabled. The prior clean score is **1474 / 2747**, wall 585.852 s,
aggregate user/system 658.747 / 132.548 s. No throughput claim is inferred from
operation counts or the diagnostic profiles. Full results will be recorded after
completion, with result-claim credentials removed.
