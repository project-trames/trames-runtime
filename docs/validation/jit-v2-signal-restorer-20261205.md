# JIT v2: signal return follows the constrained guest layout

2026-12-05. Parent Runtime `67d2ca33`. Found while starting Debian for the
owner-requested physical Geekbench run, on moto X40 / 4 KiB / enforcing SELinux.

The first Debian shell exited with guest status **139**, PC
`0x7fffffd00000` (`Unmapped`), x0=17 and SP `0x3ffefe050`. The image loader had
correctly relocated the default sigreturn trampoline below the v2 **16 GiB** VA
limit, but the AArch64 signal frame still put the old fixed high address in x30.
A caught SIGCHLD therefore returned into an unmapped guest address. The App's
old wrapper discarded nonzero guest exit codes and displayed only “stopped”.
The isolated validation wrapper was adjusted to expose that exit/PC diagnosis.

The loader and signal frame now share `trames_execution::signal_trampoline_address`.
CpuMemory reports the VM's placement limit on its existing cold ABI boundary.
Memory returns its configured limit; frozen Views retain that limit in Snapshot.
A changed limit invalidates the cached snapshot before a new View is returned.
No dependency, executable-page permission or ordinary memory instruction changes.

Prepared signal frames resolve the default LR during their copy-progress phase,
before committing architectural state. Explicit SA_RESTORER values remain
untouched. This covers direct and asynchronous/pending frame construction without
adding VM-specific state to signal actions or changing the serialized Linux frame.
The full-address-space layout retains its original return address.

## Validation

- New regression: 16 GiB and full layouts; Memory and frozen View; direct and
  pending delivery; explicit and default restorer; restored original PC.
  It also checks a subsequent View after changing the VA limit to 8 GiB.
- Apple and matching-ISA AArch64 Linux: **124 kernel signal tests + 2 task-signal
  integration tests passed** on each host.
- Apple/Linux image resource tests: **3 passed**, including constrained stack,
  trampoline, vDSO and mmap placement.
- AArch64 Linux JIT v2: **30 unit + 35 differential tests passed**.
- Clippy for execution, memory, kernel and Linux, all targets, `--no-deps -D
  warnings`, passes on Apple and Linux. Existing vendor warnings remain outside
  the reviewed crate scope.
- Complete Android validation APK rebuilt. Its App-UID native CPU/Fastmem probe
  passes, Debian shell starts, all four unchanged Geekbench input hashes are
  printed correctly, and Geekbench sysinfo and CPU benchmark startup are reached.
  Full benchmark results are recorded separately; startup is not a score.

The failing/passing device excerpts and scoped test logs are retained alongside
this report. No broad unrelated CPU/network/graphics acceptance was rerun.
