# Coherent proc maps streams — 2026-12-05

A proc maps FD re-rendered its complete text for every read while continuing at
a byte offset from the previous rendering. Concurrent mmap/mprotect/munmap can
insert or remove text before that offset, splicing unrelated layouts inside a
mapping line. Android's original BacktraceMap parser then rejects the maps.
ART's ANR stack printer can subsequently dereference its null map, turning the
diagnostic request into SIGSEGV in Signal Catcher.

Keep one maps image through a read sequence. A read at offset zero refreshes it,
so rewind/pread-zero still observes current mappings. Reuse the existing per-FD
smaps stream lock and byte storage; ordinary metadata reads and mapping writes
acquire no additional lock. PID/mm retention and path-root projection stay in
the original proc-file implementation.

The regression changes the live mapping layout between two partial reads and
checks that their concatenation equals one complete image, then confirms that a
rewind observes the changed layout. Complete Apple VFS tests: 1333 passed,
2 ignored. The original Bionic libbacktrace stress probe, with 1200 mapping
segments and concurrent mapping changes, failed 100/100 creations before this
repair, both inside Android and in an isolated HVF session. Native acceptance
and the Mac recovery receipt are recorded separately after rebuilding.

The isolated session uses the original flattened APEX linker/libraries and a
small static launcher, without starting Android's service framework. Local raw
evidence and probe sources are in trames/target/mac-waydroid-20261205.
