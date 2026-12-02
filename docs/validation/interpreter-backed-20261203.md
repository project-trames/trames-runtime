# Interpreter file-backed read metadata — 2026-12-03

Incremental baseline: published Runtime `499164ef`. [Ownership and invalidation contract](../architecture/interpreter-startup-cache.md).

## Behavior

A separate 512-entry bank caches previously reached file-page metadata, without granting raw guest byte pointers. Every hit uses the original relaxed residency admission and the same private/raw/region read guard as canonical View access. Reclaimed residency returns to canonical charging and its precise quota fault; source loading and EOF checks still happen before admission. Mapping permissions and Frame lifetimes are covered by the existing live View scope. Shared writes stay visible. Serial Memory, hardware Views and userfault-controlled paths do not opt in.

Metadata can survive same-View slices under the existing scope rules, but owns no Frame or storage. Slice exit still retires write grants. Ordered/acquire reads keep their original storage operation. Fused pairs copy only their individual operands, with separate original guards and independent temporary values, including overlap and gaps. Known declined pages bypass the file-reader probe entirely. File-copy handlers have dedicated explicit-tail-call entries; the successful anonymous raw-address handler gets no residency check or buffer call.

## Application measurements

Apple AArch64, four alternating fresh-process cohorts per arm, identical prepared guest store with warm host filesystem. No task build/test overlaps timing. Production diagnostics are disabled. All samples are retained; Node scheduling and guest retired work vary. Small differences are descriptive, not a statistically established application speedup.

| Workload | Baseline | Candidate | Baseline/candidate |
| --- | ---: | ---: | ---: |
| code-server --version / 1 CPU | 5.008 s | 5.010 s | 1.000x |
| code-server --version / 4 CPU | 4.397 s | 4.455 s | 0.987x |
| gzip / 3,677,216 bytes | 1706.415 ms | 1652.323 ms | 1.033x |

Gzip: four compressions per process, discard the first, leaving 12 warm samples per arm. All child statuses succeed and output SHA256 is `c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004`. Code-server output is 4.141.0 / Code 1.141.0. These are not cold-disk, browser-first-screen, physical-iPad or native-overhead measurements.

| CPU count | Baseline host peak RSS median | Candidate host peak RSS median |
| --- | ---: | ---: |
| 1 | 346.57 MiB | 345.26 MiB |
| 4 | 468.90 MiB | 467.21 MiB |

## Fixed read work

`backed_reads` executes about 2,097,152 instructions, reading 1/16/128 pages in the same admitted View/Engine. Each sample asserts exact retirement, loaded data and base/countdown registers. The timer covers CPU execution only. Four alternating processes per arm, discard sample zero of five (16 samples per case/arm). Both micro arms link the current additive memory API; baseline interpreter source is extracted from `499164ef` and never uses the new reader API. Both builds use the same example and release thin LTO. The application baseline is the frozen original runner.

| Storage | Pages | Baseline ms | Candidate ms | Baseline/candidate |
| --- | ---: | ---: | ---: | ---: |
| anonymous | 1 | 2.426 | 2.280 | 1.064x |
| anonymous | 16 | 1.947 | 2.011 | 0.968x |
| anonymous | 128 | 2.094 | 2.040 | 1.026x |
| file | 1 | 7.516 | 5.038 | 1.492x |
| file | 16 | 15.288 | 8.680 | 1.761x |
| file | 128 | 17.359 | 9.097 | 1.908x |

This isolates repeated reads; it does not predict whole-application performance. The metadata bank remains enabled independently of a small Node result.

## Rejected intermediate layout

The first implementation put file-copy buffers in the shared ordinary handlers. File reads improved 1.53–2.09x, but the 16-page anonymous case regressed from 1.943 to 3.109 ms. Moving copies into separate tail entries removed that material regression. Initial results are retained as `initial-*`. The first separate-tail cohort (`split-*`) restored anonymous throughput but Node remained 3.4–3.9% slower. Known-declined pages were then routed directly to their original checked handler, skipping the metadata probe and extra tail transfer. Both intermediate cohorts are superseded by the final results above.

The initial baseline gzip cohort 2 took 28.986 s externally, while its four guest compression timers remained 1.692–1.715 s and runtime CPU time was 7.219 s. The cause outside the timed compression is unknown; no sample was deleted. A summary-script filename error occurred after all initial measurements and was repaired without rerunning those measurements.

## Validation

- Apple/Linux: 96 interpreter unit tests and 6 integration tests pass with the final implementation, including overlap, positive/negative gaps, tagged addresses, register aliases, writebacks and exact short budgets.
- Memory: Apple 362 / Linux 366 unit tests and 7 integration tests pass, with 3 ignored per host. Reused after the tail-entry-only changes because memory production code did not change. The new memory case checks live shared writes, RSS revocation, unchanged output on cache refusal, quota faults and successful canonical re-admission.
- Apple differential 154 and Linux native-AArch64 differential 159 pass; Linux software differential also passes 154. Strict all-target/all-feature Clippy passes on both hosts. iOS device/simulator memory/interpreter checks and the actual production CLI build pass.
- New execution tests also cover scalar/vector/pair/structure readers, exact fault PCs and completed prefixes, post-index writes, load/branch fusion, read permission revocation and EOF after remapping. The fused-pair regression covers supported fast forms and the original checked handling of constrained aliases.
- Initial test harness corrections are preserved: require warm hits only after enough supported reads; use the reference PC for its completed fault prefix because the step oracle does not set slice fault_retired; do not require optimized hits for architecturally constrained aliases handled by the original checked path. An unused benchmark import was corrected. Architectural state/fault comparisons were not relaxed.
- Full unrelated network/graphics/product acceptance was not repeated; no installation/upload.

## Original five-direction audit

| Direction | Delivered behavior and evidence |
| --- | --- |
| Code working set | 128 → 2,048 lazy two-way slots; about 40 MiB maximum decoded storage per full worker. Initial Node process measurements improve 1.66–1.67x; set conflicts are not eliminated. See [startup](interpreter-startup-20261203.md). |
| Zero pages and denied/backed reads | Unstable writable zero exports do not invalidate unrelated frozen loans, even though Node barely exercised them. Declined tags grow to 32 per direction; this delivery adds accounting-preserving file read metadata. |
| Cross-page dispatch | 32-entry hot slot-index table transfers inside the tail chain; canonical code identity/permissions, precise budgets and stack bounds remain checked. |
| Slice/syscall flush | Stable raw and file-metadata reads survive the same admitted View scope. New Views/ownership changes revoke reuse; writes always end at slice exit. Fixed short-slice work improves 3–12%. See [retention](interpreter-loans-20261203.md). |
| Cold decode/fusion | Up to 16 same-page words under opt-in safe fetch; control-flow boundaries and unknown/live providers retain exact semantics. Fixed cold decode improves 1.48–1.79x. See [decode](interpreter-decode-20261203.md). |

Measured cohorts are incremental and cannot be multiplied into a claimed total speedup. No 15–25x native-overhead target or physical interpreter ceiling is established. Remaining performance depends on actual workload and hardware; these scoped optimizations remain default-on without new runtime switches.

[Raw samples, failed attempts, scripts, build/test logs, source and binary hashes](interpreter-backed-20261203/manifest.json).
