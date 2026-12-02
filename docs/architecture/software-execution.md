# Shared software execution

`trames-interpreter` and `trames-host-compute` are the canonical software CPU
implementation, extracted from `project-trames/trames-ipad` commit `a042d8d8ea5f6e94676682fe5a721f509f6a67da`
(`crates/trames-cpu` and `crates/trames-compute`). The implementation and its
existing tests moved together. Product compatibility crates re-export these
types; there is no additional dispatch or memory layer.

`trames-jit` is a second `trames-engine::Cpu` composition over that interpreter.
The `native-aarch64` feature is off by default and must be explicitly enabled
by the Android product. iPad depends only on `trames-interpreter`, so JIT and
executable-cache code are absent from its compilation graph. It uses the same checked memory views, Linux runtime, register state, feature
profile, worker ownership and syscall exits. CPU crates are optional workspace
members: shared kernel/session/memory crates never depend on them. An independent
CPU repository would complicate paired versions without providing an API benefit.

The initial native compiler targets AArch64 hosts on Linux/Android. Other hosts
use the interpreter and report native availability as false. Native blocks now cover baseline integer arithmetic/logic, SP forms, NZCV,
carry/conditional operations, multiply/divide, bitfields/variable shifts and
fixed, conditional and register branches. CRC, FlagM/FlagM2 and CSSC use their
actual host instructions only when the process-host HWCAP provides them.
There are no new software replacements or emulated extension registers.
Scalar, paired and ordered memory, LSE CAS/CASP/RMW and RCpc accesses now use
native memory paths as described below.
Common scalar FP and NEON arithmetic and scalar/paired vector memory also execute
natively, including structure/lane/replicate transfers and mixed memory/arithmetic
blocks. The complete fixed-width arithmetic category is described below.
Exclusive reservations, host-admitted special memory and the existing PAC/MTE
compatibility profile also use their native paths. The native configuration has
no generic interpreter fallback: every compiled cache node owns native code or a
typed operation, boundary or instruction-fault descriptor. The private execution
result cannot request interpreter stepping. The interpreter Engine and stepping
call are excluded by target/feature cfg; compile-time interpreter configurations
retain their existing behavior. CPU state and non-executing helpers still reuse
`trames-interpreter`, so this is not removal of that crate from the JIT graph.
Full host-ISA native coverage remains in progress: SVE/SME and full hardware
PAC/BTI/MTE still need shared context/memory ownership. See
[no-fallback validation](../validation/jit-no-fallback-20261128.md).

Original guest instructions are never changed. Derived code is private to each
worker, bounded, and published RW -> RX, never RWX. Guest page identities drive
invalidation at block entry, using the existing decoder invalidation model.
Blocks do not cross 4 KiB guest pages; host allocations use the actual host page
size, including 16 KiB Android hosts. x0 retains the register-frame pointer; x1-x13 hold block-local guest values.
x14/x15/x16 carry linked-block count, remaining budget and execution context;
x17 is the jump scratch. Dirty evictions and block exits write values back. Host x18, TLS, FP state and
callee-saved registers remain intact. Allocation runs only during compilation;
ordinary translated instructions perform no dynamic register/feature checks.

Guest SVC is compiled as a terminal block exit, with register writeback and
exact instruction retirement/PC advancement. It returns `SliceOutcome::Syscall`
without entering the interpreter or executing a host SVC. The common Session
worker's syscall dispatcher still owns guest syscall policy, arguments, results,
blocking/retry and tracing. Android's initial app currently validates the CPU
exit only; its full shared Session integration is a separate milestone.

