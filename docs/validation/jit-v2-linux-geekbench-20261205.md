# JIT v2 Linux: complete SIMD admission and Fastmem ownership repair

Started 2026-12-05, Asia/Hong_Kong. The owner requested moving Geekbench
debugging from Android to the existing matching-ISA AArch64 Linux VM, then
migrating the complete audited FP/SIMD tables instead of adding individual hot
opcodes. The final ordinary-release JIT result is **1260 single-core / 2187 multi-core** after complete NEON single-structure admission, up from **644 / 823** after the cache repairs. Full wall time falls from **28m58.681s to 10m24.803s**. The same-VM native reference is **3963 / 14324**; the performance gates remain unmet.

Later P0/P1/P2 scalability, lifecycle and cache-maintenance repairs complete at **1344 / 2591**; see the [2026-12-06 follow-up](jit-v2-scalability-20261206.md).

## Execution and inputs

Lima/VZ AArch64 Linux, six virtual CPUs, 8 GiB VM RAM, 4 KiB host pages. The
disposable application harness retains the real control, PTY, Session, VFS and
process path, using `trames-jit-v2` as Cpu. Guest: Debian 13, six CPUs / 4096 MiB.
This is neither an Android run nor a native-host Geekbench score.

The same original Geekbench 6.7.1 Linux ARM Preview files and verified combined
Debian fixture are reused from the [Android investigation](jit-v2-geekbench-20261205.md).
Their hashes are retained in [receipt.json](jit-v2-linux-geekbench-20261205/receipt.json).
No Geekbench executable, workload or benchmark parameter is patched. Proprietary
binaries/images remain outside Git. The Preview CLI automatically uploads results.

## Complete instruction admission

The stateless `vector_ops.rs`, `arithmetic_ops.rs` and system classification
come from Runtime `8906cbde90082056ebf288d4b38b11a7179979b5`, the parent of the
M4 cleanup. Only the tables/operand metadata move into v2; retired execution
engines are not restored.

- Pure FP/NEON/crypto operands retain all 32 resident SIMD registers and emit
  the original instruction. GPR-producing/consuming forms rewrite only their
  integer fields, including UMOV/SMOV/INS/DUP/FMOV/FCVT and conversions.
- Process HWCAP/HWCAP2, the Linux/Android ABI behind Rust's AArch64 feature
  detection, are read once. Every optional form must satisfy its frozen feature
  requirements before emission. Absent extensions retain reference execution.
- AES/PMULL/SHA1/SHA2/CRC32/DotProd/FP16 and the remaining audited stateless
  extensions share these cold gates. CRC source-width validation stays explicit.
- Guest HINT/BTI and timed waits follow the existing disabled-control-profile
  NOP semantics. Guest PAC/GCS HINT words never act on host control state.
- All allocated PRFM/PRFUM addressing classes become NOPs without a guest RAM
  read, address translation or borrow. Reserved PRFUM modes stay rejected.
- FPCR/FPSR/NZCV and existing system fields use the current Context and FP bank;
  FP writes retain the reference masks and sticky-status behavior.

The initial 60-second Linux histogram contained tens of millions of PRFM
fallbacks, plus FP/SIMD and ordinary memory fallbacks. Complete admission removes
that instruction-family gap; it does not by itself repair memory ownership.

## Private cold dispatch

Rust reentry after a checked step first checks the worker's existing IBTC.
A hit bypasses the shared Mutex/HashMap. The generated table remains 4096 ×
16 bytes; a separate 4 KiB worker-private flag bank marks empty BAIL entries.
A worker pins the complete publication generation while executing native code; dormant IBTC metadata keeps only a Weak. Cold dispatch compares
its immutable generation ID against the cache's published epoch. Reset/SMC or
pool rotation invalidates private entries. Generated direct/indirect loops gain
no counter, lock or generation load; the cooperative backedge remains its
existing stop load/branch.

The repeated-fallback regression verifies at least nine private hits and at
most three shared-cache lookups across ten checked/native iterations. Existing
SMC, generation lifetime, pool rotation and fork/COW regressions remain passing.

