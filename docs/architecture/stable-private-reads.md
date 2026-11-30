# Stable software read rows

Memory next-round 2A accelerates `parallel::View::read_array` only after the
existing exclusive or immutable private-epoch admission. Ordinary shared bytes,
backing/permission failures, hardware execution and uninitialized bytes retain
their original access protocol. This is derived translation metadata, not a new
permission or concurrency policy for native functions.

## Ownership and addresses

A View owns its immutable Snapshot and Frame slab (or its retained anonymous
Frame token). The Frame owns ConcurrentPage/MutablePage and their physical byte
allocation. The existing private_access bits admit either a single execution
owner, or immutable read-only pages shared by the complete VM execution set.
Those unsafe admissions already prohibit coordinator bytes/monitor access,
mapping changes, fork or cloning until all admitted Views retire.

On a checked readable, page-contained scalar/array access, a cold qualifier can
cache a software address when all of these hold:

- Original private mode intersects Frame.private_access; no hardware mode or
  active userfault observation, backed-read obligation or Frame error.
- The original Charge is resident and MutablePage is initialized, rather than
  a writable static ZERO address that a later store could materialize elsewhere.
- Existing `private_raw_base(false)` admits stable Heap, Mapped or materialized
  OnceLock bytes. External/hardware providers that do not provide that contract
  decline. No provider's missing proof is replaced with an optimistic pointer.

Steady hits inspect the cached class against the current private mode and copy
one unaligned `[u8; N]` value. They construct no guest slice and do not re-enter
load_frame/guard/note_zero_read. Original checked handling remains on misses;
there are no new ordinary-store counters, barriers, mutexes or worker threads.
Untouched/zero state is not negatively cached, so first checked materialization
can qualify on a later read without adding a per-store invalidation operation.
Stable declines are cached separately for Exclusive and ReadOnly modes.

The worker-only Entry stores `read_data` independently from `cpu`. cpu always
means the original hardware-protected alias. Its hardware accessor reconstructs
the original coordinator Translation using only tag/frame/cpu; read_data cannot
be passed accidentally as NativeOperand's alias or fault-recovery address.
Permission tags retain the original read/write/execute meanings. Extra class and
qualification bits occupy unused low guest-page tag bits (6–9, below 4096).
Bit 10 selects canonical software scalar reads under the original range guard.

## Retirement and changes

Rows belong to one Snapshot generation and one worker-local Cell table. A
Guarded View never uses a private pointer, even when a spare table retains rows
from an earlier private admission. Hardware admission clears the table and resets
private mode. A clone starts its original Guarded ownership.

The existing tlb_epoch checks clear recycled rows on mapping/permission/COW,
anonymous-frame retirement and physical replacement. `update_parallel_snapshot`
invalidates that epoch before replacement; retired mappings invalidate before
remove_frame. Content-only direct reuse requires `direct_matches`, retaining the
same canonical allocation. Other content refreshes write the retained allocation;
an unmaterialized address was never cached. Hardware storage transfer requires
all Views quiescent. `prepare_hardware` invalidates coordinator mappings and
advances the cached Snapshot TLB epoch before transfer. This retains spare table
allocations, clearing old rows at reuse; a nonunique metadata-only Snapshot
discards its spare tables instead. No per-read lifetime check is added.
These are existing cold boundaries, not new per-access synchronization.

Tests cover initialized pointer/alias separation, zero-to-resident transition,
read-only peers, unaligned and cross-page output, hardware admission reset,
joined permission change, COW replacement with the child's old bytes retained,
and cold row retirement checked before changing Registry mode, followed by a
real hardware export and reads through the original hardware borrow gate. The
export itself uses the required hardware-mode Snapshot to retire protected CPU
aliases as well; direct SharedPage export with live Frozen aliases is invalid.
Existing full native-code memory regressions remain active. These tests support
the stated lifetime conditions; one successful run is not the justification for
unbounded host-memory access.

## Configuration and costs

`TRAMES_MEMORY_FAST_PATHS=0|off|false` disables this optional qualification. The
coarse value is parsed once and captured in new snapshots; ordinary loads do not
parse environment text. Track 6 integrates the environment-file flag migration.
The disabled setting keeps the row representation; exact layout rollback is a
selective source revert with paired product pins, not a disk/data migration.

Coordinator Translation remains **24B**. Only View Entry grows **24 -> 32B**:
+16KiB for the default 2048 software slots per active/spare table; +2KiB for the
existing 256-slot hardware table, although hardware never uses read_data.
Configured 256/512/1024/4096 software slots cost +2/4/8/32KiB respectively. The
existing pool's maximum 64 spare tables can therefore retain **1MiB additional**
at default software capacity, separately from active Views. The cold snapshot
has one new boolean; padding is not separately attributed. None of these are
claimed as measured process RSS. The qualifier and larger rows can cost work on
cold or declining accesses; fixed-work results and misses remain in the receipt.

## Guarded software scalars

The old B3 workload keeps RW/Guarded Views; it does not perform private-epoch
admission. Therefore private cached addresses alone cannot accelerate it.
On ordinary software 1/2/4/8/16-byte reads, a paid translation can instead copy
canonical initialized Heap/Mapped/materialized-Zero RAM under the **same exact
original region guard**. The cold software tag excludes hardware execution and
backed-read obligations after the original permission/error checks. No duplicate
permission/error check or quota load is added on each hit. Protected aliases
remain the NativeOperand path and the fallback for unsupported providers.

The canonical guarded read uses exact-width AArch64 inline asm (ordinary ldrb,
ldrh, ldr or vector ldr), not a Rust/LLVM concurrent guest load or guest slice.
Only the private host output is constructed as a Rust value. x86/other hosts
keep the existing raw copier's platform contract. Uninitialized, external and
hardware providers retain their original fault/borrow boundary. This removes a
software CPU-alias helper call and separate data-TLB address, **not** the region
RMWs; shared lock false sharing and zero-RMW work remain separate 2B phases.
Some unsupported mixed-provider reads can attempt the guarded classification
before falling back; this is not claimed to have zero overhead for all providers.
