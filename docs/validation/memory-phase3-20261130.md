# Memory acceleration Phase 3 — 2026-11-30

Continues Runtime `4885490447a44fb71d5adf017ce1bdba9a720504`. Software Views
use boxed, recyclable translation rows; existing anonymous pages use shared
reader shards. The default capacity is 2048 rather than the proposed 1024:
capacity controls show 1024 still thrashing on the specified 2048-page workload.

## Implementation and configuration

The coordinator keeps its original 256 inline translations. Software Views
use a boxed table (24 bytes/row), default 2048 rows/48KiB; hardware snapshots
keep 256 rows. The view index folds VPN bits for 4MiB strides. No large inline
array is copied with worker messages. Cold host option
TRAMES_MEMORY_VIEW_TLB_SLOTS accepts 256/512/1024/2048/4096, invalid values use
2048. This is process-wide host configuration, not a per-VM manifest flag.

A snapshot-local parking_lot mutex pools up to 64 retired boxes. New/drop View
operations take this object lock; ordinary translation hits do not. Each View
stores cached_tlb_epoch. In-place update_parallel_snapshot and anonymous/frame
reclaim advance Snapshot::tlb_epoch before reuse; changed epochs clear rows.
A completely new Snapshot owns a different pool. Hardware rows are cleared on
recycling, and enabling/cloning hardware mode clears incompatible software rows.
Fresh Views refresh publication, NUMA nodes and private admission. Resident writes
still recheck charge.write_ready. Cached integers do not retain extra Frame/byte
owners. TRAMES_MEMORY_TLB_REUSE=0 disables pooling. Hardware hot rows themselves
are not reused in this phase; their boxes can be reused after clearing.

Canonical anonymous Store pages and frozen FrameCache use 64 parking_lot RwLock
shards with mixed page-number indexing. Already-created pages take a read lock;
true first touch rechecks under a write lock before insertion. Native extent
admission preserves its existing native-object/shard lock ordering. Ordered
BTreeMap range pruning is retained. Empty reservation maps bypass a tree query.
No page service/coordinator thread or per-access pool synchronization is added.

Frame::has_backing caches the previous protected-native BTreeSet predicate. The
existing backed field only means charge_reads, so it cannot replace this fact.
The new field is native-code-only, avoiding unused state in interpreter builds.
Protected export restrictions remain unchanged. Repeated private write exports
skip guard/changed publication only after full-page dirty bits, root/anonymous
dirty membership, non-executable permission and no initialized monitor. The
existing native-unmonitored latch revokes this shortcut at first reservation;
interpreter-only builds use the same OnceLock monitor fact. Public SharedPage
changed/revision behavior and monitored/executable writes are retained.
TRAMES_MEMORY_IDEMPOTENT_EXPORTS=0 restores the original repeated publication.

## Matched B1–B5 results

Four alternating Phase-2/Phase-3 cohorts, separate processes, Linux then Apple,
with frozen ELFs and no builders. Raw logs/hashes/scripts are adjacent.

| Workload | Apple throughput ratio | Linux throughput ratio |
| --- | ---: | ---: |
| B3 8MiB, 1 worker | 2.261x | 1.229x |
| B3 8MiB, 4 workers | 2.580x | 1.698x |
| B4 shared RW, 2 workers | 0.972x | 1.041x |
| B4 shared RW, 4 workers | 0.971x | 1.086x |

B2 ratios stay within about 1.1% of Phase 2. B1 retains 100% bounded exports and
eight copy callbacks. B5 common registry lookups remain under 2ns; no additional
signal improvement is claimed. Apple B4 has a measured roughly 3% regression,
recorded rather than excluded; its region/version work follows in Phase 4.

A separate fresh four-cohort Phase-0/Phase-3 B3 comparison checks the original
goal, rather than treating incremental gains as cumulative:

| Original B3 comparison | Phase 0 Mread/s | Phase 3 Mread/s | Ratio |
| --- | ---: | ---: | ---: |
| Apple 1 worker | 50.976 | 100.400 | 1.970x |
| Apple 4 workers | 65.614 | 165.930 | 2.529x |
| Linux 1 worker | 24.069 | 28.500 | 1.184x |
| Linux 4 workers | 40.701 | 69.285 | 1.702x |

The original 2.5–5x B3 goal passes only Apple 4-worker lower bound. Linux runs in
the existing Lima VM on this Mac, not bare metal; the remaining cost is not yet
isolated. No host-TLB/virtualization explanation is asserted as proven.

## Capacity controls and extra costs

Same candidate, four alternating capacity cohorts, Mread/s for 1/4 workers:

| Slots | Apple 1 / 4 workers | Linux 1 / 4 workers |
| --- | ---: | ---: |
| 256 | 36.755 / 66.972 | 24.556 / 46.593 |
| 1024 | 36.801 / 67.170 | 24.455 / 47.144 |
| 2048 | 101.168 / 161.771 | 28.230 / 69.396 |

Selecting 256 rolls back capacity, not the reader-shard implementation. Small
capacity can be slower than the Phase-2 mutex path on Apple single-thread misses;
reader admission still has synchronization cost. 1024 is configurable but does
not meet the working-set goal. Default 2048 remains enabled.

Current native-code layouts: View 568B, Frame 176B, Table header 16B on both
hosts; Snapshot 768B Apple/760B Linux; anonymous index 152B/144B; canonical Store
2128B/2120B. A 64-shard FrameCache has 2048B of inline shard/map headers. Frame
hot-field layout remains Phase 4 work. The View box moves allocation from its
old inline 6KiB table to 48KiB first-use allocation; pooling retains one box per
retired actor peak, at most 3MiB per snapshot at the 64-box cap. A new View/drop
adds two cold mutex operations in total, plus an occasional pool-vector allocation.
Mapping epochs clear an incompatible table on reuse. No per-store refcount,
region counter, memory barrier or new resource service is introduced.

All original examples pass. Reclaim retains only the expected 64 host granules
(guest bytes: Apple 1MiB/Linux 256KiB) and reaches zero guest resident bytes after
full unmap. Final host footprint in this example is 7.578MiB Apple/8.527MiB Linux,
versus the prior 7.469/8.441MiB runs; retained metadata and allocator/runtime noise
are included. These are example-process measurements, not application idle-memory
baselines. Physical reclaim assertions pass; pooled TLB metadata is intentionally
retained with the snapshot.

## Validation

Apple/Linux native-code memory units: 319/323 passes, 3 manual ignores each,
6 integration passes each. Default no-native-code memory: 299/302 passes plus
6 integrations. Interpreter: 83 each. Apple JIT integration: 154; Linux native
JIT: 136 units (4 ignores), 159 differential cases with TRAMES_JIT_STATS=1.
The actual kernel-conformance worker suite passes 79 cases on each host (2 manual
ignores), covering dispatch, checkpoints, guest waits and native/GPU boundaries.

New regressions exercise hot-row allocation reuse, disjoint live View cells,
in-place permission changes at the same Snapshot address, reclaim/remap, hardware
mode transitions, concurrent first touch and late monitor revocation of repeated
write-export shortcuts. Three separate-process option combinations run all eight
new tests on each host, with actual parsed flags/layout receipts. Strict Clippy
passes native and interpreter-only memory configurations on both platforms.
Root FFI, Mac, Linux, Android and both explicit iOS SDK targets compile. Unchanged
GPU fixture/runtime behavior does not trigger another graphics acceptance round.
