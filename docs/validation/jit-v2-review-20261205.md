# JIT v2 bootstrap review follow-up

Date: 2026-12-05 (Asia/Hong_Kong). Baseline: Runtime `e617257e`.

This follows the [M1 bootstrap](jit-v2-bootstrap-20261205.md). It does not
complete M2 linking/RAS/IBTC, enable the product backend, or establish a
performance ratio against native execution.

## Changes and review findings

- The baseline ADD/SUB immediate matcher already used `0x1f800000`, including
  bit 23. The baseline multiply matcher `0x7fe00000` already constrained
  `op31=0`: only W/X MADD/MSUB were forwarded, with both `o0` values valid.
  Long/high multiplies remain interpreter operations. Exhaustive immediate and
  multiply-selector regression tests now document these boundaries; reserved
  encodings also run through the differential guest-fault test.
- Static enter/FP helper entries have `bti c`, leave has `bti j`, and generated
  entries/recovery stubs have `bti jc`. Linux/Android code publication enables
  `PROT_BTI` when `AT_HWCAP2` advertises BTI. Old cores interpret landing pads as
  HINTs; CPU generation alone does not establish guarded-page enforcement.
- Cold compilation follows static successors synchronously, bounded by 32
  blocks, 512 fetched guest words and the first block's rounded publication
  capacity. Blocks are aligned to 16 bytes and packed before the one-way
  RW-to-RX publication. No writes append to an already published RX page.
  Unsuitable or unavailable successors leave a partially filled publication;
  arbitrary disconnected PCs are not guaranteed dense packing.
- One publication owns one recovery table and all its same-page blocks share
  that owner. Fault/recovery offsets are relocated by each block's packed
  position. The registry hashes actual host pages and reserves slots only for
  pages containing fault sites. A 16KiB host page consumes one slot, not four.
  Executing `Arc<Block>` owners keep both the table and code alive after cache
  retirement. The existing 32MiB pool limit remains in place.
- Fault-source indexing uses `wrapping_sub`, including a block spanning the
  guest PC wrap boundary. Every dispatch still refetches source bytes, so
  speculative compilation cannot bypass the bootstrap's code-change check.
- No ordinary guest-memory locks, barriers, Rust byte references, or service
  threads were added. Code publication retains its existing object lock and
  architecture-required instruction-cache synchronization.
- The [RFC](../architecture/jit-v2.md) now specifies real aligned RAS frames
  with separate call/body entries, worker-private 64KiB IBTC ownership and
  invalidation, and the complete 16-byte vector/64KiB guard bound. These are
  design corrections for later stages, not implemented M2 features.

## Validation

Native execution used the existing AArch64 Linux VM with 4KiB host pages and
`nightly-2026-10-16`.

- Linux native Debug and Release checks passed: 14 unit tests and 14 integration
  tests, including the 111,567-row scalar corpus. The production-path packing
  test confirms all three static successor blocks occupy one published page;
  this final added test was run separately in both profiles, reusing the
  unchanged passing suite results.
- A 16KiB publication-geometry stress test retained 4,352 memory-bearing tiny
  blocks in one chunk (34 publications of 128 blocks, 544KiB of code pages).
  After retiring the pool it executed retained entries, triggered real Fastmem
  faults, checked exact recovery values, and verified mappings remained RX.
  This exercises the publisher directly; production lookahead is capped at 32
  blocks and does not promise this density. The underlying kernel was 4KiB,
  so this is not a native 16KiB MMU/device result.
- All 32 blocks in another shared publication triggered real faults and
  recovered to their own distinct stubs. The integration test loaded through
  a packed successor and then modified its arithmetic successor, observing
  the new result after source refetch.
- This Linux host advertised BTI: deliberately omitting the landing pad from a
  guarded generated entry killed the isolated child with SIGILL, as expected.
  Normal generated entries, FP helper activation and fault recovery passed.
- The x18 preservation test now observes the assembly boundary directly,
  including a cold guest-x18 write and FP activation. The old test sampled
  across arbitrary Rust code, which may use caller-clobbered x18 on Linux.
  Android's wrapper keeps its actual platform/SCS pointer. Host FP environment
  preservation remains covered by the integration test.
- macOS all-feature adapter tests (13), Clippy with warnings denied, and
  Android/iOS cross checks passed. Native-only tests skip on Apple; these are
  not Apple native-JIT execution results.
- Linux memory checks with `--features native-code` passed: the compact recovery
  test (multiple same-page sites, a page without sites, retirement), 38 MMU tests
  including unrelated-host-fault forwarding, and two legacy registry tests.
  Linux Clippy for both changed crates passed with all targets and warnings
  denied. Android also passed cross checking with tests enabled.
- Runtime execution-boundary and dependency-notice checks passed.

Android BTI/SELinux/ART integration and a real 16KiB Linux/Android host still
need device acceptance. Shared arena ownership, persistent projections,
cross-block linking and performance acceptance remain later milestone work.
