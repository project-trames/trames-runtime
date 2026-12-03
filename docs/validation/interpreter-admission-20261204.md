# Ordinary-read locking, admission and lazy code sharing

This batch starts at Runtime f986498071f7a30be754903286a6824d4cca9d9d. It targets
the retained guarded-read path rather than reintroducing the rejected broad
branch-handler/opcode expansion experiment. Ordinary workers use cooperative
execution; exact budgets retain their original stepping/limit semantics.

## Changes

- Already checked ordinary read operands can use a lazily pinned allocation
  descriptor, without the writer region-mask RMW or an intermediate byte buffer.
  Exclusive/raw readers keep their original path. Descriptors are per physical
  allocation, cached in worker-local View leases across unchanged admissions.
  Only actual storage replacement uses acquire/release publication. Logical zero
  observations use immutable zero storage; mutable byte loans do not retain it.
- Reads still check file residency/charging, original permissions, EOF and checked
  operand extents. Ordered/atomic/exclusive operations and writes retain their
  original protocols. Hardware/opaque storage retains its host-access gate.
  Old storage stays pinned during hardware replacement and future reads redirect
  to that gate. The chain is bounded and retains no series of old VMs.
- Backend admission scans explicit frames on mapping/permission epoch or backend
  mode changes. The first multi-actor admission scans distinct anonymous caches;
  later admissions drain only newly published live Frames through Weak entries.
  Logical zeros can join the read backend before allocation, so first writes need
  no scan of every unrelated cached Frame.
- Same-page branch settlement is separate from cold cross-page lookup. A private
  identical-signature tail convention carries the target without a CPU.pc
  store/load. Fused flags branches use one unpack/compute entry.
- A second host thread reaching the same proven physical read-only code page can
  publish immutable decoded rows once a worker has decoded at least half a page.
  Cold low-density pages remain lazy across threads. The first thread retains
  private lazy decode. A relaxed cold hint can only delay sharing; no extra RMW
  or counter update is added to ordinary instructions.
  Rows are keyed by byte revision and decode options, share across VAs/mms, and
  use the original identity/permission invalidation. Normal dispatch has no
  global mutex, byte copy or per-instruction Arc operation. Old trace pointers
  are settled before adopting shared rows. Unknown providers decline sharing.
- Exact 16-byte reads retain the original single LDR Q but return two register
  values, eliminating forced output through an opaque asm stack pointer. Apple
  and Linux assembly show the scalar u128 wrapper has no stack frame or store.
  Big-endian/other-host fallbacks retain their original path.
- Raw zero eligibility checks the actual OnceLock allocation, not a hint that
  may change while its initializer is still running. A paused-initializer test
  proves that interval cannot qualify the static zero fallback for writing.
- PC-relative literal loads/prefetch preserve stable read loans and continue
  sequentially, rather than clearing the whole DataTlb and forcing a boundary.
  Unknown mutable providers still clear unstable loans before the checked read.
  Cached dispatch retains the current row origin so shared/local storage selection
  does not recur during PC calculation or same-page branches.
- Diagnostic-only counters attribute read routes, metadata misses, write-loan
  endings, double-capacity shadow hits and shared-code publication/adoption.
  Production builds enable none of these counters.

The read16 assembly checks are structural evidence, not an isolated speedup
claim; actual application results use the final whole-program production link.

The bounded compiler/architecture argument for raw observation of guarded Rust
writers, including its limits, is in [ordinary reads](../architecture/ordinary-reads.md).
This is read-only AArch64 asm within independently checked pinned guest byte
allocations. It does not grant general unguarded Rust references or stores.
[Shared decoding](../architecture/shared-decoding.md) documents publication,
revision handling and the boundary calling convention.

## Diagnostic evidence

A baseline version run counted 54,032,272 locked ordinary RAM reads and 2,884,023
locked file reads. A second reason-attribution baseline counted 55,178,890 RAM
reads: 9,768,257 physical-ownership declines, 31,118,412 software-monitor declines
and 14,292,221 unprepared-backend declines. These are separate scheduling-sensitive
runs, not identical instruction-count replay.

