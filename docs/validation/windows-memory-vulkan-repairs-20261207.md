# Windows memory retirement and Vulkan object limits · 2026-12-07

Continues Windows product `f3c16fb` / Runtime `cb53227e` acceptance on the native
Windows 11 / i7-12700K / 64 GiB host. Original gVisor AMD64 ELFs and Khronos
`vulkan-cts-1.4.7.0` assertions are unchanged.

Anonymous Store and frozen Frame-cache pruning previously destroyed owners one
shard at a time while holding its cache lock. The 64-way hash layout turned a
contiguous large buffer into strided native retirement. Pruning now removes the
same matching entries under the original locks, then releases those owners in
address order outside the locks. Retained Views still own their bytes; quota,
COW, permissions and guest concurrency have no new policy or ordering.

The Windows adapter separately uses dense 1 MiB host reservations with 4 KiB
commit/decommit and the existing page-level hardware byte gates. Up to 63 dead
private pages can await a coalesced GPA unmap. No backing or GPA is reused before
successful revocation. Imported file/GPU owners retire immediately, preventing
a small queued page from retaining a much larger driver allocation. No new
coordinator or service thread is introduced.

The Vulkan context's fixed total of 16,384 objects rejected valid view/backing
resource combinations and semaphore chains. Its metadata guard now scales with
the configured byte ceiling and inline Object size, with checked arithmetic.
The existing shared native-allocation quota and native heap error handling
remain intact. Actual dependency lifetimes, including destroyed IDs retained
by recordings, still determine the object count.

Validation:

- Apple memory library: 360 passed, three existing ignored tests; final logical
  zero reader check also passed after its portable expectation correction.
- Apple Vulkan library: 83 passed, 36 existing driver-dependent ignored tests.
- Native Windows: memory 311 passed / three ignored, Vulkan 83 passed / 22 ignored,
  WHPX 22 passed. The old memory source independently reproduced six original
  Windows failures. Two require Unix software CPU aliases; fallback custody/copy
  checks remain exercised, and immutable-zero reads have their actual portable
  guard expectation. Hardware Windows ownership is checked by the WHPX tests.
- Apple Session check and Linux amd64/AArch64 memory/Vulkan checks passed.
  A broader Linux Session cross-check lacked the separate OpenSSL cross C
  compiler; this did not prevent the affected libraries' target checks.
- Shared Apple and native Windows changed-package Clippy checks passed. The
  architecture guard passed and now includes the existing neutral trames-platform crate
  in its common-workspace set and checks its interpreter/product independence.
- The 181 related mmap, process, cross-process-memory and large socket-transfer
  original gVisor cases passed on the final Windows runner.
- Original gVisor readv group: 32 passed. The 2 GiB case completed in 174.233 s
  with four CPUs / 4 GiB / explicit 600 s allowance, versus the old Release
  runner's incomplete 600 s attempt. The intermediate 120 s failures remain
  recorded; no syscall assertion or workload was reduced.
- Original credential race: 18.828 s, all 5,000 iterations; three original PTY
  cases passed with their inherited guest PTY. The 46 external UDP cases passed
  using an isolated guest bridge, addresses and default routes. Six version
  guards passed in separately recorded upstream TEST_ON_GVISOR mode.
- Through-WHPX CTS, same 1,601 selected Linux ELF cases: NVIDIA 1,400 Pass / 201
  NotSupported; Intel 1,125 Pass / 462 NotSupported / 14 Fail. Neither GPU has a
  ResourceError or Timeout. The frontend's abandoned-recording Reset/Free/Destroy
  fix belongs to the paired product frontend commit.
- All 14 remaining Intel failures also fail through the original native Windows
  driver. All 64 failure-mask PNGs match byte-for-byte; 13 complete PNG sets match.
  No case is changed merely because the native reference failed.

The paired Windows validation report preserves raw XML/QPA, source and artifact
hashes, intermediate attempts and an independently checkable result overlay.
These selected CTS groups are not a complete mustpass run or certification.
Cgroup v1 controller transfer, legacy vsyscall/VVAR/rseq exposure and Windows
sparse-file KEEP_SIZE preallocation remain explicit capability boundaries.
