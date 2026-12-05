# x86-64 hardware control

Runtime-owned long-mode monitor and four-level page tables. This crate contains
no interpreter, KVM/WHP handles, Linux syscall implementation or runtime ISA tag.
Hardware execution remains same-ISA; tests on ARM only manipulate data/build blobs.

- `monitor::image()` is a 4 KiB relocatable supervisor image. State and stack
  references are RIP-relative; `layout.h` generates its Rust offsets too.
  The default high-half mapping leaves the full supported user range available.
- `paging::Tables<P>` owns control pages supplied by an unsafe `TablePage`
  implementation. User and supervisor leaves have separate address domains.
  The physical width is an explicit transport profile input.
- Allocation failure rolls back new links. Unmapped empty tables stay in the
  retired queue until the transport proves a TLB flush, then `after_flush`
  releases them. A VM exit alone is not that proof.

The caller stops every CPU using a root before editing it and retains user
storage through removal and invalidation. It also ends all hardware use before
dropping the table owner. The crate adds no byte lock, service thread or guest
access fence. Mapping policy, COW, residence, backing I/O and accounting stay in
the original Memory; writable leaves require its `HardwarePageInfo::writable`.

The current monitor uses fixed LP64 CS/SS, a supervisor mailbox and OUT doorbell,
complete syscall/user-exception snapshots, and IRETQ with a CR3 reload. The
transport configures GDT/IDT/TSS, FP/TLS, physical memory and accepted exit checks.
The KVM experiments exercise this same library image and page-table code.
`checkpoint` classifies stopped live-user, full-mailbox return and partial-save
locations. Transports must finish pending I/O and settle hardware events first;
they may restart a return, but must finish a partial save before switching tasks.
The KVM experiments exercise timer/kick interruption and every reachable return,
syscall-save and UD2-save instruction. Production task/scheduler integration,
pending hard-event reconciliation, extended xstate and WHP remain unfinished.

Building the data blob uses LLVM clang and the pinned Rust toolchain's rust-lld;
`TRAMES_X86_CLANG` can select clang. No guest instruction runs during this build.
