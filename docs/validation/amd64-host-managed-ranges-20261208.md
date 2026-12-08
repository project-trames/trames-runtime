# amd64 host-managed native anonymous ranges · 2026-12-08

`MemoryLimits::host_managed()` must select the shared Memory accounting sentinel,
independently of an execution ABI's user address ceiling. The former amd64 marker
was below `trames_memory::ADDRESS_LIMIT`, which made `native_allowed()` false and
silently kept hardware backends on per-page private backing.

The marker now uses the shared accounting ceiling. `validate()` accepts that exact
host-managed pair before checking explicit bounded budgets. This reserves no RAM;
the loader and selected CPU retain their independent VA ceilings, and ordinary
bounded quotas retain their existing validation and range refusal. Apple AArch64's
marker is unchanged. HardwareRange admission still owns uniform anonymous VMA,
cgroup, userfault and COW obligations.

Validation of the final shared source:

- Apple AArch64: 3 memory-policy tests passed.
- Apple host with amd64 ABI selected: 3 memory-policy tests passed, including
  native-range availability and the independent allocation VA ceiling.
- Linux amd64 musl: affected Session/dependency build check passed.
- Apple amd64 ABI Session Clippy completed; existing dependency warnings remain.
- Windows paired WHPX: 25 tests passed, including native range CPU execution,
  per-page/whole-range borrow overlap, original COW bytes and permission removal.

The paired Windows product supplies native 2 MiB range storage through the
existing HardwareRange interface; there is no Windows API in this shared change.
Firefox end-to-end results belong to the product acceptance record.
