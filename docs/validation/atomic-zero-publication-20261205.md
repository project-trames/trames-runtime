# Shared zero-page atomics across first materialization — 2026-12-05

The ARM64 Session conformance case
`native_workers_execute_shared_atomic_guest_loops_and_account_the_budget`
occasionally ended at 99,999 instead of 100,000 atomic additions. An instrumented
assertion retained both original expectations: the failing run retired exactly
300,006 instructions. A four-process batch reproduced this once in 120 fresh
runs of Runtime `02f7f119`; this is a lost update, not a shortened CPU budget.

## Cause and repair

An admitted raw cohort prepared logical zero pages for direct host access, but
`raw_concurrent` required an already allocated writable pointer. The first LSE
operation therefore selected the guarded/staged RMW backend. Its write-pointer
admission initialized and published canonical storage through the original
OnceLock. A peer could immediately see that storage and execute a hardware RMW
while the first operation still held its region lock and staged copy. The peer
did not take that lock, so the first staged writeback could lose one addition.

Atomic backend membership now includes pending logical zeros in the admitted
cohort. Actual writable byte loans still require initialized storage. A typed
RMW performs the existing resident admission and one-time canonical storage
initialization, then uses the same host atomic backend as its peers. Initialization
does not perform a guest RMW or expose a mutable guest slice.

An exclusive load from an untouched zero returns zero without charging or
allocating a resident page. Its token uses an otherwise unused bit in the cleaned
guest-address part, so it cannot match a host reservation on later storage.
The first exclusive store can materialize storage and fail once; the next load/
store pair uses the real host allocation and can progress normally. No software
reservation is introduced in the raw cohort. Unsuitable allocator alignment
retains guarded access rather than exporting an invalid host atomic pointer.

The existing OnceLock, object guards, write grants and host LDXR/STXR operations
retain their ownership and ordering. Ordinary byte-loan eligibility keeps its
materialization requirement. Compile-time helpers select the operand versus
byte-loan qualification; there is no new ISA dispatch, coordinator or global
lock. Warm atomic tests verify that region-lock acquisitions do not increase;
this is a mechanism check, not a general throughput claim.

## Validation

- The new zero-page backend regression fails on an immutable export of the old
  source with only the new tests added, and passes with this repair.
- All 11 raw-memory tests passed, including three new checks for first-zero RMW
  qualification, unallocated exclusive reads/peer writes and exclusive-store
  progress without a peer initializer. Existing ABA and CPU-entry monitor tests
  remain intact.
- Memory unit tests: 381 passed/three existing ignores with all features, and
  356 passed/three existing ignores with default features. Integration and
  compile-fail doctests also passed in the all-feature run.
- The real ARM64 Session counter test passed **1,000 independent runs with four
  parallel host processes**, retaining both 100,000 additions and 300,006 retired
  instructions. The complete Session conformance target then passed **569 tests
  with seven existing ignores**, including the originally failing case.
- Apple ARM64 Memory/Session all-target/all-feature Clippy passed with warnings
  denied. Linux ARM64 Session and native JIT target checks passed. The JIT check
  is compile coverage; native Linux JIT execution is not claimed here.
- Formatting and whitespace checks passed. Previously passed unchanged full
  gVisor, graphics and audio acceptance is reused.

The [evidence directory](atomic-zero-publication-20261205) retains the original
failure, before/after batch records, old-source negative control, full Session
output, package checks and hashes. The prior mainline report's open atomic-counter
observation is resolved by this mechanism and these checks, rather than by
relaxing its assertions or merely repeating the old code until it passes.
