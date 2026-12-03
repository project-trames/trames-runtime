# Interpreter branch experiments — 2026-12-03

Baseline: Runtime `a6abf60f3dc9f613e12a056284974ccb881d46cb`. Only interpreter branches are under experiment. The prior guarded zero-page/read-metadata and anonymous admission fixes are retained.

## Production scheduling

Normal workers select cooperative execution. `Control::with_budget(u64::MAX, ..)` sets `precise=false`; workers request precise execution only for single-stepping, a finite total instruction limit, or a guest perf quota. The normal quantum is 65,536 instructions. All application commands here use `--max-instructions 18446744073709551615`, exercising cooperative production scheduling. Host perf sampling does not create a guest perf quota.

Cooperative execution still needs bounded scheduling safe points for yielding and signals. It does not require per-instruction exact drain. The experimental 2048-credit condition is only a sufficient proof for bypassing the general branch boundary: a trace fits within a 1024-word page. Near the quantum boundary the existing cooperative behavior remains; exact mode is checked for correctness rather than used as the performance target.

## Experiments and decision

The broad inline branch variants are rejected. Dynamic classification duplicated code in ordinary branch handlers. Predecoding locality avoided some checks, but whole applications did not show a useful overall improvement. Moving classification into the original packer removed a redundant cold pack call, but did not fix the application regression.

| Broad variant | Browser rounds per arm | Whole-session median change | Terminal phase median change | gzip median change |
| --- | ---: | ---: | ---: | ---: |
| Locality bit plus wrapper packer | 5 | about 1.8% less time | 12.9% more time | 3.6% less time |
| Locality bit folded into packer | 3 | 2.9% more time | 25.6% more time | 3.5% less time |

Whole-session time includes startup, browser initialization, three reopens, terminal command, screenshot and cleanup; it is not an isolated terminal throughput measure. Phase timings can shift as background initialization overlaps. Neither broad variant is a production recommendation. Their data is preserved in the artifact root and `final-cohort`, respectively; that directory name is historical and does not mean the variant was accepted.

The last candidate isolates the change in the previously unused dispatch slot 62. Only fused arithmetic/flags conditional branches with aligned same-page backward targets receive this tag. The existing ordinary forward, indirect, comparison-zero and memory handlers gain no new runtime condition. CompactInst stays 16 bytes; no cache, lock or barrier is added. Cold expansion and precise execution map tag 62 back to the original tag 7 operation. With ample credit, the taken branch settles retirement and dispatches within the current page, omitting an intermediate tail transfer and PC store. Generation checks and all architectural exit publication remain. Cross-page execution and memory lifetimes are unchanged.

**Decision: reject all production branch changes, including the isolated candidate.**
All three paired first-file samples regress. The small process/gzip improvements
and 1.86% whole-session median improvement do not justify the added path: the
whole-session mean is slightly slower and the candidate has a wider slow tail.
Production interpreter and architecture documentation are restored byte-for-byte
to a6abf60f. Only the corrected benchmark example, this report and evidence are
retained. In particular, the previous zero-page/guarded-read fixes remain intact.

## Fixed work: isolated candidate

Apple AArch64 release. Five alternating processes per arm, five samples per case/process, discard the first sample: 20 retained samples per case/arm. Case order alternates. Each execution asserts retirement, countdown register and final PC, with approximately 2.1–3.1 million guest instructions per sample. Ratios are baseline/candidate.

| Case | Exact | Cooperative |
| --- | ---: | ---: |
| Fused flags/backedge | 1.352x | 1.337x |
| Unfused comparison-zero | 1.088x | 1.074x |
| Forward branch plus fused backedge | 1.154x | 1.189x |
| Cross-page branches | 1.003x | 1.002x |

The unchanged comparison-zero handler's timing difference is not attributed to targeted optimization; layout and measurement variation also affect results. These ratios are not application speedups.

Cold decoding uses serial Memory and admitted View at 1/16/128 pages, 262,144 decoded instructions per sample, five alternating processes and four retained samples each. Baseline/candidate ratios are 1.029/1.024/1.025 (serial) and 0.980/1.012/0.990 (View): small differences, including slow cases, rather than an order-of-magnitude decoding improvement. Instruction counts and register/PC results are asserted.

## Application method

Native, frozen baseline `guarded-runner` and isolated candidate `backedge-runner` use identical code-server 4.141.0 / Code 1.141.0 / Node 24.22.1 fixtures, source content, hybrid musl and gzip payload. Backend affinity is CPUs 0–3 and Chromium 4–5 in the six-vCPU AArch64 Linux VM. Fresh application user data is used for every browser round. Five version rounds, three gzip rounds and three complete browser rounds per arm alternate arm order. Each browser round includes three reopen samples and asserts visible file content and a terminal command acknowledgement. No builds or tests overlap timing.

