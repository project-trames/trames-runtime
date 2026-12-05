# Native region entry and mixed groups

> Archived: describes the removed pre-v2 compiler at `8906cbde`. Current implementation: [software execution](software-execution.md) and [JIT v2](jit-v2.md).

Next-round 3.5A keeps the original worker-private Session/CPU/provider borrowing
boundary. The generated fast entry reads `#[repr(C)] SpanCache` Cell metadata
owned by that region's Rc. It never takes a Rust CPU/memory reference. Existing
Session invalidation clears fast_entry alongside operand rows, before any loan
ends; the entry cannot be used by a subsequent slice. The region/code owner pins
the cache, and Session pins orphaned metadata until invalidation. Retained metadata
alone is not authorization to execute evicted RX code: existing generation/link
revocation still retires every code target before its RX owner drops.

On a hit, every full guest base must equal its cached base. Each dynamic extent
requires `bound <= (cached_length - access_width) >> shift`; cached length was
originally validated and covers at least access_width. W bounds truncate exactly
to u32. Containment also proves the scaled extent cannot wrap, because original
loans are bounded to 1MiB. Static extents are properties of that plan and need no
new comparison. Miss, overflow/permission/contiguity decline and unstable checked
access retain canonical Memory/View admission and original cold bridges.

The probe uses only x16/x17/x30 scratch and the existing Frame NZCV slot. It saves
flags before dynamic CMP and restores them on both hit and miss; empty cache uses
CBZ before any flag change. Host FP/vector state is untouched on a hit. A hit
copies cached biases/host bases into the existing Frame arrays and enters the
owned fast code. The owning SpanPlan pointer is also installed on a hit: a later
ordinary miss or hardware fault must readmit the correct plan, not a previous
region or null frame. Actual native ABI canaries and a cached-hit/group-late-fault
regression exercise this boundary.

x26 stays BiasTlb throughout every region. A nonbiased indexed operand loads its
host base into x30 at the actual memory instruction; cold bases and guest pointer
arithmetic keep their original values. Address-only hot bases retain original
entry bias/unbias. This trades a local pointer load per such indexed access for
removing repeated TLB/span x26 switches around unrelated operations. It is not a
claim of a universally cheaper instruction stream.

Groups are available in both ordinary and span-fast variants. Same basic block,
unconditional contiguous instructions, same invariant base, exact covered byte
range and existing scratch/dataflow checks still apply. Mixed groups use the
existing write_tlb, whose admission requires **both** equal read/write aliases.
No new read permission can be inferred from a write-only page. Probe decline
runs the original per-operation cold copy, so a later store fault cannot suppress
an earlier completed load/store. Fast groups retain per-operation fault sites;
span undo/readmission occurs at the exact failed instruction, with no replay.
Cross-branch and potentially-only-read groups are not speculatively joined.

Observed backward connections mark the actual target as a loop head independently
of the decoder's direct loop annotation. Before an unattempted cooperative target
is linked, its edge stays cold long enough to reach existing region/affine
promotion logic. Existing exact/statistical paths keep their original accounting;
no per-block generated counter or new sampling thread exists.

Existing flags jit_regions, jit_index_spans and jit_memory_groups gate compilation;
no per-instruction feature branch or additional runtime switch. SpanCache grows
112 -> 144B on 64-bit builds (+32B per indexed region), reusing Frame fields and
adding no page/table metadata. Entry comparisons, duplicated group fallbacks,
fast variants and earlier promotion add generated text/cold compilation cost.
Real-cohort regressions, source/ELF hashes and rollback belong in the phase receipt.
Native JIT remains Linux/Android AArch64 only; Darwin tests are its original
interpreter fallback, never presented as Apple native-JIT timing.
