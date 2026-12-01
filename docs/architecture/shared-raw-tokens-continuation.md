# Shared raw RAM, page observations and native continuation

Implemented 2026-12-01. [Evidence, costs, limitations and rollback](../validation/four-gaps-20261201.md).

## Admission and ordinary bytes

`View::try_shared_raw_epoch` runs at the existing complete idle admission. The
caller controls every root and View, keeps mappings/storage pinned, and permits
only typed atomics and hardware exclusives throughout that cohort. The scheduler
selects it only when every CPU permits raw memory. It creates no coordinator,
thread, polling bus, algorithm lock or stronger ordinary-memory ordering.
Legacy `try_private_epoch` remains available with its original guarded semantics.

Initialized, owned, aligned anonymous RAM can use raw rows across workers in the
same VM. Backed, external/hardware, executable, retained fork, monitored,
uninitialized and uncertain storage keeps the original protocol. Materialization
or changed ownership can qualify at a later admission. A legacy monitor revokes
eligibility through the existing backend epoch. A recycled View must acquire its
own admission; permanent page metadata alone cannot authorize raw access.

Ordinary scalar byte accesses are bounded AArch64 assembly loads/stores, including
interpreter cached rows. JIT uses its existing direct rows. These accesses do not
create Rust guest byte references and do not perform region/version RMWs, fences
or acquire loads. Original quota/readiness checks remain. Cached writable-row
installation acquires one page write capability; eviction, token query, CPU-loan
exit or View destruction retires it. View grants are bounded by its translation
slots, rather than accumulating over the whole working set.

Native memcpy/memmove/fill use preflighted raw ranges and retained allocations;
reverse overlapping copies load a bounded block before storing it. Pure string
and byte comparisons read bounded 8-byte chunks directly. Opaque reference-based
callbacks on raw pages stage private host bytes: up to 4KiB for reads and 8KiB
before/after storage for writes, then changed-run writeback, including unwind.
That fallback has real stack/copy costs. Other providers preserve their existing
protocol. Public MutablePage callbacks also stage after raw admission; raw-mode
internals never manufacture competing Rust slices.

Typed CAS/LSE/futex/allocator operations use actual ARM exclusive transactions,
so competing ordinary stores participate in the same hardware monitor. 128-bit
failed CAS validates its observed pair with successful STXP; LDXP alone is not a
single-copy observation. Opaque once-only atomic callbacks are never retried and
are excluded by the unsafe raw cohort contract. Original futex object locks and
explicit Acquire/Release semantics remain. Each CPU entry issues CLREX, preventing
another task's host reservation from being inherited. Scheduling may cause a
legitimate spurious SC failure; LL/SC progress does not require cross-slice success.

This is an AArch64/compiler contract, not permission to use concurrent Rust
references. Frozen ownership pins addresses; pointer arithmetic stays within the
validated allocation/page extent. Assembly exposes guest memory effects to the
compiler and avoids LLVM reference-based assumptions. Non-AArch64 or unknown CPU
providers keep checked fallback. TSAN was not run and cannot establish correctness
of guest races hidden inside assembly. Tests cover bounded races, monitors, ABA,
loan lifetime, mapping changes, overlap and exact faults; they are not a proof of
all possible interleavings.

## Reliable page observations

`data_page_identity` returns physical identity, observation epoch and retired
write version, or None. It tries the original whole-page guard without waiting;
a live cached writer, external revision, unsupported storage or occupied guard
declines observation. An inline sticky observation is rearmed only under that
original guard. Checked stores mark it using relaxed flag loads/stores. Cached
CPU/native/raw rows publish through one cold begin RMW and two retirement RMWs
(version increment and active-writer decrement), never one counter per store.
The original commit dirty bits are independent and are never consumed by querying.
Serial owned heap is promoted without copying bytes when observation requires it.

Coherent upload remembers a token only across equal Some values before and after
a complete mapped-page fragment transfer. Synchronize likewise rereads after the
merge. Unrelated page writes leave it equal; target writes, COW/remap, read-permission
revocation, live writable loans and uncertain providers invalidate or decline it.
Partial transfers cannot certify an entire fragment. Missing tokens retain word
comparison. A GPU synchronization racing guest writes retains the original Vulkan
host-synchronization responsibility; no snapshot consistency is added.

## Engine-owned continuation

`NativeHandler` explicitly classifies effects. Interpreter stays in one cached
slice/DataTlb loan and FP scope; JIT stays in one borrowed Session and resumes its
existing hot/IBTC lookup. Audited pure catalog functions alone retain qualified
rows. Mutating/unknown calls invalidate operands before effects. Vulkan metadata
op79 writes output and is not read-only. Registry still validates the transport.
Native Rust code executes with the caller's original host FP environment, then
restores guest controls/status on resumption.

Synchronous Registry and GPU completions resume on the same worker. Pending GPU,
video/audio, errors, debugging, profiling and unsupported engines preserve their
original boundaries and exactly-once state. Retirement accounts for HLT only once,
including 0/short credit and pending resume. At most 32 calls execute before the
existing control poll. The JIT still crosses its existing generated-code/Rust
block loop/effect bridge: this is not an all-machine-code tail trampoline or
removal of Registry validation. No service thread or global native-call lock is
introduced.
