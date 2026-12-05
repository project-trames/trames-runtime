# Structured multi-exit pointer windows

> Archived: describes the removed pre-v2 compiler at `8906cbde`. Current implementation: [software execution](software-execution.md) and [JIT v2](jit-v2.md).

Next-round JIT 3.5B extends the existing exact affine trace backend to a structured
multi-exit CFG: up to four pointer recurrences, each stride in [-64,+64], a final
backedge to the root, and any number of forward early branches outside that loop.
Internal diamonds/path-dependent recurrences, large strides, vector/ordered/atomic
operations and unsupported instructions retain canonical block/region execution.
At least one pointer must advance. This is broader than the old single-terminal
trace, but not arbitrary general CFG or every form of gzip longest_match.

Before native entry, each pointer's complete one-iteration low/high footprint
must fit a logical guest page. Available iterations are bounded by the closest
forward/reverse page edge and original scheduling budget. Only those exact ranges
are passed to the existing canonical private read/write span authority. Alignment,
rights, COW, provider, contiguity and fault policy stay there. Multiple pointers
choose the smallest common window; one pointer cannot overrun because another
has a larger window. A declined range executes zero instructions. The first
iteration straddling a page edge retains the existing precise compiler.

Within an admitted window each original load/store is a native instruction,
with no BiasTlb lookup or per-access page check. The bounded trace keeps its old
one iteration counter/branch; complete-counter elimination is disabled for the
new multiple-exit form. At consumed window/budget return, architectural pointer
values and PC identify the next original loop iteration. A later call borrows
the next page; there is no new coordinator, poll loop, whole-function lock or
ordinary-store counter/fence. Logical 4KiB windows remain valid on Apple 16KiB
host backing; actual native JIT still runs on supported Linux/Android only.

Each early branch has a cold return island that publishes all earlier complete
iterations and that exact partial iteration's GPR/NZCV state. Metadata records
its byte-pointer offsets, number of original instructions and memory operations.
A distinct native return status separates these exits from existing fault sites.
No callbacks run within a trace. Successful early return does not decode/read
its untaken successor or replay a previous store. A real memory fault retains
original canonical retry after the trace loan ends. Partial post/pre increments
are restored exactly from recorded offsets; an unexecuted writeback never occurs.

Tests compare all architectural fields against the interpreter for two pointers,
multiple early exits, reverse stride, differing exit positions, window continuation,
unmapped next pages, consumed-window decline and original first-load faults.
The example adds an independent fixed-work pointer-windows case before production
changes, retaining all prior workloads. A wrong early termination must fail its
counter, PC and instruction-retirement assertions, not merely a zero data sum.

New windows are compiled under existing jit_regions; changing options already
clears Cache. Disabling regions preserves original single-terminal affine traces
and prevents new early-exit windows from being allocated. There is no new fine-
grained variable or generated per-instruction feature check. Shared guarded early-
exit traces deliberately remain on their original path in this phase; 3.5D owns
bounded region leases, not an unproved unleased zero-RMW pointer.

Costs: a Vec header for early-exit metadata on compiled affine Loop (+24B before
layout/padding attribution), plus about 56B per actual early exit and Vec capacity
rounding. Native islands duplicate register/flag flushes and original epilogues;
newly eligible loops allocate/publish a bounded trace. Cold admission is repeated
per page/budget window and may decline. This is not zero setup or unrestricted
raw access. Same-source four-cohort results, misses, CPU/RSS/text and rollback are
recorded in the validation receipt. Full compiler/exact/host ABI checks remain
necessary; value-only micro output is not proof of pointer or lifetime safety.
