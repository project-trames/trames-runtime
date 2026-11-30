# One interpreter tail table across memory providers

4.5A erases the provider from State and all 64 static handler entries. run<M>
retains its synchronous exclusive provider loan and puts a thin raw pointer plus
an immutable four-function Provider<M> vtable into its stack State. No State,
provider pointer, callback or borrowed CpuSlice escapes this call; neither Engine
nor CodePage stores the vtable. A borrowed provider type need not be 'static: the
promoted table contains only function pointers, not M or a provider reference.

Cold decode, checked execution, instruction identity and page admission reconstruct
M only for the duration of their callback. No callback runs concurrently or keeps
a reference; no competing CPU reference is stored in State. Existing DataTlb
ownership, before_checked, code invalidation, exact-credit and unwind boundaries
remain unchanged. Option/permission/backend changes retain canonical authority.
Pure const-tag tails use a real zero-sized PureMemory with failing byte methods,
never a forged/uninitialized Memory reference. Those ALU/branch cases use no
provider method or indirect callback. Fast memory/fusion handlers still use their
existing DataTlb rows. There is one process-wide immutable ALL table.

The vtable adds one pointer (8B on AArch64) to stack State and four function
pointers (32B) per provider specialization. Cold checked accesses now pay an
indirect call and dynamic tag dispatch; no free performance claim. Exact-drain
execute_cold still specializes its mixed switch by provider in 4.5A. Removing that
remaining duplication and const-tag checked dispatch belong to 4.5B.

The proposed data=None CHECKED table duplicates an existing mechanism: CodePage
fast_memory is part of its cache key, decode_slot calls checked_memory when no
DataTlb exists, compact tags22/23/56..59 are already direct checked tails, and
extension forms retain fast=false. Only admitted-data pages that later decline
can still traverse the fast-to-checked chain. No second 512B table is added or
credited with a fictitious optimization.

Cross-provider tests alternate direct Memory and borrowed parallel Views using
one warmed Engine, including exact drain and fast traces, then destroy and
replace a provider. All original architecture, exceptions, permissions, atomic,
fusion, code-coherence and small-host-stack long-tail tests remain.

Code sharing is unconditional, not a new runtime feature flag. Existing CPU flags
still disable individual interpreter facilities. Source/pin rollback restores
the old provider-specific tails without disk or guest ABI changes.
