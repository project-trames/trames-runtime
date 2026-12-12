# Shared hardware user tables and mapping publication

Stage 1 passed correctness validation; its performance gates remain partially
failed. See [the Stage 1 measurements](../validation/whpx-v6-stage1-20261211.md).
Stage 2 below passed affected correctness checks; performance acceptance remains
partial. See [its measurements and latency scope](../validation/whpx-v6-stage2-20261211.md).

The Windows amd64 transport owns one `SharedSpace` per original Memory.
Fork clears execution_state; CLONE_VM and frozen execution Views share it.
Each CPU keeps its private PML4 and monitor high half. Only the user half is
copied on a root-version change or mm switch; a real CR3 invalidation precedes
releasing a previous mm lease. PDPT/PD owners grow monotonically within the mm;
leaf ownership and edits are protected by 64 shards selected by the 2 MiB key.
There is no per-worker user-map cache or synchronization scan.

`SharedTables` uses aligned AtomicU64 descriptors. Fresh absent entries use
Release stores; lower-level initialization precedes publishing a present parent.
Present replacement and withdrawal use atomic exchange and advance a generation.
Detached PTs and leaf/range owners stay in generation retirement until the
transport proves every possible walker has stopped with mandatory invalidation
before reentry, or has acknowledged an actual TLB flush. Hardware A/D bits are
not Runtime accounting state. Large splitting retains exact GPA, rights and PAT
translations; it requires full invalidation, including before releasing any
removed subpage. This amd64 implementation does not implement ARM BBM.

