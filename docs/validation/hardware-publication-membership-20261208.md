# Hardware publication membership · 2026-12-08

WHPX profiling identified repeated write-token refreshes after data-only joins.
The existing hardware mapping version and joined-write counter remain intact.
A separate opaque publication version now describes frame membership: complete
snapshot replacement gets a new identity, and in-place frame insertion/removal
advances its generation. Ordinary data commits retain it. The token contains no
guest allocation owner, adds no snapshot reference, lock, or per-access atomic,
and does not interfere with `Arc::get_mut` or hardware mapping/COW validation.

Windows retains its existing mapping checks, refreshes publication tokens when
this version changes, and keeps unchanged epoch/dirty-word groups when replacing
an otherwise equivalent checked token. Publication of actual writes is unchanged.

The Memory regression verifies that data-only joins preserve publication identity
while protection changes withdraw it. The Windows regression verifies continued
shared-provider publication across 32 joins with no additional token queries,
followed by withdrawal on write-protection. A second Windows test exercises
10,000 identical replacements, epoch replacement, and removal.

Apple: Memory 364 passed / 3 ignored; x86 5 passed. Linux x86_64, static musl test
binaries executed on the existing `root@pve.lan`: Memory 350 passed / 3 ignored;
x86 5 passed. Windows: Memory 315 passed / 3 ignored; x86 5 passed; WHPX 38
passed / 1 existing timing diagnostic ignored, both with and without profiling.
The extended data-join regression and strict WHPX clippy pass. Firefox profiling
measured cumulative write refresh at 3.457 s versus 14.356 s, while a subsequent
loaded-host A/B showed essentially unchanged warm-launch wall time (52.236 s
versus 52.715 s). These are distinct claims; the Firefox startup goal remains
unfinished. Measurements and evidence are in the paired product report.

Linux initially reproduced a native-buffer fixture failure on both the base
Runtime `d503645c` and this implementation. That hardware-retirement test omitted
`prepare_hardware`; a Linux 4K software-MMU alias could rehome the page during
pinning before reaching hardware retirement. The fixture now explicitly enters
hardware mode, preserving all original movable/immovable retirement assertions.
It passes on Linux and Apple; production native-buffer behavior was not changed.