The gzip input is 20,168,531 bytes, SHA256 `5adda0751dea27657788e05f4ddd2afdcd34f8cd08369c8c814e6fc8ebd1af3f`. Every compressed output has SHA256 `c3d69c99b58b9520331eaefa269dba5dda7a96bdbe105ec8af4c6171335f3de1` and decompresses to the exact input. These are process launches with fresh user data, not a claim that host page caches were dropped before each run.

## Isolated application results (rejected)

All durations are seconds; ratios compare elapsed time, not instruction throughput.

| Measurement | Native median | Baseline median | Candidate median | Candidate/native | Candidate time change |
| --- | ---: | ---: | ---: | ---: | ---: |
| version | 0.097760 | 4.964356 | 4.823209 | 49.34x | -2.8% |
| http | 0.187836 | 9.399607 | 9.495335 | 50.55x | +1.0% |
| file | 1.467713 | 41.296218 | 41.651056 | 28.38x | +0.9% |
| reopen | 0.130547 | 2.392332 | 1.191800 | 9.13x | -50.2% |
| terminal | 0.315549 | 10.573033 | 8.808143 | 27.91x | -16.7% |
| gzip | 0.328220 | 4.998008 | 4.927347 | 15.01x | -1.4% |

Ranges (minimum–maximum); version n=5, reopen n=9, other phases n=3 per arm. Reopen samples are clustered within three browser sessions, not nine independent launches.

| Measurement | Native range | Baseline range | Candidate range |
| --- | ---: | ---: | ---: |
| version | 0.088961–0.117158 | 4.877949–5.061405 | 4.800424–5.024599 |
| http | 0.187634–0.188388 | 9.278415–9.641459 | 9.298152–9.527661 |
| file | 1.429536–1.513453 | 39.482341–41.700078 | 40.706896–45.485559 |
| reopen | 0.071469–0.321656 | 0.403455–4.377357 | 0.467947–4.767209 |
| terminal | 0.297166–0.338503 | 7.602189–10.593332 | 6.844921–10.901782 |
| gzip | 0.325662–0.328495 | 4.991666–5.031926 | 4.917484–4.989939 |

First-file paired baseline→candidate: 39.482→40.707, 41.296→41.651, 41.700→45.486 seconds.

Whole-session medians: baseline 67.113s, candidate 65.864s; ranges 66.390–67.668s versus 64.850–71.216s. Means are 67.057s versus 67.310s. Large reopen/terminal median changes are not claimed as isolated throughput gains; startup work overlaps phases and the paired first-file measurements consistently lose.

All outputs and terminal acknowledgements pass; temporary proc/devpts mounts were removed and no workload process remained.

## Correctness and build validation

Before rejection, the isolated candidate passed Apple and Linux: 99 interpreter unit tests and 6 integration tests on each; strict all-target/all-feature Clippy on each; iOS device and simulator checks; production Linux interpreter CLI build. Existing tests exercise fusion, invalidation, precise limits, cooperative forward holes and bounded host stack. Added coverage checks BR/BLR/RET at page ends, link state, alignment/execute/unmapped faults and exact credit, plus tag encoding preserving signed offsets and fused operands.

After restoration, the retained benchmark example also passes strict Clippy on Apple and Linux against the unchanged production code. Baseline execution is covered by its fixed-work samples and all application comparisons above.

Memory production code is unchanged; reuse the prior Apple 363 / Linux 367 unit-test and integration passes (three ignored tests). No unrelated graphics/network/device acceptance was rerun or claimed.

## Harness corrections

The first branch micro harness called `run_with_engine` for both labelled modes; that entry always executes exact budgets. It was corrected to `run_scheduled` with an admitted View and explicit precise/cooperative selection. Earlier `initial`, `final` and `scheduled` diagnostics use superseded code or harnesses and are not accepted performance evidence. `isolated-micro` is the final narrow candidate. One intermediate macro compile failed because two call sites lacked a new argument; it was fixed before candidate execution.

One overwritten Apple micro executable exited with SIGKILL before guest output although codesign verification passed. A fresh-inode copy with identical SHA256 ran successfully. Final micro binaries use fresh paths; no failed execution is counted as a timing sample. The failure and hashes are retained without asserting a proven OS root cause.

## Evidence

[Artifact manifest](interpreter-branches-20261203/manifest.json) records compressed logs, scripts, snapshots, raw samples and binary hashes. `isolated-cohort` identifies the final narrow experiment; the earlier `final-cohort` is a rejected broad variant.
