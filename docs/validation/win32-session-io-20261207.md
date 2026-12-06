# Win32 Session I/O — 2026-12-07

The original Session I/O workers now consume one shared queue. A synchronous
standard-handle read cannot strand later work in that worker's private inbox.
Unix retains its original one/two-worker limit. Windows allows up to three
independent standard-handle waits and the original two file-work slots in the
same lazy pool. Workers start for outstanding work; there is no console pump,
coordinator, or polling message bus. This is a progress requirement, not a
thread-count performance claim.

`GuestOutput::abort_host` cancels embedding-owned work before the original pool
joins on a host error or unwind. Its default is a no-op for existing resumable
embeddings. Normal completion retains `finish_host` and the final output drain.
The original PTY adapter forwards the new hook.

## Evidence

- Exact production queue source compiled with `rustc --test` on Apple and the
  Windows amd64 machine: three tests passed on each. They cover a blocked worker
  with later work, three blocked streams with remaining file-work capacity,
  rejection after shutdown, and worker survival after an embedding panic.
- Windows WHPX integration injects a host error and a host unwind while an
  original pool job waits. Both cancel that job before pool teardown.
- Original Linux ELF through the Windows CLI: fork/COW, signals, file access,
  pipes, timers, and exit status passed. The unchanged full Session fixture had
  already passed with one and four native CPU slots.
- Actual native stdin: `EAGAIN`, epoll wakeup, binary read and EOF passed. An
  8,192-byte binary echo plus 1 MiB output matched exactly, with independent
  stderr and final drain. A second guest exited with its host stdin writer still
  open and empty; cancellation released the native read and process teardown.
- A separate owned Windows console ran an amd64 ELF through the original Linux
  PTY. Chinese/surrogate-pair keyboard input, canonical newline, `TCGETS`,
  `TIOCGWINSZ`, viewport dimensions rather than scrollback dimensions, split UTF-8
  output/final incomplete character, native screen-cell comparison, aliasing
  stdout/stderr mode restoration, and console-read cancellation passed.
- Apple amd64-guest Session check and selected Session/Linux Clippy passed.
  Linux x86_64-musl Session check and Apple iOS Session check passed.
- Windows selected Session/Linux Clippy and Windows product workspace
  all-target Clippy passed with `--no-deps -- -D warnings`. Existing vendored
  smoltcp/Vulkan warnings and missing OpenSSL debug-PDB linker warnings remain
  outside those selected lint targets; there were no unresolved symbols.

The binary acceptance harness uses Python byte pipes. Windows PowerShell 5's
.NET text writer inserted a UTF-8 BOM before raw input; that harness artifact was
identified byte-for-byte and removed by avoiding the text writer.

Windows console glyph availability is the native console host's own behavior;
the screen test compares against direct `WriteConsoleW` on the same console.
Advanced terminal application-cursor/mouse mode translation and inherited
nonblocking/overlapped standard-handle variants are not claimed by this batch.
