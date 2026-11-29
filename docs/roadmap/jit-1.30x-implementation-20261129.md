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
- Phase 2 pending: pinned GPR/vector ABI and flag-preserving budget guards.
- Phase 3 pending: bounded CFG regions, same-base grouping, bounded indexed
  loans and controlled loop-layout experiments.
- Phase 4 pending: canonical shared-page raw region protocol and bounded loans,
  including sanitizer-aware concurrency acceptance.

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
