# AMD64 gVisor difference repair, second batch

Continues the complete [14,606-case baseline](amd64-legacy-syscalls-20261204.md)
and its first repair overlay. The baseline and every original test ELF remain
unchanged. Tests run on the dedicated Ubuntu amd64 VM on the Windows Hyper-V
host through `ssh -J a123e@192.168.2.2 trames@192.168.150.139`.
Current execution is amd64 host/guest with nested KVM, not an amd64 interpreter.

## Root causes and changes

- `copy_file_range`: the six-register trace showed flags
  `0x431bde8200000000`. Linux declares this argument `unsigned int`, so the high
  half is ignored before checking for zero. Normalize its width at the native
  Session entry; retain LP64 offset pointers and the shared transfer operation.
- `MAP_32BIT`: the mapping implementation already selected the native window,
  but retained admission in the joined lifecycle and solo path still used the
  AArch64 default. Both now call `admit_mmap_for::<GuestAbi>` so the accepted
  validation plan and later execution use the same compile-time architecture.
- Native ptrace `PEEKUSER`, `POKEUSER`, `GETREGS`, `SETREGS`: connect the existing
  stopped task and register validation to the 216-byte general-register layout.
  This batch supports register words; unsupported user-area offsets still return
  EIO. Earlier valid words of a partially failing SETREGS remain committed, like
  existing native SETREGSET.
- `PTRACE_SYSEMU`: retain the stopped entry without executing the syscall,
  expose the original syscall number with RAX=-ENOSYS, and preserve an injected
  return value when continuing or detaching. The original trace slot owns the
  one-time skip; no coordinator, polling bus or global lock is introduced.
- x87 #MF and SIMD #XM: classify unmasked FXSAVE status into SIGFPE using Linux
  exception priority. Masked status alone is not a signal. The original FPU
  state remains available to signal delivery and sigreturn.
- Noncanonical user RIP/RSP: detect the user return exception before the trusted
  monitor's IRET. Invalid RIP raises guest SIGSEGV; invalid RSP raises guest
  SIGBUS. A copy with only RIP/RSP replaced must pass the transport's ordinary
  restore validation first; other invalid/incomplete transport state retains
  its host error rather than being disguised as a guest fault.