Register choices follow [AAPCS64](https://github.com/ARM-software/abi-aa/blob/main/aapcs64/aapcs64.rst)
and [Android's reserved-x18 requirement](https://developer.android.com/ndk/guides/abis#arm64-v8a).


## Same-page links and syscall continuation cache

Each worker owns 128 stable RW jump slots alongside bounded RX code mappings.
A cold lookup resolves a fixed, same-guest-page edge; later entries branch
through its slot without returning to the Rust block-dispatch loop. Natural
blocks use canonical cache keys. Exact-budget prefixes remain available for
stepping but cannot replace full-block hot edges.

A 120-byte native entry frame supplies GPR storage, budget and borrowed existing
instruction epochs. Budget and block counts stay in caller-saved registers while
chained; every exit publishes the actual guest PC and retirement count. No full
architectural-state copy occurs. Ordinary translated accesses acquire no new
checks or barriers. Entry guards use acquire only for the existing parallel-code
publication counter and relaxed loads for backing/external notifications.

`CpuMemory::instruction_epochs` is an optional cold observation capability.
Memory/View expose only counters already used by instruction identities, for the
current borrow. Unknown embeddings default to no chaining. Native code retains
no memory/epoch pointers after returning. An epoch change unwinds the chain and
invalidates links before revalidation. Mapping/permission changes between
entries use the existing checked memory identities.

A terminal SVC preserves its lightweight scalar entry. For globally checked frozen code,
a fixed ordinary block followed by an SVC block can tail-jump directly into the
latter's scalar entry when the complete pair fits the budget. Mutable code keeps
per-block epoch guards. Every SVC still returns to the ordinary Runtime syscall
dispatcher; no pair can execute two SVCs without that return.

After syscall handling, the next entry can use a generation-checked cached
continuation if guest PC, memory identity and budget match. Registers and syscall
numbers remain current; results and policy decisions are not cached. Blocking,
signal redirection, restart and worker migration retain the existing scheduler
path, with cache misses falling back to lookup. Incoming links are cleared before
RX eviction; generation handles reject slot/address reuse. Only RW link data is
updated after publication; guest bytes and RX instructions remain unchanged.


## Host-driven ISA and integer/control-flow coverage

The native backend reads process `AT_HWCAP`/`AT_HWCAP2` once. Its dynamic
`Cpu::features()` / `feature_names()` no longer advertise the interpreter's
fixed software-only capabilities. During migration, the guest mask is the
intersection of actual host capabilities and the existing shared CPU ABI;
`host_features()` exposes the unfiltered process-host mask for diagnostics.
Stateful extensions require their real context-save path before advertisement.
The target is complete coverage of the host ISA, not a second virtual extension
model. Platform/interpreter-only builds keep their existing software profile.

Capability gates for the newly translated extension families execute only in
cold translation. Missing CRC/CSSC/FlagM/FlagM2, RNDR, MOPS and LSE128 instructions
fault when reached rather than acquiring a software replacement. A preceding
translated prefix retires before that fault. Added scalar extensions emit the
host opcode with compile-time register remapping; no per-instruction feature
probe or additional extension state is maintained.

The entry frame carries temporary SP/NZCV values for the existing task state.
Virtual SP uses a compiler-only register binding; generated code never changes
host SP or x18/TLS. Guest NZCV uses the hardware flags, materialized into existing
CPU state at entry/exit. Block guards may clobber host flags, so an instruction
that reads flags restores guest NZCV first; dirty flags are captured before the
next guard. No full architectural-state copy or additional per-task register bank
is introduced.

A dynamic block publishes its selected guest PC and follows its stable RW link
only if that PC matches the resolved edge. Register branches never jump to a
raw guest address as host code. Cold resolution still enforces checked identity,
whole-mm code ownership, canonical budgets and generation handles. Both conditional
outcomes remain exact; repeated loop edges chain natively, while a different
outcome returns to normal lookup. Original guest bytes and published RX words
remain unchanged.

See [native scalar validation](../validation/jit-host-scalars-20261127.md).


## Native scalar memory blocks

All load/store primary groups now have a closed cold encoding/error boundary.
Metadata decoding is separate from W^X fragment publication, reusing the same
Operation layout, exact native words, memory aliases and callback authority.
Unrecognized words reuse the existing instruction-fault descriptors and original
page/identity checks; they do not enter the interpreter or add a native hot
preflight. Shared step/cached decoding rejects unallocated non-temporal LDPSW
and prefetch modes before data access, and uses the existing native UNDEF choice
for overlapping vector-pair destinations. No unknown-value software bank is
introduced. [Full encoding verification](../validation/jit-memory-encoding-20261128.md).

Integer LDR/STR byte/halfword/word/doubleword, signed loads, immediate/unscaled,
pre/post-index, extended register offsets, literal loads and optional PRFM hints
have cached native fragments. Cold decode selects the exact baseline host LDR/STR
opcode. The helper computes the decoded guest address and commits result/base
writeback only after success. The checked slow path uses the existing `CpuMemory` read/full-write
callback. The hardware-alias path below retains bounded, entry-scoped operands
without placing data pointers in the compiled-code cache.

`cpu_store_chunk` is a full-overwrite contract. Memory/View reuse existing write
borrowing and dirty/code/exclusive publication. Staging-only providers need not
read old bytes. Cross-page data uses canonical read/write staging before the same
exact-width native fragment; CPU results remain precise on faults. Ordinary
Memory read/write paths acquire no new fields, probes or permission policy.

Embeddings with instruction-epoch capability now compile mixed integer/memory
blocks. A generated call flushes dirty bindings before a typed, monomorphized
helper and reloads a fresh register sub-borrow afterward. The helper takes one
scoped access, checks current code identity, and returns either to the next native
instruction or a precise fault/code-change exit. Faults publish the dirty prefix,
SP/NZCV, reached PC and retired count without replay. Helpers return faults as
values; Rust unwinding cannot cross the generated native stack.

Same-block backedges stay inside the native entry through the existing budget
and epoch guards. LDR and STR still release independent borrows: merging code
never makes their read/modify/write algorithm atomic. Unknown epoch embeddings
retain the existing single-access path. Helper-bearing blocks keep a separate
entry-frame ABI. Cold links connect GPR blocks under their common helper/frame
ABI, whole-mm code identity and canonical-target rules. Hardware-mode integer
blocks share that ABI, and cached target entries handle changes in affine
direction or maximum width. Guarded helper blocks retain their original
per-operation borrows. Such jumps share the entry's balanced AAPCS64
frame and any valid page loans; hardware entries reset a preceding block's
effective-address proof, while a verified self-backedge retains its own.
Software-mode scalar/FP frame transitions and incompatible memory blocks retain typed Rust
boundaries. Incoming native links are revoked before any RX target is evicted.
Boxed decoded operands remain stable and worker-owned
until the code node is evicted. The existing node/block limits bound the cache.

The helper's cold fault return records whether its actual block retired a
prefix. A chain may contain different block lengths, so its precise fault/block
progress is not inferred from the first block's length. The emitted slow call
passes that compile-time prefix; successful inline accesses add no new checks.

Cold indices, compilation totals and memory diagnostics are kept outside the hot
entry state. Steady-state short SVC hits bypass the general block result path;
the published scalar/SVC machine-entry ABI and existing Stats fields are retained.
`Engine::memory_stats()` adds fused-entry/block counts to native-memory/staging
counts; these are updated only by memory execution. No extension register model,
algorithm lock, coordinator, guest code rewrite or ordinary-memory fence is added.

The following sections extend this original scalar lowering with paired/ordered
accesses, LSE and RCpc, plus mixed FP/NEON scalar/paired vector transfers.
Exclusive-reservation lowering remains pending.

### Entry-scoped hardware aliases

Native scalar memory blocks first try the register-held affine path described
below, then an inline 64-slot guest-page tag lookup. Both retain guest-page
containment and LDR/STR through the existing protected CPU alias. The final translation and page protection use the
host MMU. Cache hits keep guest registers bound in host registers, skip the Rust
helper and do not acquire a region lock or add a memory fence. Guest TBI follows
the shared memory model; the remaining guest address is compared in full, never
masked into a host arena or a different guest page.

Cold entry admission selects this lowering. Direct Memory exports only unique,
resident, anonymous pages with a protected alias, and discards
all operands before the next checked helper. Frozen worker Views retain operands
across scalar helpers only under existing private-epoch admission: one actor can
read/write eligible private pages; multiple actors may read immutable pages.
Shared writable/COW pages, backing providers, unpaid pages, userfault/async policy
and software-only host-page groups decline. The existing checked lowering stays
available, including its permissions, independent read/store borrows and staging.

Guest-readable executable pages may supply read-only exports too: RX constant
tables are ordinary data reads. Guest R remains required, and an executable page
never supplies a write or exclusive alias, including RWX pages. Code stores keep
their canonical publication/epoch boundary, revoke old compiled links and cannot
gain write admission from an earlier native read. Backing, residency, ownership
and large-host-page constraints apply equally to these reads.

A successful checked store admits further writes and publishes private-page dirty
fragments/reservation invalidation once before returning the alias. No write
admission is inferred from a read. All potentially writable fragments of that
private page are marked; there are no concurrent private actors or backing
writeback providers to overwrite. Exclusive-reservation instructions, syscalls and
native callbacks end the generated block/operand loan. Native stores therefore
cannot hide a write from a later guest exclusive operation. Direct Memory also
advances its existing data/revision and parallel-write metadata. Alias pointers
never outlive their canonical owner, entry, frozen mapping or permissions.

Each generated faulting instruction registers its exact native PC and local slow
continuation using the opt-in memory `native-code` feature. The existing handler
recovers only hardware faults inside a registered CPU alias; unrelated signals
continue through the existing handler chain. The dynamic registry is bounded,
uses only lock-free atomics in signal context and is retired by the thread-affine
code owner before RX unmap. Recovery flushes the pre-instruction bindings, runs
the checked access, reloads the helper's fresh register-array borrow, and rejoins
without replaying the prefix. SP/writeback/results retire only after success.
No Rust stack frame or destructor is skipped.

A 16/64 KiB host page is used directly only when the existing alias layer can
represent its entire group without guest permission leaks. Mixed 4 KiB groups,
holes and cross-guest-page operands use the established slow path. The guest
page size remains 4 KiB. iPad/interpreter builds do not enable `native-code` or
compile the JIT/executable allocator. The scalar/SVC frame and tail fast path
remain separate from the larger helper frame.

`MemoryStats::hardware` counts actual inline accesses. Instruction/staging counts
remain access counts; fused-entry/block diagnostics include scalar links that
run under the shared memory-capable frame described below. See
[hardware-memory validation](../validation/jit-hardware-memory-20261128.md).

See [fusion validation and complete measurements](../validation/jit-memory-fusion-20261127.md).

### Register-held affine regions

The hardware entry now keeps a connected admitted region's guest base, final
legal start offset and fixed host bias in x19/x20/x21. Successful exports grow a
region only when adjacent/overlapping pages have the same bias and sufficient
rights, with a 1 MiB bound. No virtual arena or physical copy is added. Mixed
read/store blocks require both read and prepared write rights; load-only blocks
can use read-only exports. A read cannot invent dirty/write admission. Unknown
pages, holes and different biases never become part of the region.

Region hits replace indexed page-cache lookup with register subtraction/range
comparison and fixed-bias addition. The existing page cache and checked helper
remain the fallback. Every non-reused access retains one-guest-page containment,
including unaligned operands, so a faulting cross-page store cannot partially
retire through this optimization. The block's widest memory operand supplies a
conservative region bound; narrower boundary operands can use the fallback.

Cold compiler register-definition versions identify unchanged effective addresses
(base/SP, index, extension/shift and offset), not just equal register names.
x22 holds the derived host address and x23 marks a valid direct proof. A later
same-address access of no greater width can reuse it; a helper always clears the
proof, reloads the affine descriptor and refreshes the CPU register-array borrow.
Pre/post-index addresses are normalized for checking, while guest base writeback
still retires after the actual access and invalidates future base proofs.

For a same-block backedge whose first guest instruction is memory, a verified
invariant first/last address can retain the proof through the existing epoch and
budget guards. The base/index must be unwritten throughout the whole block and
the final proof must cover the first operand width. First entry and helper
recovery have x23=0 and recheck. This is a cold proof; it adds no per-instruction
ISA probes, register-version counters, new CPU state or synchronization.

Hardware-mode guarded GPR entries save x19..x23 in a balanced 48-byte AAPCS64
frame and restore them on normal, helper/fault, epoch and budget returns. Their
independent scalar/SVC fast entries retain their original layout and tail path.
Guarded software-memory mode retains its smaller scalar frame. Exact native fault recovery
sites cover reused addresses as well as region/page-cache accesses; all routes
preserve guest NZCV and retire result/SP/base changes only after success.

`MemoryStats::direct` counts actual region/reused-address accesses and remains a
subset of `hardware`. Its selected counter replaces the page-path increment,
without adding another increment per access. `CompilationStats::address_reuses`
counts emitted reuse sites, not dynamic executions. The original counters and
JNI layout remain unchanged. See [affine validation and full measurements](../validation/jit-affine-memory-20261128.md).

### Borrowed affine loop traces

The memory performance acceptance target is approximately 1.30x native elapsed
time. Eligible frozen-code loops now borrow their complete resident affine spans
once per entry and keep register values/flags inside the native loop. They reuse
the scalar lowerer and original memory/control words, including forward splits;
no guest executable is patched. Mixed spans require both original guest read
and prepared write rights on the same protected alias. Loan boundaries, COW,
dirty/reservation publication, natural alignment and 4 KiB guest-page containment
remain part of admission. No helper, diagnostic increment or register-frame
round trip occurs on each access. Faults publish the exact loop-carried prefix
before the original checked retry, and exact budget chunks retain the true
guest counter/NZCV before any return.

This is optional cold compilation for same-code-page integer/memory loops with
an empty instruction-epoch mask, fixed/strided bases and no spilling or opaque
callbacks. Other control flow, dynamic code, vector/atomic/exclusive operations,
unready/fragmented spans and writable multi-View ownership use their existing
paths. It adds no extension state, memory fence, coordinator or algorithm lock.
The product-wide 1.30x goal remains open: two-block/stream private loops meet it,
while other memory classes and real gzip do not. The
[validation and raw records](../validation/jit-affine-loops-20261129.md) state the
measured scope and remaining work. `scripts/check-jit-host-cost.py` checks the
recorded memory budget offline and currently reports failure for the whole
matrix; it adds no product runtime checks.

### Shared native GPR frame and cached shape entries

In hardware-alias modes, guarded integer and memory blocks share the same
outer native frame, helper ABI and chain entry. Memory-to-integer and
integer-to-memory edges can remain in generated code. A lone scalar block or
terminal SVC still takes its independent fast entry; it does not initialize the
larger memory frame. FP/SIMD scopes and software-memory scalar frames retain
their original typed boundaries.

Different memory widths and load-only/mixed directions are descriptor shapes,
not incompatible helper ABIs. A target-owned W^X shape entry clears the old
affine union and initializes its width/direction before tail-jumping to the
normal guarded entry. Scalar predecessors use it because they may inherit any
earlier descriptor. Page-cache loans retain their independent read/write rights;
the target clears its own invariant-address proof. Register state, NZCV, budget,
epoch guards and the existing host stack stay live without a C return.

Each target publishes this entry at most once while cached. Switching a
conditional predecessor's selected edge reuses the same target entry, with no
allocation, cache flush or executable-page permission change. Eviction revokes
all incoming body/shape links before either RX mapping is unmapped; generation
handles prevent stale metadata continuations from reviving replacement slots.
No borrowed alias pointer is retained by a shape entry. See the
[correctness and application measurements](../validation/jit-native-frame-20261129.md).

Native links may cross guest code pages. Both full canonical blocks must have
been checked against the same whole-mm instruction identity and epoch mask.
`CpuMemory::instruction_epochs` covers every possible in-borrow identity change;
existing native guards and helper identity exits apply across pages equally.
Per-page tokens still avoid cold recompilation of an unchanged page, and code
writes, mapping changes, exact-budget prefixes and typed FP boundaries retain
their original behavior. No additional hot code-identity check is introduced.

The folded operand page cache has 512 entries instead of 64 (16 KiB of rows per
memory-capable frame). The generated probe widens the same UBFX index and adds
no instruction or rights check. Each row still has its complete guest page tag
and separate read/write aliases. Stable View loans retain this cache within the
runner. Unstable Memory retains at most its most recent export: a helper clears
that exact slot before reborrowing, rather than scanning the enlarged array.
An exclusive helper under a stable View still drops all earlier loans.

### Packed executable fragments

Each native cache owns a code arena. Small main blocks and their cached shape
entries share host pages with 64-byte fragment alignment, rather than each tiny
fragment starting at the same offset in a separate page. Large fragments keep
dedicated mappings; the original worst-case bound of one host page per surviving
small fragment is unchanged. This arena contains translated host instructions;
it does not reserve guest virtual addresses or change guest pointers/bytes.

Publication happens only while that cache has no executing or suspended native
frame. Lookup and connect occur before entry or after the complete native return;
independent/reentrant engines have different arenas, and standalone leaf helpers
keep independent mappings. Rc ownership makes code thread-affine. No entry-time
test, global lock, coordinator or runtime feature dispatch is added.

Appending temporarily changes the quiescent page from RX to RW, writes only its
unpublished tail, publishes the new instruction range and restores RX before
returning. Existing words and function addresses never change; no mapping is
writable and executable together. A failed append restores RX and falls back to
a new page. If an existing page cannot regain RX even on the restoration retry,
the allocator aborts instead of returning callable NX handles. The tests inject
a recoverable RX failure and verify old code still executes with RX protection.

Every fragment retains its own exact fault-site token and a page owner. Eviction
revokes incoming links, retires that fragment's token and drops its owner; the
mapping is unmapped after the final fragment. Weak arena cursors do not retain
evicted pages, and large mappings never pin small survivors.

### Paired and ordered native memory

Integer LDP/STP (W/X), LDPSW and LDNP/STNP share the scalar page/affine/address
reuse path. Total operand width is 8 or 16 bytes, covering both registers. The
emitter remaps both registers into **one original host pair instruction**; it
does not synthesize two singles, stronger atomicity or a software extension state.
Offset/pre/post-index, sign extension, non-temporal hints and architectural
zero-register behavior remain native. Cold decoding excludes reserved and
constrained-unpredictable forms. Cross-page and non-borrowable operands retain
the existing checked whole-operand transfer and fault publication boundaries.

LDAR/STLR B/H/W/X execute their actual host instruction against canonical shared
bytes. Native hits add no software alignment preflight, stronger fence or new
lock. The original page-custody bound remains shared with ordinary accesses;
same-address width proofs still skip it. Hardware controls alignment behavior
on native hits, including the host's LSE2 rules; there is no new strict software
alignment model for buggy guest programs. Checked recovery keeps the existing
interpreter fault boundary. Acquire/release does not terminate a private alias
loan; exclusive-reservation operations still do. LSE is described below.

The cold embedding capability `cpu_hardware_ordering` admits Memory/View, while
unknown CpuMemory implementations retain their abstract interpreter/fence hooks.
Scoped ordered borrows use actual aligned RAM directly. Providers that cannot
lend storage or whose host pointer cannot represent the operand use the existing
staging transport: acquire follows the canonical read, release precedes canonical
writeback. An ordered access on a temporary alone cannot publish real bytes.
Those exceptional transports use no new algorithm/global lock. Const-generic
ordinary access paths retain their old behavior and emit no additional fence.
All ordered hooks/storage helpers are opt-in through `native-code`.

Valid DMB/DSB domain/type options and ISB SY are emitted unchanged. They preserve
GPR/NZCV bindings and do not invoke a catch-all SeqCst Rust helper. No ISA-support
probe is added to execution. The pair helper uses AAPCS64 x0/x1/x2 arguments and
a two-u64 x0/x1 result, without touching host x18/TLS or callee-saved registers.
The existing exact-site native fault recovery covers pair/ordered instructions.
See [paired/ordered validation and matched measurement](../validation/jit-pairs-ordering-20261128.md).

### Native LSE and RCpc

Host HWCAP gates CAS/CASP, SWP, LDADD/LDCLR/LDEOR/LDSET and signed/unsigned min/max
(including byte/halfword, discard-result aliases and all acquire/release variants)
in the cold compiler. LDAPR requires LRCPC; LDAPUR/STLUR and signed unscaled loads
require ILRCPC. An absent extension faults when reached instead of acquiring an
interpreter implementation. No hot feature probe, software CAS loop, stronger
ordinary fence or additional CPU extension state is added.

Private hardware aliases use the existing page/affine/address proof and a single
original LSE instruction. Write admission publishes dirty/reservation metadata
before allowing inline RMW, as for native stores; no exclusive-reservation
instruction can overlap that loan. Independent shared writers cannot obtain a
private alias. Shared Views execute the actual instruction on canonical bytes
inside their existing region transaction and publish existing version/code
metadata conditionally. Quiescent Memory lends its existing anonymous/COW bytes
with write intent; a failed CAS may conservatively lose an earlier reservation
or prepare a private page, consistent with hardware write intent. Backing-only
providers retain their previous transaction/staging boundary; release precedes
canonical publication and acquire follows observation. The native-only hook is
compiled out of ordinary interpreter/iPad builds.

CAS/CASP inputs are captured before any guest output is changed, including base,
compare/replacement aliases and W/X zero registers. CASP remaps onto fixed even
pairs x10/x11 and x6/x7, keeps the selected diagnostic counter in x13 and leaves
NZCV recovery in x12. It remains one atomic 64/128-bit host operation. Reserved
registers are excluded by the cold allocator even when their slots are vacant;
this also fixes ordinary memory code under high register pressure. No new guest
error recovery precheck is emitted. The existing exact native fault site rejoins
checked access before publishing outputs or replaying a dirty prefix.

RCpc accesses retain their actual opcode and ordering; native hits do not
substitute the interpreter's stronger abstract fence. Signed/unscaled offsets
share ordinary address computation. See [LSE/RCpc validation and full matched
measurement](../validation/jit-lse-rcpc-20261128.md).

### FP/NEON register blocks

The cold decoder classifies scalar FP arithmetic, precision/integer conversion,
comparisons/selects/FMA/moves and common NEON integer/logical/saturating/FP
arithmetic. Each operation preserves its original opcode, rounding and fused
semantics. Baseline FP, AdvSIMD and optional scalar FP16 use the process-host
capability profile. H<->S/D precision conversion is baseline FP, separately from
FP16 arithmetic. No per-instruction capability query or software arithmetic
replacement runs in these generated bodies.

A cold LRU allocator binds the existing 32 guest vectors to host v16..v31 plus v0..v7. Loads,
dirty evictions and final stores address the existing interpreter vector bank;
V31 is a real vector, independent of XZR. Sources/accumulators are pinned before
destination allocation. Callee-saved d8..d15, host x18/TLS and host callee GPRs are
untouched. Dirty vector flush uses x11 after GPR/NZCV publication, preserving x17
when a dynamic guest PC has already been selected. Compiler traffic counters now
include vector-register loads/stores. A 31-FADD chain needs two vector loads and
one store, rather than copying a full architectural state around each operation.

FP entries use the original 120-byte Frame. Its offset-96 pointer carries the
existing CPU vector bank in these entries; scalar/SVC entries retain the native
edge-PC table at that offset. FP entries use generation-checked metadata edges
between blocks, with no native interblock jump that could interpret a vector
pointer as an edge table. Same-block backedges retain the existing budget/epoch
guards. There is no new per-task vector or extension-state model.

The existing host-compute Scope installs the established guest FPCR/FPSR policy
once around a native entry; the final hardware FPSR is merged into existing guest
status, and host FP environment is restored. FP comparisons share the GPR
compiler's live NZCV model. Untranslated system instructions end the block.

Mixed FP/NEON and memory blocks use the unchanged MemoryFrame prefix plus a local
FP callback tail. Before a checked-memory/provider call, generated code publishes
live GPR/NZCV/vector values, saves guest FPCR/FPSR, and restores the caller's host
FP environment. The helper refreshes both existing CPU register-bank pointers;
return reloads live bindings and guest FPCR/FPSR, including on a precise fault or
code-invalidation exit. The runner takes a raw whole-frame pointer and reborrows
the CPU only after native return. No stale CPU sub-borrow crosses Rust access.
Hardware alias hits skip this bridge entirely. No guest FP environment crosses
an external Rust/provider callback.

### Mixed vector memory

B/H/S/D/Q LDR/STR support unsigned, unscaled, register-offset and pre/post-indexed
addressing; literals support S/D/Q. S/D/Q LDP/STP and LDNP/STNP keep each pair as
one original-width native instruction, including Q pairs with a 32-byte operand.
Vector and GPR register numbers are independent: V31 is real, and writeback may
use an X register with the same numeric index as a V register.

The cold vector allocator pins both store sources or reserves both load targets
before effective-address formation. A reserved load destination is not dirty
until the hardware instruction succeeds; recovery publishes the correct old
value when the access faults. Checked helper return reloads all live vector
bindings, since the Rust ABI may clobber their host registers.

Mixed blocks reuse the existing affine CPU alias, unchanged-address proof,
one-guest-4-KiB boundary, and exact registered hardware-fault recovery. There is
no new access preflight, ordinary-memory fence or mapping policy. A cross-page
operand takes the existing checked staging path and commits vector destinations
and base writeback only after the complete operand succeeds. SVE/SME memory and
native exclusive-reservation families remain pending.

[Vector-memory validation and paired measurements](../validation/jit-vector-memory-20261128.md)
cover all widths/address modes, V31, pressure/evictions, checked providers, host FP
isolation, precise hardware and cross-page faults, and mixed-loop alias reuse.

[Validation, ABI canaries and matched measurements](../validation/jit-fp-neon-20261128.md)
cover rounding, NaNs, infinities, denormals, alternative half conversion, FPSR/QC,
source/destination aliases, spills, dynamic PC, syscall/yield/fault restoration,
and concurrent code replacement at a running FP loop's existing epoch guard.


### Structure, lane and replicate transfers

Native LD1/ST1 (one to four registers), interleaved LD2/3/4 and ST2/3/4,
single-lane LD/ST1..4, and LD1R..LD4R retain the original hardware instruction.
The cold AdvSIMD capability gate, arrangement/reserved-encoding decoder and
post-index selection run during compilation. Operands range from 1 to 64 bytes;
base-only, immediate post-index and X-register post-index use the same guest
address/writeback model as scalar vector transfers. V31-to-V0 lists wrap normally.

The cold vector allocator reserves a contiguous host group within v16..v31 or v0..v7,
reuses an already packed group without emitted traffic, and spills displaced
dirty values before loading relocated members. Full loads reserve outputs without
reading old CPU values. Lane loads bind the old full vectors to preserve every
untouched bit. Replicate and interleaved layouts are performed by hardware,
with no software lane loop or new extension state on the native path.

The existing whole-operand one-guest-4-KiB bound and precise recovery apply to
64-byte transfers as well. Checked callbacks marshal up to four CPU vectors via
caller-saved v0..v3 and a bounded 64-byte staging array when required; register
lists are allocation-free iterators. Outputs and post-index writeback commit only
after a successful checked operation. Memory accesses retain the original
instruction's ordering and atomicity, without a new aggregate lock or fence.

[Structure/lane/replicate validation and measurements](../validation/jit-structures-20261128.md)
record all arrangements, lane indices, wrapped lists, register-group pressure,
provider stores, fault recovery and Android CPU probes.


### SIMD movement and stateless crypto categories

The native decoder covers the complete copy/immediate/permute category:
scalar/vector DUP, GPR/vector INS, UMOV/SMOV, MOVI/MVNI and ORR/BIC immediate,
vector FMOV immediate, EXT, TBL/TBX, ZIP/UZP/TRN and REV16/32/64. Existing MOV/MVN,
RBIT/NOT and scalar FMOV paths complete the category. Half vector immediates
require the process-host AdvSIMD FP16 capability. Ignored INS source-index bits
remain ignored in both native and interpreter backends.

TBL/TBX use the existing cold consecutive-group allocator for one to four table
registers, wrapping V31 to V0. The whole table group and index are pinned while
binding the destination; TBX and insertion/logical-immediate forms also read the
old destination. Operand pin masks include only real vector operands, so an
unused operand or GPR XZR does not unnecessarily reserve host v31. All layout,
lookup and lane operations are original hardware instructions, without software
permutation or an interpreter bridge in the native block.

AESE/AESD/AESMC/AESIMC, PMULL/PMULL2, SHA1/SHA256/SHA512, SHA3 EOR3/BCAX/RAX1/XAR,
SM3 and SM4 also emit original instructions. Cold forms distinguish destructive
accumulators from independent destinations and preserve indexed/immediate fields.
The existing CPU vector bank and host FP scope suffice; no extension state is
added. Each optional family has an explicit host gate, including P64 PMULL's
separate feature from baseline P8 polynomial multiplication.

Optional JSCVT/BF16/FHM/FCMA/DotProd/I8MM/RDM/FP16/FRINT and SB forms
are gated in the cold compiler. Their arithmetic lowerings are now complete
for the current fixed-width shared-CPU profile. FCMA half forms
require both FCMA and AdvSIMD FP16. LS64 does not acquire the unrelated LSE gate
or the interpreter's software transaction: the current profile does not expose
its HWCAP3/device-memory contract. Shared interpreter-only compatibility remains
unchanged. [Validation and measurements](../validation/jit-move-crypto-20261128.md)
and the [remaining category plan](../roadmap/native-jit-coverage.md) distinguish
native execution, available-host coverage and outstanding categories.


## Native system-register and control category

Cold classification covers the complete shared-CPU system list: TLS/TLS2,
FPCR/FPSR and existing NZCV, read-only TPIDRRO/cache geometry, timer frequency
and all four virtual counter aliases, RNDR/RNDRRS, DC ZVA, CVAU/CVAC/CIVAC/IVAU,
all supported DMB/DSB/ISB options and SB, architectural hints, BRK/HLT and the
special native-call HLT. Capability admission stays in compilation. Guest SVC
still returns through its existing direct translated exit, never a host SVC.

TLS reads/writes address existing CPU fields through compile-time offsets. Host
TLS/x18 and host TPIDR2 are never used as guest storage. Native bank pointers
are derived directly from one whole-CPU raw pointer, without first narrowing
provenance through an array reference. The register-relative offsets name only
existing CPU fields in the same allocation. Rust CPU access is suspended until
native return; helpers refresh both bank pointers after their last CPU access.
This relies on the Rust whole-allocation raw grant and AArch64 entry ABI, not
on a lucky struct layout or an adjacent-array overrun. Offsets come from
`offset_of!` in the same build; no layout assertion runs in the hot path. The
120-byte chain frame and scalar entry ABI are unchanged.

FP system accesses select the existing floating entry and its host-environment
scope. MSR FPCR/FPSR applies the existing guest masks and updates both the CPU
field and hardware register. MRS FPSR merges hardware sticky status into that
field. Clearing FPSR therefore survives the final merge and checked-memory
callbacks. Callbacks continue to see the saved host FP environment; their
arithmetic cannot pollute guest status. There is no per-instruction scope,
second extension-state bank or full-state copy. RNDR/RNDRRS use the original
host instruction and publish its NZCV, gated by process RNG support in the cold
compiler.

On AArch64 Linux/Android, interpreter and JIT share the user CNTVCT domain and
actual CNTFRQ frequency. CNTFRQ is a cold compiled constant; ordinary guest
counter reads emit CNTVCT directly, without an implicit ISB. The two self-
synchronized aliases use ISB + CNTVCT in that same virtual domain. Explicit
guest ISB retains its hardware instruction. The ordered backend clock sampler
uses ISB + CNTVCT and enables the existing optional Linux vDSO calibration.
No per-read conversion, helper dispatch or task-local clock is introduced.
This intentionally replaces the previous artificial 1-GHz Linux software timer;
Apple/iPad use the existing continuous portable 1-GHz counter and now expose
a matching software vDSO sample; see [shared vDSO](vdso.md) for publication
and expiry rules. Linux handles trapped user CNTFRQ/CNTVCT accesses in its existing ABI;
no new userspace signal probe or handler is installed.

The guest cache geometry remains 64 bytes. DC ZVA aligns Xt (XZR, not SP) down
to 64 bytes and emits four native zero-pair stores through the existing CPU
alias. Host DC ZVA is not used because its block size can differ. Each store
has precise recovery metadata while the guest instruction retires once. The
checked provider path performs a full store without first reading write-only
backing. Other supported cache-maintenance instructions check translation
without requiring data-read permission, preserving the runtime's existing
instruction-epoch coherency. Ordinary hardware-ordering memories execute guest
barriers directly; other embeddings use their existing fence callback.

All 128 architectural HINT immediates preserve the existing guest profile,
including backward-compatible NOP behavior for unallocated hints and permitted
spurious WFx wakeups. Authentication/BTI/GCS/profiling extensions remain disabled;
these hints do not act on host LR, control state or events, or allocate extension
state. Every system-byte encoding (`0xD5xxxxxx`) has a cold native/profile or
original instruction-fault classification. Unknown/privileged system accesses
reuse the existing negative cache, instruction identity and page permissions,
without interpreter entry or an additional native hot check. Reached
BRK/HLT is cached typed metadata, never emitted as a host trap. Current native-
call opt-ins and x16/x17 are consulted at that boundary; its instruction does
not retire, and disabled calls produce the original guest trap. Metadata shares
the existing optional node storage, so ordinary nodes/entries do not grow.

[Complete system encoding-space verification](../validation/jit-system-encoding-20261128.md)
also covers every system-byte word and all HINT immediates.

[Category verification and frozen CPU measurements](../validation/jit-system-20261128.md)
cover exact slice budgets, live-bank pressure, callback restoration, permissions,
cache-line footprint, aliases, invalidation and precise traps.


## Complete fixed-width SIMD/FP arithmetic

Cold arithmetic classification closes scalar SIMD, widening/narrowing and
saturation, immediate/variable shifts and inserts, indexed multiply/add,
pairwise/across-lane reductions, reciprocal estimate/step families, precision
and scaled conversions, FP16, BF16, DotProd, I8MM, RDM, FCMA, FHM, JSCVT and
FRINT32/64. Form metadata owns both HWCAP words and compound requirements;
all host admission and encoding decisions remain in compilation. Immediate,
rotation and lane fields survive operand remapping; arithmetic executes as the
original instruction using existing vectors, FPCR/FPSR and NZCV.

Indexed half-element operations have a four-bit Rm field: its adjacent M bit
belongs to the lane selector. Their source is allocated into caller-saved
v0..v7; other forms may use v16..v31 or v0..v7. The existing cold LRU metadata
therefore has 24 slots. A cached high-register value migrates using a native
register move, retaining its dirty status without a CPU-bank store/reload.
The restricted source is allocated before Rn so source aliases follow the new
binding, and pinned operands cannot be selected even from empty slots. Repeated
uses of an existing low binding need no additional moves. Callee-saved d8..d15
remain untouched. Packed table/structure groups stay within one contiguous
allowed run, and memory load publication maps physical registers back to their
metadata slots. Native frames, CPU banks, scalar ABI and memory contracts do
not grow; the larger allocator exists only while compiling.

Narrowing upper-half and destructive operations read the old destination;
independent destinations do not. FJCVTZS publishes the hardware NZCV as well as
the GPR result and sticky FP status. There is no JNI/helper entry for arithmetic,
software lane loop, per-instruction host probe, extra FP state, global lock or
guest-text rewrite. Existing FP callback suspension and precise protected-alias
recovery apply to the newly covered operations.

An offline oracle checks all middle encoding fields of the declared scalar/
AdvSIMD classes with independent LLVM decoding, and checks for valid forms
outside native admission. The frozen suite contains 10,640 distinct arrangement/
lane forms and 7,129 independently assembled register-alias programs. LLVM is
not a production dependency. The interpreter oracle also fixes scalar SSHR's
early dispatch and adds scalar S/D floating mask comparisons, retaining its
existing architectural banks. Apple/iPad keep the interpreter build graph.
[Full verification and measurements](../validation/jit-arithmetic-20261128.md).


### Resident native ABI (Phase 2)

Epoch-capable Linux/Android embeddings now lower ordinary scalar, vector, system,
compatibility and memory blocks into one worker-private resident ABI. Host
x0–x15 and x19–x23 keep their matching guest registers; x27/x28/x29 hold guest
x29/x30/SP. Host x24 holds the remaining signed chunk budget, x25 the frame,
and x26 the read bias table (the write table is 8192 bytes later). Only x16,
x17 and x30 are scratch. Host x18 and the real aligned host SP retain their
platform roles. Guest x16/x17/x18/x24–x28 occupy the leading, 64-byte-aligned
cache line and load/store only when an instruction names them. The shared scalar
decoder changes physical operands, never arithmetic semantics.

Guest NZCV remains live in hardware across blocks and ordinary TLB probes.
Each block uses non-setting SUB x24,#count and TBNZ bit63; its cold short-budget
exit restores the debit and names the exact prefix PC. Unsigned public budgets
are chunked at i64::MAX before native entry. Guest FP/NEON uses identity v0–v31
once lazily activated. The outer AAPCS64 trampoline saves host x19–x30 and low
d8–d15 in a balanced 160-byte stack frame. Every Rust memory helper saves and
reloads **all 32 full-width q registers**, all guest GPRs, SP and NZCV; host
FPCR/FPSR is restored before the callback and before native return. Provider FP
noise cannot become guest status. Bank pointers are refreshed after the last
canonical CPU access. The eight cold GPRs are already in the native frame.

A separate indirect-cache class prevents legacy C/frame entries from being
called with this ABI; exact source generations still revoke native links before
RX release. Single scalar/SVC C fast entries and their short syscall tails remain
available at the Rust boundary. Embeddings without epoch capability, typed
closed exclusive windows and MOPS keep their existing execution boundaries.
Non-window exclusives use the original canonical typed callback within the
resident ABI, including its existing reservation token; no new state model is
introduced. Cold Rust continuations obey the same ABI class as native links. There is
no generic interpreter fallback in a native build. Temporary legacy codegen is
also retained for standalone native fragments and those explicitly typed paths.

Each resident frame uses its own stable Session slot and RAII borrowed-pointer
erasure. Slots cannot overlap with the legacy frame; the exclusivity assertion
is debug-only and generic layout assertions are compile-time. Native fault
fixups branch to typed cold stubs before destination/base writeback. A checked
successful access resumes after its original instruction; fault/identity exits
publish the precise completed prefix. No guest executable byte is changed.

Architectural hot-register and NZCV spills at block boundaries are gone.
Per-block diagnostic updates are now opt-in at cold compilation. With
`TRAMES_JIT_STATS=1` or the environment's `flags.jit_stats`, scalar blocks emit
three metadata instructions and memory blocks four (LDP, two non-setting ADDs,
STP). Default production code omits these updates completely. The helper's
statistics variant is also selected before native entry, with no statistics
branch inside a guest instruction/access. Memory/link diagnostic getters return
zero when disabled; `statistics_enabled()` distinguishes unavailable counters
from a real zero. Cold compiler and typed-boundary bookkeeping remain.

Ordinary unbounded Session workers use cooperative whole-block credits with a
65,536-instruction poll quantum. Remaining positive credit smaller than the next
full block returns to the worker without compiling a prefix; the worker refunds
that tail and requests fresh credit. Without region compilation, only a positive slice initially shorter
than one block can overrun (by at most 63 instructions); zero credit cannot run.
Host credit consumption saturates, including accepted NativeCall HLTs, so such
an overrun cannot underflow the following host boundary. CPU PC, original fault,
register results and delayed writeback remain precise. Ptrace stepping and
explicit hard-budget/test entry points keep exact instruction retirement.

Exact-prefix misses compile through the separate budget slot; up to 256 inactive
prefix owners are retained by key/page identity. Reuse revokes old links, assigns
a fresh generation and rechecks the original page token, without republishing
RX code or invalidating live operand rows. Eviction remains bounded. Guest bytes
and W^X protection are unchanged. `flags.jit_cooperative=false` requests the
precise scheduling path; clone/exec preserve the task's flags. Apple/non-JIT
engines ignore the optional choices through their existing static backend path.

Single-block SUB/TBNZ guards remain two instructions in the exact/diagnostic
compiler. Ordinary mode-24 execution can instead use the bounded region compiler
below. Shared-page loans remain Phase 4. Earlier evidence is retained in
[Phase 2 acceptance](../validation/jit-phase2-pinned-20261129.md).

### Cooperative native regions

Cold blocks remain single-block code. A Node is eligible for promotion after 16
observed outer entries, or an actually traversed backward edge marks its target
hot. Internal self-loops are observed when a bounded native slice returns to
its root. There is no generated hot execution counter. Read-only region
discovery preserves existing Data TLB rows; actual instruction identity changes
and ordinary provider boundaries still revoke them.

`region.rs` discovers at most 16 basic-block leaders and 192 guest instructions,
including both conditional successors and multiple 4 KiB code pages. An oversized
narrow-branch displacement declines at compilation to ordinary native blocks. It stops
before SVC, typed boundaries, exclusive/atomic/ordered operations and MOPS.
The scalar/vector/system lowerer and resident register ABI are shared with the
single-block compiler. For a root with a discovered backedge, reverse
reachability retains its strongly connected loop component; exit-only tails
become external edges and cannot invalidate loop invariants. Non-loop regions
retain their bounded forward CFG. Reverse postorder keeps diamond joins forward; internal
edges use native relative branches, with no forward-block budget/diagnostic
updates. CMPBR's narrow displacement uses a nearby branch island. Direct branches
to the next emitted instruction disappear. Detected loop heads are 32-byte
aligned within the arena's 64-byte-aligned fragments; the existing affine loop
already aligns its header to 64 bytes.

A must analysis tracks actual FP activation across the CFG. Untaken FP
successors do not load the vector bank. Proven-active internal edges bypass the
activation probe, including aligned loop backedges.

Only backward cycle cuts and external exits emit non-setting SUB/TBNZ. Static
mean forward distances estimate unequal paths; backedges subtract the target
prefix so loop-invariant entry work is not charged repeatedly. Numeric credits
and `fault_retired` in this production policy are approximate. Original PC,
registers, flags, memory effects and writeback/fault order are precise. A region
can overrun the lifted positive entry credit by at most 192 estimated instructions
(`max(request,64) + 192` bounds the reported slice credit); credit saturation is
unchanged. Zero requests do not execute. Exact APIs, ptrace/hard quotas and enabled
per-block diagnostics use the original exact compiler. Policy changes revoke
all approximate links before an exact entry.

Adjacent same-base, same-direction constant-offset operations spanning at most 256 bytes share
one Bias-TLB probe and an x30 anchor. Intervening native arithmetic is allowed
only when compile-time operand writes leave the base unchanged and scratch
allocation leaves x30 intact. Cold GPR and vector/pair data are supported. A
failed probe executes a per-instruction cold copy, including its ordinary TLB
hits rather than forcing the first access into a helper. A late hardware fault retries
only that instruction and continues its cold suffix, without replaying earlier
stores. The complete cold copies live after the CFG, so a successful group
falls directly into the next hot instruction without a skip branch or code hole.
Read groups use read rows; write groups use write rows. Mixed directions retain
individual operations. Unscaled
byte offsets select imm9 at compilation when a scaled immediate cannot represent
the exact address; integer and vector widths share that rule.

A forward fixed-point bounds analysis propagates unsigned byte/halfword loads,
UXTB/UXTH/UBFX, logical shifts, register copies, nonnegative SXTW,
constant masks and AND/ANDS definitions across basic
blocks. Joins retain a bound only when every predecessor proves it; merged
constant bounds use their maximum. Invariant register masks can size a span
once at admission, including 64 KiB halfword arrays. Checked multiplication and
addition reject extent overflow. Up to four invariant bases can admit protected
spans up to 1 MiB each. Each proven access is recorded separately; unknown
indices and constant-offset accesses retain ordinary probes. Mixed rights use the
existing read_write_span export.

Only regions whose root belongs to an internal cycle receive a span variant; acyclic
regions retain ordinary native probes, avoiding admission callbacks on short
table lookups. Every such loop entry, including native static/IBTC chains, reaches a cold admission
bridge. Success selects a second private native version and biases its bases
once; internal backedges bypass admission. A hot base used only by proven
indexed accesses can be biased in place. Bases also used by pointer arithmetic,
store data, branch operands or unbounded accesses keep their original guest
value. Their admitted host pointers live in Frame: the first occupies x26,
others load through x30. Cold bases use the same bound-pointer scheme. Non-span
operations restore x26's TLB role for their probe. Native indexed words need no
TLB lookup. All external/budget exits restore original guest bases.

Repeated entries reuse an admitted span only inside the same worker Session
borrow, with matching guest bases and contained lengths. Canonical exports still
own rights, contiguity and COW decisions. Session invalidation erases the per-plan
biases with its page rows; Rc metadata owners make region eviction safe, and
amortized retirement bounds metadata under long-slice churn. No span pointer
persists across borrowed slices. This is entry-side metadata, with no extra
instruction in native memory loops.

A cold miss or hardware fault restores every base before the canonical access.
If the access succeeds, spans are reacquired and execution resumes after that
operation in the fast version. Decline resumes after it in the ordinary version;
completed stores and writeback are never replayed. Failure/code invalidation
leaves at the exact original PC with canonical state. A declined partial loan
is discarded; frozen stable View page exports retain their existing validity,
while other providers invalidate before checked access. Canonical CPU banks
never contain biased bases at Rust boundaries. Frame drop erases borrowed plan
and bias metadata. No guest executable bytes change. Indexed regions retain
single-access fallback code rather than also duplicating grouped streams.

The first four distinct external fixed exits reuse four generation-owned link
cells. Other fixed exits and register targets use the existing pinned IBTC; cold
resumption refreshes colliding dynamic rows. Before promotion, the old BB arms
are detached so cells cannot retain the wrong target PC. Additional IBTC exits
cost more instructions than a fixed cell. Compatible existing incoming edges are promoted
individually; cold compilation does not clear all cache links. Any whole-mm
instruction identity change recompiles an affected cached region, even when its
root page token is unchanged. RX publication stays quiescent W^X and never
rewrites loaded guest bytes.

Environment `[flags]` defaults `jit_regions`, `jit_memory_groups`,
`jit_index_spans`, and `jit_loop_alignment` to true. Negative performance
results are investigated with controlled flag ablations, not default disablement. Choices affect cold compilation,
not per-instruction checks. They require cooperative execution with diagnostics
off; `jit_cooperative=false` or debugger precision wins. Android applies these
through the common ExecutionOptions hook; Apple/interpreter graphs do not gain a
JIT dependency. `run_cooperative_slice` exposes the same policy to a borrowing
embedding/benchmark; bounded `run_slice` remains exact.
