# JIT v2: profiles of all seven score regressions

2026-12-06, Asia/Hong_Kong. The requested scope is every workload/mode whose
**score declined** in the immediately preceding 1344/2591 → 1474/2747 comparison.
PDF and Text improved in that comparison and are outside this capture.

The strongest new signal is **host socket wakeups and CPU migration**. The
largest existing serialization problem is **Arena mapping retirement**. Code
source validation remains expensive in Background Blur and Object Detection.
These are observed paths; one window per revision does not establish that every
small score difference is a sustained regression.

## Scope and method

The unchanged ordinary release binaries are run sequentially on the same
six-vCPU AArch64 Linux VM, using the same unmodified Geekbench 6.7.1 Preview /
Debian fixture and six-CPU / 4 GiB guest profile:

- Previous: Runtime `db2b651a`, binary SHA256
  `bb0ebe3e72140d5f2b27e4a5f0545f5450ff1551ea247c210b92287102fc5922`.
- Current: code Runtime `3f283363`, docs head `6de96b4f`, binary SHA256
  `80d742e2f467a84183ec9907eb5a47b77c1383fa664db0ea19455d6a2666f8f6`.

Each selected stage starts a six-second, 199 Hz `cpu-clock` recording with
8192-byte DWARF stacks, one second after its observed `Running` line. Parallel
`perf stat` collects task-clock, context switches, CPU migrations and page faults;
thread states are observed every 500 ms. Brief read-only GDB snapshots for
Background Blur, HDR and Photo Filter start after CPU recording, taking
0.065–0.115 seconds. Postprocessing completion can appear after the next stage;
that event includes symbolization and native-code snapshot work.

Both complete all 32 workloads and return the real guest marker
`LINUX_GEEKBENCH_DONE:0`, with `completed: true`. All **14 selected windows** are
present: **18,117 current + 18,583 previous samples**, zero lost samples.
`profile-fallbacks` is disabled; production source and generated checks are
unchanged. These diagnostic runs are not new clean acceptance scores.

Anonymous RX samples are classified against saved live mappings and native code
pages. This conservatively misses earlier retired code; small additional
unknown-IP fractions remain. Percentages below are self CPU samples unless
explicitly described as a caller chain. Page faults include ordinary memory
population and are not an exact Fastmem SIGSEGV count.

## All declining results and current hotspots

Original clean scores come from
[the preceding comparison](jit-v2-preemption-20261206/scores.json).

| Workload / mode | Score before → after | Change | Current capture |
| --- | ---: | ---: | --- |
| Background Blur / multi | 3886 → 2956 | −23.93% | `frame_slow` 13.82%; source sharing identity 3.68%; `Cache::validate` 2.00%; more switches/migrations. |
| Photo Filter / multi | 1109 → 894 | −19.39% | Futex wake 24.01%, socket wake 12.21%, scheduler finish 7.50%; only 10.49% classified generated code; five Arena-lock waiters. |
| Photo Library / multi | 1998 → 1831 | −8.36% | Futex wake 15.12%, Arena sync 6.18%, frame lookup 5.08%, `sysconf` 4.01%; 34.68% generated code. |
| Object Detection / single | 1672 → 1593 | −4.72% | Frame lookup 7.74%, Arena sync 6.69%, `sysconf` 3.97%; 42.26% generated code. |
| Asset Compression / multi | 6000 → 5793 | −3.45% | 82.89% generated code; hot native PCs include Context register spills/reloads, byte parsing, indexed addressing and block links. |
| HDR / multi | 5066 → 4969 | −1.91% | 65.88% generated code; indexed scalar FP loads, address checks, cold GPR reloads and scalar FP arithmetic. |
| File Compression / multi | 2023 → 2020 | −0.15% | 65.79% generated code; Context GPR reloads, byte accesses and address checks; no newly dominant compute hotspot established. |

The corresponding previous generated-code shares are respectively 54.67%,
12.50%, 35.29%, 50.77%, 85.32%, 62.32% and 63.04%. Sampling positions include
stage setup/warmup and different amounts of adaptive benchmark work; these shares
are not per-instruction throughput or a decomposition of each official score.

## New host wake path

`__wake_up_sync_key` has **zero sampled hits in all seven previous windows**, but
appears in every current window: Photo Filter 12.21%, File Compression 2.87%,
Background Blur 2.88%, Photo Library 2.59%, HDR 1.30%, Asset Compression 0.41%,
Object Detection 0.21%.

Photo Filter's caller chain is:

```text
workers → Epoch::park → Epoch::notify → __send
        → unix_stream_sendmsg → sock_def_readable → __wake_up_sync_key
```

