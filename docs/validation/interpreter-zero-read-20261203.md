# Direct guarded interpreter reads — 2026-12-03

Baseline: Runtime `6b8513b4be78e12df8f165bf5602c85072e3544b`; its interpreter/memory production code is identical to a6abf60f. This batch keeps production scheduling cooperative and the previous zero-page invalidation fix.

## Behavior

InterpreterRead now offers a scoped `with_read` operation. It validates the original file RSS readiness gate, accounts anonymous zero reads, resolves the current byte allocation and retains the original page ownership guard while the CPU reads the operand. The pointer cannot be used after the callback, and the callback must not re-enter guest memory or create guest byte references. The existing copy API delegates to the same ownership selector.

DataTlb consumes values from that scope directly. Ordinary scalar loads, scalar/vector pairs, load-and-branch fusion, vector structure loads and fused two-pair loads no longer first copy guest bytes into stack arrays. AArch64 vector loads transfer directly into the CPU vector bank. Two-pair fusion retains the two original guarded observations and publishes registers/writeback in the original order; it never reads their gap. Misses leave architectural state unpublished and return to the existing canonical checks. Scoped guards still drop on unwind.

This removes redundant payload staging, not required shared-page synchronization. Existing complete-cohort single-actor admission already selects exclusive direct access. Shared RW storage which lacks a valid raw capability retains its original range guard, backing residency and monitor rules. No new lock, fence, service thread or per-page sharing claim is added. A zero page resolves its current allocation on each scoped read, so first materialization does not retain stale zero storage or flush unrelated entries.

Sequential FallbackPure results continue the open trace. Compatibility branches whose returned PC differs from the sequential PC still use tail_boundary; code synchronization still exits to the canonical instruction cache. No per-instruction exact-budget check is added to ordinary execution.

## Rejected opcode experiment

The initial candidate added native cached RBIT/REV/CLZ/CLS, USHLL/USHLL2, UMAXP and existing NOP-profile hints, together with the sequential fallback fix. The baseline diagnostic version launch recorded 2,180,976 fallback executions. Aggregated per-cache top-16 lower bounds include 354,840 USHLL/USHLL2 at 8-bit input, 245,951 CLZ X2/X0, 159,860 UMAXP at two encodings, and 82,443 PAC hints. Those counts identify real work but are not wall-time predictions.

That candidate passed both hosts' interpreter/host-compute tests, Clippy and iOS checks, but it is rejected: version 5.114→5.016s and gzip 5.330→5.249s improved little while first file 45.015→51.439s and whole-session median 72.408→83.001s regressed. The three whole sessions were baseline 72.408/72.140/82.298s and candidate 87.851/83.001/69.185s, so variability is substantial. All six cases and raw samples are retained. None of its new tags/opcodes/host-compute changes are in the direct-read candidate.

Diagnostics are feature-gated by cache-stats. Production has no histogram or miss-counter overhead. Added raw-bank counters separate empty versus conflicting tags and count ended write grants. The observed baseline read-empty=69,773,659, read-conflict=2,353,019, write-empty=22,371,789, write-conflict=410,990, write-ended-rows=2,653,506 cannot be interpreted as checked provider misses: raw-bank tag-miss probes include 59,999,743 subsequent guarded-reader hits. The histogram prints only each Cache's top 16; per-op aggregate counts are lower bounds. Browser teardown terminates the CLI before Rust Drop, so its partial diagnostics are not a complete browser histogram. Diagnostic runs are excluded from timing.

## Application method

Native, frozen baseline guarded-runner and direct-read zero-read-runner use the same AArch64 Linux six-vCPU VM, Node 24.22.1, code-server 4.141.0 / Code 1.141.0 and source fixtures. Backend affinity is 0–3 and Chromium 4–5. Five version rounds, three gzip rounds and three full fresh-user-data browser rounds alternate arm order. Each browser session asserts the same visible file and a terminal command acknowledgement and includes three reopen samples. Builds/tests do not overlap timings. All commands use unlimited total instruction count and production cooperative scheduling. Native timing is process launch with warm host caches, not a promise of dropped disk page caches.

Gzip input: 20,168,531 bytes, SHA256 5adda0751dea27657788e05f4ddd2afdcd34f8cd08369c8c814e6fc8ebd1af3f. Every output decompresses identically and has SHA256 c3d69c99b58b9520331eaefa269dba5dda7a96bdbe105ec8af4c6171335f3de1.

## Independent direct-read results

Retain the structural changes, without claiming a general application speedup.
All five paired version runs improve; HTTP is slower in all three paired runs.
First-file and gzip medians are essentially flat. Whole-session median improves
1.56%, while the mean changes only slightly. The reopen median regresses sharply,
but its mean improves and the range remains wide, so it is not evidence of an
isolated stable reopen throughput change. These mixed outcomes and the linking
provenance above limit performance attribution; correctness and removal of
redundant copying are distinct from a measured whole-application gain.

Seconds, medians; version n=5, reopen n=9 clustered within 3 sessions, other cases
n=3 per arm. All file, terminal and gzip validations pass.

