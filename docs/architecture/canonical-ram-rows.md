# Canonical RAM rows and shared raw audit

Next-round Memory 2B-2 reuses the existing 32B View row's independent read_data
address for qualified region-owned software RAM. Protected cpu aliases remain a
separate address class, never substituted into NativeOperand or fault recovery.
Coordinator rows remain 24B; no new per-page/table field is allocated.

## Geometry, ownership and steady access

A checked paid software row can qualify initialized Heap, Mapped or materialized
Zero RAM under **its actual touched region mask**. One nonempty mask prevents a
full storage transfer; qualification must not acquire an entire page because a
native callback may already own another disjoint region on that page. Pending
zero/source materialization is not cached as a permanent unsupported provider.
Constants, external/hardware and unsupported providers keep original paths.

The canonical pointer is pinned by Snapshot -> Frame -> ConcurrentPage ->
MutablePage. Mapping/permissions/COW/physical replacement invalidate recycled
rows before replacing ownership; cold hardware admission retires read addresses.
Read permission/error/initial residency checks remain in original row fill.
Stores retain the original **fresh write_ready check under ownership**: fork can
revoke write admission on a retained View without relocating its physical bytes.
Executable stores keep code publication and their original slow boundary.

Canonical hits read/write exact widths with ordinary AArch64 asm. They still
acquire/release the original byte regions, or use the existing exclusive/immutable
private epoch. No guest slice is formed by these scalar loads/stores or ordinary
read_fragment/write_resident_fragment copies. Hardware copies still enter their
original gate, and source/destination caller borrows retain original ownership.
No global function lock, new service thread, per-store counter or fence is added.

Explicit Frame rows now use the same tagged pointer token as anonymous Frames.
Slots reserve each 256-element Vec chunk once, never push it beyond that capacity;
root Vec growth cannot move its Frame buffers. Live Views pin Snapshot; joined
swap/pop/replacement invalidates the epoch before old rows can be reused. The
existing decoder retains its index alternative internally. Only the worker row
uses this token; hardware accessor methods consume cpu/tag, not a coordinator
frame index. Coordinator numeric IDs, MMU mappings and dirty root_frame IDs stay
unchanged. No new native/coordinator address policy or untrusted pointer source.

## Cached physical backend without ordinary metadata probing

Worker-only tag bit 3 (unused BACKED in these hardware accessor methods) caches
the immutable word/stripe backend. Canonical scalar access does not load/test the
cold Option on every acquisition. Existing bit 11 marks canonical geometry;
private read classes retain their separate mode bits. Deferred sources refresh
the backend from the actual loaded page at canonical qualification: a row filled
before loading cannot assume a word domain for an already-striped provider page.
A retained negative test without this refresh bypasses a held stripe, and passes
with the refresh; the owner uses no guest slice or mutation. All extra flags are below
the 4KiB page tag. No additional row/header bytes or per-access epoch load.

Promotion still occurs only at the original complete idle admission. Each newly
promoted physical private page clears only its matching cells across admitted
Views, not whole 64KiB tables. One cold derived TLB epoch change retires older
spare tables, and active Views are retagged before dispatch. A physical page's
original uniqueness proof excludes foreign Snapshot/byte owners that could keep
an old lock address. Already-striped pages remain immutable across later sharing.

The existing u64 TLB epoch becomes AtomicU64 without size growth. Ordinary access
never reads it. Snapshot construction/spare-table admission use relaxed loads;
complete idle promotion uses one relaxed load/store, **no RMW/fence**. Unique
joined mapping edits use get_mut; wrap clears the spare pool. The unsafe cold
admission contract, not a stronger guest memory order, supplies serialization.
Tests exercise active and older spare rows: a cached read cannot finish while a
raw region owner holds the actual backend. The test owner creates no guest slice
or mutation, even in a hypothetical incorrect implementation.

## Opaque atomics, canonical native ordering and remaining references

Generic atomic_update callbacks execute once on a private <=16B host buffer,
while the original complete region/hardware guard stays held. The original zero
materialization occurs before callback. Writeback preserves successful stores,
partial changes before panic, and byte effects even if a callback returned an
inaccurate false flag; the flag's original metadata behavior is unchanged.
The temporary and its before-image are fixed stack arrays; no heap allocation.

Native cpu_atomic_chunk is different: actual LDADD/CAS/ordered instructions must
target canonical RAM. It retains the original in-place guarded callback, as do
ordered/exclusive adapters. A hardware instruction on a temporary does not by
itself establish canonical publication ordering. The code uses a compile-time
choice; no new runtime branch or ordinary-data fence. An address-identity test
asserts that an operation reported as direct really receives canonical memory.
Interpreter/software atomics keep their existing explicit before/after fences.

The following original reference boundaries remain and **prevent unleased raw
RW admission**:

| Owner | Remaining boundary |
| --- | --- |
| parallel/access.rs | exclusive read/write callbacks; ordered/native atomic callback; arbitrary cpu_read_chunk/cpu_write_chunk |
| parallel/native.rs | native read chunks/pairs, fill/copy callbacks and output callbacks |
| MutablePage public API | arbitrary with_read/with_write callbacks and provider/hardware/export gates |
| Native algorithms | strings/numeric/stream projection callbacks can process an entire logical page; private raw-copy callbacks can be 1MiB, not uniformly <=16B |

A global conversion of arbitrary callbacks into copied snapshots would introduce
extra allocation/copying and could break pointer/ordering/partial-effect contracts.
This phase does not add that overhead solely to enable an unproven raw mode.

Removing these references alone is also insufficient. Suppose atomic_update
reads 0 for Add(1), an ordinary unleased store writes 100, then the callback writes
1. Neither legal atomic ordering yields final 1 (Add first -> 100; Store first ->
101). A CAS retry needs a repeatable pure operation; the public callback is FnOnce
and can have once-only host effects. Repeating it or inventing a guest race error
would violate the API and CPU model. A slice_active flag without entry RMW cannot
close the read-zero/enter race, and does not solve this atomic counterexample.

**No new provider is admitted to unleased zero-RMW shared RW in 2B-2.** All normal
shared scalar/store/atomic actors retain the same regions, and existing bounded
shared_native_batch still owns its actual ranges once per batch. General CFG
lease expansion belongs to JIT 3.5D; within such a bounded qualified lease, raw
instructions can avoid per-access RMW without conflicting with callbacks/atomics.
Typed hardware atomic operations plus complete retirement of opaque reference
capabilities are required before broad unleased RW could be enabled. This remains
an explicit unimplemented portion, not a TSan pass or a relabeled performance pass.

## Configuration and costs

The cold coarse memory flag disables canonical scalar row qualification. Core raw
bulk transport, once-only generic atomic staging and pointer-token representation
remain; disabling is not a byte-for-byte source rollback. Track 6 integrates file
flags. Selective source/pin rollback has no persistent data migration.

Rows/header remain 32/168B from earlier phases. Cold qualification pays one exact
region guard and geometry match per filled supported row, then skips repeated
slab/provider/hardware/Bytes lookups. Pending zero can retry on later reads;
unsupported providers decline to the original boundary. Promotion invalidates
only affected active cells, while unused old spare tables clear on later reuse.
Generic opaque atomics add <=16B read/writeback plus a 16B before-image and stack
state; native ordered atomics avoid that staging. Compiler/text/RSS, original and
admitted fixed-work metrics, losses, TSan limitations and rollback are recorded
in the phase receipt, without claiming zero overhead or blanket zero RMW.
