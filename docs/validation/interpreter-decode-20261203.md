# Bounded interpreter cold decode — 2026-12-03

Baseline: published Runtime `8e234538`. This is incremental to the earlier working-set improvement, not another comparison with the original 128-page cache. [Fetch and lifetime contract](../architecture/interpreter-startup-cache.md).

## Behavior

The decoder fetches at most 16 same-page words through a new opt-in CpuMemory contract, stops decoding at control flow/fallbacks or an already valid row, and reuses the preceding decoded form for fusion. Memory live backings, writable code, hardware Views, active userfault handling and unknown providers retain single-word fetching. View file pages can batch because the reached fetch already normalizes and charges the entire page. No guest byte pointer, extra thread or new runtime switch is introduced.

Predecode does not retire instructions, perform their data accesses, or authorize native calls. Execute-only, page-end, reached faults, code replacement and exact budgets retain their existing semantics.

## Application measurements

Apple AArch64; four alternating fresh-process cohorts per arm on the same prepared disposable guest store and warm host filesystem. Builds/tests do not overlap timed runs. Normal production binaries, diagnostics disabled. Version output and gzip exit status/hash are checked. All samples are retained. Scheduling and guest retired/syscall counts vary; the small application differences below are descriptive, not evidence of a robust startup improvement.

| Workload | Baseline | Candidate | Baseline/candidate |
| --- | ---: | ---: | ---: |
| code-server --version / 1 CPU | 5.002 s | 5.021 s | 0.996x |
| code-server --version / 4 CPU | 4.426 s | 4.328 s | 1.023x |
| gzip / 3,677,216 bytes | 1691.435 ms | 1686.073 ms | 1.003x |

Gzip runs four compressions per process and discards the first (12 warm samples per arm). All outputs have SHA256 `c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004`. Code-server output is 4.141.0 / Code 1.141.0. This does not measure browser first screen, cold disk, physical iPad or native overhead ratios.

| CPU count | Baseline host peak RSS median | Candidate host peak RSS median |
| --- | ---: | ---: |
| 1 | 344.66 MiB | 344.62 MiB |
| 4 | 456.61 MiB | 464.73 MiB |

One-CPU median decode lookups / page misses / decoded words:

- base: 35,857,575.5 / 61,492.5 / 6,731,338.5.
- candidate: 35,867,745.0 / 61,347.0 / 6,709,668.5.

Decoded words now include prefetched instructions; they are not retired work. Page misses are not cold decode calls. The counters above cannot establish the number of batched fetches.

## Fixed cold decode work

`cold_decode` starts a fresh Engine for each traversal, executes 1/16/128 sequential code pages and performs exactly 262,144 decoded instructions per sample. Guest arithmetic and retirement counts are asserted. Timer covers execution only, not setup/Engine destruction. Four alternating processes, five samples per case, discard sample zero (16 samples per arm/case). Baseline interpreter sources are extracted from `8e234538` into an isolated manifest with the same new benchmark; it links the current memory crate, but uses the original unchanged single-word fetch API. Both release profiles use thin LTO. The real-application baseline is the frozen original published runner.

| Provider | Code pages | Baseline ms | Candidate ms | Baseline/candidate |
| --- | ---: | ---: | ---: | ---: |
| serial | 1 | 4.626 | 2.600 | 1.779x |
| serial | 16 | 4.468 | 2.499 | 1.788x |
| serial | 128 | 4.424 | 2.478 | 1.785x |
| view | 1 | 3.833 | 2.590 | 1.480x |
| view | 16 | 3.692 | 2.467 | 1.497x |
| view | 128 | 3.701 | 2.456 | 1.507x |

The fixed-work result demonstrates lower cold decoding cost; it does not predict end-to-end startup gains. Keep the structural reduction even when this Node workload is effectively unchanged.

## Validation

- Apple: 360 memory unit tests pass, 3 ignored; Linux: 364 pass, 3 ignored. Seven memory integration tests pass on each host, including unknown-provider callback/fault boundaries.
- Each host: 89 interpreter unit tests and 6 integration tests pass; a subsequently added RX cold-fusion differential test also passes (90 distinct unit tests total). This test exercises every short budget in serial Memory and private worker Views. Production behavior was unchanged after the measured CLI build; the final addition is test-only, plus formatting.
- Apple differential: 154 pass. Linux native-AArch64 differential: 159 pass. Final all-target/all-feature strict Clippy passes on both hosts. iOS device/simulator memory and interpreter checks and the actual production CLI build pass.
- Initial failures are retained: one existing test equated decoded words with retired words after remapping; its assertion now checks invalidation and stable reuse. The first backing fixture omitted its parallel key; it now supplies the same public provider contract as ordinary View backings. Neither guest fault checks nor expected architectural results were weakened.
- Full unrelated network/graphics/product acceptance was not repeated. Cross-syscall DataTlb retention and backed-data read admission remain open; write-publication lifetime and residency accounting must be resolved before those fast paths can change.

[Raw samples, scripts, build/test logs, source and binary hashes](interpreter-decode-20261203/manifest.json).
