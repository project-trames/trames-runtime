# JIT Phase 3 hot-head and span follow-up — 2026-11-30

This follows the owner's four requested Phase 3 corrections. Planned optimizations
remain enabled by default. No new product flags were added. The initial
[Phase 3 cohort](jit-regions-20261130.md) remains historical evidence.

## Implemented

1. Nodes promote only after 16 observed outer executions or an observed backward
   edge targets them. A native self-loop returning to its own head also records
   heat. No generated hot execution counter is added. Cold startup code retains
   canonical blocks. Region discovery reuses each fetched instruction word and
   never invalidates Session merely for read-only compilation.
2. Coalesced cold copies are emitted after the complete hot CFG. Successful probes
   fall through compact memory/scalar sequences without a skip branch or a cold
   hole. Groups are strictly same-direction: pure reads use read_tlb, pure writes
   use write_tlb. Mixed directions retain their ordinary per-op probes. Byte-exact
   unscaled addressing and precise late-fault/writeback behavior are retained.
3. Bounds use a forward fixed point over all predecessors/backedges. Joins require
   proofs on every incoming edge. Byte/halfword loads, bitfield extraction,
   immediate masks and invariant register masks can bound index spans, including
   64 KiB arrays. Logical shifts, MOV and nonnegative SXTW preserve known
   bounds. Checked extent arithmetic rejects wraparound. Root loops retain
   their discovered strongly connected component; exit-only code is outside
   the invariant analysis. Hot address-only bases can be biased in place.
   Bases also used in pointer arithmetic, data or unknown-index operations keep
   their original guest value, with the first admitted host pointer in x26 and
   further pointers loaded through x30. Cold bases use that same scheme. Only
   proven sites bypass the TLB; other accesses restore its pointer for their probe.
   Every outer or native-linked loop entry admits spans through a cold bridge, while
   internal loop backedges bypass admission. On a non-span miss or hardware
   fault, the exact canonical access runs with all bases restored, then spans
   are reacquired and execution rejoins after the access. Decline rejoins the
   ordinary version after it; completed stores/writeback are never replayed.
4. Four fixed exits have independent generation-owned link cells, incoming-edge
   backreferences, promotion updates and eviction revocation. Extra exits retain
   the existing IBTC. Old two-arm block behavior is unchanged.

A real-workload diagnostic exposed a remaining restriction after the first
cohort: only two tiny table regions admitted spans, while exit-only tails and
ordinary uses of a base rejected gzip arrays. The final implementation confines
loop roots to their discovered SCC, propagates shifted/copied bounds, and binds
a separate host pointer when the original base must remain visible. This is
compile-time analysis plus loop-entry admission; no new loop check or flag.

The all-region experiment then exposed a second cost: 18,361,883 diagnostic
admission attempts (18,230,295 successful) across its complete gzip harness.
Frequent short table regions repeatedly saved/restored state and re-exported
spans. Its matched gzip cohort regressed to 5.995x / 6.004x native. The final
implementation uses the owner-approved loop-preheader alternative: only regions
whose root belongs to an internal backward cycle receive span admission. Acyclic roots (including roots with an untaken loop successor) keep
their ordinary native TLB code; all optimization flags remain enabled. The
negative cohort and instrumented diagnostic are retained separately.

Repeated cyclic entries also re-exported whole arrays even when their base and
range were unchanged. A worker-private Session now retains a per-plan loan cache
only within its original borrowed slice. Matching bases and contained extents
reuse the existing export; misses consult canonical Memory/View again. Actual
Session invalidation clears all cached biases alongside Data TLB rows. An Rc
metadata owner prevents eviction from leaving a dangling invalidation record;
long-slice churn retires orphaned metadata in bounded amortized batches. No
pointer export survives slice end, code invalidation or checked unstable access.

The cache's aggregate copies exposed Linux's caller-saved x18 allocation in a
Rust helper. Host ABI canaries caught it. The existing 16-byte helper stack slot
now saves x30/x18 instead of x30/ZR, with the same STP/LDP instruction count;
generated guest instructions still never allocate host x18. Full vectors and
host FP control restoration retain the original bridge contract.

The readonly native-page export contract is documented for immutable instruction
scopes. Frozen stable View rows survive a declined partial span; other providers
invalidate before checked access. These retain canonical Memory/View authority,
permissions, COW and callback state. No guest executable bytes are modified; no
shared writable RawGuard protocol or Phase 4 production code is introduced.

## Validation

- Linux AArch64: 133 unit passes, four pre-existing manual audits ignored, and
  159 exact differential passes. The 31 region cases cover cold promotion,
  preserved Data TLB rows, cold placement, cross-BB joins, 64 KiB masks, cold
  bases, native-linked admission, three-span rejoining, declined readmission
  after a post-index store, all four independently revoked exits, loop-exit
  isolation, original-pointer/unbounded-index coexistence and acyclic entry
  exclusion from loop admission. Repeated-entry loans are reused only within
  the same Session scope; a new protected slice rechecks original rights.
  Eviction retains metadata safely until invalidation erases its biases.