| Measurement | Native | Baseline | Direct read | Direct/native | Time change |
| --- | ---: | ---: | ---: | ---: | ---: |
| version | 0.116228 | 5.325702 | 5.032983 | 43.30x | -5.5% |
| http | 0.188947 | 9.551715 | 10.235037 | 54.17x | +7.2% |
| file | 1.513849 | 47.476591 | 47.453931 | 31.35x | -0.0% |
| reopen | 0.144870 | 0.850799 | 2.529203 | 17.46x | +197.3% |
| terminal | 0.318578 | 8.272932 | 7.865360 | 24.69x | -4.9% |
| gzip | 0.335024 | 5.172468 | 5.180068 | 15.46x | +0.1% |

| Measurement | Baseline range | Direct range |
| --- | ---: | ---: |
| version | 5.186358–5.508227 | 4.959798–5.374738 |
| http | 9.549102–9.962531 | 9.999603–10.614330 |
| file | 43.827454–49.647513 | 42.888764–47.537197 |
| reopen | 0.369178–7.424409 | 0.412648–4.226680 |
| terminal | 8.024665–9.317116 | 7.751588–11.613465 |
| gzip | 5.137743–5.235758 | 5.090139–5.222395 |

Whole sessions: baseline [75.25046644895338, 68.12983518105466, 76.65823202300817], direct [70.18419345398434, 74.72377113602124, 74.08024824399035] seconds. Medians 75.250→74.080s; means 73.346→72.996s. These include startup, browser, three reopens, terminal acknowledgement, screenshots and shutdown; they are not isolated terminal timing. Reopen means are 2.245→2.015s, versus medians 0.851→2.529s. Background initialization overlaps these phase timings.

The fixed API micro uses the same live two-View guarded RW page in one binary, comparing copy plus scalar conversion with direct exact-width loads. Five alternating-order processes, five samples each, discard the first: 20 retained samples per arm, 262,144 loads each and exact checksum assertions. Buffered/direct ratio 1.0017x: essentially flat. It confirms no broad API speedup and is not a replacement for application tests.

Temporary proc/devpts mounts were removed and no workload process remained.


During this work main also advanced to 0468a2e2 with Vulkan device/command-pool
admission changes. The committed interpreter/memory baseline is unchanged;
code-server and gzip use the pure headless CPU path and do not invoke that GPU
path. The baseline remains its earlier frozen runner and the candidate is a new
whole-program link on current main. This limits causal attribution of small
percentage changes (including code-layout effects); the report does not treat
the measured delta as an isolated estimate for the callback API alone. Product,
Runtime and CLI observations are recorded in integration-provenance.json.

## Validation

Apple and Linux both pass 99 interpreter unit tests plus 6 integration tests.
With all features, memory passes Apple 364 / Linux 368 unit tests (3 ignored on
each) plus 7 integration tests; default-feature suites also pass. Strict
all-target/all-feature Clippy passes on both hosts, as do iOS device/simulator
checks and the production Linux CLI build. The API micro example passes Apple
build/Clippy and executes with exact load/checksum assertions. No unrelated full
graphics/network/device validation was rerun. Added tests cover guard-held direct operand reads, post-materialization values, residency revocation suppressing the callback, return/unwind guard release, and scalar/vector/pair width, unaligned/end-of-page addresses and upper-vector clearing against the step oracle. Fallback tests cover sequential work, compatibility branches, code sync, invalid instructions, page ends and exact credit, including separately counted fault retirement.

Intermediate failures are preserved: the opcode experiment initially omitted its new tag from exact drain; tests caught it before timing. A new test initially compared fault_retired with run_reference, which does not maintain that field; it now counts reference steps. The direct-read tests needed explicit unit return types for panic closures under the unsafe never-type lint; a vector macro needed a braced expression expansion. No failed build or execution is a performance sample.

## Remaining directions

- Incremental epoch admission: the current generation test avoids scans when nothing changes, but a new anonymous Frame still initiates a scan of all cached frames. A correct queue must retain raw candidates not yet materialized/charged and react to legacy-monitor/backend transitions and snapshot pruning, not just new mappings. This batch does not claim to remove that scan.
- Lazy code sharing: a page first used by one worker should remain local; only another worker reaching the same proven code identity should trigger sharing. RX alone does not prove immutable bytes (file mutation, writable aliases and remapping remain). Current CodePage decode/fusion mutates rows. Sharing needs immutable publication with decoding-option/identity keys, bounded retention and original invalidation; no global lock on ordinary dispatch. Not implemented in this batch.
- tail_boundary cold split and FlagsBranch unpacking remain independent experiments. Source-level repeated expand does not itself establish how much unpacking survives optimization. The previous rejected broad inline experiment is not reintroduced.

## Evidence

[The artifact manifest](interpreter-zero-read-20261203/manifest.json) records both candidate sources, binary hashes, scripts, logs, screenshots and raw timings. The two cohorts are kept separate.
