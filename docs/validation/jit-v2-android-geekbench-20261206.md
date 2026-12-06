# JIT v2 Android: BTI publication VMAs and physical Geekbench

2026-12-06, Asia/Hong_Kong. Physical moto X40 / SM8550, Android reports release
16, 4096-byte host pages, enforcing SELinux. This uses the independent
non-debuggable `org.trames.android.jitv2validation` composition, App UID 10230,
with current Runtime and the retained Android template `b697080c`. The actual
Android product checkout/package/data are unchanged.

## Device regressions and first full attempt

Before the new code change, **57 native + 52 differential** tests pass on the
phone. The explicit 512 MiB contiguous retirement regression passes in **1.01 s**,
including its assertion that one mmap retires the entire range. The App-UID
probe passes: 5 native guest instructions, an actual Fastmem projection, x18
preserved and no checked fallback. Linux-only results are not substituted for
these actual device executions.

The unchanged Debian/Geekbench 6.7.1 Preview fixture SHA is
`11fbb669976a5c86d88b67647fa66831996b5ee316a95ae2a1b33fc57545ea07`.
All four original Geekbench files are verified inside the guest. The ordinary
App run uses **6 guest CPUs / 4096 MiB**, with statistics, profile-fallbacks,
sampling, tracing, debugger attachments and concurrent builds disabled.

An initial resource setup sampled 7 available CPUs before Activity launch, then
profile resolution observed only 6. It failed before any scored workload. The
isolated harness now selects the supported six-core profile and saves/restores
the exact original env.toml bytes, preserving automatic resource configuration.
This setup correction changes no Runtime CPU/permission policy.

The first full six-core attempt began 25 stages, finishing single-core and
reaching multi-core Object Detection. It then failed with **JIT code publication:
Out of memory (os error 12)**, with VMA samples reaching **60483**. No complete
score or result URL was obtained. The helper stopped the guest and restored the
original manifest. This is a real failed run, not a passing performance result.

## Reproduced BTI code-cache VMA growth

A small native C program on this same phone publishes 6144 pages in 32 chunks.
Without BTI, the old PROT_NONE → per-page RW/write → RX pattern adds 96 VMAs.
With PROT_BTI, the same pattern adds **6176 VMAs**. Seeding one shared anonymous
ancestry while the entire unpublished chunk is RW reduces both cases to **64
VMAs**. The exact sources and outputs are archived alongside the receipt.

The new actual CodeCache regression first runs on the old implementation and
fails: **192 RX VMAs in one code chunk**, expected one, with PROT_BTI=16. After
the fix it passes for native and 16 KiB publication geometry. This tests the
real allocator and page permissions, not merely the independent reproduction.

Chunk allocation now starts RW, touches only its first byte while private and
unpublished, then publishes code ranges once as RX|BTI. The shared anonymous
mapping ancestry allows adjacent BTI RX publications to merge. Link slots and
the unpublished tail stay RW. Published code never becomes writable again and
no mapping is RWX. Only one demand-zero byte is touched per new chunk; the whole
pool is not eagerly committed. Generated instructions and guest memory accesses
are unchanged. BTI remains enabled.

After the fix: **58 Android native + 52 differential** tests pass, and
**58 Linux native + 52 differential** tests pass. Linux scoped JIT Clippy with
`-D warnings` and Apple all-targets check pass. Android JIT scoped Clippy
(`--no-deps`, all targets, `-D warnings`) also passes; its dependency-inclusive
invocation hits the existing trames-shared missing_const_for_thread_local lint.
The rebuilt non-debuggable App probe also passes. Memory/Session implementations
are unchanged; their already passing results are reused. The normally ignored
large teardown test is separately recorded above.

## Complete run after the fix

The first run of Runtime `4c681517` completed all 32 computation stages without
ENOMEM, with sampled VMA maximum **13646**, but upload failed: libcurl error 6,
`browser.geekbench.com` could not resolve. It exited 255 and produced no official
score. The imported image retained its custom Cloudflare resolver configuration
(1.1.1.1/1.0.0.1), which was inaccessible from this guest on the current network.
The application correctly preserved this custom configuration. The original
resolver bytes remain in `/etc/resolv.conf.before-android-bench`.

