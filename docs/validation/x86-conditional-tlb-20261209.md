# Conditional x86 monitor TLB protocol · 2026-12-09

The private mailbox adds mode/address/protocol words at 0xd0/0xd8/0xe0. Only
protocol=1 opts in: mode=0 skips invalidation, mode=1 executes INVLPG, and every
other mode reloads CR3. Protocol=0 retains the unconditional CR3 reload used by
existing transports, including KVM. Entry offsets and the 4096-byte image stay
unchanged; no Linux userspace ABI or ordinary guest memory ordering changes.

The monitor clears mode only after executing invalidation. WHPX distinguishes
pending and in-flight requests and reclaims detached tables/roots only after a
full-flush acknowledgement. A cancelled entry alone is insufficient. Old
acknowledgements are reconciled before table/root edits so they cannot reclaim
newly detached tables. Partial monitor execution retains its in-flight command;
a restarted mailbox merges any unacknowledged request.

Fresh non-present leaves may skip invalidation only while earlier removals stay
covered by pending/in-flight requests. Present-leaf changes request INVLPG;
multiple addresses, detached parents, root switches and retired roots request
full invalidation. See [Intel SDM 5.10.4.3](https://cdrdv2-public.intel.com/874240/325462-090-sdm-vol-1-2abcd-3abcd-4.pdf)
for optional invalidation and its preceding-removal condition. PCID/PGE remain
disabled in the current WHPX profile.

Apple, Linux and Windows x86 core regressions: 5 passed each. Paired WHPX tests:
43 passed / 1 existing timing diagnostic ignored, with profiling both off/on;
strict clippy passed. Real hardware tests cover an immediate RW→RO write fault,
cancel-before-run retaining detached tables until an actual full acknowledgement,
and protocol=0 preserving invalidation even without a conditional request.
The Linux core tests execute on the existing PVE host; this is not a claim that
the complete Linux product/KVM suite was rerun.

Firefox profiling observed 724613 no-flush, 30795 single-page and 23038 full
requests, with 19237 observed full acknowledgements. Requests can be cancelled
or retried; their counts are not completed-flush counts. Ordinary warm startup
was 18.805 s versus the preceding 19.055 s sample, with correct RTX WebGL and
normal shutdown. This small, non-randomized difference does not establish a
statistical wall-clock gain or the overall 3–5 s target.