The hardware assumptions follow [Intel SDM Vol.3A, sections 4.8 and 4.10.4](https://cdrdv2-public.intel.com/671190/253668-sdm-vol-3a.pdf).
No Rust byte reference aliases running hardware walkers. TablePage providers
retain stable initialized aligned storage. Control pages belong to Partition,
not Processor, and return to its pool only after retirement proof.

Stage 1 retains Runtime joined mapping custody and mm_pause. Its original
prepare_hardware_memory hook initializes the backend, prepares a temporary
hardware View when backing is ready, and reconciles the one shared table before
dispatch. A declined View preserves the existing backing-wait retry. Executors
check the same immutable preparation tokens at entry; only the first preparation
for a changed mm can reconcile mappings. Expired bounded history revalidates the
single shared copy, not 20 worker copies. Range changes never populate guest
bytes, charge residency or perform speculative COW.

COW page faults can replace a present physical mapping even within one frozen
View. These replacements also require invalidation in Stage 1. The transport
reuses the existing single-byte native Requests admission handshake with a TLB
bit: either a stopped CPU keeps that bit and cannot enter, or a request sees
RUNNING and cancels the original native processor. TLB requests publish preceding
PTE changes with Release; consuming them uses Acquire. Ordinary scheduler hints
keep their original ordering. A stopped CPU flushes CR3 without exporting GPR/FP
state; it does not surrender its View or enter Epoch. Acknowledgements or stopped
peers behind mandatory flush admission permit retirement. Blocking waits use
the existing workers and a per-mm Condvar; mutually faulting owners service
their own invalidation while waiting, without holding shard locks.

Provider/code write-publication membership is installed before publishing its
writable PTE, so sibling CPUs cannot store and exit before that membership is
visible. The common private-RAM path sets the existing dirty bit without locking
a publication collection. Shared providers conservatively publish the mm's
registered writable memberships at exit.

### Direct shared file writes

A provider can opt into writer versions when all aliases observe the canonical
SharedPage revision and the provider accepts joined dirty ranges. FileMapping
does this for direct data pages. Copied pages, executable bindings, known code
aliases and other providers retain the existing exact path. Imported allocation
epochs remain independent.

At joined preparation the mapping journal is normalized once across updates.
Both the PTE walk and the ordered writable-address index use those intervals.
A root frame keeps its slot when the snapshot vector is compacted. Rebinding
a slot, changing permissions or replacing storage journals the affected VAs.
Anonymous adoption with identical metadata needs no new token. Unknown history,
COW or a new publication domain selects every binding. Targeted withdrawal
uses the same ordered index and retires each selected writer normally. Copy
the affected keys before taking any table shard lock. This does not narrow
the dirty set or suppress the first publication after a join.

Each HardwareWrites owns a clock. Before a writable PTE is visible, register
its clock in the physical page's metadata with the current value as baseline.
Aliases count once per writer. The last unbind, including address-space teardown,
folds that writer's delta into the retired total under the page's membership
lock. Tokens hold metadata only. Revision checks, including late executable
aliases and software reservations, add retired and live deltas to the existing
version. A stable exit advances one relaxed counter even between two checks
of the same page. Byte access still uses the original ownership protocol.

The dirty journal and its completion stamp are shared across retained snapshots.
The first publication checks the current storage and arms full-page obligations
in this mm, independently of the physical dirty fragments shared with other mms.
A changed set only adds newly bound entries if the predecessor stamp still
matches. Removing a binding leaves pending writeback intact. Concurrent first
publishers may repeat the idempotent arming. Only the joined handoff consumes
the journal, so this stamp orders no byte accesses. The join resets the stamp,
coalesces direct aliases and keeps failed and unvisited obligations for retry.
This preserves the conservative writable-set model without querying hardware
dirty bits or revoking write permissions on every exit.


## Concurrent anonymous edits — Stage 2

Frozen anonymous VMAs and additive publications now use one execution index.
The original Memory remains the Linux VMA authority; live edits reuse its
ordinary validation and mutation rather than implementing a second Linux ABI.
Only published anonymous ranges qualify. Explicit descriptors (including pins
and small eagerly materialized mappings), executable mappings, userfault,
pending cleanup, placement-changing NUMA unmaps and surviving older execution
generations retain the original joined checkpoint.

A per-mm RW gate spans a failed hardware lookup, export and PTE installation.
Metadata edits take its writer. Guest instructions take neither side. The index
has its own read custody through cold Frame creation; its writer excludes a late
old Frame being inserted after the retirement set is collected. Readers of
different chunks remain concurrent, with the existing 64 hardware shards.

The writer changes the original VMA metadata, replaces the affected index
neighborhood and withdraws affected hardware PTEs before releasing the gate.
It always publishes a software mapping epoch and bounded eight-entry interval
history. No removed Present PTE means no cancel or native TLB handshake.
Otherwise the original VP interrupts request a same-CR3 flush. The initiator
waits after releasing the mapping gate; peers resume their own guest without
returning Views or taking scheduler queue custody. A peer that detached its old
root and left the mm registry also qualifies, even if it is now running another
mm. Hardware owners retire only behind this flush/reentry proof.
The TLB-only handler does not scan software caches or reclaim Runtime Frames;
those scopes consume their epoch on the next host access or failed PTE export.

Software metadata has an additional ownership obligation: native functions and
kernel copies can retain Frame pointers while the VP is stopped. Anonymous
lookups return owning Arcs; no raw Range reference escapes the live index.
Software TLB rows hold the exact anonymous Frame they name. A row replacement
moves its old owner into the View's current borrow scope, so a safe `&Frame`
borrow survives collisions until the next mutable scope boundary. Ordinary
loads/stores retain their existing row access; these owners change only on cold
lookup, row replacement and scope retirement.

Active scopes acknowledge `Snapshot::tlb_epoch` after invalidating affected
rows, ending old raw write grants and revoking dormant interpreter loans.
History overflow clears the table. Joined epoch changes release stale spare-row
owners before reclaiming quota. Instruction/data access scopes begin at CPU,
syscall and native boundaries, including assignment reentry. Parking a worker
ends its scope and removes it from the retirement quorum. Its dormant rows keep
only their own exact Frames; a futex/I/O waiter cannot pin the whole process's
retirement queue. Reentry consumes the interval history before guest accesses.

Hardware and software acknowledgement are separate lifetime proofs. A stopped
native VP behind a mandatory flush does not prove that a host native function
has ended its Frame borrow. Conversely a software epoch acknowledgement does
not invalidate a hardware TLB. Shared table retirement and Runtime Frame
retirement retain their owners until their respective proofs hold.

## Software execution — Stage 3

The interpreter opts into the same original-mm edit/publication contract through
software execution state. `hardware == false` still creates no hardware tables.
Initial admission preserves any older external/service Views and their pending
writeback Snapshot; it defers while that Snapshot is shared, then attaches state
in place at a unique idle boundary. It never discards an older dirty Snapshot.

CPU entry and the existing 65,536-instruction boundary reconcile mapping epochs,
including direct embeddings with an unbounded outer instruction budget. The
dispatcher distinguishes budget exhaustion from an actual guest yield. There
is no per-load/store mapping poll. An unchanged epoch takes no mapping lock.
On change, CPU DataTlb write grants end first; under the mm read gate, its affected
byte/metadata loans are revoked before View refresh acknowledges the generation.
This gate prevents an acknowledgement of a newer publication than the CPU has
invalidated. Unaffected read rows and per-address read leases survive; eight
missing journal generations invalidate the entire scope. Native continuations
keep the same actor active until all of their borrowed memory operations end.

Software mapping syscall completion ends the issuer's scope and waits on the
original publication Condvar until every running scope has advanced. Queued,
futex and I/O jobs are parked before publication into the scheduler; they do not
block this quorum or consume a new service thread. Reentry activates and checks
the current epoch before using dormant CPU rows. Parked rows/read leases retain
their exact owners only; no unchanged-scope byte pointer is used before CPU
reconciliation. This covers both a single worker with queued peers and twenty
simultaneously running actors.

Permission replacement preserves the old Frame's canonical bytes, raw/guarded
storage protocol and private-access bits. A mutable anonymous cohort does not
gain Rust immutable-borrow privileges merely because mprotect temporarily makes
it read-only. Cold frames in those ranges follow the same rule. Originally
immutable anonymous cohorts still require joined admission for a write upgrade;
external pins, code, file/custom mappings and other complex cases retain their
existing fallback. This avoids mixing an old raw writer with a new guarded or
unguarded Rust byte borrow. Fork and arbitrary original-owner byte access remain
subject to the original complete-cohort custody.

See [Stage 3 validation](../validation/whpx-v6-stage3-20261211.md). HVF shared
TTBR0, ARM BBM and the ETW-led Stage 4 work remain outstanding.

## Stage 4 status

The Stage 4B scheduler broadcast groups original futex tickets per executor and
uses one queue custody and notification-planning pass per group. The independent
physical WHP OUT probe shows RIP remains at OUT on direct reentry; the existing
explicit completion is required and the monitor is unchanged. Correctness passed,
but neither formal run reaches the v6 multi/width targets. See the complete
[measurements and collector limitations](../validation/whpx-v6-stage4b-20261211.md).

The HVF starting layout needed correction before any user root could be shared:
its monitor/context previously lived in TTBR0 with TTBR1 walks disabled. Mac's
validated `b20e0d7` prerequisite moves them to each CPU's own upper-canonical
TTBR1 root. This does not yet implement shared TTBR0 or opt HVF into concurrent
mapping edits. ARM BBM, per-mm retirement and the flush/admission proof remain
required before that opt-in; the amd64 leaf replacement rule cannot be reused
as an ARM valid-to-valid update.

## KVM promotion and amd64 shared tables — 2026-12-11

The earlier Stage3/4 status above is historical. HVF's subsequently validated
shared ARM tables now live in `trames-aarch64::shared_tables`, reused by HVF;
`trames-kvm` itself is now an independent Linux-gated Runtime crate. See
[the extraction](../validation/kvm-v6-stage0-20261211.md) and
[the promotion](../validation/kvm-v6-stage1-20261211.md).

KVM amd64 now owns one `SharedSpace` per original mm, with common amd64 tables,
HardwareWrites and TlbDomain. Workers retain that space while their private low
PML4 half references it. The private supervisor half and monitor are immutable.
A mapping read gate covers admission and shard installation, never peer waits;
publication tokens precede writable descriptors. No-Present edits return0 and
issue no request. Empty private write publication takes no object lock.

Native entry uses the common Requests byte and existing thread-directed kick
signal. immediate_exit is cleared before admission; a racing request either
prevents admission or signals that admitted run. Pure TLB cancellation installs
a native invalidation barrier and resumes without full user register capture,
View return or scheduler mm queues. Software scopes refresh independently so
withdrawn Frame owners can retire without claiming a hardware ACK proves the
end of a software byte loan. Explicit scheduler kicks retain the original
non-SA_RESTART host-I/O cancellation even outside native RUNNING; pure TLB kicks
remain restricted to admitted runs.

For KVM amd64, a native invalidation ACK is an irrevocable **kernel entry
barrier**, not an assertion that a descheduled physical CPU has already flushed.
Linux's same-CR3 SET_SREGS does not force an MMU reset. While stopped, KVM reads
actual SREGS (preserving interrupted user/monitor mode and TLS), sets CR3=0 and
restores the original value. Changed CR3 installs KVM_REQ_TLB_FLUSH_GUEST; KVM
services that request before a subsequent guest walk. Neither immediate_exit
nor ordinary restore removes it. No guest instruction executes with zero CR3,
and no GPR/XSAVE bank is transferred on this path. This kernel-enforced barrier
has the same retirement implication as a stopped CPU's mandatory flush latch;
merely returning from KVM_RUN without installing it is insufficient.

Switch/drop clears the private lower root, installs the barrier, unregisters
the old domain slot and only then releases its strong mm owner. The VM pools
actual stopped vCPU FDs: KVM IDs survive FD close and cannot be recreated in a
live VM. New owners rebuild private controls, avoid post-RUN CPUID installation
and clear inherited events using valid kernel flags. Failed/unusable IDs are
not recycled. FD/control pool allocations contain Weak<Vm>, so they cannot
keep the owning Rust VM alive cyclically. Walker pages are separate zeroed
control allocations, never guest anonymous memory or Rust byte slices.

At the Stage2 checkpoint ARM KVM still used its old lower tables. It had to reuse the
common ARM tables, preserve its private upper controls and execute real EL1
TLBI with authenticated, fully completed SMCCC/MMIO exits before joining this
concurrent mapping protocol. No ARM hardware execution is claimed here.
[Stage2 evidence and unmet latency targets](../validation/kvm-v6-stage2-20261211.md)
separate correctness, performance and hardware coverage.

## KVM aarch64 shared TTBR0 and native maintenance — Stage 3

The ARM KVM executor now uses the same `trames-aarch64::shared_tables::Tables`
as HVF. One original mm owns its TTBR0 root, 64 mapping shards, BBM retirement,
TlbDomain and HardwareWrites. The old per-worker lower tables, 32-root LRU and
131072 weak-page cache are removed. A small private upper-table constructor
only maps immutable vectors, mailbox and doorbell; it implements no guest
mapping policy. Normal entry compares preparation and instruction identities,
without enumerating mappings. Diagnostic binding snapshots serve tests only.

Admission takes the original mapping read gate before the relevant shard. It
checks a pending BBM/duplicate binding, tries a 2MiB range before materializing
4KiB backing, and registers publication membership before a writable PTE.
User TBI0 normalization preserves bits55:48 and rejects addresses outside the
ABI before the duplicate check. A private upper fault cannot alias a user PTE.
Admission releases both locks before servicing/waiting for native invalidation.
No-Present edits create no TLB generation or kick. Complex mappings keep joined
preparation and the existing original-Memory fallback.

BBM Break clears the old descriptor and retains its backing/control owners.
Active native peers execute `dsb ishst; tlbi aside1is; dsb ish; isb` before ACK.
Stopped peers retain a mandatory Requests TLB bit before any next user entry.
Only that quorum permits common-table Make and retirement. The pure handler
keeps its View and existing deadline; it neither exports the complete user bank
nor returns to the scheduler's mm queues. Software scopes independently consume
their mapping epochs. There is no new collector, timer or reclamation thread.

Unlike amd64's kernel entry barrier, ARM maintenance actually executes trusted
EL1 instructions. The private entry performs TLBI **before any mailbox load**.
It clobbers only x0/x1; the host saves/restores those two registers and exact
PC/PSTATE using scalar ONE_REG ioctls. SP_EL0, SP_EL1, ELR_EL1, SPSR_EL1 and the
remaining GPR/SIMD/FP/TLS bank remain unchanged. SP_EL1 names the same private
mailbox throughout both original monitor and maintenance code. A matching exit
must authenticate its transport payload and exact privileged continuation PC.
SMCCC forwarding has no pending userspace completion callback. MMIO's pending
STR is completed with immediate_exit **before** restoring the interrupted PC,
so KVM cannot advance a restored user/partial-save PC. Errors quarantine the
native CPU; no failed flush authorizes later user entry.

An mm switch selects a retained empty TTBR0, executes actual TLBI for the CPU's
lifetime ASID, unregisters and drops the old space, then selects/registers the
new shared root and flushes before user entry. ASID is native CPU id+1, fitting
even 8-bit ASIDs within the existing 64-slot domain. A pooled stopped FD retains
its exact private upper root, vector, mailbox and empty root for its entire
native lifetime. Reusing an FD never frees/rebuilds the instruction page needed
to reach its next TLBI. These controls contain only Weak<Vm> through allocation
ownership; the VM pool has no strong cycle. Failed FDs/IDs/ASIDs are never reused
and close before their old mm/control owners are released.

Executable publication retains the exact canonical HardwareStorage owner and
host alias through DC CVAU/IC IVAU. The shared reconciliation result owns that
storage until publication finishes, including imported mappings. Native IC
IALLUIS remains tied to actual instruction identity/execute faults; ordinary
pure TLB maintenance does not acquire an instruction-cache flush or code scan.
HVF uses the same owner-retaining publication result through its existing
machine publisher.

Kernel references: [separate core SP/SP_EL1 registers](https://github.com/torvalds/linux/blob/v6.14/arch/arm64/kvm/guest.c#L139),
[SMCCC userspace forwarding](https://github.com/torvalds/linux/blob/v6.14/arch/arm64/kvm/hypercalls.c#L243),
[MMIO completion before immediate-exit admission](https://github.com/torvalds/linux/blob/v6.14/arch/arm64/kvm/arm.c#L1110).
These source/assembly proofs and Apple hardware regressions do **not** replace
Linux ARM KVM hardware validation. See [the Stage3 coverage and outstanding
gates](../validation/kvm-v6-stage3-20261211.md).
