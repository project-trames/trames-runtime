# Thunk / Vulkan Phase 2 — 2026-11-30

Continues Runtime `676498e8`. This round replaces native object-tree lookup,
recording membership scans, global pool scans and per-row driver descriptor
updates. No new coordinator, global lock or ordinary-memory barrier is added.

## Implementation and corrections to the input

- Default object storage is a generational slab: 20-bit index and 12-bit
  generation, generation zero invalid, exhausted slots permanently retired.
  Each bank has its own domain from the existing relaxed domain allocator.
  Object domains are separate from instance/device/queue/compile IDs; otherwise
  a slab generation would collide with the existing auxiliary-ID counter.
  The usual lookup is one array probe. Additional banks preserve host-managed
  capacity beyond one million slots. Destroyed and foreign IDs do not alias.
- Per-recording membership uses a bounded linear path through eight resources,
  then a lazy open-addressed pointer index. Repeated A/B/A recordings remain
  independent and deduplicate exactly. The input's single `last_retained` tag
  does not deduplicate A after B overwrites that tag. An owner-local index is
  required for its claimed behavior. Ordered structural dependency duplicates
  remain intact, including pipeline-layout set positions. Reset clears only
  occupied index entries and retains allocation capacity.
- Pools own dense child IDs; swap removal repairs the moved child's position.
  Descriptor pools also own a live reverse index of interested recordings.
  Reset visits the pool's actual children/interests, rejects pending commands
  before native reset and invalidates affected recordings. Weak recording links
  unregister in O(1); reset reuses their vector and reverse-index slots.
  Publication failure also removes its registered child. No production
  whole-object-table scan remains when pool indexing is enabled.
- Immutable layouts are sorted contiguous binding records, with precomputed
  slot bases and dynamic-only records/range bases. Descriptor bind uses pointer
  equality before layout comparison, stack arrays for up to eight sets and 64
  offsets, and visits only dynamic bindings.
- Descriptor resources occupy fixed two-reference slots. Instead of eagerly
  zeroing and scanning a potentially huge partially-bound array, the default
  store uses lazy 64-slot pages with an occupancy mask and dense active-page
  list. Resource traversal visits initialized slots only. Empty pages leave
  that list and retain allocation for reuse. Dynamic ranges are allocated only
  for dynamic bindings. Metadata allocation failure falls back to sparse
  storage without creating a new guest allocation failure.
- Descriptor updates stage owned native buffer/image/view arrays in a reusable
  worker-local scratch object. Pointers are installed only after vector growth
  finishes, consumed synchronously and cleared before storage reuse. Guest
  pointers and RefCell borrows do not escape to the driver. Ordinary one-binding
  writes read at most 64 payload elements into initialized stack words without
  wire/span heap allocation. Consecutive-binding and copy preparation can still
  allocate transient span/snapshot vectors.
- Normal write-then-copy packets issue one native `vkUpdateDescriptorSets`.
  An overlay lets copies observe earlier writes and copies in the same packet.
  Pure-write batches skip that index. Legacy mixed packets containing a write
  after a copy end the previous segment first, preserving their original order.
  Pending sets retain the original update-after-bind resource protection and
  coherent boundary. Metadata commits follow the native call.
- Immutable source samplers copied into mutable descriptors retain their native
  sampler object after the source layout/set and public sampler ID retire.
- Guest batches negotiate capability bit 17 for 128 records; old hosts retain
  32-record chunks. The independent 256-element payload bound remains.
  Templates write wire payloads directly, removing the old three 64-element
  temporary arrays and intermediate VkWriteDescriptorSet construction.

## Configuration and costs

Host process options are sampled once, default enabled:
`TRAMES_VULKAN_OBJECT_TABLE`, `TRAMES_VULKAN_RETAIN_INDEX`,
`TRAMES_VULKAN_POOL_INDEX`, `TRAMES_VULKAN_DESCRIPTOR_SLOTS`,
`TRAMES_VULKAN_DESCRIPTOR_BATCH_DRIVER`. Values `0`, `false`, `off` disable;
`tree` selects object-tree storage and `sparse` selects sparse descriptor slots.
These are host environment options. Existing shared/native ownership and caller
external-synchronization contracts remain in force.

