# Memory acceleration Phase 2 — 2026-11-30

Continues Runtime `1513707d47cfbf66910f0cd43cc1ea44d23b10cd`. Fixed operands
reuse their first checked translation; exact fault registries avoid unconditional
full-table scans. No new ordinary guest-access counter, lock or barrier is added.

## Implementation

View operand translation requires VALID plus the requested access bit. Protected
stores require writable, resident and non-executable translations before entering
assembly. This fixes cached read-only aliases faulting before reporting Permission,
and prevents a write-only cached row from admitting a guest read on permissive
host protections.

Single-page View read_array/write_array reuse the resolved Frame directly for
software fallbacks, including non-scalar array lengths. Read loading, backing
charges and zero-read accounting remain. Writes reuse resident admission while
rechecking write_ready (fork can revoke admission); backed/deferred sources keep
loading and write-charge checks. Region ownership, hardware raw access, dirty
publication, code epochs and exclusive invalidation retain the original protocol.
Zero-length and cross-page operations keep their existing validation semantics.
Serial Memory arrays also reuse the first translation instead of unconditionally
repeating access_translation/page_for_access. Cold descriptor materialization and
MMU alias retirement can replace anonymous frame IDs, so their required refresh
remains; this phase does not promise one lookup through a mapping mutation.

NativeCodeFixups records a historical MAX_PROBE before publishing each real PC.
Lookup searches only that distance. Retired slots still clear to zero; colliding
live entries behind holes remain discoverable without tombstones. Registration
finishes before owner-thread native execution; publication/owner lifetime remains
the original contract. The bound does not shrink or add work to guest stores.

Window registration hashes the first 1MiB address chunk, records its historical
probe bound and publishes a 512-byte no-delete address filter. A <=1MiB unaligned
range can start in the queried chunk or its predecessor; contains checks both
hash probes and exact interval membership. Larger NativeOperand ranges keep the
exact high-water interval fallback while such owners are live. This goes beyond
a high-water-only implementation: hashing avoids scanning 1,024 active windows
on an ordinary hit. No aligned-base assumption is made for arbitrary native ranges.

The linker scalar fixup section is copied/sorted once before signal installation;
recovery uses binary search. The uninitialized test path retains the linear oracle.
The signal handler allocates nothing, takes no lock, and only reads published
immutable storage/lock-free atomics. Native instruction/guest recovery and previous
host signal forwarding remain unchanged.

## Matched measurements

Four alternating baseline/candidate cohorts per case, separate processes, Linux
then Apple, with no builders running. Baseline and candidate are frozen ELFs;
raw samples, commands, hashes and paired medians are in the adjacent receipts.
B2 forces cpu == 0 and checks the actual private qualification in each mode.

| B2 mode | Apple Mops/s before → after | Time reduction | Linux Mops/s before → after | Time reduction |
| --- | ---: | ---: | ---: | ---: |
| Guarded | 91.611 → 132.986 | 31.1% | 88.658 → 123.101 | 28.0% |
| Exclusive | 99.067 → 147.391 | 32.8% | 98.277 → 145.339 | 32.4% |
| ReadOnly | 157.851 → 185.331 | 14.8% | 156.065 → 183.534 | 15.0% |

The 30–45% B2 goal passes Apple Guarded and both Exclusive cases, but misses
Linux Guarded and both ReadOnly cases. No aggregate pass is claimed.

| B5 measured operation (ns) | Apple before → after | Linux before → after |
| --- | ---: | ---: |
| Native site hit | 0.634 → 0.676 | 0.666 → 0.713 |
| Native site miss | 330,928 → 1.871 | 399,057 → 1.953 |
| Window hit | 551.811 → 1.288 | 564.597 → 1.433 |
| Window miss | 8,925.390 → 0.885 | 11,007.276 → 1.104 |
| Actual recoverable signal roundtrip | 2,346.840 → 1,778.809 | 1,152.563 → 581.086 |

All four registry lookup medians are below the 50ns goal in this cohort. Kernel
signal delivery itself remains hundreds/thousands of nanoseconds; it is a
separate operation. Sub-nanosecond differences should not be treated as precise
hardware instruction costs. The extra dynamic-site bound load has a small hit
cost while removing the former 24MiB miss scan.

B1 remains 100% bounded private exports and eight callbacks per 8MiB raw copy.
B4 throughput ratios are Apple 1.422x/1.059x and Linux 1.674x/1.258x for 2/4
workers; Phase 4's 3–6x objective is still pending. B3 throughput ratios are
Apple 0.958x/0.968x and Linux 0.962x/0.990x for 1/4 workers: a measured additional
1–4% regression. Its cause is not yet isolated; both arms already use Phase 1's
mapped allocation policy. Do not attribute this comparison to switching heap
storage. The planned TLB/cache miss work follows in Phase 3.

## Costs and remaining limits

The 24MiB site array and 512KiB window/length arrays retain their sizes. New
process metadata is the 512-byte filter, several atomic words and a sorted copy
of nonzero linker pairs (16 bytes each, allocated once during installation).
The manual Apple ELF's linker section is 112 bytes including its zero sentinel.
Registration adds a few cold atomic updates and filter bits for covered chunks;
very large ranges saturate the filter instead of looping over unbounded chunks.

Historical probe bounds and filter bits are not reset on retirement. Heavy table
occupancy or lifetime churn can enlarge probes/saturate the filter. An active
>1MiB native range can still require the high-water linear fallback for its
interior/misses; hashing does not establish a constant bound for every possible
interval. A fully indexed arbitrary-interval registry is not implemented. These
limits do not add per-load/store defenses, new threads or a resource service.
These are internal algorithm/permission fixes, without a new host configuration
switch. Phase 1's optional allocation/export switches remain available.

## Validation

Apple memory: 311 units pass, 3 manual ignores, 6 integration passes. Linux:
315 units pass, 3 manual ignores, 6 integrations. Interpreter: 83 each. Apple
JIT integration: 154; Linux explicit native JIT: 136 units (4 manual ignores)
and 159 differential tests with TRAMES_JIT_STATS=1. Strict library Clippy passes
for memory/interpreter/JIT on both hosts. Added regressions cover read-only alias
zero unintended signals, a deliberate positive-control recoverable signal,
write-only cached read rejection, small-window cross-chunk/hash-hole lookup,
arbitrary long ranges, all exact linker fixups, and dynamic site collision/deletion.

All eight original example runs pass, including physical reclamation. Both iOS
SDK targets, root FFI, Mac, Linux and Android product checks pass. Later added
tests do not change production code; unchanged caller checks are reused. No
unrelated CPU/network/graphics acceptance or unchanged GPU fixtures are rerun.
