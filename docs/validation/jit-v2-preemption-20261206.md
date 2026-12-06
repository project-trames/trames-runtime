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

The ordinary unprofiled release will run the same complete Geekbench 6.7.1 Preview
fixture and six-CPU / 4 GiB guest profile. The preceding official result is
[1344 / 2591](https://browser.geekbench.com/v6/cpu/19564141), wall 601.064 s;
the unchanged informative same-VM native reference is 3963 / 14324 on Ubuntu
with a different reported memory profile. No speed claim is inferred from the
functional regressions. Full-run results will be retained here after completion.
