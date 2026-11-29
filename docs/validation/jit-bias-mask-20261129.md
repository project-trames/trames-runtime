# Bias-TLB owner amendment: in-place AND/ADD — 2026-11-29

The [updated owner solution](../roadmap/jit-1.30x-bias-tlb-amendment-20261129.md)
is now emitted by the native memory lowerer. It replaces the two-endpoint
ADD/OR sequence from `336f85dd` with:

```asm
sub x10, x17, x10       // existing: clean address - cached tag
and x10, x10, #0x7fffffffffffffff // only size > 1
add x10, x10, #size_minus_one    // only size > 1
lsr x10, x10, #12       // existing
cbnz x10, cold         // existing
```

Both variants add exactly two flag-preserving instructions for wider operands;
bytes omit both. No new branch, NZCV operation, permission check, barrier or
runtime policy is introduced. The new sequence does not keep a second delta
live in x11. x11 is still needed earlier for the current ABI's hash/table address;
this is not a claim that the entire current lowerer reserves fewer registers.
The in-place form fits the later three-temporary pinned ABI more directly.

After TBI cleanup, A < 2^56 and T is a clean page tag or EMPTY=2^57. For A<T,
D has bit 63 set; masking leaves D in [2^63-2^57,2^63-1]. Adding size-1 (at most
63 for current native operands) cannot wrap to a page offset. For A>=T, the mask
is an identity and D+size-1<4096 is the exact one-page bound. The proof requires
no adjacent-page hash assumption and covers the existing slot-256 collision.

Validation:

- Linux native JIT: 91 unit tests passed, 4 existing explicit/manual audits
  ignored; 158 differential tests passed. Strict all-target Clippy passes.
- The range oracle uses non-wrapping u128 intervals for every width 1..64 and
  future 256-byte spans across page starts/ends and the clean-address extremes,
  plus EMPTY tags. It also compares the old OR formula. Native tests retain the
  colliding next-page/TBI fault case and assert the exact two emitted words.
- All 16 NZCV combinations and budgets 1..25/64 now cover both byte and 8-byte
  loads/stores with ADC between them. The expanded test and Clippy pass after
  changing this test-only coverage; unchanged passing cases are reused.
- Android AArch64 native JIT all-target check, Apple default JIT check and iOS
  CPU facade check pass. Shared Memory, dependency manifests, stack/FP ABI and
  executable allocation are unchanged; prior unrelated validation is reused.

There is no new timing claim. The [Phase 1 samples](jit-phase1-session-20261129.md)
remain attached to their original OR-variant source/binary hashes. Static work
is unchanged and one temporary value is removed; end-to-end performance is not
retimed for this small replacement. The complete 1.30x goal remains open.

[Compressed checks and exact source hashes](receipts/jit-bias-mask-20261129/source-sha256.json).
