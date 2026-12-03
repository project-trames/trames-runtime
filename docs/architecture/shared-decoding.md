# Lazy shared decoded pages

Workers keep bounded private CodePage wrappers. The first host thread reaching a
physical read-only code page keeps its existing lazy decode/fusion behavior. A
second host thread with the same physical identity, byte revision and decoding
options may publish immutable decoded rows once a worker has decoded at least
half of that page. A short cold path remains lazy even across two threads. Two Engines on the same thread do not
trigger publication. Unknown providers and hardware/userfault mappings decline.

The provider first performs the original executable permission and normalized
page checks. Read-only mapping alone is insufficient: publication includes the
physical byte revision, verifies it before/after a complete same-page instruction
fetch, and still obeys the original instruction epochs on every code transition.
Writable aliases and file mutations therefore use the existing revision and
invalidation mechanism. Different virtual addresses and address spaces can share
rows because rows contain relative operands and register indices, not a guest PC.

A bounded weak directory is consulted only during cold page registration. It
retains no byte buffers, address spaces or sleeping VMs. Builders decode outside
the directory mutex; OnceLock selects one immutable winner. Concurrent builders
may duplicate cold work, without a waiting service thread. Workers adopt one Arc
at a page/trace boundary and read it directly thereafter. Normal instruction
execution acquires neither the directory mutex nor a reference count. This is
shared software decoding, not executable host code.

Adoption must first settle instruction credit from pointers into the old local
allocation. Cold dispatch does so before replacing rows, then reloads generation,
entry and trace-start pointers. The current allocation origin is retained in
dispatch State, so calculating a PC or same-page target does not select the
CodeRows variant on every instruction. Page transitions and adoption refresh it. Exact-budget execution retains its original final
credit handling; ordinary workers continue cooperative execution. Code identity
or options changes detach to fresh private rows and a new ticket. The sentinel
and fused instruction extents remain page-bounded.

Only sufficiently decoded pages reached by another host thread pay for complete-page publication.
The word-count hint is updated only during cold decode, using relaxed loads/stores.
A racing smaller hint may delay sharing; it cannot admit bytes or affect guest
results. Ordinary dispatch performs no hint update or new atomic RMW.
Whether the resulting reduction in repeated decode and allocations outweighs
unused decoded words is a workload measurement, not an assumed fourfold gain.

# Branch boundaries

Same-page branches settle credit in a compact common boundary. Cross-page cache
lookup, identity validation and permission/fault handling live in a separate cold
tail entry. The compiler requires identical explicit-tail-call signatures, so the
boundary-only convention carries guest target bits in the instruction-pointer
argument (never dereferenced), the after-row pointer in the trace-start argument,
and the bounded trace length in the generation argument. Normal instruction
entries retain their original argument meanings. Architectural PC and flags are
published at yield, fault and canonical exits. Fused flags branches now unpack and
compute flags in one entry before selecting the next target.
