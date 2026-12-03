# Ordinary read observations

A reached ordinary CPU read may observe guest bytes without acquiring the
writer's region mask. Permission, EOF and residency checks retain their original
provider behavior. Ordered loads, atomic operations, reservations and byte writes
retain their original protocol; this capability grants no write access and never
touches monitor metadata.

`SharedPage::read_descriptor` registers a stable initialized Heap, Mapped or
materialized Zero allocation under the existing full region mask. It creates a
descriptor only when a reader actually needs it. A View owns the descriptor Arc
for its lifetime, including unchanged repeated admissions; its Frame retains the
original SharedPage. Scope validation still guards every cached reader row. Cached
reader entries contain only an inert pointer into that View-owned lease. The
ordinary operand uses an exact-width AArch64 asm load and no Rust guest slice,
allocation, reference-count RMW or lock operation. Existing exclusive/raw readers
keep their original path and need no descriptor.

Storage replacement is different from byte mutation. Hardware export holds the
original full region mask, moves the old Bytes owner into the old descriptor and
publishes a successor with OnceLock. In-flight observations keep their exact old
allocation alive; future observations follow the successor and fall back to the
original hardware host-access gate. The Page retains only the current descriptor;
old storage is freed after the last old View lease retires. A terminal gated
successor is reused on later hardware rebindings, so the chain has at most two
nodes and does not retain a series of old VMs. Opaque external/hardware allocations
do not export an ordinary pointer. An unmaterialized zero instead observes the
immutable process-lifetime zero array, without charging or allocating a payload.
After materialization, the same lazy lease captures the real allocation under the
original mask; the logical zero address is never retained as a mutable loan. No speculative load
or pointer use is permitted outside the original checked in-page extent.

## Compiler and architecture conditions

This is a controlled low-level observation protocol, not a claim that arbitrary
concurrent Rust slice accesses are defined. Guarded legacy writers can still use
Rust mutable slices of guest bytes. A new observer must perform **reads only**
through the audited exact-width asm helpers; it cannot construct a guest reference,
change bytes, enter a guest/provider callback or access host ownership metadata.
The allocation is initialized and pinned independently of those byte borrows.

On the pinned AArch64 Rust/LLVM toolchain, an extra asm observer cannot change a
writer's inputs, slice bounds, allocation ownership or host control metadata. A
writer can merge, vectorize, omit intermediate stores or reorder ordinary byte
stores as permitted by its compiler. The observer can see the resulting old, new
or intermediate **guest-byte values**; this matches the permitted racing ordinary
guest accesses. All host accesses stay within independently checked allocations.
The observer introduces no new concurrent mutation on which a writer could base
an unreachable path or invalid host address. Guest register/address consequences
still pass through the same CPU and guest-memory bounds/permission checks.

This argument does not extend to arbitrary raw stores, Rust reference-producing
read callbacks, mutable host metadata, relocated/freed storage or opaque hardware
pointers. Those retain their guards. Non-AArch64 builds currently decline this
capability. Tests exercise exact read bounds, concurrent guarded writers, LL/SC
monitor preservation, residency revocation, scope retirement and hardware export
redirection; those tests support the protocol but do not replace these lifetime,
compiler and architecture conditions.


## Incremental admission

A complete idle cohort prepares explicit frames only after a mapping/permission
TLB epoch or backend-mode change. Distinct anonymous FrameCaches share one initial
scan; subsequent new-frame generations drain a queue of Weak Frame references.
Queueing begins only when a multi-actor backend actually uses it. Mapping changes
perform a full refresh and discard stale queue entries. Removed Frames are not
kept alive by the queue. Logical zero reads can be admitted without allocating or
charging a page; raw byte loans and writes still require their original residency
and stable materialized geometry. Materialization therefore needs no rescan of
unrelated Frames. Existing software reservations still prevent raw ownership.
