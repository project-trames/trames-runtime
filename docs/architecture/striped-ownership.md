# Quiescent striped ownership

Memory next-round 2B-1 keeps the original 64-byte byte-region protocol, monitor
semantics, native/scalar permission model and CPU atomicity. It changes where
region bits live, without adding synchronization to the guest algorithm.

## Admission and immutable lock domain

`View::try_private_epoch` is the existing unsafe admission of the entire idle VM
execution set. All generations must have exactly these live Views on the same
Snapshot; no source byte/monitor access, mapping change, fork, retained CPU/native
loan or View cloning can overlap it. Its multiworker admission now initializes
striped ownership at cold metadata changes, only on existing writable Frames with the
original Exclusive private_access bit. That bit proves canonical bytes have no
foreign VM/provider/retained pin actor. External/hardware storage cannot switch backend here, even if a retained older
Frame has private ownership metadata. Shared/custom/fork-retained storage stays
in its original physical domain. The source and workers have not started yet.

A MutablePage starts with the original single held word. An 8B cold Option<Box>
inside UnsafeCell can be installed at admission, and is then immutable until
page retirement. No byte actor reads it during publication. Existing scheduler
handoff/thread start supplies publication; ordinary operations need no new
Acquire pointer load, atomic activation field, store counter or fence. Private
exclusive/read-only access retains its existing zero-lock admission.

The first complete multiworker admission walks existing explicit Frames and
reached sparse anonymous Frame caches. Relaxed generation comparisons at admission
prevent a full walk each dispatch. The existing cold anonymous Frame insertion
advances one metadata generation per new Frame (one relaxed RMW, never per
ordinary store, disabled by the coarse flag or hardware mode). A new Frame or
Snapshot TLB-epoch change schedules the next idle walk. Unreached sparse pages do not allocate stripes. Reached writable Frames,
including logical zero storage, choose their stable backend before execution;
this allocates only lock metadata, without materializing or charging guest bytes.
Thus later zero materialization cannot require a live-domain switch or a new
per-store notification. Frames reached after admission become eligible at the
next complete idle handoff. A read-only zero scan of writable RAM can therefore
allocate 1KiB extra host lock metadata per reached page despite unpaid bytes;
this is a deliberate and measured/documented space-for-speed cost. Existing stripe allocations remain valid after fork/pin/provider
publication, because every actor now uses the same immutable backend. Such later
sharing does not permit a second domain switch.

We deliberately do not infer promotion from failed spin attempts. Nonoverlapping
regions can false-share with zero failed locks. Nor do we install a second active
lock domain while another worker can resume using the old held address.

## Bits, nested operations and native code

Eight AtomicU64 words keep the original region masks. Region r uses stripe
`7 - (r & 7)`, equivalently `CLZ(1 << r) & 7`; each stripe keeps its eight original
bit positions. Single-region operations retain the original fetch_or acquire and
fetch_and release. Multi-region operations try stripes in ascending order,
releasing their previously acquired pieces on any conflict before waiting or
retrying. They never wait holding a partial union: a callback holding a disjoint
region may need a nested region elsewhere on this page. The existing bounded
spin/yield policy remains; no service thread, message bus or new polling loop.

All Guard/Regions/RawGuard unlocks use the selected backend. Bit 2 of the
original aligned page pointer captures that selection, retaining 16B guards.
The word backend unlock avoids reloading or rechecking the cold stripe pointer;
metadata tags are stripped before dereference. Original mode bits remain 0–1,
including the hardware gate, so a striped hardware callback retains both tags.
Wait/union retry stays in cold non-inlined helpers; scalar acquisition is inline. Full-page hardware
transfer, callback slices, reservations/exclusives, atomics and native batches
use these same words; original full-region host hardware gates remain intact.
No scalar can bypass a live slice or monitor by consulting the unused old held.

SharedNativePage exports the optional stripe base alongside the original held
pointer. JIT's existing 64B SharedOperandPage replaces one padding slot with this
pointer (offset 40 asserted); table size stays unchanged. Shared scalar generated
code selects the stripe with CLZ/AND/ADD before its original LDSETA/LDCLRL.
Original mask, monitor recheck and fault-release address remain identical.
Private-hit code never executes this shared stream. Multi-page/native batches
retain provider-ordered RawGuards and never apply the scalar selection to a union.
The export's original CPU-slice lifetime excludes admission/backend changes.

This is **not zero-RMW shared RAM**. Existing scalar loads/stores still acquire
and release regions. Atomic_update versus ordinary access remains mutually
exclusive. 2B-2 separately audits raw byte actors and atomic requirements; absence
of a Rust slice alone is not sufficient proof for removing these locks.

## Costs and deviations from the input sketch

MutablePage header grows from 160 to **168B** in native production (+8B on every
allocated page, including unpromoted ones); test-only acquisition counters are
separate. We do not claim the sketch's zero header cost. At one million allocated
pages, that pointer alone is about 7.63MiB, excluding allocator rounding.

Each enabled page allocates eight **128B-stride** words: **1024B** plus allocator
metadata. A 64B stride would still false-share neighboring stripes on Apple's
128B physical data-cache lines, including this host's Linux VM. Linux-only hosts
also use 128B for one portable ABI; their extra padding is explicitly paid.
Read-mostly metadata never modifies the stripe cache lines. The stripe pointer sits in the read-mostly prefix, at least 128B before held;
it must never introduce a shared metadata read on the contended word line.
Held moves 152 → 160B in the 64-bit native layout; consumers receive its actual
pointer, not a hardcoded page-header offset. The 16B Guard representation is retained. SharedNativePage transient metadata
adds 8B; JIT persistent rows stay 64B. Generated shared stream adds six words
(one load, branch, move, CLZ, AND, ADD); original single-word shared hits execute
the load and taken branch, with no new instructions on private hits.

Admission walks/allocations and two relaxed epoch comparisons are cold but not free.
The Snapshot caches two u64 epochs; Anonymous retains one u64 generation. Formal operation benchmarks
exclude this setup by their original convention; process CPU/RSS includes it.
Sparse first-touch during execution retains the word backend until the next
complete handoff; custom/shared providers remain on their original domain.
Activation covers reached uniquely owned writable Frames, not untouched VMAs. A startup
`TRAMES_MEMORY_FAST_PATHS=0` prevents new stripe admission and retains 2A's disabled
behavior; the coarse file flag migration remains Track 6.

Tests exercise simultaneous disjoint locks without a failed attempt, union
rollback preserving the incumbent, region-crossing callbacks/full-page reads,
real multiworker admission and eight JIT region selections. Native stress races
JIT scalar loads against software atomic callbacks with deliberately split writes:
no intermediate bytes may be observed while the transaction owns its region.
TSan/raw-assembly coverage and quantitative acceptance are recorded separately;
a successful run alone does not justify the unsafe publication contract.
