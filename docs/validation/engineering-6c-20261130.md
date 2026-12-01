# Engineering6C — pure test-module splits and final text gate

Base Runtime964f80780b41c5ae99acc0f2eb569e9247adda52. Five touched large owning
files shed11,445 lines net; all original test function bodies remain byte-identical.
No production algorithm, field, visibility, borrow, lock, memory model or ABI
changes. The existing bench-only View impl moves before the external test
module declaration, removing items_after_test_module without source allowances.

| Owner | Before lines | After lines |
| --- | --- | --- |
| crates/trames-session/src/process.rs | 10454 | 6250 |
| crates/trames-session/src/workers.rs | 5513 | 1666 |
| crates/trames-linux/src/direct.rs | 5666 | 3266 |
| crates/trames-jit/src/native.rs | 4646 | 4014 |
| crates/trames-memory/src/parallel/native.rs | 931 | 569 |

[Exact reconstruction/body SHA256 proof](engineering-6c-20261130/split-proof.json).
Module names/visibility unchanged. Workers tests have two explicit child path
attributes pointing to their original aio_exit_tests/signal_delivery_tests files;
removing only those metadata attributes reconstructs the original test body.
The first compile exposed Rust's changed default child path after externalizing;
corrected with explicit paths, both failed logs retained. Other four modules'
original body bytes are untouched, including raw strings/indentation. No public
visibility widening. File/line/include macros were absent from moved bodies.

Both-host kernel-conformance compilation passes, enumerates571 tests as before;
actual moved worker-native1 and moved Process mount/procfd1 each pass on both,
with additional CPU-tag control1 each. Relocated native-memory7 tests each and
Direct stdio/OFD1 each pass. Linux17 relocated native-JIT tests pass. Strict
all-target memory bench-internals lint on both hosts has **no named exceptions**;
Linux nativeJIT strict all-target lint passes. The last three historical memory
test warnings are now fixed (two needless_borrow in6B, item placement here).

Four product/iOS and full affected memory/interpreter/Vulkan/driver checks from6B
are reused, not repeated for test-only structure. Pure-body proof/targeted checks
replace an unjustified new four-cohort speed claim. No full network/GPU/CPU
acceptance rerun or mobile installation claim. Production Process6250, Direct3266
and nativeJIT4014 lines remain sizable; this is progressive splitting, not a
claim every file is now small or every production responsibility separated.

## Final interpreter linked-text gate, refreshed after5C/6B

Same seven-case host-cost harness, no native-JIT feature in either arm, release
thin LTO/overflow checks true on both hosts. Control is exact32 original
interpreter files from cc7a3203 (all bytes checked against git); **all other path
dependencies are the current identical source**, not an old whole Runtime binary.
No code was changed for this measurement; artifact/source hashes archived.

| Host | Preplan control text B | Current text B | Increment B | Increment KiB | <64KiB | <50KiB desired |
| --- | --- | --- | --- | --- | --- | --- |
| apple | 1211036 | 1262780 | 51744 | 50.53125 | pass | miss |
| linux | 1235228 | 1286508 | 51280 | 50.07812 | pass | miss |

This refresh supersedes4.5B's absolute numbers for the final text gate. Apple
misses desired50KiB by544B, Linux by80B; do not round these into a pass. Linked
host .text excludes generated native RX-cache bytes. It is a static size check,
not a new throughput or false-overflow-profile A/B. Performance regressions,
gzip/recording misses and unimplemented protocols remain in the all-track index.

Rollback this pure split with paired prior Runtime/product pins; no data format
or runtime configuration migration. No new heap/runtime metadata or store cost.
[All checks, failed attempts, source and final-size receipts](engineering-6c-20261130/manifest.json).
