# Interpreter working sets and page transfers

The code cache has 2,048 two-way slots per execution worker (previously 128).
Slots and replacement metadata allocate on first use; decoded pages allocate only
when touched. The bound is about 40 MiB of compact instructions/original words
per fully populated worker, plus boxes and metadata. Idle CPUs and fork clones
carry no replacement array or decoded working set. Address-space/code identity,
page identity, execution options and generation wrap retain their prior checks.

An aligned cross-page branch now settles its old instruction trace and performs
a 32-entry hot-slot lookup inside `tail_boundary`. The local table stores only
slot indices, not persistent CodePage pointers. Every hit checks the page base
and canonical instruction identity, derives a fresh page pointer, and updates
replacement metadata; a miss calls the original full cache lookup. The provider
vtable gains one page-lookup callback. Flags stay in the tail-call arguments instead of publishing
to Cpu and reconstructing them at every page crossing. Identity and execute
permission checks are still performed; this is not an unchecked guest-address
pointer table. Exact credit, cooperative boundaries, alignment faults and code
publication retain their previous behavior.

`State` borrows the worker Cache and holds a temporary pointer to its current
CodePage allocation. All raw row pointers used by a trace belong to that page.
Before a cache lookup can replace it, the trace is fully counted; after lookup,
only the newly returned page/generation and newly derived row pointer are used.
Neither an old row nor an old trace start is dereferenced or subtracted after a
page switch. Decode/checked callbacks are synchronous. No pointer or reference
escapes `run`; no guest memory lifetime is extended. The million-cross-page
small-stack test checks the explicit-tail-call path, in addition to existing
permission, replacement, exact-budget, publication and provider-switch tests.

A frozen provider's writable unmaterialized zero page is not installed in DataTlb.
It stays on canonical checked accesses until storage is stable. This avoids
revoking unrelated stable loans. The provider's frozen eligibility is retained
separately from current rows, so a full revocation does not force empty-table
clears at every following checked access. Unfrozen Memory providers retain their
original short-lived loans. The declined-export cache has 32 direct-mapped tags
per direction; it caches eligibility, never an access result or permissions.
Every declined access still executes the canonical operation.

Cold decoding still fetches only the reached instruction. A conservative compact
tag filter avoids expanding/repacking neighbors for which none of the existing
fusion rules can apply. Actual fusion still uses the original detailed rules and
only reached words. Native-stub authorization remains unchanged.

The `cache-stats` compile feature prints per-DataTlb clear calls, cleared rows,
admission attempts and unstable exported-page counts on destruction. It adds no
counters or logging in normal production builds. For the iPad CLI diagnostic:
`cargo build --release -p trames-cli -p trames-cpu --bin trames-run --features trames-cpu/cache-stats`.
Normal CLI `--metrics` already reports decode lookups, misses and instructions.

Cross-syscall data loans are deliberately unchanged: the Memory/View owner can
retire storage at slice boundaries, even if guest mapping/permission versions
look unchanged. Retaining them requires ownership guarantees as well as mapping
versions. Backed-file loans remain checked because residency/EOF/accounting also
matter for read-only pages. Bulk speculative decode is not introduced; an
immutable page-fetch contract would first have to preserve fetch failures,
publication and provider side effects. These remaining costs are not claimed as
solved, and a benchmark's lack of gain is not a reason to leave structurally
unnecessary invalidation in place.
