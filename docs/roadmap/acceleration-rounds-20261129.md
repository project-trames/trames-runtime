# Ordered acceleration rounds — 2026-11-29

Owner sequence: finish the amended JIT count policy, then JIT Phases 3 and 4,
then interpreter Phases 1–4, then thunking/Vulkan Phases 0–5, then Memory
Phases 0–5, then VFS Phases 0–4. Each delivery round
advances one phase. Every phase needs implementation, focused tests, applicable
Apple/Linux/Android checks, measured overheads and a main commit with paired
pins. Configurable optimization choices belong in the environment flags. A
partial implementation or failed performance gate does not complete the round's
full goal; document remaining requirements and continue the same sequence.

Owner scope update (2026-11-30): **this batch ends after Memory Phase 5 and the
consolidated delivery/rollback documentation. VFS starts in the next owner
round.** Earlier JIT/interpreter/thunk phases were delivered under the best-effort
policy; their numerical misses remain open. No later phase is considered done
from an earlier compatible implementation or a green test that does not exercise
it. The final batch index is maintained in the product repository at
`docs/validation/acceleration-round-summary-20261130.md`.

## Plan inputs

Live owner plan directory: `/Users/main/.gemini/antigravity/brain/022c6bcd-cc3a-4d81-92da-1e289d5924e6`. Re-read the relevant live plan when entering
its phase; these hashes identify the versions inspected for this count revision:

- `jit-1.30x-plan.md`: `2b1a10fd7f2ba70d6d416d6cd3685c8a35fb64a008a1e713659875786e26a0e0`
- `interpreter-acceleration-plan.md`: `91613e3f7f83afed986c9678ed8104c0c3a46cfcc42320ab13916bc311d3bde5`
- `thunking-vulkan-acceleration-plan.md`: `de24cfc88be5e00040e0ff1d9d05689a7bdbc36df63d8ff8b15a5c3f9639698e`

Owner added these later inputs on 2026-11-30; implementation order above is
unchanged within earlier rounds:

- `memory-acceleration-plan.md`: `333474906bd39ff9cf9e99efbffcf0e673a0e5da2d8662c794f8e3dfd8e1d004`
- `vfs-acceleration-plan.md`: `f9470298fbabbbe09266838889d2fa1e8a9abe80928325f19d87999e13546221`

## Delivery status

- JIT Phase 1: delivered; prior measurements/limits remain in its receipt.
- JIT Phase 2 resident ABI: delivered at `0aa4fc9e`; the count-policy amendment
  below supersedes its always-on diagnostic accounting.
- JIT Phase 2.2 amendment: delivered default-off emitted statistics,
  whole-block cooperative credits, a 65,536-instruction scheduling quantum,
  bounded exact-prefix reuse, and environment flags. Linux 102 unit / 159
  differential passes; Apple 154 differential passes. Matched gzip improves
  43.46% / 46.74% to 3.117x / 3.009x native; diagnostic mode adds about 5.9%.
  The whole 1.30x memory gate still fails (4 pass / 8 fail). Evidence:
  [budget receipt](../validation/jit-cooperative-budget-20261129.md).
- JIT Phase 3: bounded CFGs, backedge/exit-only approximate budgets, same-base
  groups, bounded-index loans and aligned loop headers implemented behind
  `jit_regions=true`, enabled by default as requested. Negative performance
  results must be investigated and recorded, not handled by disabling features.
  Real-workload and full 1.30x acceptance remain open.
  See [implementation, regressions and measurements](../validation/jit-regions-20261130.md).
  Follow-up implements heat promotion, tail cold streams, cross-BB/dynamic-mask
  bounds, cold bases, native-chain span admission/rejoining and four fixed exits.
  [Follow-up receipt](../validation/jit-regions-followup-20261130.md) records
  the remaining measured gap; this is not a claim that the JIT goal is done.
- JIT Phase 4: shared-page inline region gates and four-page/256-iteration affine
  batch leases delivered with configurable flags. Linux native 136 unit / 159
  differential passes, Apple 154 differential passes, and six TSan shared-region
  cases pass. Shared micro elapsed falls 97.99–99.40%; gzip is 3.194x / 2.803x
  native. The full 1.30x gate still fails (4 pass / 8 fail). General CFG batch
  leases remain an explicit deviation; continue the ordered phases under the
  owner's best-effort policy. See [receipt](../validation/jit-shared-pages-20261130.md).
