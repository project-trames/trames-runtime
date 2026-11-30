# Memory acceleration Phase 5 — 2026-11-30

Continues Runtime `95183a027d58624cf24feaef2a3569f76d0f597b`. This phase completes
the planned source split and final cumulative measurements. It adds no algorithm,
configuration lookup, lock, counter, allocation or ordering requirement.
The owner ends this batch here; VFS has not started and belongs to the next round.

## Source structure

| File under `crates/trames-memory/src/` | Final lines | Responsibility |
| --- | ---: | --- |
| `parallel.rs` | 697, formerly 3548 | Types, registry, public lifecycle and epoch API |
| `parallel/access.rs` | 1012 | Frame translation, scalar/native/direct/exclusive access, CpuMemory |
| `parallel/commit.rs` | 870 | Frame preparation, parallel-view admission and commit/publication |
| `parallel/hardware.rs` | 579 | Existing hardware helpers and hardware View exports |
| `parallel/tests.rs` | 553 | Former inline `parallel::tests`, same test namespace |

Inherent helper visibility is adjusted for the module boundary; external API and
trait implementations are unchanged. Comparing the old parent/hardware files
against all five final files matches **161 function bodies**, using balanced
Rust-body SHA256 after whitespace and cosmetic trailing-comma normalization.
This is a movement check, not a semantic proof of arbitrary source edits;
compilation and regression suites cover signatures, visibility and cfg paths.
The extraction script, checker and proof are archived alongside the receipts.

## Incremental Phase 4 → 5

Four alternating frozen-binary cohorts per case and host, with no concurrent
builders, Linux then Apple. Each arm is a new process with default configuration.
Ratios use the median throughput of each arm. No selective sample removal.

| Case | Apple | Linux |
| --- | ---: | ---: |
| B2 Guarded time reduction | 2.12% | 0.12% |
| B2 Exclusive time reduction | 0.72% | -0.31% |
| B2 ReadOnly time reduction | 0.16% | -0.14% |
| B3 1-worker throughput ratio | 1.007x | 1.000x |
| B3 4-worker throughput ratio | 0.983x | 1.023x |
| B4 2-worker throughput ratio | 0.999x | 1.014x |
| B4 4-worker throughput ratio | 1.005x | 1.039x |

Source placement produces small measured positive/negative changes; no broad
speedup is attributed to this refactor. Apple B3 four-worker is 1.7% lower.
B5 site-miss lookup moves 1.545→2.033ns Apple and 1.791→2.033ns Linux
(+0.488/+0.242ns); signal roundtrip moves 1698.9→1711.1ns and 558.0→577.1ns.
Those regressions are retained, without claiming their cause is established.

## Final fresh Phase 0 → 5 comparison

A separate four-cohort interleaved run compares the original frozen Phase-0
binary (`4a2e572d`) with final Phase 5. Do not multiply earlier incremental
ratios or reuse the earlier Phase-3 passing sample as a final acceptance result.
Apple uses 16KiB host pages; Linux uses 4KiB pages in the Lima AArch64 VM on the
same physical Mac. These are component benchmarks, not application or bare-metal
Linux performance claims.

| Original gate | Apple final | Linux final | Result |
| --- | --- | --- | --- |
| B1 ≥99% bounded private anonymous exports | 4096/4096, 100% | 4096/4096, 100% | Pass for tested resident private workload |
| B1 contiguous 8MiB raw copy | 2048→8 callbacks; all bytes qualified | 8→8 callbacks; all bytes qualified | Apple gap closed |
| B2 Guarded time -30–45% | -37.39% | -36.67% | Pass |
| B2 Exclusive time -30–45% | -40.00% | -38.60% | Pass |
| B2 ReadOnly time -30–45% | -15.61% | -14.50% | **Miss** |
| B3 1 worker 2.5–5x | 51.415→108.764 Mread/s, 2.115x | 23.641→28.457, 1.204x | **Miss** |
| B3 4 workers 2.5–5x | 65.913→156.371 Mread/s, 2.372x | 40.590→68.450, 1.686x | **Miss** |
| B4 2 workers 3–6x | 29.744→55.590 Mops/s, 1.869x | 22.272→47.299, 2.124x | **Miss** |
| B4 4 workers 3–6x | 41.380→56.090 Mops/s, 1.356x | 31.157→54.918, 1.763x | **Miss** |
| B5 common lookup <50ns | 0.702–1.789ns | 0.698–2.426ns | Lookup-only pass, scope below |
| B5 complete recoverable signal roundtrip <50ns | 2323.6→1746.1ns | 1085.5→572.7ns | **Miss** if applied to complete recovery |

Apple protected `NativePage` exports remain 0/4096: the new bounded software
capability is deliberately distinct from hardware protection. Existing
interpreter software exports were already 100% in Phase 0; that is not a new
gain. NativeOperand remapping/exclusives and variable MOPS retain hardware
requirements. The B1 large lazy-mapping result does not cover all small mappings.

B5 dynamic-site misses fall from 327698/392780ns to 1.789/1.709ns;
window misses from 8937/10807ns to 0.885/2.426ns. This eliminates the tested
registry scans, not kernel signal-delivery cost. Arbitrary active windows larger
than 1MiB still use a linear high-water fallback; historical probe bounds and
filters may grow/saturate. No universal O(1) claim is made for every window.

## Unfinished requirements, regressions and costs

- B2 ReadOnly and all final B3/B4 gates above remain unmet. The 2048-row table
  replaces the proposed 1024 because controlled 1024 runs still thrash on B3;
  it does not achieve the original complete target on either host.
