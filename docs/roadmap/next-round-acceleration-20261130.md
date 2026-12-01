# Next-round acceleration execution ledger — 2026-11-30

> 2026-12-01 update: the four previously open mechanisms are now implemented.
> See [current delivery, scoped fallbacks, costs and remaining failures](../validation/four-gaps-20261201.md).
> The original results and chronology below remain historical evidence.

Owner input:
`/Users/main/.gemini/antigravity/brain/022c6bcd-cc3a-4d81-92da-1e289d5924e6/next-round-acceleration-plan.md`.
Input SHA-256: `65c9977edc6cf6411bc55611de3a9a62baaa67c3d4d2e51ff0f8877f1fca0a9f`.
Starting Runtime `2d81ac5f301ed93d45c20df1745e0889d8a144c9`; root's subsequent
`18345d3c` only expands the previous round's all-subsystem audit.

## Accepted execution decisions

Proceed through all six tracks in order, one independently reviewable subphase
per delivery. A functional failure must be fixed. A performance miss is
investigated, retained with the optimization enabled, and does not prevent the
next phase. Commit/push validated work on main with paired product pins.
Preserve unrelated CLI work and the published history.

Track 6 removes obsolete fine-grained performance variables immediately, without
compatibility aliases. Replacement subsystem configuration and its migration
table are delivered together. Core CPU flags, native timing and necessary
driver/build settings remain. Until then existing independently useful options
remain supported. Ordinary accesses never parse configuration.

## Ordered implementation status

| Track | Subphases | Current outcome |
| --- | --- | --- |
| 1 VFS | 0–4 | Delivered; hostfs/IO performance misses and cold sync costs retained |
| 2 memory | 2A / 2B-1 / 2B-2 | Implemented; complete unleased shared zero-RMW remains open |
| 3 JIT | 3.5A/B/C/D | Delivered; last full microgate10/12, gzip1.70x goal missed |
| 4 interpreter | 4.5A/B; optionalC assessed | Shared handlers/checked callbacks delivered; unleased shared rows not implemented; final text passes64KiB, misses50KiB |
| 5 thunk/Vulkan | 5.5A/B/C | Partial implementations delivered; true dirty tokens/no-exit continuation and numeric misses remain |
| 6 engineering | 6A audit / 6B coarse controls / 6C structure | 6B/C delivered; global overflow checks remain true, no false-profile A/B |

[Final all-track delivery/gap/regression/rollback matrix](../validation/next-round-outcome-20261130.md).
All phase work has been implemented or explicitly assessed for this round; this
is not a claim every proposed feature or numerical goal was achieved. Earlier
progress sections below preserve their original chronology.

## Corrections that must survive implementation

- Every disk layer, including DiskOptions::default, uses deferred ordinary
  operations. No StrictPerOp fallback. Explicit synchronization, threshold
  checkpoint/compaction and orderly store close/shutdown establish durability;
  ordinary guest FD close is not a new flush boundary. Honor explicit synchronous
  I/O requests. No new background coordinator/service thread.
- New logical WAL recovery must know which sequence the durable manifest already
  covers. A crash after manifest replacement and before WAL truncation must not
  replay historical rename cycles twice. Read old images/WAL; document new-format
  downgrade boundaries, failed append rollback and explicit flush failures.
- B5 lookup <10ns is a new metric; historical signal roundtrip remains separate.
  Preserve the old JIT memory-hot test and add neutral workloads; its bimodal
  physical cause is not established. No historical failure is silently relabeled.
- Actual JIT cold registers are [16,17,18,24,25,26,27,28], not the whole x19–x28
  range. Shared callback lengths are not uniformly <=16B. Shared raw access must
  preserve atomic operations against ordinary stores as well as remove competing
  Rust byte references. Incomplete provider proofs retain their original protocol.
- Nonoverlapping region false sharing need not produce a failed lock attempt;
  contention-triggered promotion alone cannot fix that workload. Change backend
  only at an original quiescent admission, never mix two active lock domains.
- Sticky dirty bits/unobserved versions cannot prove unchanged bytes after
  repeated writes. Observation requires complete writer coverage and retired
  write capabilities; uncertain providers keep word comparison, without adding
  a counter/RMW/barrier to every ordinary store.
