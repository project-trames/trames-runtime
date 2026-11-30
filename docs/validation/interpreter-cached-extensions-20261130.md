# Interpreter Phase 3: cached extension families — 2026-11-30

Baseline Runtime `201b9419`, including the isolated reservation-loan correction.
One static interpreter continues to use the original guest memory providers and
floating-point scope. No executable memory or new coordination thread is added.

## Implementation

Default-on environment `interpreter_cached_extensions` admits virtual system
reads, S/D scalar arithmetic/comparison/conversions, common libc AdvSIMD, CRC32
and CRC32C, noninterleaved LD1/ST1 (one to four vectors) and ordered scalar
loads/stores into the same 16-byte compact rows. The flag is part of the cold
code-page key. Disabled mode retains canonical decoding of these families.
iPad and Android wire the saved flag; unsupported hardware formats keep their
existing portable CPU implementation.

A shared immutable 64-entry function table per provider replaces the previously
repeated dispatch match in every tail. The table costs 512 bytes per provider,
requires no allocation and carries the same nine-argument preserve-none ABI.
This removes duplicated dispatch code without specializing guest register IDs.

Pure fallback operations preserve data loans and never query instruction
identity. Actual memory writers remain on the canonical write/invalidation path.
Memory barriers end unstable provider loans; ISB and IC IVAU end the current
code-page run once so externally patched code is fetched again. The exact drain
uses the same synchronization boundary. There is no per-pure-instruction code
identity scan. The active local exclusive reservation still blocks cold write
page admission, preserving the preceding monitor correction.

Ordered hits use AArch64 LDAR/STLR at the original naturally aligned pointer;
checked misses preserve original alignment errors and ordering. Both guest and
host alignment matter because CpuMemory exports need not have aligned host
buffers. Ordinary transfers gain no new fences. Contiguous structure transfers
perform one bounded same-page TLB lookup for 8–64 bytes; post-index writeback
occurs after the complete transfer. Ineligible providers reuse negative admission
rather than repeatedly exporting the same frozen page.

## Validation and limits

Apple/Linux each pass 74 interpreter unit cases, two register-state cases, the
public reservation-loan regression and two six-million-transition 256KiB-stack
cases. Four shared compute tests pass. JIT differential passes are Apple 154 /
Linux 159. Strict all-target Clippy, iOS/Android compile checks, iPad FFI, flag
roundtrip and execution-boundary checks pass.

The new comparisons cover GPR/vector register 31, SP, all modified-immediate and
narrowing forms, scalar NaNs/subnormals/FPCR rounding/FZ/DN/FPSR, ordered signed
widths, cold/warm exact credits 1–16 and long credit 2048, data crossing/fault delayed
writeback and code stores replacing a warmed instruction. An external concurrent
code patch followed by ISB observes the new instruction. Test-only completion
counters establish actual ordered/structure hit execution and are absent from
production. Memory implementation is unchanged; earlier live-EOF/COW/provider
coverage is reused.

Complete-body audits on both hosts cover 32 fixed memory tails and 67 arithmetic,
control, helper and new extension tails across the two instantiated providers.
All seven new fast families per provider have no stack accesses or ordinary
calls. Existing extended compare/LUT tags 26/27 retain their documented framed
helpers. The audited bodies total 33,076B Apple / 32,948B Linux across both
providers, roughly 16.5KiB per provider; cold checked/decoder code is separate.

Counter and FPSR reads intentionally use a checked CPU-only tail: Darwin's
existing portable counter domain and accumulated host status must be preserved.
A timer read is not claimed to take two cycles. CRC uses its existing hardware
feature/fallback helper from the checked tail. Fixed-scale conversions, other
floating formats and interleaved structure transfers keep canonical routines.
Pure canonical fallback still publishes its existing checked-operation boundary,
although its data loans survive and it no longer scans code identity. These are
explicit departures from blanket all-instruction frameless claims.

