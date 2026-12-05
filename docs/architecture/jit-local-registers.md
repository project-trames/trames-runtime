# Region-local cold register residency

> Archived: describes the removed pre-v2 compiler at `8906cbde`. Current implementation: [software execution](software-execution.md) and [JIT v2](jit-v2.md).

Next-round JIT 3.5C retains the original block/native Frame ABI. Actual cold guest
registers are [16,17,18,24,25,26,27,28], not the whole callee-saved range. Compiler
frequency masks rank their uses over a real loop region. Slots are chosen only
from physical x0..x12 whose corresponding logical guest is completely unread and
unwritten across **every discovered region instruction/branch**, including memory
bases/index/data, writeback, compare/test/register branches and link effects.
No prediction that a branch is unlikely licenses reuse. Lack of free slots leaves
that operand cold. Acyclic regions keep the original residency.

Original logical used masks remain authoritative for selecting free slots. Span-
only base reads already removed from the fast body are excluded from frequency,
not from the used mask: do not pay residency entry/exit for an eliminated read,
or borrow a genuinely used original guest register. Scalar emitters are re-lowered
with an explicit Copy RegMap; memory operands/branches/groups use the same map.
Native operation metadata retains original guest IDs for checked retries. The
ordinary and span-fast variants share one map, never an independently recomputed
one. No TLS/global compiler setting or runtime lookup controls these instructions.

Entry maps only after the original canonical span probe/admission. The fast
variant maps at its own entry. First save the **live incoming physical value**
of each unused slot into its original canonical CPU-bank element: an earlier
linked block may have changed it without saving the bank. Then load the cold
Frame value into that physical slot. The bank is owned by the original exclusive
CPU/frame loan; guest-byte buffers and providers are not involved.

Every external link, indirect return, budget exit and actual Rust retry first
spills promoted values back to their original Frame.cold slots and restores the
unused physical guests. SAVE_GPRS then sees the original ABI and publishes cold
Frame values to CPU. Resume re-establishes mapping before either version's native
continuation. Span undo precedes unmapping; plain decline does not rebias. A
register target is stored to Frame.pc before unmapping, because the mapping
helper uses x16; it is reloaded afterward before indirect dispatch.

Internal backedges retain the mapped state without entry work. Internal budget
cold exits unmap once; external-edge budget exits were already canonical and
must not unmap twice. Shared inline hits execute mapped native operands under
their existing byte ownership and resume mapped; only an actual canonical Rust
retry needs the conversion. Native FP activation only LOAD_VECTORS using x16/x17;
it calls no Rust or GPR publication and keeps the map. All these moves/load/stores
preserve NZCV. Host x18 is untouched, including promotion of *guest* x18.

No Rust CPU/provider callback observes the temporary bank/physical discrepancy;
original thread/frame ownership excludes concurrent CPU-bank readers. Signal
fault fixups retain raw context and resume at the same code-owned canonicalizing
island. Original byte loans, permissions, memory ordering and code-epoch authority
are unchanged. No new ordinary-access counter, feature branch, lock or fence.

RegMap is eight bytes of compiler state in Emit, with no new production Frame,
page or retained Region metadata. Tests retain the map only for inspection. Cold
selection may allocate a small ranked Vec; body re-lowering costs compiler work.
Entry and leave each add one CPU-bank pointer load plus two instructions per
promoted slot; each real Rust miss repeats the conversions. Hot bodies save the
old cold-register loads/stores, but frequent short entries/misses can lose. Whole-
region conservative liveness can leave no free slots; no universal gzip-variable
promotion or speedup is claimed. Current original jit_regions gates region
compilation; option changes already reset Cache. Full selective rollback is the
paired Runtime/product pin, not a new fine-grained flag or ABI migration.

Tests compare every architectural field and byte effects, including a changed
incoming unused register not yet in its bank, cold indexed bases/data, late mixed-
group faults, indirect exits and Guarded shared hits/retries. Existing host ABI,
span-cache flags, fallback, eviction and exact differential cases remain. Fixed-
work cold-register, original/control micro and real gzip cohorts with costs and
all negative samples belong to the phase validation receipt.