- Metadata queries can write guest output. Native effect authorization uses the
  actual implementation, not its name. End Rust CPU/provider loans before native
  effects; preserve only qualified non-reference metadata and resume with fresh
  borrows. Unknown effects, code changes and pending work keep original boundaries.

## Measurement and evidence policy

Freeze same-source fixed-work examples before production changes. Use four
alternating process cohorts for comparisons; no builds/tests on either host
during timing. Archive raw samples, output checks, source/ELF identities,
negative intermediate cohorts, costs, unimplemented portions and rollback scope.
Linux is the existing 4KiB Lima AArch64 VM on the same physical Apple 16KiB host;
do not claim bare-metal Linux or physical mobile-device performance.

Reuse unchanged results. Scope platform/product checks to the change and run
cross-subsystem regression at track boundaries. Pure structural changes have
separate commits/body-movement checks. Final documentation covers every track,
including changes in acceptance metrics, regression and compatibility scope.

## VFS Phase 1 delivery (Asia/Hong_Kong 2026-12-01)

[Full receipt and retained misses](../validation/vfs-phase1-20261130.md).
Series filenames retain the 2026-11-30 plan date. Logical WAL02/v5 covered
sequences, deferred ordinary durability, content-bound capability sidecars,
ordered reclamation and last-owner close are enabled. No StrictPerOp fallback.
Apple/Linux M1 medians 39,161/115,184 ops/s, 661x/1615x P0. Apple private stat
remains a measured 9.0% regression after supplementary controls; leave enabled,
carry it forward without a claimed physical cause. Apple M1 peak RSS rises
7.66MiB; Linux falls 2.59MiB. Full sync of the separate 8MiB-write fixture costs
293ms/1397ms, explicitly outside operation timing. Other gains are not claimed
for hostfs or small read allocation.

Library suites 1320 Apple / 1328 Linux pass with two original ignored tests each;
402 independent Swift reader cases, product/iOS compilation and scoped strict
lint pass. Raw failures, I/O-budget/capability size changes, downgrade limits,
extra memory/FD/flush costs and no physical power-cut/device-install claims are
retained in the receipt. Rollback must preserve deferred policy and new readers.

Phase 2 remains separate unstaged work: no redundant namespace/inode writes,
stack names, confined Linux openat2, original FD/stat reuse and cheap fresh ACL
observations. A universal ctime-only cache is not sound on coarse kernels; its
qualified-provider gap and primary kernel evidence are recorded in the phase-2
candidate notes. No phase-2 code was linked into phase-1 measurements.

## VFS Phase 2 delivery

[Implementation, raw evidence, misses and rollback](../validation/vfs-phase2-20261130.md).
Host identity/name hits avoid redundant exclusive writes and cache generation
churn; native FD/stat reuse, stack names, confined Linux openat2 and small fresh
ACL buffers are enabled. Complete initial suites 1321 Apple / 1330 Linux pass;
final affected suites 43/52 and disabled-mode suites 43/52, strict lint, four
products and both iOS targets pass. Unchanged Swift evidence is reused.

Formal M2 stat: Apple 128014 -> 137448 ops/s (1.074x, **3x target missed**), Linux
21715 -> 69089 (3.182x, passes). Four-worker aggregate: 1.573x / 4.461x; positive
but non-linear scaling. M5 stat/open: Apple 1.100x/1.075x, Linux 4.425x/4.755x.
Both hosts now allocate 23 times / 426 cumulative bytes per M2 stat. Fresh ACL
observations remain; universal ctime qualification is unimplemented. TLS cache
can retain 16 metadata FDs/root grants per idle worker. M2 process RSS Apple
+0.094MiB, Linux approximately unchanged.

Apple private M3 read/pread is 2.6%/5.5% slower in the formal cohorts despite
unchanged private-read source. Preserve the miss and controls without assigning
an unproved cause, keep enabled and continue. Linux cycle 0 overlapped a syscall
diagnostic, retained/excluded in full and replaced by cycle 4; formal four-cohort
sets stay balanced. No builds/tests overlap timing. Phase 3 remains unstaged and
was not compiled into this delivery's products or frozen hot benchmark.

Supplementary isolated Apple M3 four alternating controls yield 1.017x read /
1.008x pread; the formal negative cohort remains the acceptance record. The
regression does not reproduce in that control and its physical cause is unproved.