## Repeated stack-page faults

With complete admission and private dispatch but before the ownership repair,
the 60-second diagnostic recorded **54,920,159 Fastmem faults** and
**54,294,275 failed projections**. The dominant failures target stack page
`0x3ffefb000`, with metadata `0x3b`: known, readable/writable, admitted writable,
and software-exclusive. The page's historical software monitor permanently
prevented Fastmem reactivation. Ordinary stack loads and stores consequently
repeated the signal/projection/reference path.

Cold hardware export now invalidates all prior software reservation tokens
while holding the complete logical-page region/host-borrow guard, then returns
that subpage's native ownership. Each later software reservation reacquires
ownership and revokes native aliases, even if its version rows already exist.
The current Cpu's still-live software LL/SC window stays interpreted through
SC/CLREX. A peer's old SC may fail spuriously after a handoff, as the architecture
permits. Native ordinary loads/stores gain no bookkeeping or barrier.

Ownership uses one bit per 4 KiB subpage of a host granule. Clearing one bit
cannot reenable a 16 KiB alias while another subpage still belongs to software.
Physical 16 KiB execution remains an outstanding device gate.

The next 60-second window records **zero failed projections**, passes File
Compression and reaches Navigation. Its total 3,137,379 faults include cold
population and borrow reactivation; it is at a different workload position.
These diagnostics are not a controlled end-to-end speedup measurement. The
remaining leading fallbacks are bounded MOPS memory operations; this Linux
host lacks that native extension.

## Navigation allocation failure

Navigation then reported `std::bad_alloc`. Guest syscall trace shows repeated
320 MiB + 16 KiB mmap/munmap pairs advancing the cursor toward 16 GiB. A request
of `0x14004000` finally returns ENOMEM despite earlier ranges being released.
The AArch64-specific placement override preserved a no-wrap legacy policy,
omitting the generic ABI's lower-hole retry.

Constrained layouts now retry from the normal low allocation area after the
upward search fails. Full legacy address-space placement is unchanged. The
regression maps/releases that exact size 100 times below 16 GiB and verifies
hole reuse without resident data allocation. Apple and Linux pass; the full
retry has subsequently advanced beyond Navigation, HTML5 and PDF Renderer.

## Clang diagnostic and validation cost

The pre-profile-fix run progresses through Clang, Text Processing, Asset
Compression and the image workloads, but is diagnostic rather than a score.
A five-second, 486-sample user CPU perf recording during Clang attributes
14.40% to Cache::validate, 12.96% to hash_one and 8.85% to DefaultHasher::write.
Interpreter Cpu::step accounts for 11.73%; execute_extended adds 1.44%.
No claim of an exclusive-token stall is supported by that sample.

The cache now groups source words by guest page at publication, sorted and
deduplicated across overlapping blocks. Unknown/raw providers still compare
all required bytes, and proven pages still compare their original identities.
Validation no longer hashes a page for each instruction or repeats overlapping
source words. A cross-page overlapping-source regression verifies that a later
rewrite is rejected. This changes neither invalidation boundaries nor generated
instruction checks.

## Multi-core bulk publication regression

The native-capability-profile retry completed every single-core workload, then
spent over ten minutes in Multi-Core / HTML5 Browser. It was stopped after
50m52s to repair a newly measured bottleneck; it has no complete score. One
five-second host perf sample during that stage collected 489 user CPU samples,
none lost. **97.96%** is in Anonymous range lookup/get_inner/frame_slow, with the
caller chain **Arena::sync -> View::mark_hardware_write**. The full sample and
caller report are retained. This retry includes host sampling and is not an
unprofiled score.

`hardware_writes` changes at joined dirty publication. Arena sync formerly
replayed every writable resident page through frame lookup after each such
join, even for private canonical RAM. Large heaps make this proportional to all
resident pages while holding the shared Arena lock, serializing workers.

