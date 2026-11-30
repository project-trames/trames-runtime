# Deferred recording scope with original resource lifetimes

5.5A keeps the original Dependencies membership index and A/B/A interleaving
semantics. Once an original dependency is admitted, recording adds its stable
index to a reusable flat Vec. No repeated static-root Rc clone or interval-tree
work happens in that retain call. Descriptor sets and secondary command buffers
keep separate original dynamic snapshot/link handling. Native-only metadata
objects retain their original command dependencies, without a second summary
clone or even creating an empty summary for them.

Original dependency positions are append-only during recording. EndCommandBuffer
first succeeds in the original driver, then resolves pending indices once under
the existing Context lease. It clones the actual buffer/image/view/framebuffer
roots for frozen capture, walks their immutable binding closure and builds scope
in a locally owned compact sorted Vec of allocation IDs/intervals. Ordered appends
are cheap; arbitrary insertion retains sorted union semantics. The builder needs
no per-binding Rc::make_mut, staging Binding Vec or second sorted-array copy.
Descriptor content snapshots continue to invalidate by original slot generations.

The first measured implementation staged/sorted Binding values then copied them
into final ranges. Its source, ELFs and32-process cohort are retained separately.
Final construction avoids those allocations/copies. Large unordered interval sets
can still require quadratic Vec shifting, as the earlier incremental interval
merger did; common small scopes/ordered bindings take the short append path. The
byte-coverage oracle tests shuffled overlapping allocation intervals independently.
No additional graph-wide visited registry, lock, worker or polling mechanism.

Capture finalizes once before cloning an immutable Recording, also supporting
existing private fixtures that retain without an explicit native End. Original
Dependencies already deduplicates roots; no redundant sorting/dedup pass over
those unique object references is added. Read-only captures share scope Rc data;
merges preserve copy-on-write. All original descriptor/secondary dependencies
and actual GPU fence authority remain. Root ownership lasts through physical
private-fence retirement, including a logically completed/reset command buffer.

BeginCommandBuffer previously replaced native command contents without resetting
its old summary. It now resets recording metadata before truncating dependencies
and installs the new validated recording after native Begin succeeds. Explicit
reset/pool reset/invalidation clear pending indices before any later dereference.
No retained pointer into a reallocating dependency Vec exists. Tests prove the
new scope excludes old bindings while an already captured old root remains alive
until its capture/fence releases it. Index access uses the original internal
append/reset invariant, without guest-visible race errors or extra per-root checks.

Cost: one pending Vec header and a finished flag/padding (~32B/Recording), pending
index capacity8B/root retained for reuse, final Rc roots8B/root as before, compact
allocation entries plus interval Vec capacity. A second metadata pass, cold root
clones and interval insertion move to End; they do not become free. Scope retains
no guest pointer or native execution loan. Submission summary flags still provide
coarse rollback; full phase rollback uses paired product pins. No wire/disk ABI
change or new fine-grained flag. Validation measures retain, End **and total**,
with both old/new summary-on/off controls, all misses/negative samples preserved.