The paired snapshot workspaces reused a target directory whose compute-library
artifact had been overwritten by the other snapshot. Cleaning that package and
its dependents rebuilt the matching API; the final checks and candidate build
use that result. Future paired builds must invalidate changed packages when
switching snapshots rather than trust an already-present artifact. An initial
application snapshot had an empty archived runtime directory instead of a valid
symlink; it failed before producing an executable. Setup notes retain these observations; failed logs overwritten by successful
focused retries are not represented as original raw failure logs.

## Measurements

Four alternating processes per variant follow 250ms cell warmup and five samples.
Native processes bracket each cohort. Linux uses virtual CPU 2; physical core,
frequency and unrelated host activity remain uncontrolled. Builders/tests were
stopped on both hosts; Linux micro, Linux application and Apple micro cohorts
ran sequentially on the same physical Mac. Both production variants include the
reservation admission correction. No historical speedups are multiplied.

| Workload / mode | Linux speedup | Apple speedup |
|---|---:|---:|
| integer-33 / serial | 0.937x | 0.922x |
| memory-hot / serial | 1.141x | 1.052x |
| memory-two-blocks / serial | 1.073x | 1.024x |
| memory-stream-512k / serial | 1.057x | 0.963x |
| integer-33 / private | 0.952x | 0.884x |
| memory-hot / private | 1.098x | 1.017x |
| memory-two-blocks / private | 1.094x | 1.076x |
| memory-stream-512k / private | 1.141x | 1.007x |
| integer-33 / guarded | 0.949x | 0.889x |
| memory-hot / guarded | 1.005x | 1.014x |
| memory-two-blocks / guarded | 0.977x | 0.963x |
| memory-stream-512k / guarded | 1.029x | 0.967x |
| integer-33 / readonly | 0.949x | 0.901x |
| memory-hot / readonly | 1.018x | 1.010x |
| memory-two-blocks / readonly | 1.046x | 0.993x |
| memory-stream-512k / readonly | 1.021x | 0.982x |

The integer-only cells regress by about 5–7% on Linux and 8–12% on Apple.
The new dispatcher loads its table pointer from State then indirectly branches
through the selected function, replacing a duplicated local dispatch plus direct
tail branches. Its dependent table load/changed branch targets are a plausible
added steady-state cost; this cohort does not isolate their causal contribution.
Reduced instruction-cache footprint helps some memory cells, but is not a
blanket throughput improvement. Keep the new families enabled and investigate
the dispatch cost with Phase 4 rather than silently disable them.

| Gzip input | Native ms | Baseline ms | Candidate ms | Speedup | Candidate/native |
|---:|---:|---:|---:|---:|---:|
| 919304 | 35.956 | 396.021 | 384.748 | 1.029x | 10.701x |
| 3677216 | 135.508 | 1573.249 | 1518.850 | 1.036x | 11.209x |

All gzip outputs, lengths and SHA-256 match. Each variant retains twelve
post-startup timing samples per input. These are Linux-hosted interpreter product
runs, not physical phone/iPad acceptance. The 5–8x-native memory target still
fails: private hot/two-block/stream ratios are 23.582x / 43.152x / 22.947x on Linux and 11.039x / 42.485x / 26.312x on Apple.

Exact benchmark .text shrinks 32,832B Apple / 31,296B Linux against the
matched corrected Phase 2 baseline. Apple cumulative growth versus `cc7a3203`
is 57,640B, below 64KiB. Linux cumulative growth is 53,680B, checked with a
fresh default-feature pre-plan ELF: earlier Phase 1/2 receipt sizes included native JIT code,
so their absolute sizes must not be mixed with this default-feature build.

Full CoreMark/Python/GCC/Vim acceptance remains outstanding for Phase 4.
Raw samples, binary/source identities, scripts, final assembly audits and check
logs are retained in the [receipt manifest](receipts/interpreter-cached-extensions-20261130/manifest.json).
