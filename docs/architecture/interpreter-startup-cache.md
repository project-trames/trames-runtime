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

Cold decoding asks `CpuMemory::fetch_instruction_words` for at most 16 words,
bounded by the same page and the next already-decoded slot. The default provider
fetches only the reached instruction. Memory opts into a prefix only for
non-writable, unbacked resident code with no active userfault handling. A software
View can also batch normalized file-backed code: the canonical reached-page
operation loads and charges that page, then copies initialized bytes using its
existing storage guard. Writable code, hardware Views and userfault-controlled
providers retain single-word fetches. Execute-only pages need execute permission,
not an added read permission. No raw guest byte loan escapes the fetch.

Decoding stops at control flow or a generic fallback, even if the fetched prefix
contains additional words. Predecode neither retires instructions nor performs
their data accesses; precise budgets, faults and native-stub authorization stay
with execution. Canonical code identity checks invalidate prefetched words after
publication/remapping. `DecodeStats.instructions` counts decoded words, including
ones not yet executed, and must not be interpreted as retired work.

A conservative compact tag filter avoids expanding/repacking neighbors for which
none of the existing fusion rules can apply. Adjacent batch words reuse the
previous decoded form; actual fusion uses the original detailed rules. Unknown
providers and live Memory backing callbacks keep their exact one-word behavior,
including callback counts and reached-PC failures.

The `cache-stats` compile feature prints per-DataTlb clear calls, cleared rows,
admission attempts and unstable exported-page counts on destruction. It adds no
counters or logging in normal production builds. For the iPad CLI diagnostic:
`cargo build --release -p trames-cli -p trames-cpu --bin trames-run --features trames-cpu/cache-stats`.
Normal CLI `--metrics` already reports decode lookups, misses and instructions.

Cross-syscall data loans are deliberately unchanged: the Memory/View owner can
retire storage at slice boundaries, even if guest mapping/permission versions
look unchanged. Retaining them requires ownership guarantees as well as mapping
versions. Backed-file loans remain checked because residency/EOF/accounting also
matter for read-only pages. These remaining costs are not claimed as solved, and
a benchmark's lack of gain is not a reason to leave structurally unnecessary
invalidation in place. See the [bulk decode validation](../validation/interpreter-decode-20261203.md)
for the incremental application and fixed-work measurements.
