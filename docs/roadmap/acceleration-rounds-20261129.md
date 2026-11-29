# Ordered acceleration rounds — 2026-11-29

Owner sequence: finish the amended JIT count policy, then JIT Phases 3 and 4,
then interpreter Phases 1–4, then thunking/Vulkan Phases 0–5. Each delivery round
advances one phase. Every phase needs implementation, focused tests, applicable
Apple/Linux/Android checks, measured overheads and a main commit with paired
pins. Configurable optimization choices belong in the environment flags. A
partial implementation or failed performance gate does not complete the round's
full goal; document remaining requirements and continue the same sequence.

The full goal is still **active**. No later phase is considered done from an
earlier compatible implementation or a green test that does not exercise it.

## Plan inputs

Live owner plan directory: `/Users/main/.gemini/antigravity/brain/022c6bcd-cc3a-4d81-92da-1e289d5924e6`. Re-read the relevant live plan when entering
its phase; these hashes identify the versions inspected for this count revision:

- `jit-1.30x-plan.md`: `2b1a10fd7f2ba70d6d416d6cd3685c8a35fb64a008a1e713659875786e26a0e0`
- `interpreter-acceleration-plan.md`: `91613e3f7f83afed986c9678ed8104c0c3a46cfcc42320ab13916bc311d3bde5`
- `thunking-vulkan-acceleration-plan.md`: `de24cfc88be5e00040e0ff1d9d05689a7bdbc36df63d8ff8b15a5c3f9639698e`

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
- JIT Phase 3: pending full bounded CFG discovery, internal native branches,
  backedge/exit-only approximate budgeting, same-base groups, bounded-index loans,
  and controlled alignment. Per-basic-block SUB/TBNZ is still present until this
  phase; it is not claimed removed by the Phase 2.2 amendment.
- JIT Phase 4: pending canonical shared-page inline region gates and bounded batch
  leases, including concurrency/sanitizer-aware evidence and the whole 1.30x gate.
- Interpreter Phase 1: pending software data bias TLB and frameless memory handlers.
- Interpreter Phase 2: pending register file, compact decode and zero-count dispatch.
- Interpreter Phase 3: pending high-frequency fallback handlers.
- Interpreter Phase 4: pending macro-op fusion and full performance acceptance.
- Thunk/Vulkan Phase 0: pending clock/query/cache and uncontended lease fixes.
- Thunk/Vulkan Phase 1: pending coherent direct mapping and word/page synchronization.
- Thunk/Vulkan Phase 2: pending handle slab, retention and descriptor batching.
- Thunk/Vulkan Phase 3: pending compact command tape and allocation acceptance.
- Thunk/Vulkan Phase 4: pending internal fence pooling and submission scope summaries.
- Thunk/Vulkan Phase 5: pending native stub fusion and in-slice calls across engines.

## Precision policy and known scope

Production scheduling credit is approximate and may finish at a whole-block
boundary. A positive slice shorter than one block can overrun by at most 63
instructions; zero credit cannot execute. Debugger stepping and explicitly hard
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
