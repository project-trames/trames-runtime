# JIT v2: demand-driven preemption and cross-page read paths

2026-12-06, Asia/Hong_Kong. Base Runtime `48747574`, product `846cf6cb`.

## Changes

The Session fairness check previously ran only after the backend returned. A
cooperative JIT could spin forever with queued runnable lock owners or an expired
sleep deadline. Assignment interrupts now bind to the existing run queue and host
wait. Eligible queued demand requests the oldest needed busy slot after the
existing 250 µs quantum; idle slots and already requested returns cover demand
first. A due resource deadline returns one slot when all are occupied. There is
no new timer thread, periodic no-demand interruption, guest scan, instruction
counter or CNTVCT read. Guest work and resource service stay on original workers.
A zero-count physical Yield requeues for a fresh interrupt token.

Exclusive-window side exits remember whether their target is backward. Taken
backward cold exits use the ordinary stop safepoint; cold emission drains the
additional Yield stubs it creates. Fetch extends a tail LR through at most its
sixteen following instructions, bounded by eighty words total.

Integer LDP stages both results in scratch before committing guest registers and
no longer checks page splitting. Vector pair/structure reads branch only when
the actual range crosses 4 KiB: a cold end-byte probe repairs the missing second
page and the original native instruction completes the transfer. Both probe and
actual transfer have recovery rows; only affected Q registers are saved on this
cold path, so concurrent revoke after the probe also preserves precise state and
host stack. Page-contained transfers retain their direct path. Cross-page stores
retain the original checked partial-write boundary.

Non-writeback pairs and structures reuse the same checked base proof as scalar
transfers. Writeback or a loaded integer destination overwriting its base drops
the proof. The stop check remains exactly LDR/CBNZ in cooperative code.

## Validation

Linux AArch64, six vCPUs / 8 GiB, 4 KiB pages: **54 native unit + 52 differential
+ 5 Session preemption tests pass**; one existing large teardown test remains
ignored. Apple: **44 differential + 2 queue preemption tests pass**. Tests execute
real Session/JIT cloned threads on one, two and six slots: excess pure spinners
complete, uncontended compute has zero scheduler yields, and a nanosleep deadline
wakes a thread while the only execution slot is occupied by a pure spinner.

Additional regressions cover LR at every tail index 50..63, interruption of a
backward exclusive side exit before its LR, resident repeated integer/vector
pair and structure page crossings with zero fallback, deliberately faulting the
cold actual vector transfer after its probe, original register/FP state,
consecutive SP pairs and a loaded base alias. Shared SMC, LL/SC and mapping stress
remain included in the native suite.

Scoped JIT/Session Clippy passes with `-D warnings` on Apple and Linux. Android
AArch64 native/profile JIT + Session check also passes (NDK 28.2, API 29).
Source hashes and retained transcripts are recorded in the
[receipt](jit-v2-preemption-20261206/receipt.json). Memory implementation is unchanged; the existing
394 Linux / 384 Apple memory passes are reused. Unrelated CPU, network and graphics
acceptance is not repeated.

## Benchmark

Runtime **3f283363** / product pin **65399ceb**, ordinary release SHA256
`80d742e2f467a84183ec9907eb5a47b77c1383fa664db0ea19455d6a2666f8f6`,
completes the same unmodified Geekbench 6.7.1 Preview fixture and six-CPU / 4 GiB
guest profile. All **32 workloads** complete, upload succeeds, the guest prints
`LINUX_GEEKBENCH_DONE:0` and the harness reports `completed: true`. Profiling,
syscall tracing, concurrent builds, perf recording and debugger attachment are
disabled. Result claim credentials are removed from retained evidence.

The [official result](https://browser.geekbench.com/v6/cpu/19564370), visibly
verified through the in-app browser, is **1474 single-core / 2747 multi-core**.
The preceding result is [1344 / 2591](https://browser.geekbench.com/v6/cpu/19564141).
The full native/before/after workload scores are retained in `scores.json`.

| Run | Single-core | Multi-core | Wall | Aggregate user / system |
| --- | ---: | ---: | ---: | ---: |
| Previous scalability repair | 1344 | 2591 | 10m01.064s | 694.892 / 121.962s |
| This preemption/read repair | 1474 | 2747 | 9m45.852s | 658.747 / 132.548s |
| Unchanged same-VM native reference | 3963 | 14324 | 3m53.956s | 145.295 / 10.895s |

Total scores rise **9.7% / 6.0%** and wall time falls **2.5%**. Aggregate user
time falls 5.2%, but system time rises 8.7%; a general reduction in kernel time
is not established. This is one full run per revision, not repeated-median data.
Workloads adapt their amount of work, so stage time is not a score substitute.

| Workload | Single-core before → after | Multi-core before → after |
| --- | ---: | ---: |
| Object Remover | 890 → 1504 | 2285 → 2789 |
| Ray Tracer | 1925 → 2079 | 4357 → 8445 |
| PDF Renderer | 1044 → 1191 | 607 → 641 |
| Text Processing | 885 → 967 | 581 → 671 |
| Clang | 1096 → 1217 | 3586 → 3640 |
| Photo Filter | 1119 → 1247 | 1109 → 894 |

Object Remover single-core improves **69.0%** and Ray Tracer multi-core **93.8%**.
PDF and Text still scale negatively despite improved scores; Photo Filter
multi-core regresses **19.4%**. The observed multi-core PDF stage is 71.211 s,
versus the previous 73.370 s, so its main remaining cost is not explained away
by the now-covered scheduler starvation case. No profile was recorded during
this clean run to assign the remaining time to a new cause.

The unchanged native reference uses Ubuntu and a different reported memory
profile; it is informative, not a strict same-environment acceptance gate.
The new totals are **37.2% / 19.2%** of that reference. **Near-native throughput
and the remaining multicore performance gate remain unmet.** Android device
performance and native execution on 16 KiB host pages remain separate gates.
