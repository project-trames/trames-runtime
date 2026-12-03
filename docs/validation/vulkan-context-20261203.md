# Vulkan Context device admission, 2026-12-03

Baseline Runtime: `6b8513b4be78e12df8f165bf5602c85072e3544b`.
The change routes complete original instance/device graphs through independent
leases; native bodies still run on the calling worker. See
[ownership and lifetime conditions](../architecture/vulkan-context.md).

Four alternating baseline/candidate measurement cycles, one warmup and five
timed samples per process, release builds and frozen binaries. For four threads
recording batches of 64 viewport commands on independent devices from one
instance, aggregate equivalent ns/flush changed from 2772.41 to 621.29 on Apple
MoltenVK (4.46x) and 4001.52 to 1114.18 on Linux Lavapipe (3.59x). This measures
host Context/driver recording, not GPU execution or application FPS. Same-device
command pools remain serialized. The primary-graph path borrows its Context;
the new argument snapshot/admission bookkeeping still costs about 16 ns in the
Linux single-thread batch-1 host control and 17–23 ns in Apple's shortest HVF
Vulkan boundary controls. Nested KVM boundary results were essentially flat.

Validation:

- Vulkan test coverage: Apple 115, Linux 100 passing tests, combining the initial
  full suite with affected final-source reruns. Apple's initial suite passed
  114/114 and the added common retirement test passed. Linux's initial 99 passes
  plus one incorrectly platform-independent new completion-observer test were
  corrected by restricting that observer test to MoltenVK and adding the common
  busy-child retirement test, which passed. Linux's existing completion observer
  is unsupported; this change does not implement it.
- After the final borrowed-Context optimization, Apple reran 12 Context tests,
  the shared surface test and completion wake test; Linux reran 11 Context
  tests. Unchanged passing tests were reused.
- Interpreter Session GPU conformance: 16 passed, one manual timing test ignored.
- Real guest Vulkan: Apple HVF 20/20, Linux SMCCC/MMIO 40/40; one/four execution
  slots, concurrent independent devices and shared-device command pools, compute,
  coherent memory, batch templates and headless rendering. All 36 concurrent
  guest outputs match the three original Linux native Vulkan oracle outputs;
  every fixture round checks mapped GPU results after fence completion.
- Apple and Linux release products built. Both release all-target Clippy checks
  passed with `-D warnings -A clippy::too_many_arguments`; the exemption is for
  unchanged `trames-session/src/worker_syscalls.rs::sleep_wait` (8 arguments).
  Vendor smoltcp warnings are unchanged. Execution-boundary and formatting checks
  passed. No APK/IPA installation or release was performed.

Full scripts, source/binary hashes, raw samples, logs, failed initial test output,
and SHA-256-verified evidence archive are in the product repository's
[validation report](https://github.com/project-trames/trames-ipad/blob/main/docs/validation/vulkan-context-20261203.md).
Apple uses the existing static MoltenVK archive; Linux is AArch64 Lima/VZ nested
KVM with Lavapipe, so its absolute costs are not bare-metal KVM measurements.