The initial combined diagnostic version run records 58,517,551 pinned direct reads,
759,210 existing private reads, zero locked RAM reads and 15,279 remaining locked
file reads. No cached-reader residency rejection occurs in that run. Remaining
opaque/gated file storage is intentionally retained on the canonical path.

There are 59,292,040 cached metadata-reader hits and 100,794 metadata conflicts.
The 1024-slot shadow retains only 45,652 additional metadata-reader hits; raw
read/write shadows retain 109,982/3,530 additional hits, and 63,817 raw empty
write probes revisit a tag whose write loan ended. These count probes, including
raw probes followed by metadata hits; they are not independent checked calls or
an exact simulation of replacement in a differently sized production cache.
The 512-slot banks are retained: this version run does not justify enlarging all
banks. Larger browser/terminal working sets may behave differently.

Lazy shared decoding records 54,091 cold registrations, 24,985 foreign-thread
registrations, 3,915 successful publications and 37,320 adoptions. These are
cumulative events, not simultaneous live pages or proof of a fourfold RSS gain.


After the literal-load/origin correction, the version diagnostics count 931,833
literal loads and 1,129,677 fallback writes. Full clears fall from 2,082,375 to
1,155,486; admissions from 11,642,582 to 6,908,927; cleared rows from 15,555,524 to
9,234,291. There are 56,930,287 pinned reads and zero locked RAM reads. These are
work/scheduling-dependent counters from separate executions, not precise replay
or percentages of application time. Unknown writes/exclusives retain full clears.


The density-gated version diagnostic counts 56,825,476 direct pinned reads,
zero locked RAM reads, 15,325 gated/opaque file reads, 1,161,291 full clears and
6,831,851 raw admissions. Only 255 full-page publications and 1,578 adoptions
remain, compared with 4,329/37,900 before gating. A second thread reaching a short
cold path is now explicitly tested to retain private lazy decoding. The progress
hint uses relaxed loads/stores and may lose a racing maximum; that can only delay
this optional optimization.

Existing CLI metrics, collected separately from timings, record baseline
35,895,483 code lookups / 61,031 misses / 7,083,324 decoded words and pre-gate
35,772,682 / 56,981 / 7,066,067. The lookup miss ratio is about 0.17%; enlarging the
2048-page cache is not established as the main remaining issue by this run.
These counters include frequent successful cross-page checks and repeated decode;
they do not imply that all lookup work disappeared. Previous opcode-expansion
experiments remain rejected as documented in the prior zero-read report.

## Application measurement

There are five separate cohorts: initial combined changes, an isolation check
removing both the new dispatch and code sharing, the literal/origin
correction, the density gate, and the shipping register-output/readiness correction. The literal/origin variant improved
version/HTTP/first-file but retained a terminal regression after five runs per
interpreter arm; it is not the promoted final measurement. Initial and isolation arms use the same number of previous profile
initializations, so isolation describes a reused-profile comparison and cannot
identify sharing separately from dispatch. The shipping cohort uses entirely new
profile labels for all arms; only that cohort supplies the final native table.

Native and both interpreter binaries use the same AArch64 Linux VM (six CPUs,
8 GiB), files, cooperative execution and backend/browser affinities 0–3/4–5.
Each process starts fresh, with five alternating version samples and three
alternating gzip/browser samples per arm. Every browser verifies file content,
three reopen operations and an actual terminal HTTP acknowledgement. Reopen
medians pool nine operations, whose first/second/third cache states differ.
No test/build runs overlap measurements. Diagnostic runs are excluded. This is
process cold start with reused host file caches, not a machine/page-cache cold
boot. The same extended remote handshake timeout is used by all arms.

| Measurement | Native (s) | Baseline (s) | Shipped (s) | Shipped/native | Time saved |
|---|---:|---:|---:|---:|---:|
| code-server --version | 0.093 | 5.090 | 4.710 | 50.90x | 7.5% |
| Start to HTTP ready | 0.188 | 9.421 | 8.834 | 47.02x | 6.2% |
| Page visit to file content | 1.494 | 42.389 | 37.764 | 25.29x | 10.9% |
| Reopen file | 0.140 | 1.335 | 0.472 | 3.37x | 64.7% |
| Open terminal to first command acknowledgement | 0.294 | 10.746 | 10.163 | 34.53x | 5.4% |
| gzip ~20 MB | 0.336 | 5.115 | 5.038 | 15.01x | 1.5% |

