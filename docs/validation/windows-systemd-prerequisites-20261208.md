# Windows systemd prerequisites — 2026-12-08

Native amd64 WHPX validation used the existing Windows dev installation on
192.168.2.2. Stable and its data were untouched.

## Missing Unix socket parent

Indexed path lookup attempted a scheduling lookahead through an unresolved
component, leaking internal EIO before the ordinary ENOENT/ENOTDIR lookup.
The lookahead now waits for that component to resolve. Real missing paths
`/run/nscd/socket` and `/var/run/nscd/socket` return ENOENT, so musl
getgrouplist and the original Alpine D-Bus daemon can use their normal fallback.
No error is globally translated and actual permission checks remain unchanged.

The regression covers a root child, tmpfs missing parent, symlink into tmpfs,
and a non-directory parent using the actual namespace call and mounted VFS.

## Windows realtime timer cancellation

Systemd 257 originally exited at timerfd_settime with flags ABSTIME |
CANCEL_ON_SET: Windows had no ClockWatch backend (EOPNOTSUPP).
A native Windows Event Log pull subscription now exposes Kernel-General
system-time-change event 1 as an owned waitable event to the existing executor.
Only future clock steps are consumed; timezone and rate adjustment events are
excluded. Wait leases retain the event and subscription until their final close.
No message window, polling timer, callback or resource-service thread is added.

[Microsoft EvtSubscribe documentation](https://learn.microsoft.com/en-us/windows/win32/api/winevt/nf-winevt-evtsubscribe)
describes the signal-event subscription model. Event Log delivery depends on the
host Event Log service. Host clock mutation was intentionally not performed;
actual host-clock-step delivery latency is not measured by this acceptance.

The shared PID 1 monitor exposes its authenticated readiness latch so Windows
can announce startup only after READY=1 and use the existing guest shutdown
signal protocol.

## Validation

- Windows namespace tests: 146 passed. Final four-case regression: 1 passed.
- Windows timer_io: 8 passed, including realtime cancellation arm/disarm.
- Windows native clock subscription: 1 passed; no replay of historical records.
- Apple namespace: 144 passed, plus the corrected path fixture and sandbox-denied
  network test both passed on targeted reruns. Path position: 2 passed.
- Shared distro systemd tests: 4 passed.
- Apple and x86_64 Linux musl trames-host cargo check: passed after the final
  platform changes. Unchanged CPU, Vulkan CTS and gVisor suites were reused.
- Installed Windows dev: original Debian systemd 257.13 booted as PID 1,
  multi-user.target ready in 7.360 seconds, system state running, zero failed
  units. Original system D-Bus and systemd-run transient service passed; the
  service entered /system.slice/trames-acceptance.service and exited success.
- Graceful host stop: 2.726 seconds; restart: 6.279 seconds; running and zero
  failed units again; final graceful stop: 2.853 seconds. No forced host kill.

Product-side evidence and Firefox/WinUI acceptance are recorded separately in
trames-windows/docs/validation/windows-app-fixes-20261208.md.