Linux source references: [copy_file_range argument widths](https://github.com/torvalds/linux/blob/v6.14/fs/read_write.c#L1543)
and [FPU exception priority](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kernel/fpu/core.c#L782).

The execute-only ELF process_vm_readv case returns the expected 8 bytes and
EPERM when run alone with flags=0, but fails in its full group with flags
0x400000000000. The original source passes an untyped int zero to variadic
syscall's seventh C argument; the upper half of that stack argument is not
specified by the C ABI. Unlike copy_file_range, Linux process_vm_readv has an
unsigned long flags argument and rejects any nonzero high bits. Runtime must
retain this rejection. An explicit LP64 C oracle confirms zero flags succeed
and high flags fail with EINVAL on both native Linux and Runtime. The group
failure stays visible as an upstream argument-width limitation; no original
source/assertion is edited. See [argument traces](amd64-gvisor-differences-20261205/argument-width-traces.log)
and [native/guest oracle](amd64-gvisor-differences-20261205/process-vm-flags-oracle.log).
Linux [process_vm declarations and flags validation](https://github.com/torvalds/linux/blob/v6.14/mm/process_vm_access.c#L1250)
confirm its full-width contract.

## Traced pause follow-up

Connecting GETREGS exposed another real difference: ordinary syscall entry
snapshots must show RAX=-ENOSYS, and ignored signals must remain observable on a
traced task. A paused tracee now publishes ERESTARTNOHAND at syscall-exit-stop
before signal-delivery-stop. The original executor retains the restart decision
until the tracer and signal disposition resolve it: an injected result wins,
a caught handler gets EINTR, otherwise the original syscall restarts. Tracing is
captured before lifecycle/action locks to avoid nesting their object locks with
the trace slot. The isolated original `PtraceTest.85` now passes on KVM in 1.010 seconds.
The full ptrace and signal regression groups also cover the earlier SYSEMU path.

## Validation

- AMD64 ABI: 51 tests passed, including retained MAP_32BIT admission and dirty
  high-half copy flags.
- AMD64 ptrace: 13 tests passed, including legacy register requests and a
  SYSEMU detach that preserves the injected return and skips exactly once.
- x86-64 signal/exception suite: 19 tests passed, including masked/unmasked FPU
  status classification.
- AArch64 ptrace: eight tests passed.
- Apple and Linux AArch64 Session checks passed. The final signal producer
  adjustment also passed AArch64 ptrace tests, Apple Session and Linux Kernel checks.
- Full AMD64 Kernel unit suite: all 213 passed; process_vm import tests: two passed.
- Original gVisor hardware acceptance completed. The final runner uses Runtime
  `eeaf437b` and Linux `93346f5`; its SHA-256 and release command are in
  [the build record](amd64-gvisor-differences-20261205/diff-v4-build.json).

| Original test group rerun | Selected | Passed | Skipped | Failed | Timeout |
| --- | ---: | ---: | ---: | ---: | ---: |
| First seven difference groups, before pause follow-up | 255 | 247 | 6 | 1 | 1 |
| readv, transfer stress, Unix socket pair, processes | 956 | 862 | 94 | 0 | 0 |
| Eternal page-table test | 1 | 1 | 0 | 0 | 0 |
| Intermediate 11-group trace/entry regression | 284 | 278 | 5 | 0 | 1 |
| Isolated original ptrace pause, final runner | 1 | 1 | 0 | 0 | 0 |
| Final 16 complete syscall/signal groups | 313 | 307 | 6 | 0 | 0 |

The final 16 groups are copy_file_range, exceptions, mmap, ptrace, sigreturn,
sysret, pause, select, eventfd, getdents, signalfd, sigaction, kill, tkill,
tgkill and rtsignal. The full exec_binary group retains the single flags
failure described above. Original test sources, ELFs and assertions were not
changed. The final group run has six guest CPUs/3 GiB, a 4 GiB service limit,
400% CPU quota and 512 tasks. The heavy group reruns use six guest CPUs/6 GiB,
a 10 GiB service limit, 600% quota and 2,048 tasks, with no service swap.

The seven former timeouts passed using the optimized runner and explicit
headroom: readv TruncatedAtMax took 19.930 seconds, the three transfer cases
3.361/4.278/4.200 seconds, peer-credential race 12.555 seconds and thousands of
threads 8.434 seconds. The page-table test used its original 1,800-second case
budget and passed in 294.293 seconds, with about 44 MiB process RSS and zero
observed memory PSI. These seven passes are build/budget validation, not claims
that a new syscall semantic fix made them faster. The other 15 repaired
outcomes follow the implementation changes above.

## Cumulative comparison and evidence

The [second repair overlay](amd64-gvisor-differences-20261205/repair-overlay.json)
replaces exact suite/case identities only after verifying the original ELF
hashes, matching plans, complete result sets and original XML. Every changed native-passing outcome
records its prior outcome, Runtime and product revisions, runner/ELF hashes,
release profile and guest CPU/memory settings. Independent XML audits found
zero status/identity mismatches; see [audit](amd64-gvisor-differences-20261205/xml-audit.json).
Compressed plans/results/summaries and both complete raw evidence archives
are retained alongside [archive hashes](amd64-gvisor-differences-20261205/archives.json).
The [audit script](amd64-gvisor-differences-20261205/audit-overlay.py) reconstructs
these counts from the original full baseline and exact reruns.

Among the original **13,764 native-passing cases**, verified passes rise from
**13,723 to 13,745 (99.8620%)**: 22 additional passes. One argument-width
failure, 14 skips and four LP64-inapplicable 32-bit cases remain visible.
There are no remaining assertion differences attributable to a diagnosed
Runtime bug, invalid backend exits or timeouts in this focused comparison.
This is the complete original baseline plus targeted reruns at multiple
commits and resource profiles, not a new full run of one final binary.


The [next fixture/remaining-case batch](amd64-gvisor-fixtures-20261205.md)
extends validation beyond the originally native-passing oracle, fixes IPC
fixtures and ping exhaustion, and records explicit compatibility-mode and
separately hashed upstream-test diagnostics. Counts above retain this checkpoint.