The repair classifies writable bindings using the existing
`HardwareWriteFrame::needs_publication` API at cold admission. Private bindings
maintain one count and use the existing VM dirty bit once per sync. Only shared
provider pages requiring publication remain in the per-page replay set.
Mapping/COW generation changes still validate the affected bindings and refresh
publication membership. A dirty-only join skips mapping traversal entirely.
Revocation removes membership along with its binding. Generated instructions
and memory/borrow permissions are unchanged. The existing 1000-cohort LL/SC,
fork/protect/unmap and SMC tests, full differential suite and Clippy pass.
Android native/profile cargo check passes; unchanged Apple results are reused.

## Photo Library lost hardware wake

The bulk-publication retry completed single-core in approximately 22 minutes,
passed Multi-Core HTML5 Browser/PDF Renderer and then stopped making progress
in Photo Library. It was terminated after 53m39s for a proven lifetime repair.
The earlier process-wide `%CPU` readings were lifetime averages, not current
CPU progress: consecutive `/proc/PID/stat` samples and per-thread wait channels
show all six CPU workers parked. Those readings must not be cited as continued
execution during the stall.

Read-only GDB stacks show the workers waiting in `Epoch::take_with_engine` and
the host control thread waiting for events. Offline type information was loaded
from an object file, with the queue offset verified against the original
executable's assembly. The queue has zero ready/running/completing jobs and
nine parked jobs: three shell/child waits, two unready HardwareWait wrappers,
and four futex waits. No inferior function call or process-memory write was used.

`PressureTask::hardware_wait` wraps a Fastmem resource with `retaining(stall)`.
The Fastmem gate registers only a Weak source wait. The wrapper formerly retained
only the pressure lease, allowing its original source wait to be destroyed
before the host borrow finished. The later release then had no live callback
source to upgrade. The parked wrapper could never become ready.

The completion lease now owns `(Arc<source wait>, pressure lease)`. The source's
callback retains only a Weak wrapper, so cancellation releases both and no
cycle forms. Firing releases the source/lease before dispatching the ready
callback. This adds one Arc retention only at an actual resource wait, with
no instruction-path or guest-futex semantic change.

Before the repair, an Apple lifecycle regression fails because the Weak source
cannot upgrade, and a Linux JIT two-worker host-borrow regression reports zero
wakeups instead of two. Both pass after the repair. The new memory case checks
both wake and cancellation ownership. Linux now passes **392 memory tests,
36 native JIT unit tests and 43 differential tests**; Apple passes **383 memory
tests**. Scoped Clippy passes on both, and Android native/profile check passes.
The unchanged Apple JIT differential result is reused.

## Code-cache false invalidation and repeated wake cost

The wait-lifetime repair passes Multi-Core Photo Library, then spends over half
an hour in Clang. This retry was stopped after **92m36s** for measured cold-cache
repairs. Its process time is **34m20s user + 74m22s system**, so it must not be
reported as time spent running generated code. It contains short host perf
samples and concurrent validation/build work, not a clean comparative score.

A five-second user-only sample has 76 samples, mainly publication, page identity
and validation. The separate kernel-inclusive sample has 536 samples: 63.06%
`try_to_wake_up`, 10.07% context-switch completion, with publication/identity work
also visible. Counts come from separate windows and are not a precise user/system
ratio. The evidence and callers are retained.

Three generic cold-path fixes follow:

- An optional page proof changing/disappearing now falls back to the original
  source-word comparison. It no longer immediately discards the entire pool.
  A migration regression fails before the repair despite identical code bytes;
  it passes afterward and still rejects a subsequent raw hardware byte edit.
- Fresh link slots resolve already-published targets before publication. Earlier
  unresolved slots are patched only for targets added in this batch. Appending
  no longer scans/rewrites every historical incoming edge. A real far-TBZ test
  forces separate code chunks and checks both publication orders finish with
  exactly one native entry, covering old miss slots and new resolved slots.
- `CpuMemory::instruction_words_equal` compares already-derived contiguous source
  words. Unknown providers preserve scalar fetches. View compares each known
  page span under its original read/host-borrow scope once, instead of releasing
  it for every word and repeatedly revoking/waking peer aliases. This is not an
  immutable code identity or speculative decode prefetch: hardware pages still
  decline instruction-sharing identity, and every required word is compared.
  Execute permission checks, cross-page faults, first mismatch across pages,
  raw edits and writable/untracked-code rules remain covered.

