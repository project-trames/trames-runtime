# Thunk / Vulkan Phase 4 — 2026-11-30

Continues Runtime `931ab973`. Queue bookkeeping fences are reused after physical
completion. Submission captures immutable recording roots and current descriptor
snapshots, replacing full static resource-graph traversal on the default path.

## Lifetime and synchronization

Idle private queue fences are retained up to 64 per Backend. Reuse resets the
native fence and re-arms the existing completion observation. Logical timeline
completion can permit command reset before the bookkeeping fence signals; it
never returns that fence to the idle pool. Recycle requires actual native fence
completion and sole ownership. Guest fences keep their original path. Failed
submissions drop their selected private fence rather than accumulating unused
observations. Device retirement clears the idle pool.

The input's `_count.is_none()` test alone does not identify a reusable queue
fence. WSI acquire also uses private per-use backing that the driver can signal
again at later presentation completion. Those submissions are explicitly
nonrecyclable, preserving the existing acquire-fence isolation contract. No new
service, busy polling, global algorithm lock or ordinary-memory barrier is added.

Each recording caches static root references and their already-bound memory
intervals. Views/framebuffers have fixed structural closures; pipelines/layouts/
samplers own no guest RAM. Descriptor sets and secondary recordings are separate
mutable dependencies. Submission visits command buffers and current sets, rather
than traversing the complete static resource DAG. Address-exposed buffer roots
remain conservatively retained through the original address registry.

Immutable recording snapshots keep old roots alive through command reset until
physical fence retirement, including early logical timeline completion. When no
submission holds a snapshot, reset reuses its root/set/child array capacity.
Shared snapshots stay frozen and the new recording receives a separate owner.
Original command/set pending counts and native submission rollback remain.

Descriptor slots lazily cache current resource snapshots. Scope memoization uses
weak snapshot keys so a stale memo cannot pin old GPU buffers after a descriptor
rewrite. Each accepted submission owns strong current snapshots. Pending-set
updates retain old snapshots and the original changed-resource protection.
Offset/range-only rewrites with identical resource references keep the same
snapshot: coherent intervals already conservatively cover the bound resources.
Changed slots invalidate once; snapshots rebuild only when next needed.

Coherent scopes use shared immutable interval maps with copy on write. Empty
scopes allocate nothing; the common single-recording scope clones in O(1).
Merging distinct scopes or changing producer/readback intervals detaches the map,
preserving frozen submission ranges. Original CPU/native access permissions,
region ownership and shadow merge boundaries remain unchanged.

## Configuration and costs

Host process options `TRAMES_VULKAN_PRIVATE_FENCES` and
`TRAMES_VULKAN_SUBMISSION_SUMMARIES` default enabled; `0`, `false`, `off` disable.
They are sampled on Backend admission. The latter retains the original resource
DFS for rollback. Existing in-flight submission/accounting policies are unchanged;
64 bounds idle cached fences only, not host-managed unfinished submissions.

Recording admission now prepares scope metadata and duplicates static root
references (one pointer per root). Only command-buffer objects allocate recording
holders/snapshots. Descriptor snapshots own current initialized root references;
per-command weak keys retain small snapshot control blocks and metadata, not stale
GPU allocations. Cold descriptor changes and distinct-scope merges still allocate.
The original submission/semaphore wire parsing and driver completion observation
also retain their allocations. This phase does not claim allocation-free submit.

Object heads gain one optional holder pointer. Coherent Scope headers shrink from
24 to 8 bytes; sharing a nonempty map adds an Rc header/owner allocation.
Submission captures retain vectors of command recording and descriptor snapshots
until physical completion. Idle fence caching retains native fence objects plus
their Rust metadata; exact measured structure sizes and admission/submission costs
are recorded with isolated results below.

## Validation and measurements

Apple units: 76 pass, 28 ignored; Linux: 77 pass, 14 ignored in the final
benchmark-containing build. Strict release Clippy passes on both hosts. Twenty-five
serial patched Apple GPU cases and 11 Linux lavapipe cases pass. Simultaneously
disabling both options passes the Apple native suite (the enabled-cache-specific
case returns early when that feature is disabled). Existing CPU/network passes
are reused; Guest ICD source is unchanged from Phase 3.

