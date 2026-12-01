# Debian systemd console access regression

`ConditionPathExists=/dev/console` failed in the production FFI boot path even
though `stat /dev/console` succeeded. The original Debian 257.13 systemd then
skipped console-getty, leaving terminal 1 in `starting` with no shell.

`access_at_empty` creates a credential-only VFS view using `Vfs::clone`, whose
normal task-fork semantics clear terminal authority. Preserve the calling task's
terminal authority for this metadata view so access checks resolve the original
legacy devpts bind mount. This does not acquire a controlling terminal or perform
terminal I/O.

Validation on Apple AArch64 and Linux AArch64:

- The focused bound-terminal access regression fails before the fix and passes
  after it, covering real/effective credentials and follow/nofollow checks.
- VFS library tests: 1260 passed, 2 ignored on each platform.
- Production FFI library tests: 32 passed on each platform.
- Original Debian systemd in the same isolated prepared QA store now launches
  the real shell. `printf '\nSYSTEMD_SHELL_READY\n'; ps -p 1 -o comm=` returns
  the marker and `systemd`, followed by the shell prompt. No replacement init,
  skipped getty condition, or shell fallback is used.

Local receipts: parent repository `target/systemd-shell-20261202/`, including
`access-authority-before.log`, `access-authority-after.log`,
`apple-vfs-regressions.log`, `linux-vfs-regressions.log`,
`apple-ffi-regressions.log`, `linux-ffi-regressions.log`, and
`systemd-after-access-fix.log`.

This fixes the reproduced missing-shell failure. The separately reported iPad
App termination has no matching build 58 crash/Jetsam report available yet and
is not attributed to this failure or declared fixed by these tests.