The scoped retry passes **393 Linux memory + 38 native JIT unit + 43 differential
tests**, **384 Apple memory tests**, Clippy on both platforms and Android
native/profile check. Unchanged broader results are reused. No PC/workload
specialization, polling service or per-instruction metadata is introduced.

## Shared validation lock serializes Clang workers

The `db55b24f` retry completes every single-core stage in approximately 13
minutes, passes the previous multi-core stalls, then is stopped in Multi-Core
Clang after **66m06s** to validate the repaired implementation. Process time is
**18m04s user + 65m49s system**. Two read-only debugger snapshots about a minute
apart show five compiling guest CPUs changing PC/registers and one guest wait
loop: this is slow progress, not a claimed deadlock. The decision to retain the
old binary was revised after identifying its exact shared-lock release hotspot.
The subsequent `ffa99a57` run uses the same original inputs without profiling
or syscall tracing, and reaches a separate recovery-registry capacity failure
described below. It has no complete score.

A five-second sample collects 551 kernel-inclusive CPU samples, none lost.
`Cache::validate` has **88.75% inclusive** CPU cost; kernel self costs include
78.40% `try_to_wake_up` and 9.44% context-switch completion. The raw stacks
place **446 samples at `Cache::validate + 0x333`**. Disassembly of the running
original executable identifies this as the futex wake after releasing the
code pool's publication Mutex. This is evidence of the whole-cache validation
critical section serializing workers, rather than an assumed guest lock.

Validation now briefly clones an immutable source-page snapshot under the
existing publication lock, then checks it outside that lock. Optional proofs
live in the worker's Engine. Stable page indices retain unchanged proofs across
appends; new/extended pages clear their own proof before any early-returning
comparison. Cold publication copies the source-page vector and only changed
pages when an older snapshot is pinned. Already-recorded overlapping words
retain their original page object. There is no new lock, counter or validation
load in generated instructions, and no relaxation of byte/permission checks.

The new concurrency regression pauses two independent validations inside their
provider reads. Both must arrive before release, while append and reset can
complete; both old snapshots remain valid. Another regression uses a real
read-only View proof and appends mismatching source on the same page, verifying
that unchanged optional identities cannot conceal the new bytes and that a
separate unchanged page retains its proof. Linux passes **40 native unit +
43 differential tests**, Clippy, and Android native/profile check. Apple passes
its unchanged **36 differential tests** and scoped Clippy. Memory code is
unchanged, so its previous passing results are reused.

## Recovery-registry capacity and dormant generation ownership

The `ffa99a57` release completes single-core in **786.6 seconds**. Observed
Clang time is **93.4 s** and Asset Compression **370.6 s**. Multi-core passes
PDF Renderer and Photo Library, then all Session workers disappear in Clang.
Only the harness's terminal-polling thread remains by process elapsed 30m21s.
This is a failed Session, not continuing guest computation or a completed score.
The harness is terminated after **43m24s**, which includes subsequent diagnosis.

The final application `Live.phase` is read without calling any inferior
function: **`failed: execution backend: JIT code publication: fastmem code
registry full`**. `App::live` disassembly identifies the sessions map root and
Arc value offsets, and offline type information decodes the retained Live.
The exact readout, supporting assembly and full console are retained. No guest
terminal command or process-memory write is used. The next harness checks its
normal read-only status API once per second and reports an ended Session instead
of silently polling until the four-hour timeout.

The old recovery index has one global 16,384-slot budget across VMs and live
code generations. Even correctly retained concurrent pools can exceed it. Its
maximum hash-probe length also only grows over process lifetime. The index now
uses a sparse address radix covering untagged AArch64 VA, including 52-bit hosts.
A 4 KiB leaf covers 2 MiB of code VA, with one entry per actual host granule
containing fault sites. Cold registration allocates missing nodes; signal
recovery performs fixed-depth atomic pointer loads plus the original exact-site
binary search. It allocates nothing, takes no lock and maintains no reader RMW.
Overlapping registration is rejected, and partial failure removes only its own
new entries. No generated memory instruction gains metadata work.