Start to terminal acknowledgement: native 3.067s, baseline 67.922s, shipped 60.739s (19.81x native, 10.6% less time). Terminal activation starts at median 56.292s / 50.820s, respectively. The faster file/reopen phases therefore change the state and age of concurrent background work when terminal activation begins. This is a potential confound, not proof that all previous terminal regressions had that cause. Prior terminal samples remain in the evidence; three shipping samples do not establish a stable isolated terminal speedup.

Reopen samples vary substantially and pool sequential cache states; the 64.7% median change is specific to this cohort and is not a general editor speedup claim. Native and interpreter ranges and all raw samples remain in summary.json. No timeout/error run was discarded.

Version peak RSS is 350.9 / 334.5 MiB; server peak is 1201.0 / 1200.5 MiB. The conservative density gate gives up much of the initial version RSS reduction; browser peak is effectively flat. These are same-process baseline/shipped comparisons; native server RSS excludes its separate children and should not be compared as total application memory. No fourfold RSS reduction is claimed.

The gzip input is 20,168,531 bytes, SHA-256 5adda0751dea27657788e05f4ddd2afdcd34f8cd08369c8c814e6fc8ebd1af3f; every output is c3d69c99b58b9520331eaefa269dba5dda7a96bdbe105ec8af4c6171335f3de1 and decompresses identically. Node is v24.22.1; code-server is 4.141.0 / Code 1.141.0. Frozen shipped runner SHA-256 is ad093feeafbced28f4b4ac7f8a99471b44304195ad3934fe30d65b9d0efc4d11; baseline is 08ecdced51585f9b6b777bd1160ed6abde08185e9f0dacb342e44363dc75f88f.


## Validation

Apple: 107 interpreter unit tests plus 6 integration tests; 371 memory unit tests
plus 7 integration tests, with 3 ignored. Linux: 107 plus 6, and 375 plus 7 with
3 ignored. Strict all-target/all-feature Clippy passes on both hosts. iOS device
and simulator checks and the Linux production CLI build pass. Runtime execution
boundary checks pass; product pin checks run after integration. All temporary proc/devpts mounts were
removed, with no remaining workload processes. Tests cover
unchanged-scope reads, monitor preservation, racing guarded writers, zero
materialization/charging, residency rejection, allocation replacement/hardware
gates, incremental Frame visitation, cross-thread/different-VA sharing,
revision/options/permissions, cold adoption and exact/cooperative credit.

Intermediate failures are retained in the artifacts. One existing cache-pool test
occasionally observed a legitimate process-wide backing revision advanced by
another parallel test; it now tests the same unchanged Snapshot pool directly.
The compiler rejected changing the explicit-tail-call argument count, so all
entries keep their original signature. A new test initially lacked PageBacking
check; a cold-adoption assertion initially failed to predecode its local prefix;
a later invalidation test tried to drop a View already moved into a joined
thread. These were corrected before measurements. Clippy's map simplification
was fixed. No failed run is a timing sample. The literal preservation test initially expected a raw-page admission for a
file-backed reader, whose raw-page admission counter correctly remained zero
while its metadata reader was admitted; its expected count was corrected. The default-feature zero test initially
selected an eagerly initialized software MMU slot; it now explicitly reaches a
logical zero without that optional slot, so the same laziness assertion tests
the intended geometry with and without native-code. Default-feature suites pass
on both hosts. Final all-feature and default suites were rerun after the raw-read
assembly/publication changes; earlier unchanged results were reused during the
intermediate dispatch-only iterations. The product pin check initially
rejected the expected uncommitted Runtime state and is repeated after committing.


## Evidence

The [artifact manifest](interpreter-admission-20261204/manifest.json) records
source/binary hashes, all cohorts, scripts, counters, assembly checks, selected
screenshots and validation logs. Intermediate diagnostic binaries are excluded
from application timing tables. The source-only change between the register and
shipping build is the tested raw zero publication check; the final source freeze
and binary hashes identify the exact shipped measurement.
