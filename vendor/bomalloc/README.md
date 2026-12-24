# bomalloc

An experimental Rust allocator for hosted runtimes and kernels. The first crate,
[`bomalloc-core`](crates/bomalloc-core), is `#![no_std]` and has no runtime
dependencies. It can run before a global allocator exists.

## Hosted Rust and C

```rust
#[global_allocator]
static GLOBAL: bomalloc::BoGlobalAllocator = bomalloc::BoGlobalAllocator;
```

The [hosted crate](crates/bomalloc) uses per-thread leases over a single
arena, backed by Darwin VM, anonymous Unix mappings or VirtualAlloc2.
Use `GLOBAL.flush()` before a long park and `GLOBAL.collect()` under memory
pressure. The explicit `Arena::new(OsSource, limit)` interface supports
independent limits. Allocation during TLS teardown uses the same arena.

On Linux with 4 KiB pages the hosted allocator can request transparent
huge pages during sustained small-object growth. It checks residency of
the preceding segment and leaves at least one mapping unhinted after
seven consecutive hints. The large-run cache samples a 64 KiB boundary
unit on growth. One dense observation permits a hint inside the next run,
and two can extend it over the remaining unused space in that region.
A change from dense to sparse writes can still increase RSS. See the
[Linux experiment](benchmarks/lab.md#linux-mapping-density).
Use `default-features = false` for the hosted Rust or C crate to omit the
`linux-thp` feature. Explicit `Arena<OsSource>` instances use ordinary mappings.

The hosted allocator uses `Arena::local_buffered().with_page_reserve()`.
The base cache holds up to 1600 KiB of objects across size classes and
ordinary page runs up to 128 KiB. Runs above 64 KiB pay for their first
slot from the growth budget. Repeatedly drained page lists can share up
to 2 MiB more per thread (3648 KiB total). Explicit buffered locals
keep the base limit unless opted in. A few objects can pin more backing,
so flush before parking. See the [paired measurements](benchmarks/experiments/refill/README.md).
`Arena::local_batched()`
coalesces remote returns targeting one 64-bit word, up to 16 blocks or
16 KiB. The release operation leaves the payload untouched. Plain
`Arena::local()` keeps the smaller lease array and publishes remote
returns immediately.

Collection advises whole idle slices inside pinned segments. It cannot take
another active thread's leases. After sustained pooled frees without a
refill, the hosted allocator can also collect during deallocation. Disable
this per thread with `GLOBAL.set_thread_automatic_collection(false)` or
`bo_thread_set_automatic_collection(0)` when release latency is critical.
Explicit arenas enable this behavior with `Local::with_automatic_collection()`.

Hosted large allocations above 1 MiB through 16 MiB with at most 4 KiB
alignment reuse runs inside up to eight lazy 31.5 MiB regions. One
region (31.5 MiB) can stay mapped after the last large return. The cap
applies only to this cache. When busy or full, independent mappings
still serve requests. `GLOBAL.reserved()` includes entire regions even
when partially used.
`GLOBAL.collect()` releases empty regions and advises idle groups.
For repeated requests above 16 MiB through 64 MiB aligned to at most
4 KiB, the hosted heap may hold one more mapping of up to 64 MiB plus
a 4 KiB prefix. The first return releases the mapping. The next ordinary
backing request or explicit collection drains this spare.
`Arena::new(OsSource, limit)` bypasses this cache for exact backing charges.
See the [retention policy](docs/ownership.md#retention-policy) for details.

`cargo build --release -p bomalloc-ffi` produces shared and static libraries.
The [C header](include/bomalloc.h) defines a prefixed version 2 ABI. C
allocations store the requested size and alignment in a private prefix,
with padding for over-alignment. Never mix them with libc or Rust frees.
Run `checks/abi.sh` on macOS or Linux for the C integration test.

## Performance

The [55-case comparison](benchmarks/results/README.md) includes Rust
and C allocation, cross-thread frees, whole-program Rust applications,
SQLite, sampled tail latency and memory retention. The [tables](benchmarks/results/tables.md)
include every throughput case. Open [the offline chart](benchmarks/results/index.html)
from a checkout to change the platform and comparison allocator.
The [six-way ARM64 comparison](benchmarks/results/six.md) reruns all 55
cases with snmalloc and rpmalloc alongside bomalloc, mimalloc, jemalloc
and the system allocator.

Four-worker mixed allocation reached 1.65–2.73× mimalloc throughput
and 1.68–2.38× jemalloc throughput across the four measured hosts.
Recursive trees favored mimalloc on three hosts, as did sampled
four-worker p99.9 latency. Results depend on the workload, CPU and
operating system.

The [address-space experiment](benchmarks/experiments/address.md)
spreads a fixed 128 MiB of writable segments across as much as 1 TiB
on macOS, Linux ARM64, Linux x86-64 and Windows x86-64. In these trials
the median paired change in allocation time for 64 B and 4 KiB objects
stayed within 2% on every host. Mapping and read costs varied more.
A separate trial compares sparse writes to single large allocations across the
four allocators. See the [Linux policy measurements](benchmarks/experiments/mapping.md)
for the cost of hinting dense runs and [reproduction guide](benchmarks/README.md)
for the measurement boundaries.

The separate [Trames hosted trial](benchmarks/trames/README.md) installs each
allocator under the same pinned `trames-memory` code. It covers sparse
address spaces, anonymous remapping, fork and cross-thread child teardown.

## Try the core

```sh
cargo run --locked --example handoff
cargo test --locked
rustup target add aarch64-unknown-none-softfloat x86_64-unknown-none
checks/freestanding.sh
```

The [handoff example](crates/bomalloc-core/examples/handoff.rs) uses the system
allocator as a test source. An embedding supplies its own `SegmentSource`
and shares one `Arena` between workers. Keep a `Local` per execution context
and flush it before parking. A worker can release objects from a different
worker in the same arena. Dropping a local relinquishes its leases.

The [static grant test](crates/bomalloc-core/tests/reuse.rs) alternates one
backing allocation between two arenas, overwriting the header after each
return. The freestanding script links the same exercise for ARM64 and
x86-64 without a global allocator. These files test linking only. The host
test harness executes the exercise.

## Page storage and placement

`Arena::try_zeroed_pages(count, align)` returns an owned [PageRun](crates/bomalloc-core/src/run.rs).
Both arguments are in units of 4 KiB. The run dereferences to a byte slice
and can split at page boundaries. Each piece releases independently without
writing a free-list link to the pages. The embedding still owns any device
pins, mapping lifetime and physical contiguity requirements.

A scheduler can supply a logical domain with `Local::set_locality`,
`Arena::try_zeroed_pages_in` or `GLOBAL.set_thread_locality`. In C,
`bo_thread_set_locality(-1)` clears the preference. Switching domains
flushes that context. A custom source can implement `acquire_segment` to
choose backing. The [placement policy](docs/ownership.md#placement)
allows fallback across domains and leaves physical placement to the source.

## Layout

| Request | Storage |
| --- | --- |
| Size and alignment at most 4 KiB | 48 size classes, one 32 KiB slice per lease |
| 4097–4608 B, alignment up to 512 B | Seven 4608-byte objects per 32 KiB slice |
| Remaining requests up to 1 MiB in both size and alignment | Contiguous 4 KiB logical pages |
| Larger size or alignment | Direct source allocation with the original layout |

Zero-size requests return `None`. Each pooled segment is 2 MiB aligned and
2 MiB long. Slice zero contains metadata, leaving 63 slices or 504 pages for
objects. A 4,609-byte allocation occupies two pages. Logical pages carry no
implicit promise of physical contiguity or OS-level discard.

The arena limit counts bytes requested from the source, including idle pooled
segments. Use `Arena::collect` to release empty segments. Direct allocations
must be explicitly freed. All pointer lifetimes end no later than arena drop.

## Status

The library is opt-in. It does not change Trames or own guest frames. The core implements
exclusive small-object leases, remote publication, adoption of unleased
slices, bounded backing charges, and cooperative reclamation. It does not
yet implement automatic hardware topology discovery.

Read [the ownership protocol](docs/ownership.md) before implementing a
source or changing synchronization. In particular, a busy directory shard
can cause a transient allocation failure under a tight limit. The measured
workloads do not establish production readiness.

The [segment fill diagnostic](docs/scaling.md) measures allocation cost as
the working set grows and records the first page-search comparison.

## License

Available under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