## VFS Phase 3 delivery

[Complete results, raw evidence, failures and rollback](../validation/vfs-phase3-20261130.md).
Worker-owned read output survives waits/copyout and recycles up to 64KiB per
existing worker; scalar/single-vector output is reusable, ordinary position
lease inline, ready local work avoids notification/result allocation. Original
OFD retention for pread was fixed after regression caught premature lock release.
No disk format/durability policy change or new worker/service thread.

Apple VFS 1323 pass / 2 ignored; Linux 1331 pass / 2 ignored in a full final
process plus one existing store-reopen EBUSY, followed by an unchanged isolated
pass and ten same-ELF controls passing. No claim of a clean final Linux full
process; cause unproved, retain at track boundary without a production retry.
Final direct 410 pass / 1 ignored on both; disabled buffer/read tests, strict
lint, four products and iOS device/simulator checks pass.

The 1.5x small-I/O target is **missed**: direct read 1.072x Apple / 1.025x Linux,
pread 1.012x / 0.998x; owned-Vec M3 roughly flat. Pool removes one allocation and
4096 requested bytes/op; inline position removes another allocation/16B per
ordinary read. The 4MiB workload still exceeds the unchanged 256-page cache and
has about 1.5 allocations/op from remaining work; no global zero-allocation claim.
Same-binary pool enabled/disabled controls show only 0.3–2.0% throughput gains.

Formal Apple M4 is 7.0% slower, isolated four-alternating control is 1.044x and
does not reproduce it. Preserve both; physical cause unproved. Apple private
stat is 3.2% slower in this comparison, also retained. M4 process RSS Apple
+3.64MiB / Linux -0.19MiB is not an attribution to the 64KiB bounded scratch.
Multi-vector and registered io_uring buffers retain their owned-output path.
The current flag disables recycling, not every inline completion change; full
coarse configuration integration stays Track 6. Keep optimization enabled.

Phase 4 is separate unstaged body movement: 5135 Vfs implementation lines split
into seven modules; root 6847 -> 1718 lines. Canonical full-fragment equality
covers bodies, signatures, attributes, comments and strings after mechanical
parent-private visibility adjustment. No P4 source was linked into P3 measures.

## VFS Phase 4 / track boundary delivery

[Pure movement proof and full receipt](../validation/vfs-phase4-20261130.md).
5135 implementation lines moved into seven modules; lib.rs 6847 -> 1718. Exact
canonical full-fragment equality verified, only 72 root-private -> parent-private
visibility changes. Remaining actual namespace structural writes are retained;
Phase 2 already removed the demonstrated hot metadata write/invalidation.

Clean full VFS suites Apple 1323 / Linux 1332 (two original ignores), direct 410
(one ignore) each; strict lint, four products and iOS targets pass. Boundary
interpreter 83 each, default memory 305/308 (three ignores), native 10 each,
Vulkan 76/77 (27/14 ignores), real Linux native-aarch64 JIT 136 (four ignores).
Default JIT zero-test fallback is not counted as native coverage; Apple remains
its original platform fallback. Phase-3 Linux store-reopen EBUSY does not repeat
in the clean full suite, without altering production retries or test assertions.

Four alternating frozen P3/P4 cohorts: throughput roughly flat with retained
formal negatives (Apple M4 -3.6%, private stat -2.1%; Linux M1 -2.7%). Isolated
Apple M4 control is 1.042x, not reproducing the formal miss; cause unproved.
Benchmark text Apple -448B / Linux +4032B confirms binary identity is not claimed.
No algorithmic speedup or RSS attribution to pure movement. Keep all earlier
misses, unimplemented parts, resource costs and rollback boundaries. Phases 0–4
are complete as implementations, not a claim that all performance targets pass.

Next is memory 2A. Its immutable baseline was frozen before Memory source edits;
its current software-read pointer work is uncommitted and was never compiled
into this VFS phase's verified products or frozen timing artifacts.


## Memory 2A delivery

