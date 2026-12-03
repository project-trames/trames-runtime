# Interpreter guarded reads and anonymous admission — 2026-12-03

Baseline: Runtime `cc37f5866b00f4d5c0cf57b9b6e108b704564ef6`. This follows the [six-workload native comparison](https://github.com/project-trames/trames-ipad/blob/main/docs/validation/interpreter-native-20261203.md). Only the pure interpreter and Linux-native execution are timed; no JIT performance measurements.

## Where the time goes

Linux AArch64 VM, same frozen production CLI and fixture as the native comparison. Separate diagnostic runs use `perf record -e task-clock:u --call-graph dwarf,8192 --clockid mono`, 199 Hz for version and 99 Hz for the browser. CLI metrics are enabled only for diagnosis. Sampling percentages describe aggregate user CPU time, not elapsed time or a recoverable speedup. Inclusive rows overlap and must not be added.

| Inclusive sampled CPU path | First file | Reopen interval | Terminal |
| --- | ---: | ---: | ---: |
| Shared raw ownership admission | 6.90% | 10.56% | 11.15% |
| Anonymous backend preparation (inside admission) | 5.52% | 7.27% | 8.67% |
| Cold decode | 5.27% | 10.17% | 12.16% |
| Branch/page boundary | 7.50% | 8.43% | 8.09% |

The generic ordinary memory instruction handler accounts for another 13.74% inclusive during first-file rendering. Its callers overlap this value. Normal interpreted arithmetic, loads and dispatch occupy much of the rest; there is no evidence for attributing all the native gap to one cache or syscall mechanism.

First-file rendering takes 41.691 s in the diagnostic run while four CPU workers consume 96.31 CPU-seconds; the terminal interval takes 11.456 s and 41.44 CPU-seconds. These phases are substantially CPU-busy, rather than primarily waiting on disk/network. Thread snapshots count only `trames-cpu*` threads, exclude the perf wrapper, and use the VM's 100 Hz task ticks. Diagnostic timings are not mixed into normal benchmark samples.

The version diagnostic retires 882,219,202 guest instructions, reports 35,802,834 decode lookups, 58,858 misses and 6,882,816 decoded instructions. Runtime wall time is 5.015 s; syscall-accounted time is 0.154 s (14,094 syscalls). CPU/memory/syscall internal times are not a disjoint partition. Page-cache misses are only about 0.164% of these lookups after the prior cache expansion; this does not mean cold decoding is free, nor establish a physical interpreter performance limit.

## Changes

- Extend the existing separate read-metadata bank to reached guarded anonymous pages, including writable zero storage. Hits keep the original `page_access_guard`, resolve current storage on each access, and preserve anonymous first-read accounting. No relocatable zero-page byte pointer is retained. Raw successful loads gain no guard, residency test or additional lookup.
- If a frozen zero-byte loan is refused, try the guarded metadata reader before declining the page. The frozen zero still cannot mark the entire DataTlb unstable or flush unrelated stable entries. This mechanism is retained regardless of application timing.
- Deduplicate anonymous backend preparation by shared FrameCache identity. Mapping splits can retain the same cache in multiple ranges; preparation now visits it once, with the original frame eligibility and invalidation rules. No incremental-generation shortcut, new global lock, shared state, or stronger memory order is introduced.

Read permissions, source/EOF failures, backing residency/quota fallback, frame lifetime, scope revalidation, write grants and ordered/acquire operations retain their original rules. The bank names now describe general guarded readers (`read_admits`, `cached_read_hits`) rather than file-only readers. See the [ownership contract](../architecture/interpreter-startup-cache.md).

## Validation

Apple: 97 interpreter unit tests and 6 integration tests; 363 memory unit tests and 7 integration tests pass, with 3 memory tests ignored. Linux: the same interpreter tests and 367 memory unit tests plus 7 integrations pass, with 3 ignored. Strict all-target/all-feature Clippy passes on both hosts. iOS device/simulator checks and the Linux production interpreter CLI build pass. No unrelated complete graphics/network/device acceptance is claimed.

New tests verify zero materialization and peer writes through retained readers, unrelated raw reads remaining admitted, and shared-cache visitation after a real mapping split/unmap. The prior guarded read/write loop now expects one declined write direction and 99 cached guarded reads; it still checks the exact guest result and peer visibility. Initial expectation failures were test accounting assumptions (a zero export attempt exists only in the exclusive case, and guarded reads no longer decline), not weakened architectural assertions.

The first benchmark launch failed before candidate execution because copying into the root-owned fixture directory lacked permission. The candidate was then copied with sudo and the failed candidate sample was excluded as an execution failure; the two already successful version samples were retained. Failure logs are included.

## Candidate diagnostic profile

A separate after-change profile confirms the generic ordinary load/store handler's
inclusive share falls from 12.03% to 7.26% for version, 13.74% to 7.50% for first
file, and 12.42% to 7.66% for terminal. Guarded-reader work takes part of its place;
these percentage differences are not a direct prediction of elapsed-time savings.
Anonymous preparation during first-file changes only from 5.52% to 5.36%, so there
is no established large application gain from cache deduplication alone. Its
split-mapping test proves the structural duplicate work is removed and the fix
remains enabled independently of benchmark benefit.

The first three normal browser cohorts showed a 13.4% slower terminal median,
with overlapping ranges. Two more complete alternating cohorts were requested
before concluding; `summary-three-rounds.json` preserves the initial result.
The final table includes all five rounds, not a selection of faster samples.

The candidate diagnostic first-file phase takes 42.900 s / 99.84 worker CPU-seconds,
versus baseline 41.691 s / 96.31 CPU-seconds. Its terminal phase takes 9.388 s /
26.93 CPU-seconds, versus 11.456 s / 41.44 CPU-seconds. These individual instrumented
runs differ in work scheduling and do not independently establish the application
speedup or regression; only the normal alternating cohorts enter the results table.

## Same-round application measurements

Same Linux AArch64 VM and byte-identical guest inputs as the prior native comparison: Node 24.22.1, code-server 4.141.0, original 20,168,531-byte gzip input. Backend CPUs 0–3; Chromium CPUs 4–5. Five alternating version rounds, three gzip rounds, five fresh browser sessions per arm and fifteen reopen samples. Native / published interpreter / candidate run sequentially, alternating direction each round. No task builds/tests overlap measurements. Production counters/profiling are disabled. Warm filesystem caches, new processes/user-data directories, original extended handshake allowance and complete initialization are retained. All file content and terminal HTTP acknowledgements pass. Every gzip output has identical SHA256 and decompresses to the original bytes.

| Workload | Native | Baseline | Candidate | Candidate/native | Time saved |
| --- | ---: | ---: | ---: | ---: | ---: |
| version | 0.091 s | 5.184 s | 4.889 s | 53.71x | 5.7% |
| http | 0.188 s | 9.608 s | 9.460 s | 50.45x | 1.5% |
| file | 1.489 s | 47.463 s | 42.057 s | 28.25x | 11.4% |
| reopen | 0.133 s | 1.926 s | 1.277 s | 9.62x | 33.7% |
| terminal | 0.320 s | 9.208 s | 10.439 s | 32.57x | -13.4% |
| gzip | 0.333 s | 5.002 s | 5.064 s | 15.21x | -1.2% |

| Workload | Baseline range | Candidate range | Samples per arm |
| --- | ---: | ---: | ---: |
| version | 5.060–5.240 s | 4.860–5.143 s | 5 |
| http | 9.460–9.873 s | 9.280–9.718 s | 5 |
| file | 39.903–48.970 s | 41.529–46.324 s | 5 |
| reopen | 0.419–4.017 s | 0.324–3.677 s | 15 |
| terminal | 6.625–11.606 s | 7.486–10.747 s | 5 |
| gzip | 5.000–5.178 s | 5.033–5.980 s | 3 |

Small sample medians are descriptive. Reopen and terminal overlap asynchronous extension initialization; they are not isolated instruction-throughput tests. A structural reduction in redundant work is not a claim of uniform workload speedup. The gzip candidate has a 5.980 s sample; it remains included.

[Compressed samples, scripts, profiles, validation logs, source/binary hashes and screenshots](interpreter-guarded-20261203/manifest.json). Original perf.data stays at the local paths recorded in that manifest; the committed profile reports are reproducible from those files.

Whole scripted browser session (server spawn through screenshot/browser closure, including HTTP startup, file display, three reopens and terminal acknowledgement): baseline median 72.562 s, candidate 67.480 s (7.0% less elapsed time); native 3.627 s. This includes browser setup/cleanup, so it is an additional end-to-end observation, not a sum of independently isolated timings. Terminal alone remains slower in this cohort and must not be called optimized. Earlier file readiness can shift overlapping background initialization into the terminal phase; that is a plausible explanation, not an established causal diagnosis.
