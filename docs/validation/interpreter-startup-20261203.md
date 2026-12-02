# Interpreter startup working sets — 2026-12-03

[Implementation and lifetime rules](../architecture/interpreter-startup-cache.md). Baseline Runtime `c7f7b63a`; unchanged guest Node/code-server, BusyBox and loader inputs. No guest code rewriting, extra coordination thread or new runtime optimization switch.

## Actual application measurements

Apple AArch64 host; four alternating baseline/candidate cohorts, fresh host processes, the same disposable prepared store and warm host filesystem. No build/test job from this task overlaps these timers. These are process-start measurements, not cold-disk, browser-first-screen or physical-iPad measurements. Normal production binaries have cache diagnostics disabled. All samples, including outliers, are retained.

| Workload | Baseline | Candidate | Baseline/candidate |
| --- | ---: | ---: | ---: |
| code-server --version / 1 CPU | 8.263 s | 4.982 s | 1.659x |
| code-server --version / 4 CPU | 7.256 s | 4.347 s | 1.669x |
| gzip / 3,677,216 bytes | 1753.362 ms | 1717.733 ms | 1.021x |

Gzip uses four compressions per process, discards the first, and compares the remaining twelve samples per arm. Every child exits successfully and all outputs have SHA256 `c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004`. Version output is checked against code-server 4.141.0 / Code 1.141.0.

## Memory and decode cost

| CPU count | Baseline peak RSS median | Candidate peak RSS median |
| --- | ---: | ---: |
| 1 | 301.06 MiB | 344.84 MiB |
| 4 | 311.52 MiB | 464.50 MiB |

The cache is lazily allocated and bounded at approximately 40 MiB per full worker; the extra memory is a real tradeoff, not guest RSS. Replacement metadata is also lazy, so idle/forked CPUs do not acquire a large inline array.

base: median decode lookups / misses / decoded instructions = 35758983 / 1487502 / 98557043.
candidate: median decode lookups / misses / decoded instructions = 35853408 / 61553 / 6751051.

Separate diagnostic baseline: 6,723,210 DataTlb clear calls, 12,408,878 cleared rows, 11,804,936 admission attempts, only one unstable exported zero page. Stage 1 recorded 2,148,983 clears and 12,352,794 cleared rows. Therefore reduced **clear calls** must not be presented as an equivalent reduction in evicted rows. The zero-page fix remains on correctness/structural grounds even though this workload scarcely exercises it.

## Fixed-work cache stress

Each case executes approximately 8.4 million guest instructions; four alternating processes per arm, three warm samples each. Guest arithmetic results and exact instruction counts are asserted. These are synthetic working-set measurements, not predicted application speedups.

| Code pages | Baseline ms | Candidate ms | Baseline/candidate |
| --- | ---: | ---: | ---: |
| 16 | 8.055 | 7.749 | 1.040x |
| 128 | 50.168 | 10.144 | 4.946x |
| 512 | 186.494 | 10.860 | 17.172x |
| 2048 | 186.455 | 65.487 | 2.847x |

Earlier 16-page short samples were sub-millisecond and noisy; they were extended to equal retired work. Before the 32-entry hot-slot lookup the extended case regressed (8.105 -> 8.816 ms), while Node already improved 1.633x. All intermediate samples are retained. The final hot-slot cohort above supersedes that candidate. The 2,048-page case still has set conflicts; this delivery does not claim their elimination.

## Validation and remaining work

- Apple and Linux: 87 interpreter unit tests plus 6 integration tests pass, including one million cross-page transfers on a 256 KiB host stack, stale cache replacement, zero-page isolation, provider changes, faults, code publication, atomics and exact budgets.
- Apple fallback differential: 154 pass. Linux native-AArch64 differential: 159 pass. Release all-target/all-feature Clippy is warning-free for the changed crate on both hosts. iOS device and simulator interpreter checks pass; the actual iPad CLI consumer builds.
- The isolated benchmark preparation initially hit the sandbox restriction on `/usr/bin/time` resource counters, duplicate fixture import, and BusyBox argv[0] basename recognition. These setup failures are archived and excluded from passing performance samples. No guest workload assertion or timeout was relaxed.
- Cross-syscall loans, backed-file page admission and speculative bulk fetch/decode remain unchanged; see the lifetime/accounting requirements in the architecture note. No complete code-server UI acceptance, native-overhead ratio, installed iPad performance, or pure-interpreter physical ceiling is claimed.

[Raw samples, source and binary hashes, build/test logs, failed attempts and scripts](interpreter-startup-20261203/manifest.json).
