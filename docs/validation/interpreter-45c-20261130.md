# Interpreter 4.5C — shared DataTlb assessment and remaining contract

This optional phase was evaluated against final Memory2B-2/JIT3.5D rather than
treating slice removal as proof. **Unleased writable SharedDataTlb is not shipped.**
No speedup, zero-RMW, TSan pass or full shared cache implementation is claimed.
Reuse final4.5B source/build/test/cohort evidence; this assessment changes no code
and intentionally triggers no duplicate CPU/product/performance verification.

Current DataTlb Entries retain unleased pointers until their slice Loan drops.
View::interpreter_page already lends constants or actual private_access-qualified
storage; ordinary mutable Guarded storage declines. CpuMemory's default page
capability declines. Ordinary private primitive/structure/pair/fusion helpers use
Rust raw scalar accesses under that private authority; enabling shared rows alone
would also require replacing each relevant primitive with architecture-qualified
raw accesses. AArch64 hardware atomicity is necessary but insufficient.

Actual opaque atomic_update FnOnce callbacks still require atomic read/modify/
write exclusion. Counterexample: opaque increment reads0, ordinary Store100 runs, then
the callback writes1. Legal serialized outcomes are100 or101, not1. Stack staging
removes guest references but does not make that transaction retryable or atomic.
Large native/chunk callbacks and monitor/charge transitions additionally retain
original region ownership. No new guest race errno or deterministic winner is
introduced to disguise this API gap.

JIT3.5D solves a narrower case with actual bounded shared leases, preserving those
transactions and raw pointer lifetime. The existing native batch interface is
native-code cfg scoped; it does not authorize a shared pointer for a complete
arbitrary interpreter trace. A separately qualified bounded interpreter macro
loop could reuse such leases, but that is not the proposed light SharedDataTlb
and requires control-flow/precise-exit proofs absent here. Adding per-scalar
locks to a second cache retains RMW, duplicates existing Memory2B-2 canonical rows
and has no measured2–3x evidence; it has not been presented as a completed target.

Further implementation requires typed retryable hardware atomics or original
byte ownership that covers all racing callbacks, plus cold page-token/monitor/
quota retirement and all fused/scalar accesses. It must not add ordinary-write
counters/fences, function/global serialization or a service/polling thread.
Until then current checked transport and qualified immutable/private DataTlb stay
enabled. Remaining checked double expansion is a separate 4.5B documented gap.
Rollback is simply existing interpreter_data_tlb=false/core flags or paired pins;
no new option or production partial shared path needs maintenance.

[Final4.5B measured source/checks/negatives](interpreter-45b-20261130.md).
