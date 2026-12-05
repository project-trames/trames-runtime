# JIT v2 physical Android speed

2026-12-05 (Asia/Hong_Kong). moto X40 / SM8550, 4 KiB pages, SELinux Enforcing.
Runtime code is `e83f6adf`; `cafb6851` adds device validation records only.
The owner requested speed measurement after the passing functional checkpoint.
**Gzip remains above its ≤1.35× native target on this phone.**

## Application gzip

Same BusyBox, musl loader, input bytes, gzip options and static process timer as
the Linux host-cost fixture. The fixture SHA is
`e3e403c21642bfa76d9ab746e6e729f3b9c80c332168ea12367f37b83d69db91`.
Native runs the retained BusyBox with its retained musl loader explicitly;
the App runs those binaries through the real guest Session/PTY path.

Both paths run on **CPU 4**, whose reported maximum is **2,803,200 kHz**.
Shell's allowed CPU mask is `3f`; the prime CPU 7 is outside that mask, so it
was not used for an unequal comparison. Native uses `taskset 10` (hex mask).
The validation-only JNI helper pins the calling instrumentation thread before
Session construction; its spawned execution thread inherits that affinity.
The custom fixture profile has **one guest CPU** and **1,025 MiB** RAM.

Order: eight native samples per input, eight App JIT samples per input, then
eight native samples per input. Discard the first sample of each cohort; report
median of the remaining seven JIT samples and combined fourteen native samples.
Build, image import, PTY setup and SHA/stat verification occur outside the timed
process invocation. The timer covers **fork/exec plus gzip completion**, so
these are warm process-level results, not isolated gzip-loop cycle counts.

| Input bytes | Native median | App JIT median | JIT / native |
| ---: | ---: | ---: | ---: |
| 919,304 | 67.014 ms | 168.305 ms | 2.511× |
| 3,677,216 | 263.584 ms | 571.063 ms | 2.167× |

For the larger input, native before/after medians are **264.360 / 263.532 ms**;
for the smaller input they are **66.782 / 67.538 ms**. The bracketing baselines
show little drift in this run. Every timer reports wait status zero. Native
before, App JIT and native after produce identical compressed bytes:

- 919,304-byte input: output 517,581 bytes,
  `cd0171216d1797c63d08de4b2890b9a8a26ed8f57175c8ecf31d74cab22dfca1`.
- 3,677,216-byte input: output 2,070,447 bytes,
  `c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004`.

Instrumentation confirms ordinary **App UID 10228**, **debuggable=false**, CPU 4,
zero guest command exit code and `RESULT_OK`. The native reference uses shell
UID; Android scheduling/UID policies therefore remain a practical limitation
of this comparison even with the same core. No thermal/governor override or
root access was used, and no interpreter timing comparison was taken.

## Same-instruction microbenchmarks

The existing M2/M3 example code was copied into an isolated Android benchmark
crate. Only the host cfg was broadened from Linux to Linux/Android; JIT source
and optimization policy were unchanged. Release/ThinLTO, NDK clang, matching
AArch64 hardware. Native and JIT execute the same guest instruction words,
with the final native RET replaced by guest SVC for JIT execution.

M2: **32 fresh sequential processes per case**, CPU 4, two million iterations,
seven samples per process, first excluded, alternate native/JIT order. Cases
rotate across processes. Ratios below are the ratio of medians of summed warm
native and JIT times. Cold first-iteration times are retained in the raw data;
they include the loop execution itself and are not pure compiler latency.

| Case | JIT / native |
| --- | ---: |
| Resident scalar arithmetic | 1.022× |
| Same-base load/increment/store | 1.006× |
| Cold guest GPR arithmetic (x12–x17) | 3.640× |
| Pointer chase | 1.329× |

M3 shared-memory: **32 fresh processes per case**, four workers pinned to
**CPUs 0–3**, same per-process warmup/order rule. Sum worker times, then compare
medians across processes:

| New shared-memory case | JIT / native |
| --- | ---: |
| `guarded`: disjoint 64-byte cells on a shared page | 0.981× |
| `readonly`: load/accumulate shared read-only page | 1.107× |

These are the newer memory-loop tests; the old 14.8× cold-register benchmark
has not been reproduced. CPUs 0–3 differ from CPU 4; only ratios within each
benchmark are compared. All benchmark outputs match native. Processes ran
sequentially; microbenchmarks did not contend with the App gzip measurements.

## Interpretation and next work

Ordinary resident-register arithmetic and same-base loads/stores are near native
in these small loops. Cold guest GPRs have a large measured cost, consistent with
the current ABI's spills. That is a useful lead for investigating real gzip hot
blocks; this run does **not** prove that spills explain all gzip overhead. The
2.167× process-level gzip result remains the application performance finding.
A fresh on-device hot-path profile is needed before choosing the next change.
No microbenchmark specialization or JIT hot-path change was made in this batch.

These measurements do not transfer the prior Linux 1.694× gzip result to this
phone. Full M2/M3 performance acceptance and the physical 16 KiB/device/product
migration gates remain outstanding.

## Evidence and reproduction

Raw sample JSON/JSONL, App transcript, build logs, source/archive receipts and
runners are retained in [the artifact directory](jit-v2-android-speed-20261205/receipt.json).
The exact modified App and microbenchmark source snapshot is in
`performance-harness.tar.gz`; gzip/Alpine binary assets are excluded and restored
from the pinned fixtures. Scripts contain the original workspace/device paths;
adjust those paths for another workstation. The tests use the independent
`org.trames.android.jitv2validation` package and retain its test environments.
The production Android checkout and package are unchanged.

For the App cohort, build/install the archived performance composition and use:

```sh
adb shell am instrument -w -r -e suite jitv2perf \
  org.trames.android.jitv2validation.test/org.trames.android.CpuAcceptance
```

The archived runners record native-before/App/native-after and 32-process micro
cohorts. Preserve sequential execution and the recorded affinity when comparing.
