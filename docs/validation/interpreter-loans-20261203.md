# Interpreter read-address retention across short slices — 2026-12-03

Baseline: published bulk-decode Runtime `df2ce926`. This is an incremental comparison. [Ownership and revocation contract](../architecture/interpreter-startup-cache.md).

## Behavior and lifetime proof

An admitted View receives an opaque identity that is never shared with another View or reused after a new admission. Stable read addresses can remain dormant between CPU slices and are validated once at the next entry. New providers, clones, ownership changes and hardware transitions revoke reuse; unknown providers and serial Memory do not opt in. Dormant pointers own no storage, are never dereferenced by cleanup, and must match a current live View scope before CPU dispatch uses them. Dropping the old View before dropping or migrating the Engine is supported.

Write grants always end before the slice returns, while their metadata owner is alive. Separate read/write occupancy lists let this end/publish only the write bank; the next store re-enters canonical COW/residency admission. Declined eligibility tags also expire at slice boundaries, and unwind clears both banks. The per-load path gets no added epoch load, barrier or lock. Unstable writable zero pages still cannot poison or enter the retained stable read bank.

This is same-View read reuse, not persistence across unrelated snapshots or retention of write grants. Read-charged file pages remain canonical: Charge::invalidate_cache can revoke residency even while the underlying byte owner survives, so read-only permission alone cannot justify bypassing ensure(). File admission still needs a live accounting/ownership contract.

## Application measurements

Apple AArch64, four alternating fresh-process cohorts per arm, identical prepared disposable guest store and warm host filesystem; no task build/test overlaps the timers. Production binaries have diagnostics disabled. All samples, including first-process outliers, are retained. Node scheduling changes guest instruction/syscall counts. Small differences must not be presented as a statistically established end-to-end improvement.

| Workload | Baseline | Candidate | Baseline/candidate |
| --- | ---: | ---: | ---: |
| code-server --version / 1 CPU | 4.942 s | 4.933 s | 1.002x |
| code-server --version / 4 CPU | 4.371 s | 4.309 s | 1.014x |
| gzip / 3,677,216 bytes | 1713.443 ms | 1702.832 ms | 1.006x |

Gzip: four compressions per process, discard the first, 12 warm samples per arm; every child succeeds and output SHA256 is `c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004`. Version output is code-server 4.141.0 / Code 1.141.0. These are not cold-disk, browser-first-screen, physical-iPad or native-overhead measurements.

| CPU count | Baseline host peak RSS median | Candidate host peak RSS median |
| --- | ---: | ---: |
| 1 | 341.87 MiB | 345.29 MiB |
| 4 | 463.88 MiB | 461.45 MiB |

## Fixed short-slice workload

`short_slices` keeps one admitted View and Engine, touches 1/8/32 materialized anonymous pages per SVC-terminated CPU slice, and executes about 1,048,576 instructions per sample. It asserts every slice outcome, exact retired count and loaded value. The timer includes CPU reset, run and assertions, but no guest kernel. Four alternating processes; discard sample zero of five, leaving 16 samples per case/arm. Baseline interpreter source is extracted from `df2ce926` with the same new example and release thin-LTO profile. Both micro arms link the current additive memory API; the old interpreter never calls the new scope API. The application baseline is the frozen original runner.

| Read pages per slice | Baseline ms | Candidate ms | Baseline/candidate |
| ---: | ---: | ---: | ---: |
| 1 | 19.374 | 17.354 | 1.116x |
| 8 | 9.236 | 8.792 | 1.051x |
| 32 | 7.433 | 7.208 | 1.031x |

This isolates the unnecessary read-bank flush/refill cost; it is not a syscall-latency or whole-application speedup claim. The structural change remains enabled independently of Node benchmark benefit.

## Validation

- Apple/Linux: 92 interpreter unit tests and 6 integration tests pass. New tests verify repeated same-View read hits, canonical intervening writes, re-admission invalidation, destruction/replacement of the old owner, inactive Engine migration to another host thread, writer count/version retirement and unwind cleanup.
- Memory: Apple 361 / Linux 365 unit tests pass, 3 ignored on each; 7 integration tests pass on each. A new scope test covers unknown/serial providers, separate admitted Views, new ownership epochs, clones and hardware transition.
- Apple differential 154 / Linux native-AArch64 differential 159 pass. Strict all-target/all-feature Clippy passes on both hosts. iOS device/simulator memory/interpreter checks and actual production CLI build pass.
- Initial logs retain a deprecated atomic method spelling (renamed to the toolchain-supported try_update without behavioral change) and a missing benchmark trait import. Passed unit suites were reused; failed example/lint builds and remaining differential checks were completed after the import fix. Only comments and the additional Engine-migration test case changed after the measured CLI build; that targeted test was rerun on both hosts.
- Full unrelated network/graphics/product acceptance was not repeated. No product installation/upload or iPad performance claim.

[Raw samples, scripts, build/test logs, source and binary hashes](interpreter-loans-20261203/manifest.json).
