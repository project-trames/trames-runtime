# Shared hardware user tables — v6 Stage 1

Status: implementation under validation; no Stage 1 performance acceptance yet.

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

Stages 2–4 are not implemented by this change: concurrent destructive metadata
edits, interpreter interval invalidation and HVF shared TTBR0 require their own
validation and memory-lifetime proofs.
