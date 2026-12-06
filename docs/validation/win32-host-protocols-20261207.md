# Native Windows environment transports — 2026-12-07

The original `trames-host` exec and independent-terminal servers now use
`trames-platform::local_net`. Unix retains its original AF_UNIX transports and
socket modes. Windows uses native Winsock AF_UNIX and the endpoint's one retained
`SocketEvents` observer, registered directly in the original `HostWait`.
There is no broker, new pump, resource thread, or nested IOCP wait.

The original bounded framing, backpressure, guest credentials, per-job streams,
PTY resources, completion, cancellation and host task admission are unchanged.
The `guest-amd64` feature forwards the original Linux/VFS/Distro ABI selection.
The Runtime lockfile and source-checked guest CLI manifests were refreshed
together; the guest client source and executable bytes are unchanged.

Windows products must bind inside a current-user-private directory, created
using `private_directory` before endpoint publication. The Windows registry's
control directory already does this. The adapter does not pretend Unix mode
bits implement a Windows ACL, nor change an arbitrary caller's parent directory.
Existing nonsocket/reparse-file substitutions are rejected before stale cleanup.

## Validation

- Seven original protocol tests passed on the Windows amd64 machine. These
  cover framing, independent terminal channels, detach/close, credentials,
  original init locks/streams, and notification of newly admitted work.
- A new actual native-socket test passed on Windows and Apple: connection
  readiness, 8 KiB input consumed in two partial reads, and peer-close readiness.
  Waiting for buffered remaining bytes completes immediately. Native waits may
  first return an already queued completion for a retired registration; the
  test retains the current registration and waits for its source with a deadline.
- All seven original Apple cases passed (the four socket-binding cases required
  running outside the filesystem/network sandbox).
- Windows and Apple selected all-target Host Clippy passed with
  `--no-deps -- -D warnings`; Linux x86_64-musl Host all-target check passed.

These are transport/resource tests. Product environment boot, cold manager,
ordinary distribution workloads and WinUI presentation require separate
acceptance; transport unit tests do not establish those outcomes.