[Full evidence, costs, misses and rollback](../validation/memory-2a-20261130.md).
Stable private read pointer distinct from protected aliases, plus exact-width
canonical Guarded scalar reads under the original region guard. Hardware cold
admission retires cached read rows. No ordinary-store counter/RMW/barrier added.
B2 ReadOnly time -64.2% Apple / -66.8% Linux, passes. B3 Apple 1.353x/1.056x
**misses 2.8–4x**; Linux 4.148x/2.513x. B4 lock false sharing remains for 2B.
Native-code library 334/338 pass (three ignores) enabled/disabled; production
strict lint and four products/iOS pass. Test strict lint retains three baseline
warnings, narrowly allowed only in its recorded command; Track 6 debt remains.
Worker rows +16KiB/default table; max spare tax +1MiB, coordinator rows unchanged.
Formal Linux B5 signal +20.9%, isolated control +0.26% does not reproduce; cause
unproved, original signal target still historical miss. Keep enabled and continue.


## Memory 2B-1 delivery

[Full results, original/admitted metrics, intermediates and rollback](../validation/memory-2b1-20261130.md).
Original complete idle admission chooses one physical stripe domain; cold Frame
publication schedules later handoff, never per-store instrumentation. CPU/native,
callbacks, explicit atomics and JIT share the same region words. Existing 16B
Guard captures backend in spare pointer bit; metadata lookup is separated from
held by 136B. Hardware callback unwind, union rollback and native atomic-closure
stress pass. Header +8B, enabled table +1024B/page; transient native export +8B,
persistent JIT row stays 64B. Reachable RW zero Frames can pay host lock metadata
without guest byte materialization. No new coordinator or algorithm-level lock.

Admitted B4 2/4-worker 6.114x/8.617x Apple, 4.827x/7.493x Linux; aggregate 4-vs-2
scales 1.632x/1.634x. **Original unadmitted B4 remains a target miss**, with
5.0%/1.1% Apple and 2.9%/9.3% Linux slowdowns. Original B3 1/4 workers retains
10.7%/4.3% and 11.4%/10.3% negatives. Keep enabled; preserve all 224 intermediate
runs, including the ~2x Apple word regression reduced after pointer relocation.
Final 112 alternating runs pass. No blanket physical-cause or zero-RMW claim.

Memory native 340/344, default 317/320 (three original ignores), actual Linux JIT
138 (four ignores), TSan parallel 97/109 (one ignore), products/iOS and scoped
strict lint pass. Existing test-lint exceptions remain a Track-6 debt. Next 2B-2
must audit guest references and atomicity against ordinary stores; stripes alone
do not supply that proof. Preserve all original performance misses and metrics.


## Memory 2B-2 / track boundary delivery

[Full evidence, failures, extra costs and rollback](../validation/memory-2b2-20261130.md).
Canonical software scalar rows avoid repeated Frame/slab/Bytes/backend lookup;
exact-width raw access retains original region/private ownership. No new row or
page metadata bytes, per-store instrumentation or fences. Opaque <=16B generic
callbacks stage once under the original guard; native ordered operations retain
actual canonical addresses. Original complete idle admission retires matching
active/old-spare rows; deferred source qualification refreshes the actual loaded
backend. Deliberate refresh removal reproduces a held-stripe bypass; fixed.

112 same-source four-alternating frozen runs. Original B2 Guarded 1.533x Apple /
1.490x Linux; original B3 one-worker 1.365x/1.530x, four-worker 1.001x/1.132x.
Admitted B4 additional two/four-worker gains 1.668x/1.589x Apple and
1.673x/1.564x Linux; scaling 1.495x/1.517x. Apple admitted B3 four-worker -0.67%,
keep enabled; original B4 still misses >=3x. No blanket zero-RMW/JIT <=1.25x claim.
Arbitrary references and opaque FnOnce atomic-vs-store linearizability remain
concrete proof/API gaps, not solved by slice_active or a dirty bit. Continue JIT.

Native-code memory 348/352, default 324/327 (three original ignores), six
integrations and interpreter 83 each; real Linux JIT 138/four ignores; final
instrumented-std TSan 103/116 (one manual ignore). Production strict lint, named
baseline test-lint exceptions, four products and iOS dual targets pass. No new
VFS/network/graphics or physical-device acceptance claim. Track 6 owns lint debt.


## JIT 3.5A delivery