Radix nodes remain for process lifetime so signal readers cannot race node
reclamation. Retiring code clears table entries and frees their recovery payload
and RX owner; reused code VA reuses nodes. Metadata scales with the distinct VA
regions ever covered, approximately 4 KiB per 2 MiB plus sparse upper nodes.
This retention is limited to index nodes, not retired RX code or guest RAM.
Physical 16 KiB execution remains a device gate.

Independently, the worker formerly retained a strong Generation through idle,
reference execution and resource waits. It now keeps a Weak and upgrades it
before using a private native entry. The strong local owner pins the complete
linked generation until assembly returns; it is dropped before checked execution
or parking. A stale/missing owner discards the cached entry. Lock-free compilation
compares unique generation IDs without retaining an old RX pool. This adds an
Arc upgrade only at cold native entry, never to emitted loops or ordinary memory.

A four-thread recovery test concurrently publishes **20,480 host code pages**,
checks every exact/missing site, retires one pool, reuses its VA and finally
retires all entries. It exceeds the previous hard capacity and passes. The
partial-overlap case preserves existing pages while rolling back the newly
registered page. A worker regression spans 32 run/reset cycles and proves old
generations expire while the worker/IBTC remain alive, then successfully reenters
native code. Existing linked-entry lifetime, real fault recovery and 1000-cohort
SMC/LLSC tests remain passing. Validation: **394 Linux memory unit + 41 native
unit + 43 differential tests**, scoped Clippy on Linux/Apple, and Android
native/profile compile check. Unchanged Apple memory/differential results are
reused because both changed native implementations are cfg-excluded there.

## Code working-set capacity

A five-second Clang sample from `5e70fa9d` collects **945 samples**, none lost.
Cache::get has **40.42% inclusive** cost and publish_generation **39.58%**;
the latter includes whole-Pool destruction on capacity rotation. The original
Geekbench executable has **0x306df30 bytes (48.4 MiB)** in `.text`, before
translation expansion. The prototype pool's 32 MiB total contains only 24 MiB RX.
Together, capacity rotation and the source size point to code-cache working-set pressure in this window.

The sample also contains **20.63% inclusive** perf mmap-event sideband work
under mprotect (`perf_event_mmap_output -> local_clock -> arch_counter_get_cntpct`).
This counter cost belongs to the profiler's publication observation, and must
not be attributed to deadline reads in generated cooperative loops. The run is
stopped after **60m59.827s** (33m35s user + 79m59s system), still in Multi-Core
Clang, and retained as diagnostic. A fresh repaired-binary run follows. It has
no completed score.

The general Linux/Android cache bound becomes **256 MiB total / 192 MiB RX**,
allocated only as chunks are needed. This trades a higher worst-case cache
footprint for reuse of large compiler/browser working sets. Source snapshots
now copy a root of 256-page groups plus changed groups/pages, rather than a
reference to every source page on each publication. Stable page indices and
per-worker proofs are unchanged. The same default applies to all programs.
Android memory-pressure/LMK behavior remains a device gate.

A real 40-chunk publication regression verifies early entries and their generation
remain reusable beyond the old limit. The proof regression now crosses the
256-source-page boundary, checking changed-page rejection, retained proofs and
unchanged neighboring groups across append/reset. Linux passes **42 native unit
+ 43 differential tests**, scoped Clippy and Android check. Unchanged memory and
Apple differential results are reused; Apple scoped Clippy passes.

## Native reference