A live slab slot occupies 16 bytes plus vector capacity; a freed reusable index
occupies four bytes. Retired slots retain their storage to prevent ABA reuse.
Recording indexes keep pointer and occupied-position arrays at a maximum half
load (plus the insertion triggering growth), amortizing reset/re-recording.
Pools add child and live-interest arrays only to pool objects. Per-set flat
storage pays an eight-byte directory entry per 64 declared slots, then 1040 bytes
per populated page and an eight-byte active-page index: about 16.5 bytes per
slot when dense, plus Vec/owner headers. Dynamic ranges cost 16 bytes per dynamic
element. Sparse holes do not allocate pages or enter resource iteration.

Reusable update scratch retains peak capacity until its Backend retires.
Mixed copy packets additionally maintain a temporary latest-slot index and
resource snapshots; pending-set updates retain their existing resource graph
work. Host batch envelope storage uses 9216 stack bytes at 128 records, and a
write payload uses 1536 initialized stack bytes. Guest batch storage increases
by 6912 bytes for the extra 96 wire records, while direct templates remove
3584 bytes of buffer/image/view arrays. These costs are explicit; this round
does not claim allocation-free submission or command replay (Phases 3–4).

## Validation and measurements

Apple units: 73 passed, 23 ignored; Linux: 74 passed, 9 ignored. Strict
release Clippy passes on both hosts. Twenty-one patched MoltenVK native GPU
cases and seven Linux lavapipe cases pass serially. All five Phase 2 options
simultaneously disabled pass the same 21 Apple cases. The existing native-driver
concurrent-test limitation from Phase 0 is unchanged; no production lock was added.

Targeted cases cover stale/foreign IDs, generation exhaustion and more than one
million host-managed slots; 513-resource A/B/A membership and repeated reset;
128 rounds of independent command-pool reset and descriptor-pool interests;
pending reset rejection; moved-child index repair; compact dynamic range bases;
100 staged writes/copies reaching one actual driver call; copy-from-write and
copy-from-copy snapshots; immutable sampler lifetime; sparse page removal and
reuse. Expanded overlay assertions after ELF freeze pass separately on both
hosts; production code and benchmark remained unchanged.

Actual guest ICD C serialization passes normal strict compilation and UBSan,
including legacy 32 and negotiated 128 records, long arrays, padded templates,
ordered copies and mixed resource types. Packaging mismatch rejection and the
original-musl ICD build pass. iOS device/simulator checks and locked release
FFI/Mac/Linux/Android product checks pass. Mac uses an archived current product
workspace with candidate Runtime and its unchanged CLI dependency.

The original Alpine loader, current Runtime and actual Apple GPU produce identical
compute, persistent coherent, batch-template, compatible dynamic rendering and
clear-attachment results with old/new ICDs at both one and four CPUs (10 pairs).
Only the ICD changes in that comparison: the old ICD already has command
batching. Template worker GPU calls fall from 161 to 159; other tested call
counts are unchanged. Pixel images and compute output match byte-for-byte.
Unchanged CPU/network acceptance is reused.

Four alternating baseline/candidate cycles use the same manual benchmark added
to Runtime `676498e8`. Linux precedes Apple, with no builders/tests during timing.
The benchmark times host object lookup and retention, actual native descriptor
bind and 32 one-element sampler writes. These are isolated throughput kernels,
not complete application FPS, general descriptor-mix or Zink measurements.

| Case | Apple baseline/candidate ns | Speedup | Linux baseline/candidate ns | Speedup |
| --- | ---: | ---: | ---: | ---: |
| Lookup among 4096 objects | 8.704 / 2.065 | 4.215x | 8.972 / 2.182 | 4.112x |
| Interleaved retain among 4096 resources | 267.707 / 3.718 | 71.994x | 289.616 / 3.715 | 77.961x |
| Bind one non-dynamic set | 121.428 / 40.426 | 3.004x | 169.216 / 105.131 | 1.610x |
| Batch of 32 sampler writes | 4632.594 / 1419.667 | 3.263x | 3526.861 / 1325.596 | 2.661x |

Object heads are 696 -> 680 bytes, Backend 1504 -> 1840 bytes on both hosts,
excluding pointed-to tables, pool metadata and retained scratch capacity.
Descriptor copy span/snapshot preparation and immutable-source sampler lookup
still have transient allocation / linear work. Incremental submission summaries
remain Phase 4 work. Complete application performance is not established by
these microbenchmarks. Continue ordered Phase 3.

[Receipt manifest](thunk-vulkan-phase2-20261130/manifest.json) retains compressed
raw logs, scripts, all four cycles, guest outputs/pixels and frozen artifact
hashes. Product check logs are retained in the paired product receipt.