[Full evidence, misses, costs and rollback](../validation/jit-35a-20261130.md).
Inline fixed-layout span cache checks preserve bases/dynamic extents/NZCV and
original slice retirement. Owning plan installed on hits for later cold recovery.
x26 stays BiasTlb; both ordinary/fast regions allow mandatory same-block R+W
qualified mixed groups. Backward links reach original promotion via a cold edge,
without per-block counters. Span cache +32B/region, probes/duplicates add text.

Four alternating cohorts / 32 runs output-match. Real Linux gzip 3.67MiB
365.736 -> 354.212ms (**1.033x**, **2.639x native**, <=1.70x missed). Original hot
case retained plus new disjoint-address control. Neutral/two-block/stream gate
**6/12 pass**, shared cells 2.47–2.89x native remain misses. Serial/private neutral
-5.5%/-2.7%, Guarded hot -2.9%, streaming small negatives retained, cause unproved.
Apple native JIT is still excluded by platform cfg; same-ELF native controls and
154 fallback differential passes are not native-JIT performance evidence.

Real Linux 142 native units/four ignores, exact differential159 with statistics,
strict all-target lint both hosts; product Android-core jit host build passes.
Stats-disabled first differential failures and old expectation failures retained.
Old stripes::pointer now native-code cfg only, fixing Apple default strict lint.
Unchanged/excluded product checks reused; no new mobile-device claim. Next 3.5B.


## JIT 3.5B delivery

[Full evidence, exact scope, misses and rollback](../validation/jit-35b-20261130.md).
Small positive/reverse recurrent pointers and structured multiple early exits use
common logical-page/budget windows. Private canonical span authority unchanged;
inner loads/stores native, no TLB lookup. Partial early GPR/NZCV/pointer/PC and
retirement state match interpreter; consumed/unmapped windows decline precisely.
Existing jit_regions gates new eligibility; no new fine variable or hot check.
Internal diamonds/general path-dependent CFGs and shared early leases remain gaps.

32 four-alternating processes output-match. New same-source scan 14.251x serial /
2.927x private, still private 1.381x native and shared 22–36x. Gzip 3.67MiB
353.486 ->353.897ms (-0.12%), **2.620x native**, <=1.70x missed. Twelve-cell gate
still6/12. Older neutral/stream negatives 1–4% retained without proved physical
cause; no synthetic-to-gzip extrapolation. Vec header +24B/compiled Loop, actual
early metadata ~56B/exit plus islands/rounding; cold page exports recur.

146 native units/four ignores, exact differential159 and both-host strict lint
pass; real product jit host build/smoke digest passes. Unaffected/excluded owning
product/Apple154/iOS checks reused; no new physical/mobile build claim. Next3.5C.


## JIT 3.5C delivery

[Full evidence, lifetime/ABI proof, costs and rollback](../validation/jit-35c-20261130.md).
Real loop logical masks choose wholly unused physical0..12 for actual cold guest
[16,17,18,24,25,26,27,28]. Scalar/memory/group/control lowering shares explicit
compile-time RegMap, including ordinary/fast versions. Save incoming live unused
values (not a stale CPU bank), restore original ABI at all exits/real bridges;
no runtime mapping lookup or new Frame/page state. Span-eliminated base reads
stay out of frequency while original logical used masks remain authoritative.

32 four-alternating processes pass output checks. Cold-register case
2.746x/2.748x serial/private, ~0.995x native; shared remains ~15x. Gzip3.67MiB
351.231 ->352.890ms (**-0.47%**, **2.643x native**), <=1.70x missed. Original
12-cell gate6/12; memory-hot diagnostic again shows native multimodality, not a
claimed solved physical mechanism. All formal/smoke negatives retained enabled.
Compiler Emit+8B, small rank/re-lower work; each boundary1+2*promoted instructions;
no universal hottest-gzip coverage or generated RX-cache-size attribution.

149 native units/four ignores, exact differential159, both-host strict lint and
real product jit host build pass. New cold live-slot, full-state, indirect/late
fault/shared-retry cases; old unaffected/excluded checks reused, no device claim.
Initial compilation/lint failures retained. B manifest exclusion-label metadata
corrected only; no B code/samples changed. Next3.5D shared CFG/primary layout.


## JIT 3.5D delivery

