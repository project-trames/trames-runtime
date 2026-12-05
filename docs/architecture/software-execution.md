# Shared software execution

`trames-interpreter` and `trames-host-compute` supply the shared software CPU
and static compute helpers. Products compose them through `trames-engine` and
`trames-execution`; common kernel, Session and memory crates never depend on a
CPU implementation.

`trames-jit-v2` is the current opt-in AArch64 JIT. The old `trames-jit` compiler,
its region/span/batch lowering, examples and dedicated audit scripts have been
removed. The implementation is described in [JIT v2](jit-v2.md), with current
limits and measured results in the linked validation reports. Older JIT reports
and the archived documents listed below describe their recorded Git commits.
They are historical evidence, not current coverage or build instructions.

The `native-aarch64` feature enables generated code only on AArch64 Linux and
Android. Apple and other hosts compile the interpreter adapter. iPad links only
`trames-interpreter`; executable-cache code is absent from its dependency graph.
Exact budgets and debugger stepping use the reference interpreter. Cooperative
Session execution uses v2's generated blocks and checked instruction fallback.

Workers of one VM share its Fastmem reservation and immutable RX code cache.
Each worker owns its IBTC and retains its referenced code generation. Compiling,
projecting a page and publishing code use cold object locks; ordinary generated
loads/stores use hardware memory accesses. RX code pages never become writable
again. Adjacent RW link slots can be updated without changing executable pages.
Guest mapping permissions, COW, byte borrows and software monitor ownership stay
with the original `trames-memory` interfaces. Host-borrow faults can return the
existing `HardwareWait` to release a Session execution slot.

The architecture RFC and M3 report explicitly track remaining work: complete
physical-page SMC/alias invalidation, paired atomics, full Session/gVisor
acceptance and physical Android 4 KiB/16 KiB validation. Removing old source does
not establish these gates. Android product migration and device acceptance are
separate from this cleanup checkpoint.

## Current entry points

- `cargo test -p trames-jit-v2 --features native-aarch64 -- --test-threads=1`
  executes the native tests on matching AArch64 Linux hardware.
- `m2-bench` compares scalar, memory, cold-register and pointer loops with native.
- `m3-bench` and `scripts/benchmark-jit-v2-shared.py` measure four-worker shared
  memory. This benchmark requires four allowed CPUs.
- `scripts/benchmark-jit-v2.py` runs the M2 fresh-process comparisons.
- `scripts/check-execution-boundaries.py` verifies CPU dependency isolation and
  rejects a reintroduced `trames-jit` package.

## Archived compiler designs

- [Region entry and mixed groups](jit-region-entry.md)
- [Local registers](jit-local-registers.md)
- [Page windows](jit-page-windows.md)
- [Shared primary path](jit-shared-primary.md)

Their source and removed audit tools remain available in Git at `8906cbde`.
