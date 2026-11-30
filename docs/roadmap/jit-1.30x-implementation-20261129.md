# JIT 1.30x implementation ledger — 2026-11-29

Owner plan: [frozen input](jit-1.30x-owner-plan-20261129.md). Baseline Runtime
`f7ca50c8`, Android `eb20c69`. Work proceeds Phase 1 → 4, with functional,
platform and performance evidence per phase. The whole budget remains open.

- Phase 1 implemented and validated:
  persistent typed Session frame and slice-scoped operand loans; compact read/write
  Bias-TLB; exact aggregate memory retirement; out-of-line slow stubs; dual
  conditional edges, indirect target cache and unified lazy FP scopes.
  [Final acceptance](../validation/jit-phase1-session-20261129.md): gzip 5.414x /
  5.493x native, about 60% less elapsed time; whole memory budget still fails.
- Phase 2 implemented: fixed 24-GPR / 32-vector / hardware-NZCV ABI,
  non-setting budget guards and typed cold helper bridges. Host ABI, full vector
  high halves, exact prefixes and Session slot erasure are covered. Acceptance
  and matched measurements: [Phase 2 receipt](../validation/jit-phase2-pinned-20261129.md).
- Phase 2.2 amendment delivered: default-off generated diagnostics, cooperative
  ordinary-session credits, 65,536 polls and bounded exact-prefix reuse.
  [Acceptance](../validation/jit-cooperative-budget-20261129.md): gzip 3.117x /
  3.009x native, 43.46% / 46.74% less elapsed than the resident-ABI baseline;
  optional diagnostic mode costs about 5.9%. The 1.30x gate remains open.
- Phase 3 mechanisms implemented and enabled by default: bounded CFG regions,
  same-base grouping, bounded indexed loans and loop alignment. Real-workload
  performance and coverage gaps remain open. Owner requires investigating
  negative results while keeping planned optimizations enabled.
  [Initial evidence](../validation/jit-regions-20261130.md). The follow-up adds
  observed heat promotion, fully out-of-line same-direction group fallbacks,
  cross-BB bounds/invariant masks and cold bases, native-chain span admission
  with post-miss rejoining, and four owned fixed exits.
  [Follow-up evidence](../validation/jit-regions-followup-20261130.md).
- Phase 4 delivered shared-page raw region gates and bounded affine loans with
  flags and sanitizer-aware concurrency acceptance. Shared micro elapsed falls
  97.99–99.40%; whole 1.30x performance acceptance remains open, as do general
  CFG batch leases. [Phase 4 evidence](../validation/jit-shared-pages-20261130.md).

Already delivered and reused: 512 operand rows, GPR/memory frame compatibility,
cross-page code links with whole-mm identities and packed W^X code pages.
The ledger in the input predates these changes.

Implementation clarifications:

- Keep the existing quiescent cache-private W^X arena; no concurrently writable
  alias of a callable executable page is needed.
- Filled-slot invalidation is O(number of admitted slots), not O(1); it avoids
  clearing untouched rows and removes every old alias/bias before slice exit.
- All Rust transitions, including native returns into the Rust runner, restore
  host FP state. Full guest vectors survive helpers; x18 stays reserved.
- Memory hit counts require exact path accounting. Per-block aggregation may
  need one native ADD; zero per-access diagnostic stores is the requirement.
- Predicted speedups, 99% admission rates and the asserted memory-hot alignment
  cause are hypotheses. Only matched measurements establish acceptance.
- Shared-region contention cannot clear another actor's bits. Reuse the current
  bounded wait/release protocol and physical-identity ordering.

- The initial input's adjacent-page hash proof was false: guest pages
  `0x1ffff000` and `0x20000000` both map to slot 256. Phase 1 used an OR of
  start/end deltas. The [owner amendment](jit-1.30x-bias-tlb-amendment-20261129.md)
  now clears delta bit 63 before adding size-1 in place: the same two
  flag-preserving instructions, without a second live delta. Byte probes
  still omit both instructions. This is the current emitted solution.

Phase 1 details:

- One stable heap frame slot belongs to each worker Session; RAII drops owned
  fault storage and erases borrowed CPU/provider/epoch pointers on return/unwind.
  Nested invalidation retries begin only after the earlier native frame returned.
  The slot's exclusive-use assertion and generic layout assertions compile away
  in release. Independent single scalar/SVC C fast entries remain available.
- Two independent conditional link slots retain both outcomes. A 512-slot
  indirect cache per temporary ABI class admits only checked, canonical full
  blocks. The unified product frame uses one of those classes, including NEON.
  Null entries also reject a guest target equal to the empty MAX tag.
- Incoming edges have source generations and O(1) swap-removal backreferences;
  eviction revokes related edges before releasing executable ownership.
- Native FP activation is lazy. Guest state remains active across integer/NEON
  links; generated suspend/resume bridges isolate Rust helper FP noise and every
  generated native return restores host controls/status before entering Rust.
- The exact memory aggregate uses one non-flag-setting ADD per retired block;
  cold helpers account fault/code-invalidation prefixes. No per-access hot
  diagnostic load/store chain remains. Phase 2 must carry this exact accounting
  through the new register ABI; its budget register also needs x24.
- Shared-memory code is unchanged in this phase. Reuse its prior Apple/Linux
  validation. Phase 4 sanitizer coverage must account for emitted/inline assembly;
  the input's "TSan 100%" statement is not an established result.


Phase 2 details:

- The fixed map follows the owner table exactly. Eight cold GPRs occupy one
  64-byte-aligned leading cache line; hot operands emit their original arithmetic
  directly. Scalar decode/lowering shares one semantic implementation with the
  legacy emitter through compile-time operand/flag methods.
- A 160-byte balanced outer assembly frame saves host x19–x30 and d8–d15.
  x18 is untouched. Guest vectors use their identity registers; every actual
  Rust helper preserves all 32 full-width q registers when active, restores host
  FP controls/status first and refreshes canonical CPU bank pointers afterward.
- Block/ordinary-memory paths never save/restore NZCV. SUB/TBNZ budget guards
  and cold debit restoration preserve flags and exact partial budgets, including
  public u64 budgets above i64::MAX. Memory writeback remains after successful
  access. The amended AND/ADD range proof is unchanged.
- A separate IBTC ABI class and matching cold-continuation eligibility keep
  resident entries distinct from temporary legacy paths. A real gzip run found
  the initial legacy runner's overbroad unified-frame continuation; both the
  mismatch and non-window exclusive-to-RET path now have dedicated regressions.
  Closed hardware LL/SC windows/MOPS stay typed; non-window exclusives use the
  same original native callback and reservation token within the resident ABI.
- Pure scalar/SVC C fast entries and tails remain available. No-epoch providers
  retain their original embedding behavior. Slot exclusivity is debug-only;
  layout/generic ABI checks are compile-time; test-only host canaries are absent
  from production.
- The full register map reserves x24 for budget. Exact exported diagnostics use
  three metadata instructions per scalar block or four per memory-containing
  block; no per-access hot store or architectural hot-register/NZCV boundary
  spill remains. Region aggregation in Phase 3 can amortize these diagnostics.


The owner's updated count policy supersedes the Phase 2 always-on diagnostic
accounting described above. Exact retirement remains available for stepping and
hard-budget acceptance, while ordinary unbounded workers yield at full blocks.
The [ordered full goal](acceleration-rounds-20261129.md) also retains all later
interpreter and thunk/Vulkan phases; this amendment does not complete them.
