# Windows concurrent file I/O and fusectl acceptance · 2026-12-11

The fresh Windows/WHPX gVisor default run used all available guest CPUs and the
unchanged upstream `89cacadae21eca4270a8f7c79281d0426d33ac5f` binaries. It exposed
`SpliceTest.FromPipeWithConcurrentIo`: concurrent `lseek` returned internal
`EAGAIN`. The original 29-case suite and two of three single-case repetitions
failed on Windows; the identical native Linux suite passed 29/29.

An OFD position can become reserved after `FileWork`'s optimistic busy probe.
The final completion path already parked an implicit read on this race, but
omitted seeks and writes. All original position commands now use the existing
OFD pending subscription and yield their execution slot. No new lock, polling,
coordinator, guest error or deterministic race ordering is introduced.

The same full run found 24 FUSE cases unable to reach their assertions because
util-linux 2.41.5 uses `fsopen("fusectl")`. The legacy mount implementation
already supported the filesystem. Forcing mount(2) confirmed 23 pass/1 skip.
The fd-based mount API now selects that same control filesystem, preserving
the legacy global SYS_ADMIN check and nosuid/nodev/noexec flags. The regression
checks the shared legacy/modern root, invalid options, fd attachment and flags.

Validation of the final source:

- Windows native VFS library: **1284 pass, 3 ignored**.
- Physical Linux amd64 VFS library: **1285 pass, 2 ignored**.
- Apple VFS original run: 1270 pass, 14 sandbox-dependent network/clock failures,
  2 ignored; those 14 exact cases pass with native host access. After adding the
  mount regression, all **71 mount** and **20 file-work** tests pass.
- Windows original splice suite **29/29** and repeated original single **30/30**.
- Windows original FUSE group with default modern mount: **23 pass, 1 skip**,
  without the diagnostic mount(2) environment override.
- Runtime formatting passes; Linux tests were cross-built using the existing
  GNU sysroot/compiler wrapper and executed on physical Linux, not an emulator.

The Windows product also fixes the native stdout completion/requeue idle gap;
its original 1 MiB backpressure assertion passes 30/30 after failing two of
three isolated attempts. That product-only change is outside Runtime.

The original full-run ledger is retained, including fixture failures. The
[Windows report and raw evidence](https://github.com/project-trames/trames-windows/blob/main/docs/validation/windows-full-20261211.md)
distinguish that fresh run from subsequent targeted repairs. No new registry,
deployment, worktree or branch was created; Stable was not promoted.