For this isolated test environment, the harness now explicitly sets the Runtime
host DNS endpoint **169.254.0.53**, verifies guest A/AAAA resolution before timing,
and checks host HTTPS connectivity. The HTTPS preflight returns **200**. Both
DNS and guest HTTP routing were checked separately. Runtime networking code and
system-wide Android network settings are unchanged. The official Preview rejects
`--save` as Pro-only; no result file was retained, so a full rerun was necessary.

The final ordinary run **passes all 32 stages**, reports
**`ANDROID_GEEKBENCH_DONE:0`**, guest exit codes **[0,0]** and Android
**RESULT_OK / INSTRUMENTATION_CODE -1**, restores the original manifest and
uploads successfully. The complete official score table was read back from
[Geekbench Browser](https://browser.geekbench.com/v6/cpu/19565110).

- **Single-core 638 / multi-core 984**.
- Wall time **972.576 s (16 min 12.576 s)**, including final upload.
- Guest-reported user/system **2493.449 / 0 s** use emulated getrusage accounting;
  the zero is not a claim of zero host kernel CPU cost.
- One-minute VMA samples peak at **18898**, versus **60483** sampled before the
  BTI fix. These are sampled high values, not exact continuous peaks.
- Non-debuggable App UID **10230**, six guest CPUs and 4096 MiB throughout.
- No profiler, tracing, debugger, concurrent build, forced CPU affinity,
  thermal/governor override or root operation is used in the timed run.

Tested Runtime is `4c6815170a2215a920bbb2af70bbaa77e6875506`, paired product
`e3c3682ba8702abdea14871b50dc451ac5045fbe`. Production source hashes remain unchanged
through the run. The final primary APK has the same native bytes as the APK
that passed the post-fix App probe; the instrumentation-only rebuild adds DNS
and HTTPS preflight. Exact hashes are in the receipt.

| Workload | Single-core | Multi-core |
| --- | ---: | ---: |
| File Compression | 573 | 650 |
| Navigation | 629 | 914 |
| HTML5 Browser | 582 | 1453 |
| PDF Renderer | 460 | 445 |
| Photo Library | 720 | 1242 |
| Clang | 412 | 743 |
| Text Processing | 454 | 386 |
| Asset Compression | 766 | 1694 |
| Object Detection | 754 | 984 |
| Background Blur | 658 | 988 |
| Horizon Detection | 1086 | 2242 |
| Object Remover | 753 | 1534 |
| HDR | 806 | 1733 |
| Photo Filter | 598 | 300 |
| Ray Tracer | 906 | 2472 |
| Structure from Motion | 614 | 1390 |

Multicore scaling remains weak: the aggregate score ratio is **1.54×** with six
guest CPUs. PDF Renderer is **460 → 445**, Text Processing **454 → 386**, and
Photo Filter **598 → 300** (single → multi). Completing the workload closes the
observed code-publication failure; it does not establish the native-parity
performance target. No same-phone, same-core native Linux reference or new
post-fix hotspot profile was taken in this batch, so no slowdown ratio or causal
attribution is inferred from the Mac/Linux reference.

The before/after thermal service status is 0/0; battery temperature is
40.0/44.0 °C. These snapshots are retained rather than treated as continuous
frequency telemetry. This phone validates physical **4 KiB** operation; the
16 KiB publication test above is geometry coverage on this 4 KiB kernel.

## Evidence and reproduction

Use the pinned Debian fixture and the isolated Android composition. Build the
current Runtime with the retained SDK/NDK/JDK setup, install the validation and
androidTest APKs, then run `JitV2Geekbench` with six guest CPUs and 4096 MiB. The
[final harness](jit-v2-android-geekbench-20261206/validation-harness-network.tar.gz)
performs host HTTPS and guest host-resolver preflight before timing. The earlier
harness and failed transcripts are also retained for the failure sequence.
Proprietary Geekbench executables and binary guest images remain outside Git.

The temporary loopback fixture HTTP server, USB reverse and batch-owned shell
native binaries are removed. The independent test package and its guest image
remain for inspection, with the guest stopped and original resource manifest
restored byte-for-byte. The production Android checkout/package/data are
unchanged. This source change is limited to JIT native code-cache allocation;
unrelated CPU/network/graphics acceptance is not repeated.

[All scores](jit-v2-android-geekbench-20261206/scores.json) and
[source hashes, APK hashes, validation and redacted evidence](jit-v2-android-geekbench-20261206/receipt.json).
