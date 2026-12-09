# Shared x86-64 monitor context

The private RX monitor and supervisor-only RW mailbox are shared by the same-ISA
hardware backends. User page mappings never expose either control allocation.
`layout.h` generates both assembly and Rust constants; the image stays one 4 KiB
page. The transport authenticates the exit reason, CPL, instruction address and
payload before accepting a mailbox. General registers alone are not a checkpoint
while the entry is still saving them.

## Optional complete-state mailbox

The context protocol is enabled by `CONTEXT_ENABLED`. An existing transport that
leaves that bit clear retains its own FP/TLS transfer, independently of the
conditional TLB protocol. WHPX enables the complete mailbox. Its control fields
are FS/GS bases at `0x100/0x108`, control bits at `0x110`, completion at `0x118`,
FS/GS selectors at `0x120/0x128`, and a 64-byte-aligned standard XSAVE image at
`0x140`. The 832-byte image contains x87/SSE, the standard header, and all sixteen
YMM upper halves. It is distinct from the public WHP API's compacted state format.

After saving GPRs, a syscall or non-page-fault exception saves FP/TLS in Ring 0.
A shadow page fault marks the extended bank unsaved and leaves those registers
live through internal repair. The save helper marks completion only after every
field is stored. Guest FS/GS selector loads and FSGSBASE writes are observed,
not inferred from the previous task snapshot. FSGSBASE requires the host and WHP
capability intersection; MSRs provide the original baseline alternative.

Restoration writes a changed FP/TLS bank to the mailbox and sets the corresponding
restore bits. The monitor clears each bit only after the architectural operation,
so an interrupted restore can be restarted. XSAVE headers originate from the
fixed standard serializer; user MXCSR validity is checked before entering Ring 0.
Unchanged syscall state and internal page faults skip XRSTOR and TLS writes.

The checkpoint classifier includes the save and restore helpers. Partial saves
must finish before a task can leave its worker; a partial restore retains the
intended mailbox and unacknowledged restore bits. A real CPL3 interruption or a
page fault promoted to a public handoff uses a cold complete WHP capture. Explicit
writes to captured FP/TLS/fault registers withdraw the old mailbox proof; CR3,
RIP and event writes preserve a pending restore. Every public task handoff
is complete: there is no syscall whitelist, deferred task bank, or worker identity
lease for FP/TLS. The original per-worker scheduling budget remains unchanged.

WHPX keeps one stopped-processor observation for changed-only restoration, and
withdraws it on execution or explicit native writes. It does not change guest
memory ownership, add a coordinator, or retain guest byte borrows across entry.