Shared-primary inline checks preserve private cold fallback and original region guards.
Structured early-exit loops use bounded shared leases; complete loops use <=four pages.
Final154 native /159 exact differential, strict lint both hosts, product jit host
build and scoped TSan stress pass. Four alternating cohorts/32 processes, plus
separate first32 source/ELF samples retained. Gate 10/12; gzip3.67MiB
351.017ms, 2.673x native, <=1.70x miss.
Compiler/text/longer-lease costs, negatives, corrected capability assumption,
unleased zero-RMW/general CFG gaps and rollback in [receipt](../validation/jit-35d-20261130.md).
Continue Interpreter4.5A; all remaining tracks stay in scope.


## Interpreter 4.5A delivery

One erased State/static handler table, direct pure tails and four cold provider
callbacks. Normalized exact preplan crate/current deps comparison: cumulative
text Apple55,616B /Linux60,928B, strict64KiB passes, desired50KiB still misses.
Both hosts84units+integrations, Apple154/Linux159 differential, strict lint,
four products+iOS release checks pass. D default-feature test cfg failure fixed
and old reuse claim corrected. Four alternating cohorts/36 processes; gzip3.67MiB
11.291x native, 1.004x baseline. Negatives, costs,
source proof and rollback in [receipt](../validation/interpreter-45a-20261130.md). Continue4.5B.


## Interpreter 4.5B delivery

Const-tag checked callbacks remove dynamic-tag dispatch; one pure exact-drain
switch avoids remaining arithmetic duplication. +120B/provider cold table; no
duplicate512B checked dispatcher. Existing data=None packing already bypassed
fast tails; data=Some declined double expansion remains a gap. Four cohorts/36
processes, gzip3.67MiB11.286x native, 1.006x baseline.
Both hosts84units+integrations, Apple154/Linux159 differential, strict lint,
actual interpreter consumer/iOS checks pass; HVF/KVM checks exclude interpreter.
Text, all negative cells, costs and rollback in [receipt](../validation/interpreter-45b-20261130.md). Continue4.5C
contract assessment, then5.5A.


## Interpreter 4.5C assessment

Optional unleased writable SharedDataTlb is **not implemented**: opaque FnOnce
atomics/large callbacks still require exclusion; existing private raw accesses
and page tokens do not prove concurrent ordinary access. Structured JIT leases
are a narrower delivered case. No fake zero-RMW/2–3x claim, counter/fence or
new serialization. [Concrete counterexample, scope and follow-up contract](../validation/interpreter-45c-20261130.md).
Docs only: reuse exact4.5B validation/cohorts, no duplicate tests/builds. Continue5.5A.


## Vulkan/Thunk 5.5A delivery

Flat pending dependency indices, deferred necessary root clones, compact sorted
Vec scopes and direct end builder. Implicit Begin stale-summary bug fixed while
old captures retain physical-fence ownership. Apple77/Linux78 units, actual
driver26/12, strict lints, four products+iOS and10 final guestGPU cases pass.
Final32 four-arm cohorts plus separate first32 exact-source samples retained.
1024-root full recording1.178x Apple/1.163x Linux gain; Apple total overhead+36.3%
vs old-off stillmisses5%, Linux controls variable. Submit38.316x/14.901x misses50
(current matched prephase43.283x/14.561x alreadybelow50). Initial driver/sandbox
config errors, cold-trial limits, costs, negatives and rollback in [receipt](../validation/thunk-55a-20261130.md).
Continue5.5B/5.5C; do not label unmet goals complete.


## Vulkan/Thunk 5.5B partial delivery

Owned staged CPU input equal to shadow skips word merge and preserves GPU bytes.
No new buffer/page state/store counter/fence. Four cohorts/32 processes: clean
kernel1.82–2.57x Linux/1.96–2.01x Apple; actual4MiB staged provider1.34–1.68x,
shared O(1) token skip remains unimplemented. Negative sparse/dense/down controls retained enabled; late
dirty-tail extra scan remains unmeasured. True O(1) shared dirty tokens **not
implemented**, scanned bytes remaincounted, existing writer grants lack complete
observation/retirement proof. Apple78/Linux79 units, actualdriver26/12, strict
lint, four products+iOS and affectedguest1/4coherent bytechecks pass.
[Full scope, writer gap, costs and rollback](../validation/thunk-55b-20261130.md). Continue5.5C.


