# Exec completion with queued stdin · 2026-12-07

Windows CLI completion exposed an existing TRMEXEC1 transport boundary: a guest
can finish before consuming its host stdin. Closing its AF_UNIX connection with
unread input can reset the client and hide a valid final wait status behind
Winsock error 10054. The actual CLI reproduced this with 1 MiB queued stdin.

The server now sends the unchanged final frames, shuts down only its write side,
and drains late input until the client disconnects. Completed jobs release their
process/pipe/PTY owners before waiting for disconnect. Done peers subscribe only
to transport readiness, excluding the already-completed process. The original
32-peer ceiling and bounded queues remain; no deadline polling or service thread
is added. Windows local_net exposes the same shutdown operation as UnixStream.

A native socket regression verifies status 37, output EOF, accepted late stdin
and peer removal after disconnect. All nine Host protocol tests pass on Apple
and native Windows. Linux amd64 Host checks pass with the existing GNU sysroot
cross C compiler. Shared Host/platform Apple Clippy and changed Windows package
Clippy checks pass. Guest ELF, memory, scheduling and terminal semantics are
unchanged; prior CPU/GPU validation is reused.

The paired Windows CLI forwards binary stdin, native console keys, signals and
viewport changes using the existing Runtime PTY and TRMEXEC1 schema. Its owned
Windows system-console acceptance checks Unicode, Ctrl+C, resize and restoration;
it adds no terminal emulator. Public configuration shares the WinUI validator and
atomic save, including previews and revision conflicts. Product acceptance and
artifact hashes are recorded in the paired Windows CLI completion report.