The recent [notify hook](../../crates/trames-session/src/run_queue.rs) invokes
`wake_preemption`; ready/deadline hints call `control.notify_host`, which wakes
the embedding's HostWait transport. This is the directly related new source
path. Coalescing already exists inside HostEvents while armed, but an owner
that wakes and rearms rapidly still permits repeated socket sends. The profile
supports checking **when the owner really needs a new scheduling deadline**,
while preserving fairness and the two-instruction generated stop check.
A separate wake-hook ablation has not yet measured its exact score contribution.

| Six-second counter | Previous | Current |
| --- | ---: | ---: |
| Background Blur context switches | 12,802 | 45,442 |
| Background Blur CPU migrations | 58 | 1,264 |
| Photo Filter context switches | 213,846 | 206,444 |
| Photo Filter CPU migrations | 7,007 | 24,021 |
| Photo Library context switches | 97,422 | 112,263 |
| Photo Library CPU migrations | 2,315 | 5,272 |

Background Blur has **3.55× switches / 21.79× migrations**. Its task-clock is
similar (15.81 versus 15.76 CPU seconds), about 2.6 CPU equivalents over the
six-second window. The short post-sample snapshots in both versions catch all
six executors in `Epoch::take_with_engine`; this is an instantaneous queue wait,
not evidence that every sleeping executor holds the Arena mutex.

Photo Filter's total switch count actually falls slightly. Its new socket wake
cost and migration rise are observed; calling this a uniform increase in all
scheduler activity would be incorrect.

## Existing Arena serialization in Photo Filter

The current 0.115-second stack snapshot catches five executors at:

```text
Mutex::lock_contended → Vm::sync → native::run
```

The sixth is at:

```text
mmap → Alias::retire → FastmemMapping::drop
     → Arena::remove_resident → revoke_resident → sync
```

The previous snapshot **also catches five executors waiting in `Vm::sync`**;
its owner is destroying Fastmem storage and calling `madvise` through Slot drop.
This is an established shared bottleneck, not something newly introduced by the
preemption repair. Current software page-fault events total 1,092,259 in the
window, versus 1,301,374 previously; they did not increase in this capture.
An independent /proc observation also sees over 600,000 minor faults across
about seven current seconds. Those counts do not alone identify which guest
mapping or COW change required each retirement.

[`Vm::sync`](../../crates/trames-jit-v2/src/native/shared.rs) holds the Arena mutex
across [`Arena::sync`](../../crates/trames-jit-v2/src/native/fastmem.rs), including
metadata checks, retirement and write-publication refresh. The useful next
measurement is why bindings fail their mapping/storage proof, and how much
unchanged residency can survive these boundaries. The profile does not justify
removing real mapping/COW revocation.

## Code validation and generated compute

Background Blur's `frame_slow` caller chain enters through
`Cache::validate → instruction_page_identity`. The
[validator](../../crates/trames-jit-v2/src/native/code_cache.rs) walks all cached
source pages and observes their identities even when its stored proofs match.
The previous frame-lookup share is already 11.03%, versus 13.82% now. Preserving
valid source proofs across more frequent assignment returns is a concrete next
optimization to assess; unchanged instruction epochs should not imply a new
whole-pool walk on every short return.

Object Detection's previous/current frame shares are 0.51% / 7.74%, with 691 /
36,306 software page-fault events in their selected windows. These are only
392 / 478 samples, and initialization position may differ; this establishes a
current validation/mapping hotspot, not a proven explanation of the 4.72% score
change.

Saved native disassemblies for File Compression and Asset Compression show
frequent `ldr/str x16/x17,[x28,#0..48]` accesses to the cold guest GPR bank around
byte loads/stores and `ubfx/cbnz/bfxil` address lowering. HDR has similar indexed
scalar loads and address work, plus scalar FP arithmetic. These are general
register/address lowering costs. Their small score declines have not been
separated from run variance by repeated unprofiled cohorts.

## Profiler effects and retained evidence

`arch_counter_get_cntpct` appears prominently in some samples. Its captured
chain goes through **`perf_event_mmap_output → local_clock` during mapping
retirement**. It is sampler overhead from mmap event production, not proof that
the cooperative JIT has reintroduced CNTVCT deadline reads. Reported percentages
retain this overhead rather than silently renormalizing it away.

The [comparison JSON](jit-v2-score-regressions-20261206/comparison.json) and
[receipt](jit-v2-score-regressions-20261206/receipt.json) retain exact counters,
binary hashes, source identities, sample counts and raw-data hashes. Each stage
has compressed flat/caller reports, thread observations, native disassembly,
stat counters and selected wait stacks. Result claim URLs are redacted.

Raw perf.data and native-page snapshots remain outside Git at
`/Users/main/dev/trames/target/jit-v2-linux-geekbench/score-regression-profiles`.
The capture/analyze scripts are retained beside the receipt. No production code
changed, so existing Apple/Linux/Android build and correctness results are reused;
this report adds profiling evidence, not a new throughput acceptance claim.