## Vulkan/Thunk 5.5C partial delivery

Linux JIT four-word reached prefix terminal plus pointer-free code-identity RET
cache; full Registry five-word authorization and effect loan boundary preserved.
Four cohorts28 processes: enabled native-route component1.068–1.125x; disabled
negative controls retained. Largegzip350.596→352.107ms,2.622x native misses1.70.
157 native/159 differential/84 interpreter+integrations, Apple154 fallback,
45 actual-worker filtered tests, strictboth, four products+iOS pass. No-exit
Session/DataTlb/BiasTlb/Span retention and directIBTC continuation unimplemented;
op79 writes guest memory. Costs, failures, rollback and scope in [receipt](../validation/thunk-55c-20261130.md).
Continue Track6 engineering closure.


## Engineering 6A audit gate

Selected security arithmetic sites inspected; global release overflow checks
remain true because cross-object journal/residency/descriptor bounds are not
fully proved. No false-profile A/B or claimed gain. [Concrete outstanding
proof obligations](../validation/engineering-6a-20261130.md). Continue6B/6C, retain this implementation gap.


## Engineering6B delivered

17 fine environment variables removed with no aliases; Snapshot loses3 policy
bools/hot branches; stable rows/reuse/version/export policy fixed. Memory/VFS
coarse controls retained, Vulkan onecoarse control added. CPU manifest flags and
diagnostics stay. Process-level scope and full rollback limits explicit. Four
cohorts112 processes, all checksums match; Apple original4-workerB3 .9023x,
GuardedB2 .9381x and empty-record regressions retained, causes unproved. Both-host
on/off units, driver26/12+off coherent1/1, native157/differential159, interpreter84,
four products+iOS pass. Strict memory lint retains only old items-after-test
exception until6C. [Migration/receipts/costs](../validation/engineering-6b-20261130.md). Continue6C/final index.


## Engineering6B delivered

17 fine environment variables removed with no aliases; Snapshot loses3 policy
bools/hot branches; stable rows/reuse/version/export policy fixed. Memory/VFS
coarse controls retained, Vulkan onecoarse control added. CPU manifest flags and
diagnostics stay. Process-level scope and full rollback limits explicit. Four
cohorts112 processes, all checksums match; Apple original4-workerB3 .9023x,
GuardedB2 .9381x and empty-record regressions retained, causes unproved. Both-host
on/off units, driver26/12+off coherent1/1, native157/differential159, interpreter84,
four products+iOS pass. Strict memory lint retains only old items-after-test
exception until6C. [Migration/receipts/costs](../validation/engineering-6b-20261130.md). Continue6C/final index.


## Engineering6C delivered / final engineering closure

Five touched files' inline test bodies externalized with exact SHA/reconstruction
proof, unchanged571 conformance tests and explicit original child paths. Both-host
moved tests/compilation pass, Linux17 nativeJIT tests pass. All-target memory lint
now strict without old exceptions. Production bodies unchanged;6B product/iOS/
throughput checks reused. Final normalized text refresh Apple+51744B/Linux+51280B,
strict64KiB passes, desired50KiB stillmisses544/80B. Process6250/Direct3266/nativeJIT
4014 lines remain; progressive split only. [Proof, receipts and costs](../validation/engineering-6c-20261130.md).
All six tracks have been implemented/assessed for this round; performance misses
and incomplete protocols remain explicitly open, not silently passed.


## Engineering6C delivered / final engineering closure

Five touched files' inline test bodies externalized with exact SHA/reconstruction
proof, unchanged571 conformance tests and explicit original child paths. Both-host
moved tests/compilation pass, Linux17 nativeJIT tests pass. All-target memory lint
now strict without old exceptions. Production bodies unchanged;6B product/iOS/
throughput checks reused. Final normalized text refresh Apple+51744B/Linux+51280B,
strict64KiB passes, desired50KiB stillmisses544/80B. Process6250/Direct3266/nativeJIT
4014 lines remain; progressive split only. [Proof, receipts and costs](../validation/engineering-6c-20261130.md).
All six tracks have been implemented/assessed for this round; performance misses
and incomplete protocols remain explicitly open, not silently passed.
