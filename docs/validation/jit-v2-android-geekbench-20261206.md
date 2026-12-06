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

The ordinary six-core run will be retried after publishing the validated code.
Results, VMA samples, exact source/APK hashes and complete redacted transcripts
will be recorded here. No successful full phone score is claimed yet.

[Source hashes and evidence](jit-v2-android-geekbench-20261206/receipt.json).