- Interpreter Phase 1: software data page loans and frameless fixed-width handlers
  delivered behind default-on `interpreter_data_tlb`. Apple/Linux 64 interpreter
  unit tests, two register-state and two small-stack long runs pass; JIT 154/159
  differential cases pass. Gzip improves 1.696x/1.703x, private micro 2.37–4.67x;
  integer and checked-mode regressions remain recorded. Full performance targets
  fail; continue Phase 2 under the best-effort policy. See
  [receipt](../validation/interpreter-data-tlb-20261130.md).
- Interpreter Phase 2: 34-slot register roles, 16-byte decode rows/cold words,
  pointer-counted traces, register-carried flags, exact cold drain and default-on
  cooperative scheduling delivered. Apple/Linux 66 interpreter units and both
  six-million-step small-stack cases pass; real concurrent worker exact quotas
  pass. Micro speedup is 1.01–2.06x against Phase 1, matched gzip 1.987x/1.988x.
  Full 5–8x-native memory and cumulative 64KiB code-growth aims still fail.
  Extended compare/LUT tails retain frames. See
  [receipt](../validation/interpreter-compact-traces-20261130.md).
- Interpreter Phase 2 correction: cold write-page admission now waits until the
  CPU's active exclusive reservation ends, preserving precise 16-byte invalidation
  without new checks on hot stores. The isolated Phase 2 oracle regression passes
  on Apple/Linux after reproducing the published-source failure. See
  [receipt](../validation/interpreter-reservation-loans-20261130.md).
- Interpreter Phase 3: cached system/FP/SIMD/CRC/ordered and contiguous structure
  families, pure fallback qualification and one static dispatch table delivered
  behind default-on `interpreter_cached_extensions`. Apple/Linux 74 unit cases,
  budget 1–16 matrices and 154/159 JIT differential cases pass. Gzip improves
  1.029x/1.036x; integer micro regresses 5–12%, with dispatch costs recorded.
  Cumulative exact .text growth is 57,640B Apple / 53,680B Linux (<64KiB).
  Full native-ratio/application goals remain open. See
  [receipt](../validation/interpreter-cached-extensions-20261130.md).
- Interpreter Phase 4: reached-word TST/branch, load/CBZ and same-base pair
  fusion delivered with default-on `interpreter_fusion`. Final Apple/Linux
  coverage totals 81 units (74 unchanged reused), 154/159 JIT differential
  passes and frameless new families, at most 55 audited hot bodies / 20KiB
  per provider. Four-cycle whole-interpreter comparison against `cc7a3203`:
  gzip 3.561x/3.568x, CoreMark 2.407x, fixed memory 7.348x, Vim 1.207x,
  Python 1.184x, GCC 1.075x and sustained SMP 1.217x. All outputs validate.
  Shared/checked regressions, bimodal native hot timings, 5–8x-native memory
  misses and cumulative .text growth 85,672B/93,648B remain explicit limits.
  Continue ordered phases under best-effort policy; see
  [receipt](../validation/interpreter-fusion-20261130.md).
- Thunk/Vulkan Phase 0: optional native timing, folded 256-slot validation,
  negotiated batched resets, adaptive yielding waits, retained immutable driver
  data/tables and AArch64 RCsc quiet unlock delivered. Apple/Linux native-entry
  gains 1.849x/2.400x; Linux memory-property queries 17.447x. Small Apple property
  and Context regressions / variance remain recorded, with per-registry +15KiB
  and per-physical ~7.5–9KiB cache costs. Units, native GPU tests, strict Clippy,
  iOS targets and TSan pass; original parallel native-driver test failure also
  reproduces before the change. See [receipt](../validation/thunk-vulkan-phase0-20261130.md).
- Thunk/Vulkan Phase 1: padded dedicated imports, word shadow merges,
  commit-after-success download runs and all-direct scope early return delivered.
  Serial observations reuse the existing global write revision; shared/hardware
  providers keep word comparison, without new per-store metadata. Four-cycle
  merge kernels improve unchanged upload 12–15x, unchanged download 10.5–13.3x,
  dense download 4.5–4.9x; the 20–40x whole-sync estimate remains unmet. Native
  GPU/word-oracle tests, metadata budgets, platform checks and cache costs are
  recorded in [receipt](../validation/thunk-vulkan-phase1-20261130.md).