The original official files complete natively on the same six-vCPU VM after
all tests/builds and before the repaired JIT run: **3m53.956s wall, 2m25.295s
user, 10.895s system**, exit 0 and successful upload. The public result page
reports **3963 single-core / 14324 multi-core**:
[official native result](https://browser.geekbench.com/v6/cpu/19562621).
The webpage tool/direct HTTP fetch cannot read it, but the actual in-app browser
shows the complete official result, matching 6.7.1 Preview, the six-core VM and
its 7.73 GiB reported memory. Result-claim links are removed from retained logs.

This is an informative same-VM reference. Native uses Ubuntu 24.04.5 libraries
and 7.73 GiB reported RAM; Trames uses Debian 13 libraries and its 4096 MiB
profile. It is not by itself the strict same-environment ≤1.35× acceptance gate.
Native runs serially with JIT. The 5e70fa9d diagnostic subsequently includes one five-second sample and concurrent validation of the working-set repair; those observations are not a clean comparative score.

## First complete JIT result

Runtime **e5d92b8d**, ordinary native release SHA256
`c373e18fcb6c707ce78838dafb4770d96a04dea045006e9ae2fdca69768015a6`,
completes all 32 stages and uploads successfully. The actual terminal marker is
`LINUX_GEEKBENCH_DONE:0`, and the harness reports `completed: true`.
Wall time: **28m58.681s**; aggregate process time: **29m56.803s user + 42m05.142s
system**. The complete console and observed stage timestamps are retained with
result-claim credentials removed.

[Official JIT result](https://browser.geekbench.com/v6/cpu/19562870):
**644 single-core / 823 multi-core**, visibly verified in the official browser
page, matching Debian 13 / six cores / 4 GiB / 6.7.1 Preview. These are **16.3%
and 5.7%** of the native reference scores. Functional completion is achieved;
near-native throughput and the architecture's performance gates are not.

Observed single-core Clang falls from about 92 s to **13.1 s**; multi-core Clang
finishes in **36.2 s**, whereas the 32 MiB diagnostic was still in that stage
when stopped after an hour. These are phase observations across diagnostic
runs, not a standalone controlled speedup. Single-core Asset Compression remains
**363.6 s**. The full score breakdown is retained in `scores.json`.

This run has no concurrent build or perf recording. One **0.209-second read-only
GDB observation** is taken during multi-core Asset Compression; its timing must
be disclosed when using the scores. No inferior function is called or process
memory written. The native/guest library and memory-profile differences above
also apply, so this remains an informative reference rather than the formal
same-environment parity gate.

The state snapshot finds four guest PCs at `0x41b94ad8..0x41b94aec`; their
software-exclusive reservation widths are all zero. The two repeated memory
words are **`0x0d400141` (`ld1 {v1.b}[0], [x10]`)** and **`0x0d4011a1`
(`ld1 {v1.b}[4], [x13]`)**. Actual original ELF disassembly and worker stacks are
retained. One worker is in the reference step and two others in FP activation,
consistent with repeated native/reference transitions in this loop. This window
does not support a pending software-exclusive token as its cause.

The missing family is AdvSIMD **single structures**: lane LD/ST1..4 and
LD1R..LD4R, separate from the already admitted multiple structures. The follow-up
emits their original legal instruction through the existing checked-address,
page-boundary and recovery path, rewriting Rn and preserving all resident vector
lanes. Post-index updates the original guest base only after the transfer;
register offsets include cold GPRs, SP bases, self-index aliases and register
wrap. A one-byte transfer omits the impossible page-split check. The complete
selector space is compared against reference admission; full state/memory and
fault differential tests cover the family and require zero fallback for normal
resident accesses. Results above are **before** this follow-up repair. The follow-up passes **43
Linux native unit + 44 differential tests**, **37 Apple differential tests**,
scoped Clippy on both platforms and Android native/profile check. Its allocation
audit covers **3072 selector combinations**; **9792 differential cases** cover
lanes, replication, GPR/writeback aliases, register wrap and precise faults.

## Complete single-structure result — 2026-12-06

Runtime **402c51b3** (product pin **f130406b**), ordinary release SHA256
`7d8cec52823ccdba0c670093e0924c01f2b93385d9d66f45e852d6a82ff17c77`,
completes all **32 workloads**, uploads successfully and exits with
`LINUX_GEEKBENCH_DONE:0`; harness `completed` is true. Both `profile-fallbacks`
and syscall tracing are disabled. There are **no concurrent builds, perf
recordings or debugger attachments** during this run. The pristine inputs,
CLI options, guest profile and VM are unchanged from the first complete run.

The [official final result](https://browser.geekbench.com/v6/cpu/19562936),
visibly verified through the in-app browser, reports **1260 single-core /
2187 multi-core**. The entire 16-workload score breakdown for native and both
JIT runs is retained in `scores.json`.

| Result | Single-core | Multi-core | Wall time |
| --- | ---: | ---: | ---: |
| Before single structures, e5d92b8d | 644 | 823 | 28m58.681s |
| Complete single structures, 402c51b3 | 1260 | 2187 | 10m24.803s |
| Same-VM native reference | 3963 | 14324 | 3m53.956s |

Against the first complete run, scores improve **1.96× / 2.66×** and wall time
falls **64.1%**. Aggregate process time is **10m41.933s user + 4m15.448s
system**, versus **29m56.803s + 42m05.142s** previously. This is one completed
run per version, with the earlier 0.209-second diagnostic pause disclosed above;
it is not a repeated-median acceptance measurement.

The Asset Compression score changes from **60 / 48 to 1637 / 6074**
(**27.3× / 126.5×**). Its throughput is **50.7 / 188.2 MB/s**, versus the
native reference's **112.4 / 527.7 MB/s**. Externally observed stage duration
falls from **363.588 to 18.081 seconds** single-core and **458.626 to 10.037
seconds** multi-core. These stage durations include setup and benchmark
scheduling; the official scores/throughput are the performance measures.
Single-core total stage duration changes from **698.190 to 257.295 seconds**.

The final scores remain only **31.8% / 15.3%** of native, with differing native
and guest OS/library/memory profiles as described above. PDF Renderer, Text
Processing and Photo Filter still scale poorly with multiple cores; the score
table identifies follow-up targets but does not establish their causes.
The generic instruction-family repair is validated, and full benchmark completion
is established; **near-native performance is not achieved**. No workload address,
ELF symbol, benchmark input or microbenchmark-specific lowering is used.

## Validation and evidence

- AArch64 Linux: **43 native unit tests**, **44 differential tests**, and
  **394 memory tests** pass; three memory tests and the separately invoked
  large alias teardown stress remain ignored in their normal suite.
- The complete 524288-selector FP/SIMD classification audit passes. The frozen
  LLVM corpus has **10640 encodings + 7129 operand aliases**; full architectural
  state matches the reference, and host-supported forms assert zero fallback.
- New tests cover all guest HINT values, prefetch families and rejected modes,
  FP control/status/flags, CRC widths/polynomials/aliases, private reentry and
  100 software/native monitor handoffs followed by 100 fault-free native reads.
- Apple: **37 differential + 384 memory tests** pass. Native emission is cfg
  excluded there. Scoped memory/JIT/Linux Clippy passes on Apple and Linux.
- Linux mmap group: **9 tests pass**; Apple explicitly passes the new constrained
  cursor case. Android AArch64 native/profile cargo check also passes.
  Existing passed results outside the affected scope are reused.
- The two new Linux unit cases cover host capability/profile-name consistency
  and unproved cross-page source validation. JIT tests run serially to avoid
  contending for the existing 128 GiB process-wide Fastmem VA budget; a default
  parallel invocation hit that budget and consequently failed native-entry
  count assertions. The serial invocation passes all 43 + 44 tests.

The [artifact directory](jit-v2-linux-geekbench-20261205/receipt.json) contains
compressed diagnostic transcripts, mmap trace, tests, source hashes, aggregated
histograms and the disposable Linux harness sources. Diagnostic builds enable
`profile-fallbacks`; the final complete run disables both that feature and
syscall tracing. The retained db55b24f retry includes a five-second perf sample and concurrent validation of the subsequent cache repair; it is diagnostic, not a clean throughput comparison. Cooperative
`native_instructions` remains zero by design, and must not be read as an exact
retirement count. Both complete runs and the final official scores are recorded above; all retained transcripts have result-claim credentials removed.