- Linux native JIT strict all-target Clippy passes. Core's earlier exact startup
  integration probe is reused because its frontend/caller sources are unchanged;
  final native ABI and loan behavior are exercised by the complete JIT suite.
- Apple: 154 differential passes and strict all-target JIT Clippy pass. iOS
  AArch64 CPU check passes; interpreter/iPad composition excludes JIT.
- Android AArch64 native JIT library build and Core all-target check pass.
  Existing unrelated Vulkan unused-variable warnings remain. Android's
  compile-time feature selection and Runtime execution boundaries pass.
- No phone, APK, emulator or new VM is used. Existing Linux VM and reusable
  snapshots are used with four build jobs; only batch-owned targets are cleaned.

## Matched measurements

Existing ARM64 Linux VM: 6 vCPU, 8 GiB configured, 4 KiB pages, fixed vCPU 2.
All tracked compilers/tests ended before the final cohort. Physical core placement
and frequency remain uncontrolled. The comparator is the frozen initial Phase 3
ELF from Runtime `9cfb2efd`; all optimization flags are enabled for both lanes.
Native before/after bracket two baseline and two candidate processes. Four samples
per process discard the first, giving six timed samples per family/case. Loader,
BusyBox, input, timer, child exit status, output size and SHA-256 match. Timing
includes fork/exec, I/O and wait; fixture setup/PTY polling are outside the timer.
These are Linux-hosted product JIT measurements, not Android app-UID, Darwin
native or a Trames KVM backend comparison.

| Input bytes | Native ms | Initial Phase 3 ms | Follow-up ms | Follow-up/native | Change vs initial Phase 3 |
|---:|---:|---:|---:|---:|---:|
| 919304 | 34.652 | 112.599 | 111.170 | 3.208x | -1.27% time |
| 3677216 | 135.507 | 390.908 | 380.156 | 2.805x | -2.75% time |

The matched final cohort shows modest improvement, not the proposed <1.8x or
1.30x result. Keep the optimizations enabled and the gap open. The first limited
coverage cohort improved 5.74% / 2.85%; broad admission regressed to 5.995x /
6.004x; restricting admission to cyclic roots without reusing loans still cost
3.815x / 3.449x. These are separate cohorts, retained as diagnosis rather than
combined into the final result. Slice-local export reuse removes that repeat
admission cost, but not the complete native-entry/ordinary-memory overhead.

Eight alternating micro cycles use 250 ms warmup and five samples per cell.
The full 1.30x memory gate remains **4 pass / 8 fail**. Private/serial memory-hot
is about 3.419x, two-block is about 1.006x and streaming 1.092x / 1.067x.
Guarded/readonly cells remain about 210–482x and await Phase 4. The memory-hot
result is not accepted as solved or attributed to alignment alone.

Separate fresh sampler processes report Linux RUSAGE_CHILDREN peak RSS:
**92.48 MiB baseline / 85.74 MiB follow-up**, a decrease of
**6.74 MiB**. This includes fixture import, VFS, runtime and
code/data caches. It does not establish that the earlier +14.06 MiB increase
against Phase 2.2 is entirely gone; that was a different matched cohort.

Raw samples, checks, diagnostic sources/logs, ELF/source identities and separate
negative cohorts are in the [receipt manifest](receipts/jit-regions-followup-20261130/manifest.json).
Frozen ELFs remain under `target/local-ci/io/region-followup-20261130`; only the
batch-owned compiler targets are removed after freezing this evidence.


## Remaining costs and deviations

- Heat is sampled at existing cold dispatch/link boundaries. A fully linked
  multi-block cycle can stay canonical until a relevant cold observation; there
  is deliberately no per-block hot counter.
- Bases must remain invariant in the emitted loop/region. Ordinary data and
  pointer arithmetic uses keep the original base; unrelated unknown-index
  sites remain canonical. Derived addresses and loop-carried indices without
  a proof at the region root still decline. Array naming/shape is not guessed.
- Up to four protected spans / 1 MiB each are bounded by canonical exports.
  Contiguity, rights, COW, shared-writer and provider restrictions still apply.
  Fast and ordinary versions consume code space. Span entry/reentry callbacks
  save live architectural state; internal loop iterations contain no callback.
- No new switches split these four corrections. Existing optional region policy
  remains enabled; a regression is recorded and fixed rather than default-off.
- Shared writable memory remains the Phase 4 task. The full JIT round and all
  later interpreter, thunk/Vulkan, Memory and VFS phases remain open.
