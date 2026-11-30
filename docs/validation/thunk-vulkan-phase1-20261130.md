# Thunk / Vulkan Phase 1 — 2026-11-30

Continues Runtime `c6f77a7c`. Dedicated host-buffer imports now cover requests
smaller than a host granule, while shadow synchronization uses aligned words
and unchanged-page observations where the original provider qualifies. The
estimated 20–40x synchronization goal is not met; ordered work continues.

## Implementation

- Coherent, host-importable dedicated buffers enter the existing shared
  allocation path without requiring guest size to be a host-alignment multiple.
  The original allocator pads/aligned-zeroes owned storage to the larger of the
  imported-pointer alignment and host mapping granule. Object.size and guest
  binding/map bounds retain their original logical requirement size. Generic,
  image, unsupported-import and existing driver-owned allocation paths remain.
- The plan's `VUID-VkMemoryAllocateInfo-pNext-01874` reference concerns Android
  buffer export. Both fixed Vulkan 1.3.281 validusage.json and its
  [original specification source](https://raw.githubusercontent.com/KhronosGroup/Vulkan-Docs/v1.3.281/chapters/memory.adoc)
  specify `02806`: host-pointer imports cannot chain dedicated information with
  an actual buffer/image. The native import therefore omits that record for
  aligned sizes too; the guest dedicated-buffer request still selects this
  allocation. This corrects the plan rather than adding a hot validation layer.
- Shadow upload compares 64-bit words. Equal words skip; an aligned word whose
  eight bytes all changed uses one volatile 64-bit store. Mixed words write
  only changed bytes, preserving independent GPU outputs. Unaligned heads and
  tails keep their byte path. No new ordinary-memory barrier is introduced.
- Download uses one aligned volatile word read when CPU bytes equal baseline.
  Equal words skip immediately. Fully GPU-changed words extend one output run;
  mixed ownership falls back within that word. Only changed runs reach the
  original guest writer. Baseline commits follow successful writes, retaining
  failed and later runs for retry. The enabled path removes the previous 4KiB
  stack snapshot/copy; its original staging page remains.
- Backend tracks its existing shadow-mapping count under the original Context
  lease. All-direct `coherent_sync_scope` returns in O(1), preserving its call
  counter. Direct external-write revision notifications remain in their original
  completion paths. Scope construction / producer handling are later Phase 4
  work; an arbitrary scope of direct entries alongside other shadow mappings
  can still require scope traversal.

Host process options, sampled on allocation, default true:
`TRAMES_VULKAN_DEDICATED_IMPORTS`, `TRAMES_VULKAN_COHERENT_WORDS` and
`TRAMES_VULKAN_COHERENT_PAGE_SKIP`. Values `0`, `false`, `off` disable them.
The original `with_native_pointer_imports` embedding policy is preserved.
These are Runtime host options, not ICD guest-process variables or CPU `[flags]`.

## Observation qualification and costs

New tests exposed that serial Page.data_revision is only maintained while
parallel dirty tracking is active. Using it directly missed an ordinary scalar
write and a partial-page upload; these failures were reproduced before fixing
the implementation. The serial provider now reuses its already-maintained global
write revision. Unrelated writes invalidate observations, including call-packet
and stack writes. No per-store counter or shared RMW was added.

Shared Views, shared storage, backings, userfault and hardware pages decline the
new optional CpuMemory observation hook. Their coalesced revisions cannot certify
that concurrent cached writers are idle; they keep the fast word comparison.
The serial capability is consulted at the existing native checkpoint, after CPU
write exports retire. Future in-slice device calls must preserve that boundary.
This is partial coverage of the planned per-page clean skip, not a claim that
ordinary concurrent workers avoid all shadow reads.

Qualified serial mappings allocate optional 32B tokens per touched logical page
(0.78% of 4KiB; Option tuples are 32B rather than the plan's 24B estimate).
Whole mapped page fragments alone may publish clean upload observations.
Partial uploads and downloads invalidate them: readback can preserve unsent CPU
input bytes, so successful readback cannot itself mark a page clean. Other
providers allocate no token array. Optional budget/allocation failure retains
the ordinary byte path rather than failing an otherwise valid guest map.

Measured state size is 88B versus the original 48B (+40B per shadow mapping),
plus the token array when qualified; Backend adds one owner-local usize count.
A 4KiB baseline plus one token charges 4,128B and releases all bytes on drop.
The same mapping succeeds without a token when its explicit budget is 4,096B.
No allocation is introduced in the enabled per-word merge loop.

Dedicated imports may increase native-owned padding/budget by
`round_up(requirement, granule) - requirement` (12KiB for a 4KiB requirement on
a 16KiB host). They eliminate the shadow baseline and separate guest-byte copy.
Net RSS depends on the driver's original pooling; no universal RSS reduction is
claimed. The guest logical size does not grow with native padding.

## Validation

- Apple: 285 Memory and 69 Vulkan unit tests pass; Linux: 288 and 70 pass.
  Existing three manual Memory tests remain ignored. A later budget-test
  expansion passes separately on both hosts; unchanged production ELFs and
  earlier passing cases are reused.
- The new word/original-byte oracle matrix covers lengths 0–129, all eight
  alignments, mixed CPU/GPU byte ownership and failure/retry after the first or
  second output run. Existing write-only, failed-baseline and original hardware
  no-revocation cases pass. Full-word dense handling passes the same matrix.
- Serial observation regression covers writes, replacement/ABA, permissions and
  shared execution. It also passes with the native-code provider enabled on
  Apple and Linux; unchanged JIT/interpreter acceptance is reused.
- Apple M6 driver and Linux lavapipe explicitly run the three native overhead
  cases: batched reset plus dedicated 4/8/12/16/20KiB imports and shadow-token
  correctness. Tests check exact logical bounds, direct import identity, partial
  uploads, a partial first page, unsent CPU inputs, GPU output and mapping count
  retirement. Word/page optimizations disabled together pass the original
  shadow path on both hosts. No zero-selected GPU run is counted.
- Original patched Apple MoltenVK adapter: 19 native GPU cases pass serially.
  The pre-existing parallel-driver harness limitation is documented in Phase 0;
  no production global lock is added. Strict all-target Clippy and iOS device /
  simulator checks pass. Product pin/build receipts are paired separately.
- Guest ICD source is unchanged; its Phase 0 build/source/manifest checks are
  reused. No device installation, public release or end-to-end FPS claim.

## Matched four-cycle merge measurements

Identical manual benchmark source is appended to the unmodified `c6f77a7c`
archive and candidate, with output/count checks. Builds/tests stop first;
Linux VM and Apple run sequentially. Each case processes 32MiB, using individual
4KiB merge fragments. The 1MiB sweep is a working-set experiment, not a DRAM
bandwidth claim. Ratios are median baseline ns / median candidate ns.

| Case | Apple 4KiB | Apple 1MiB | Linux 4KiB | Linux 1MiB |
| --- | ---: | ---: | ---: | ---: |
| unchanged upload | 14.325x | 14.876x | 13.902x | 12.006x |
| sparse upload (1 byte/64B) | 8.031x | 7.647x | 7.823x | 6.099x |
| dense upload | 3.330x | 3.423x | 3.382x | 3.353x |
| unchanged download | 11.502x | 10.533x | 13.258x | 10.815x |
| sparse download | 4.932x | 5.311x | 5.319x | 4.708x |
| dense download | 4.791x | 4.518x | 4.852x | 4.556x |

The initial word version walked eight mask bits even for fully changed output;
its dense download was about 2x. Extending whole-word output runs directly raises
that case to 4.5–4.9x. Both sets of raw cohorts remain separate evidence.
These kernel measurements exclude transport, guest read/permission costs,
resource scoping and actual GPU execution. They do not establish the proposed
20–40x whole-synchronization gain. Dirty-byte loops and guest write callbacks
remain costs; shared/hardware page skipping remains follow-up work without
adding defensive per-store synchronization.

[Receipts](thunk-vulkan-phase1-20261130/manifest.json) retain source/ELF hashes,
raw cohorts, build/test logs and the exact benchmark recipe. Continue Phase 2
object/recording/descriptor work under the ordered best-effort policy.