- Thunk/Vulkan Phase 2: generational object banks, recording-local membership,
  pool child/live-recording indices, compact dynamic layouts, paginated fixed
  descriptor slots, one driver call per normal write/copy batch, negotiated
  128-record guest batches and direct template packing. Four alternating cycles:
  lookup 4.1–4.2x, interleaved 4096-resource retention 72–78x, bind 1.6–3.0x,
  batch32 2.7–3.3x. Object heads save 16B; Backend adds 336B plus retained scratch
  capacity. Apple/Linux, native GPU, rollback, Guest compute/render, iOS and
  paired product checks pass. See [receipt](../validation/thunk-vulkan-phase2-20261130.md).
- Thunk/Vulkan Phase 3: negotiated prefix-sized arguments, reusable 64KiB tapes,
  merged End, one snapshot/header preflight, reused Device references and stack /
  borrowed hot payloads. Four cycles: viewport 1.70x Linux / 1.97x Apple; old
  fixed/new fixed/tape Rust allocations 131/3/0 per publication (64/64/1024
  commands). Complex rendering/sync/query paths retain allocations; full all-op
  zero allocation is partial. Guest outputs, rollback, native GPU, Apple/Linux,
  iOS and paired products pass. Costs and receipts:
  [validation](../validation/thunk-vulkan-phase3-20261130.md).
- Thunk/Vulkan Phase 4: bounded idle queue-fence pool (WSI acquire backing
  excluded), immutable recording roots, weak descriptor-snapshot memo keys and
  COW coherent scopes. Native count: 32 no-fence submits use 1 create/31 resets.
  Four-cycle 1024-root submit kernels improve 14.1x Linux / 79.5x Apple; admission
  grows 36% / 62%, and pool-only timing benefits are variable. Native lifetime,
  descriptor release, rollback, actual Guest GPU, platform/product checks pass.
  Exact costs and remaining allocations are in the
  [receipt](../validation/thunk-vulkan-phase4-20261130.md).
- Thunk/Vulkan Phase 5: reached interpreter MOV-prefix fusion, software RET
  completion, one JIT RAII loan retirement and synchronous Registry/Vulkan
  continuation delivered with default-on `native_stub_fusion`. Apple/Linux
  worker 79 passes each; explicit Linux native JIT 136 unit/159 differential
  passes, matched real-GPU profiled/unprofiled 1/4-CPU pairs pass. Isolated
  Registry improves 1.067x Apple/1.019x Linux; Vulkan metadata 1.070x/1.077x.
  Large roundtrip reduction is not established; a dedicated JIT five-word
  terminal remains unimplemented. See
  [phase receipt](../validation/thunk-vulkan-phase5-20261130.md).
- Memory Phase 0: delivered frozen original examples and optional B1–B5 manual
  benchmark on Apple 16KiB/Linux 4KiB. Protected lazy exports are 0%/100%, while
  existing interpreter software exports are 100% on both; 8MiB raw copy uses
  2048/8 callbacks. Dynamic site misses cost 324/392us. Apple/Linux memory units
  301/305 plus 6 integration passes each; no production optimization claimed.
  See [baseline receipt](../validation/memory-phase0-20261130.md).
- Memory Phase 1: delivered mapped anonymous windows across 16KiB and pure
  interpreter configurations, distinct software DirectPage/bounded span API and
  JIT consumers. Apple B1 100% bounded exports, eight copy callbacks instead of
  2048; protected exports remain hardware-only. Both startup switches/rollback,
  16KiB neighbor/reuse, COW/ZERO/revision regressions pass. Apple/Linux memory
  307/311 units plus 6 integrations; interpreter 83 each; native JIT 136/159.
  Apple B3 same-binary mapped/heap is 0.904x single-thread (known regression,
  retained default-on; lookup work follows). See
  [phase receipt](../validation/memory-phase1-20261130.md).
- Memory Phase 2: delivered checked single-translation View scalar fallbacks,
  bounded native-site probes, hashed small-window lookup/filter and sorted linker
  fixups. Apple/Linux memory 311/315 plus 6 integrations, interpreter 83 each,
  native JIT 136/159 and four-product/iOS checks pass. B2 time reductions are
  Apple 31/33/15%, Linux 28/32/15%; common B5 registry lookups <2ns. B3 adds a
  measured 1–4% regression; arbitrary >1MiB interval fallback remains linear.
  See [phase receipt](../validation/memory-phase2-20261130.md).
