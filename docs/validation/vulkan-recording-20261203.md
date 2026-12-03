# Vulkan recording ownership, 2026-12-03

From baseline `60bfa66607cb23645c021eb21e8bba6a15022501`, recording takes a device
arena read lease and its original command-pool lease. Resource/control operations
retain the write lease. Tape/legacy replay borrows one resolved command and uses
pool-owned scratch. Shared capabilities use Arc, local command borrows retain
RefCell, and resource borrow bookkeeping uses relaxed atomics ordered by the
arena. Only descriptor-pool interest membership needs an additional object mutex.
See [the explicit unsafe envelope contract](../architecture/vulkan-context.md).

Apple Vulkan 119 tests and Linux 104 tests passed on final production code; a
subsequent test-only addition for concurrent descriptor interests passed on both,
covering 120/105 total. New driver cases also cover independent pool admission,
busy admission without self-wakeup, shared-buffer lifetime after handle removal,
and tape/legacy GPU readback. Session GPU conformance: 16 passed, 1 manual timing
case ignored. Final product GPU: Apple HVF 20/20, Linux SMCCC/MMIO 40/40; all 36
concurrent outputs matched the native Vulkan oracle byte-for-byte.

Release builds and all-target Vulkan/Session clippy passed on both hosts.
Existing too_many_arguments exemption and vendor smoltcp warnings are retained;
the backend's scoped arc_with_non_send_sync allowance documents the private
arena/pool contract, without making Object independently Send or Sync.

Four alternating fixed-binary cycles, each with one warmup and five samples:
same-device four-pool batch-64 aggregate equivalent ns/flush changed from
2788.14 to 586.28 on Apple/MoltenVK (4.756x), and 4129.34 to 1059.83 on
Linux/Lavapipe (3.896x). Single-thread batch-64 improved 6.8% / 4.8% by speedup
ratio; Linux single-thread batch-1024 was about 1.1% slower. The smallest
already-independent-device four-thread control regressed by 8.7 ns on Apple
and 3.8 ns on Linux. Full matrices retain these regressions. These host recording
metrics exclude guest exit, ICD serialization and GPU execution; no FPS claim.
Linux is nested Lima/VZ KVM rather than bare metal.

Full method, raw logs, binary/source hashes and paired product delivery:
[product validation record](https://github.com/project-trames/trames-ipad/blob/main/docs/validation/vulkan-recording-20261203.md).
