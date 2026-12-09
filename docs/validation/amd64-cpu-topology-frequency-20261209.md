# amd64 topology and nominal counter frequency, 2026-12-09

Phase 4A integration supplies the original Runtime CPU count with the current
slot through `Cpu::set_processor_topology`. Its default delegates the existing
`set_processor`, preserving other backends. The session passes its already
retained `Snapshot.cpus`; no coordinator, lock, CPU affinity, or execution-slot
change is introduced. WHPX uses this count for virtual CPUID topology and the
existing slot for both RDTSCP's TSC_AUX and vDSO LSL.

amd64 `/proc/cpuinfo` now formats its existing `RuntimeInfo.cpu_counter_hz` as
nominal MHz rather than the hardcoded zero. This is the virtual counter rate,
not an instantaneous physical turbo-frequency measurement. A missing backend
counter remains zero. The same procfs unit checks the 3600.125 MHz conversion
and preserves the ARM-specific text and file flags.

Apple engine library tests (3) and amd64 procfs test (1) passed; the Apple product
workspace check passed. Linux native amd64 ran the same 3 engine tests and 1
procfs test successfully. The GNU-target amd64 session check passed. Native
Windows ran the same engine/procfs tests; the paired product additionally tests
real CPUID, instructions, vDSO CPU slots, signal/fork and 20-worker execution.
The product's Phase 4A record contains the final profiler and application data.

Linux procfs validation used the retained GNU cross toolchain after the minimal
musl setup lacked `x86_64-linux-musl-gcc` for trames-net's C helper. No production
compiler, dependency, or platform workaround was changed.