- Optional 16KiB hardware-protected lazy groups are not implemented. Small
  eager mappings (≤64KiB) can remain fragmented and decline contiguous spans.
- Hardware-mode recycled TLB rows are cleared. Only compatible software epochs
  retain hot rows. Cold shard mutation still synchronizes real first touch.
- Optional unowned zero-RMW scalar accesses are not implemented. The actual
  native-slice/guard interleaving and compiler-boundary limitation are explained
  in [region-memory](../architecture/region-memory.md), not inferred from an
  `unsafe` label. Ordinary array calls still acquire/release original 64B region
  ownership. Single-bit LSE acquisition predates Phase 0 and is not a new gain.
- Bounded raw batches use exact write masks; cached whole-page JIT shared-page
  capabilities still decline when any region on the page has a monitor.
- Earlier regressions remain evidence: mapped-window Apple B3 same-binary
  0.904x at Phase 1; Phase-2 additional B3 loss ~1–4%; Phase-3 Apple B4 ~3%
  lower; Phase-4 Apple B3 four-worker 4.8% lower. Phase-4 initial Linux B4
  -26%/-34% was investigated and corrected by metadata placement; its original
  logs, source fingerprints and intermediate ELF hashes remain in that receipt.
  These are different controls, not additive losses or final cumulative ratios.
- Default software TLB costs 48KiB per View; up to 64 retired boxes retain
  3MiB per Snapshot, with two cold object-lock operations per recycled View.
  Store/cache use 64 reader shards. Frame stays 176B. Phase 4 adds 8B historical
  region state per created MutablePage and 8B Snapshot storage including padding;
  native production page header is 160B. First actual monitor adds one cold
  relaxed OR per reached region; ordinary writes add no new counter/barrier.
- Physical reclaim examples pass, including retained 64 host granules and full
  guest release. Retained pools/caches keep host process bytes above startup;
  these figures are not a clean-install or application-idle baseline.

## Configuration and rollback

The six host options and CPU flags are documented in
[environment configuration](../architecture/environment-configuration.md).
Memory boolean options default on; `0`, `false`, `off` disable. They are cached
on first use, so start a new host process for a reliable control. They are not
per-VM `[flags]` entries. No new option is needed for the source-only split.

| Control | Scope of fallback |
| --- | --- |
| `TRAMES_MEMORY_ANONYMOUS_WINDOWS=0` | Old mapped-slot eligibility; independent of software direct exports |
| `TRAMES_MEMORY_DIRECT_EXPORTS=0` | Protected-only JIT direct-page/span admission; interpreter has its own existing flag |
| `TRAMES_MEMORY_VIEW_TLB_SLOTS=256` | Old capacity only; keeps new hash, reader shards and other changes |
| `TRAMES_MEMORY_TLB_REUSE=0` | No retired-box/hot-row pool |
| `TRAMES_MEMORY_IDEMPOTENT_EXPORTS=0` | Eager repeated private-export publication |
| `TRAMES_MEMORY_LAZY_VERSIONS=0` | Eager ConcurrentPage version publication |

Disabling both publication options restores both eager mechanisms. A backing,
code, hardware or observed-region consumer always preserves its required version
even with the optimizations on. None of these switches restores all historical
code/layout. Phase-2 signal indexing and Phase-4 layout have no runtime toggle;
use a reviewed revert if reverting those implementations.

For a source rollback, revert the Phase-5 commit on `main` and move all product
pins to the resulting tested Runtime commit. For a complete memory-round source
rollback, revert phases in reverse dependency order (5→4→3→2→1→0), resolving
documentation changes as needed, preserving paired direct-page consumers. Never
reset/rewrite published history or leave products pinned to different Runtime
revisions. The consolidated product index records phase commits and pin receipts.
This document describes recovery; no rollback was performed.

## Validation and reproducibility

Final full release suites cover `trames-memory`, `trames-interpreter`,
`trames-jit`, `trames-accel` with
`--features trames-memory/bench-internals,trames-jit/native-aarch64` on both hosts:

- Memory 326 Apple / 330 Linux unit passes, 3 manual ignores each, 6 integration
  passes each; interpreter 83 plus 5 integrations each; accel 41 each.
- Apple JIT 154 differential passes; Linux explicit native backend 136 unit
  passes (4 manual ignores) and 159 differential passes with `TRAMES_JIT_STATS=1`.
- Strict Clippy for all four libraries; default-feature memory Clippy; root FFI,
  Mac, Linux, Android and explicit iOS device/simulator target checks pass.
- Existing private/readonly/shared fixed-work examples repeat three times;
  reclaim repeats its three populate/release cycles. All assertions pass.
- Phase-4 default/native TSan 86/96 passes and Phase-3 real worker 79 passes per
  host are reused: the relevant function bodies and protocols are unchanged.
  No new graphics/network test repetition is attributed to this source split.

Manual benchmarks remain opt-in `bench-internals`; no production benchmark
counters are added. Build examples after other cargo commands to avoid feature
variant overwrite. Each host's five final binaries are frozen before timing;
the archive manifest records their sizes/SHA256 and the original comparison
binaries. `comparison.json` is incremental; `origin-comparison.json` is cumulative.
Every raw sample, parser, function check and test/build receipt is compressed in
[the phase directory](memory-phase5-20261130/manifest.json). Executable files
remain local under `target/local-ci/io/memory-{p0,p4,p5}-20261130`; the committed
manifest identifies their exact bytes without checking binaries into source.
