# Interpreter write-page admission and exclusive reservations — 2026-11-30

This is a focused correction to Phase 2 (`58659fb6`), independently validated
and delivered before the remaining Phase 3 work. It changes no public ABI,
configuration, mapping custody or synchronization interface.

A successful checked store could admit a whole writable page while this CPU
still held an LDXR reservation. Frozen View admission invalidated the whole
page, incorrectly failing STXR after an unrelated 16-byte-granule store. Serial
Memory could also admit after an unrelated store, allowing a later hot store to
the reserved granule to bypass its precise invalidation. Clearing rows only
when LDXR establishes its token is insufficient for either sequence.

The cold write-page admission now declines while the CPU's existing local
reservation is active. Stores in that window use canonical granule tracking;
SC/CLREX ends the window and normal admission resumes. Existing read loans and
ordinary hot loads/stores gain no checks, fences, locks or atomics. The extra
cost is one local CPU-state check on cold write admission and canonical stores
inside an active reservation window; there is no permanent page revocation.

The public `Cpu::step` oracle regression covers Memory and private View, budgets
1 and 2048, cold/warm decode reuse, unrelated offsets 16 and 64 bytes, and a
subsequent same-granule store. Unrelated writes preserve SC success; the same-
granule write must make it fail. The new test fails on the published Phase 2
source and passes with this isolated patch on Apple and Linux AArch64.

Validation used a clean Phase 2 source snapshot plus only this patch/test,
excluding the in-progress Phase 3 changes. The unchanged Phase 2 platform/ABI
checks and normal-path measurements are reused; no new performance acceptance
is claimed. [Logs, patch and hashes](interpreter-reservation-loans-20261130/checks.json)
retain the failing baseline and passing focused runs. The ordered phase sequence
continues with Phase 3.