- Memory Phase 3: delivered configurable boxed View TLB (default 2048),
  epoch-checked snapshot-local recycling, 64 reader shards and idempotent private
  write exports. Native memory 319/323, default 299/302, workers 79 each, CPU/
  product/iOS checks pass. Incremental B3 Apple 2.26x/2.58x, Linux 1.23x/1.70x;
  fresh Phase-0 comparison reaches the 2.5x lower bound only on Apple 4-worker.
  Apple B4 regresses ~3%; 48KiB per retained software table/cold pool locks are
  recorded in the [phase receipt](../validation/memory-phase3-20261130.md).
- Memory Phase 4: delivered lazy observed-region versions, actual backing
  consumer preservation, exact native-batch write masks and cacheline-separated
  metadata. Frame stays 176B; production page header 160B including an added 8B
  history mask. Initial shared-write regression was investigated/fixed; formal
  incremental B4 gains Apple 1.33x/1.29x, Linux 1.18x/1.22x. Original 3–6x goal
  remains unmet; Apple B3 four-worker regresses 4.8%. Native/default memory, CPU,
  flags/products/iOS and TSan 86/96 cases pass. See
  [phase receipt](../validation/memory-phase4-20261130.md).
- Memory Phase 5: delivered hot access/cold commit/hardware/test modules;
  parallel.rs shrinks 3548 to 697 lines. All 161 audited function bodies match
  Phase 4 after whitespace/cosmetic-comma normalization. Apple/Linux four-package
  suites, strict Clippy and product/iOS checks pass. Fresh Phase-0/5 comparisons
  give B2 Guarded/Exclusive time reductions 37–40% Apple / 37–39% Linux;
  ReadOnly remains only 15–16%. B3 reaches 2.115x/2.372x Apple and
  1.204x/1.686x Linux; B4 reaches 1.869x/1.356x and 2.124x/1.763x.
  Original B3/B4 targets remain unmet on the final cohort. Lookup-only B5 is
  below 2.5ns, not the full signal roundtrip (1746ns/573ns). See
  [final memory receipt](../validation/memory-phase5-20261130.md).
- VFS Phases 0–4: **not started; next owner round**, including the baseline.
  Metadata/small-I/O baselines, logical WAL/deferred durability, hostfs lookup,
  read-buffer/path-cache reuse and lock/source structure are outstanding.

## Precision policy and known scope

Production scheduling credit is approximate and may finish at a whole-block
boundary. The default path can overrun a short positive entry by at most 63
instructions; optional regions can overrun the lifted positive credit by at most
192 estimated instructions. Zero credit cannot execute. Debugger stepping and explicitly hard
quota/test entry points retain exact retirement. CPU PC, faulting instruction,
register state and delayed memory writeback remain precise in every policy.

The current cache already refuses prefix targets as canonical hot links, so the
amended input's claim that such links are currently overwritten is outdated.
Remaining prefix publication/TLB invalidation is real; cooperative slices avoid
it, while bounded cached exact prefixes retain RX owners without republishing.
Legacy no-epoch frame code still uses its original control/accounting ABI; normal
Linux/Android Memory/View execution uses the resident path. Optional diagnostics
are emitted by that resident compiler only when requested. Cold Rust/typed
window bookkeeping can remain; it is not a per-access generated counter.

No phone/emulator run is required for these Mac/Linux-hosted CPU rounds. Reuse
unchanged shared-memory checks, preserve unrelated CLI work, and remove only
batch-owned build caches after freezing raw evidence and ELFs.

## Owner execution policy — 2026-11-30

Continue one phase per delivery round within the currently authorized batch;
the latest scope ends at Memory Phase 5. Functional and
platform failures must be fixed before delivery. A measured performance miss is
recorded with its cause and remaining work; it does not block entering the next
phase or establish that the performance objective passed. Keep the planned
optimizations enabled and investigate regressions.

Normal disk operations must not synchronously flush every operation at any
layer, including `DiskOptions::default()`. VFS Phase 1 uses deferred persistence
throughout, with explicit fsync/fdatasync/sync, checkpoint, compaction and orderly
shutdown as durability boundaries. Do not retain StrictPerOp to preserve old
sync-trace assertions: update those tests to the intended contract.

Interleaved command recording and shared-page accesses prioritize the lowest-cost
correct implementation: reuse tables and bounded region leases, keep immutable
qualification at admission, and avoid repeated whole-graph scans or defensive
per-access checks unrelated to actual ownership/monitor requirements. Native
Rust slices and software exclusive monitors continue using the same original
region protocol; no second global safety lock is introduced.
