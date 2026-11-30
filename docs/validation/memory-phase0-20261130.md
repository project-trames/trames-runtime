# Memory acceleration Phase 0 — 2026-11-30

Baseline Runtime: `20cb7ed2acd38a09388eb8df28c36db4052b27bd`. Both hosts are
AArch64 on the same physical Mac: macOS uses 16,384-byte pages, Linux VM uses
4,096-byte pages. Linux and Apple cohorts run sequentially with no concurrent
builder or test. These are host memory costs, not physical iPad measurements.

## Scope and reproducibility

Before changing memory code, build/freeze/run private-memory, shared-readonly,
shared-memory (128 MiB) and reclaim-footprint on both hosts. All eight runs pass;
private/readonly examples retain their three alternating fixed-work repetitions.
Reclaim retains one host granule in each of 64 arenas: final-cycle guest resident
bytes are 1,048,576 Apple/262,144 Linux, then zero after complete unmap. The existing
Apple shared-memory example has no smaps report; reclaim uses actual
`ri_phys_footprint`, avoiding RSS summed across aliases.

The new manual `memory-hot-bench` requires Cargo feature `bench-internals`, which
implies native-code and is off in production defaults. There is no timing gate.
Its only default-build change extracts the identical inline signal-window
membership expression for reuse; lookup algorithm and ordering remain unchanged.
Manual helpers clear only a View's derived CPU-alias cache field, expose private
qualification, and inspect the real private_run path outside timed regions.
No ordinary access counter, flag branch, lock or service is added to production.

Run, for example:

```sh
cargo build --release --locked -p trames-memory --features bench-internals --example memory-hot-bench
./target/release/examples/memory-hot-bench b1
./target/release/examples/memory-hot-bench b2
./target/release/examples/memory-hot-bench b3
./target/release/examples/memory-hot-bench b4
./target/release/examples/memory-hot-bench b5
```

B2 defaults to 10 million reads plus 10 million writes for RW modes; ReadOnly has
10 million reads and an untimed rejected-write probe. B3 has 2 million reads per
worker across 2,048 pages; B4 has 1 million read/write pairs per worker on distinct
64-byte lines of one shared page. Their optional second argument changes iteration
count. Each case runs in a separate process for four fixed-work cohorts.

B1 publishes a 16 MiB lazy anonymous View before touching all pages in permuted
order, then checks sequential exports and an 8 MiB raw copy. Source remains idle
through the exclusive epoch. The copy callback counter is diagnostic, untimed;
qualification inspects production private_run and actual callback count confirms
its chunk geometry. No guest byte slice is manufactured over concurrent storage.

B2 verifies actual page qualification (Guarded=0, Exclusive=1, ReadOnly=2), rather
than merely setting a View mode. It forces the populated single-page translation's
cpu pointer to zero once, before timing, and asserts it remains zero afterward.
All source/private lifetimes and the complete immutable View set remain valid.

B5 owns 1,024 real PROT_NONE CpuMappings (1 GiB sparse VA), plus 4,096 real static
image loads with registered local RET recovery sites. Static signed-image code
avoids dynamic executable mappings on Apple. Loads/faults preserve Rust stack
frames. Lookup hits/misses and 128 actual recoverable faults are timed separately.
The extra 64 KiB instruction image and diagnostic metadata exist only with this
manual feature; actual signal diagnostics currently support AArch64.

## Four-cohort baseline medians

| Metric | Apple 16 KiB | Linux 4 KiB |
| --- | ---: | ---: |
| B1 protected native exports | 0 / 4,096 | 4,096 / 4,096 |
| B1 existing interpreter software exports | 4,096 / 4,096 | 4,096 / 4,096 |
| B1 qualified private_run bytes / 8 MiB | 0 | 8,388,608 |
| B1 actual raw-copy callbacks | 2,048 | 8 |
| B1 longest private run | 0 | 1,048,576 bytes |
| B2 Guarded, M operations/s | 91.878 | 88.518 |
| B2 Exclusive, M operations/s | 99.104 | 99.236 |
| B2 ReadOnly, M reads/s | 159.962 | 159.520 |
| B3 1 worker, M reads/s | 51.069 | 24.082 |
| B3 4 workers, M reads/s total | 66.036 | 40.590 |
| B4 2 workers, M operations/s total | 29.965 | 22.482 |
| B4 4 workers, M operations/s total | 41.416 | 31.344 |
| B5 dynamic site hit, ns | 0.603 | 0.583 |
| B5 dynamic site miss, ns | 323,891.926 | 391,914.028 |
| B5 window membership hit, ns | 533.846 | 547.941 |
| B5 window membership miss, ns | 8,765.590 | 10,668.671 |
| B5 complete recoverable signal fault, ns | 2,272.954 | 1,119.277 |

The input predates Interpreter Phase 1: private_raw_base/interpreter_page already
provide software-qualified pages independently of protected aliases. Their 100%
Apple hit rate does not imply NativeOperand alias protection or mapped run
coalescing; the latter paths still show the 16 KiB degradation. Preserve this
capability distinction in Phase 1 instead of relabeling software pointers as
hardware-guarded aliases.

Dynamic sites already hash successful lookups, but find_site scans the entire
1,048,576-entry table on a miss because retirement clears collision-chain holes.
Window membership still scans its 32,768-slot table. These measured miss costs
and B3/B4 scaling are baseline bottlenecks for later phases. The <50 ns lookup
target is separate from kernel signal delivery; this phase claims no optimized
throughput or completed performance gate.

## Checks

Apple: 301 memory unit passes/3 ignored, plus 2 and 4 integration passes. Linux:
305/3 plus the same 6 integration passes. Both manual benchmark Clippy checks
with -D warnings and production-default memory builds pass. All B1–B5 cases
verify data/counts/permissions, including real signal recovery. Caller APIs,
production feature defaults and platform dependencies are unchanged, so Phase-5
product/iOS checks are reused; paired Runtime pins still advance together.
Raw logs, scripts, source checksums, ELF hashes and four-cohort samples accompany
this receipt. Every later memory phase compares against these frozen workloads.