New actual-driver cases observe 32 sequential no-fence submissions: enabled pooling
creates one fence, resets it 31 times and destroys none during the loop; disabled
pooling creates/destroys 32. A controlled physical-status mask after real GPU
completion exercises the same logical-completion transition as a final timeline
signal: command reset and logical buffer/memory retirement keep old static roots
until physical bookkeeping retirement, then release them. Descriptor snapshot
keys preserve unchanged slots and release stale samplers after the last in-flight
capture drops. Scope clone/merge/removal/readback tests prove copy-on-write
intervals preserve original snapshots. Existing timeline, acquisition, shared
mapping and shader-output cases remain green.

The same Phase 3 Guest ICD with original Alpine loader produces identical output
and pixels under old/new Runtime for five compute/render modes at one/four CPUs
(10 pairs). Worker calls remain 153/152/153 compute and 101/116 rendering; this
phase changes internal work, not the guest call protocol. A four-CPU template /
dynamic-rendering pair also passes with both host options disabled. Locked
FFI/Mac/Linux/Android and iOS device/simulator checks pass. No app installation or
public release is claimed.

Four alternating cycles per host use the same manual benchmark appended to
baseline `931ab973`, plus enabled / no-pool / no-summary candidate arms. Linux
precedes Apple with no builders or other tests during timing. The benchmark
retains 0/256/1024 real bound buffers on an empty native command buffer to isolate
submission dependency metadata, without GPU bandwidth/shader execution. Each
sample performs 100 timed actual submits, waiting/collecting outside the submit
interval. Recording admission is measured separately; it is a single setup per
case rather than a statistically broad recording workload.

| Host / roots | Recording baseline/new µs | Submit baseline/new µs | Submit speedup |
| --- | ---: | ---: | ---: |
| Apple / 0 | — | 2.715 / 1.880 | 1.44x |
| Apple / 256 | 8.937 / 16.521 | 21.211 / 1.462 | 14.51x |
| Apple / 1024 | 27.563 / 44.583 | 120.968 / 1.522 | 79.47x |
| Linux / 0 | — | 3.173 / 3.112 | 1.02x |
| Linux / 256 | 11.459 / 13.772 | 13.094 / 3.028 | 4.32x |
| Linux / 1024 | 31.690 / 42.981 | 44.388 / 3.147 | 14.11x |

At 1024 roots, submit + wait/collect round trips are 132.115 -> 10.292 µs Apple
and 80.338 -> 35.567 µs Linux. Recording admission grows about 62% / 36% there:
work is deliberately cached before submit, and additional root references / scope
metadata have a real cost. This kernel's recording-plus-one-submit total still
improves, but these numbers establish neither general scene FPS nor every
resource-layout distribution. Empty-root Linux round-trip latency is effectively
unchanged.

Disabling summaries restores the scaling cost. Fence pooling alone has modest,
variable timing gains: it removes native create/destroy calls, but observation
allocation and reset work remain. The Apple 1024-root no-pool arm has lower submit
time (1.355 vs 1.522 µs) and slightly lower round-trip time in these cycles; no
universal CPU improvement is attributed to pooling. Both planned options remain
enabled, with this driver/kernel variation retained in the raw evidence.

On both hosts, Object is 680 -> 688 bytes, Backend 1888 -> 1904 and Submission
184 -> 216. Cached fence Rust objects include their Rc header (about 704 bytes
per idle fence), plus vector capacity and opaque driver allocations. Recording
root/set/child and weak-key vectors add eight bytes per reference plus capacity;
nonempty shared interval maps also own Rc/tree/range storage. Original patched
driver observations retain a weak readiness Box per arm. These costs supplement
the metadata accounting above.

[Receipt manifest](thunk-vulkan-phase4-20261130/manifest.json) retains all raw
cycles, ablations, native tests, guest outputs/pixels, scripts and frozen artifact
identities. Paired product checks retain build logs. Continue Phase 5.
