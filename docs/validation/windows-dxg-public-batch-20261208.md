# Windows public dxg ABI foundation — 2026-12-08

This is a source and native KMT checkpoint, **not guest CUDA acceptance**. The
installed dev backend has not been replaced by this batch; stable is unchanged.
Work uses the existing Windows development repository and TramesDev data. No
third installation, registry clone or temporary TRAMES_HOME was created. The
concurrent WinUI work is outside this change.

## Static scope and implementation

The fixed Linux UAPI has 67 encoded requests. The checked-in
[public inventory](../architecture/dxg-public-abi.json) records every request,
size, native symbol/signature route, family, current state and translation
requirement. In SDK 10.0.22621 all 58 comparable outer sizes match. Nine records
require a special signature, a Linux FD/virtualization translation or a newer SDK.
Neither that size comparison nor inclusion in the inventory establishes support.

31 requests now have experimental admitted implementations. This batch adds
scalar video-budget/reservation, clock, device-state/error and context-priority
controls; paging queues with live native fence mappings; synchronization object
creation/destruction and seven signal/wait controls. Unknown private formats and
unsupported union variants still return errors. Native status and actual driver
output are preserved; there are no synthetic CUDA capabilities or computations.

Native CPU fence pages retain their real original owners and share the existing
SharedPage byte domain across aliases. Read-only imports cannot gain mutable
borrows, writable VMAs or WHPX GPA write permission. Original-mm MappingLease
cleanup controls retirement and cancellation. Device and queue destruction does
not free bytes still mapped into guest memory.

Native CPU waits use real events through existing HostEvents/IoSubscription and
return the execution slot. The new regression found that non-faulting memory
could bypass retained ioctl dispatch; dxg now always selects that path. Event
completion retains the original eventfd across FD reuse and counts independent
CPU notifications once. Static comparison also found that legacy Signal2 accepts
eventfd zero, whereas the pinned GPU2 variant rejects it; the translation retains
that distinction.

## Validation

| Check | Observed result |
| --- | --- |
| Native Windows NVIDIA KMT device + paging queue + monitored fence + video budget + pending CPU wait satisfied by CPU signal | 1 passed; real native event and live fence value |
| Apple memory unit suite | 361 passed, 3 existing ignored |
| Apple dxg VFS ownership/mapping/copyout/notifications | 7 passed; subsequent eventfd-zero regression 1 passed |
| Apple descriptor-control regressions | 28 passed, including original native wait and FD reuse |
| Apple original eventfd/epoll/pipe resources | 17 passed |
| Native Windows dxg VFS ownership/mapping/copyout/notifications | 7 passed; subsequent eventfd-zero regression 1 passed |
| Native Windows imported-memory regression suite | 7 passed |
| Native Windows descriptor-control regressions | 28 passed |
| Native Windows original eventfd/epoll/pipe resources | 17 passed |
| Native Windows CLI and WHPX compilation | Passed |
| Linux amd64 host compilation | Passed |
| Runtime execution-boundary guard | Passed |

The standalone native KMT test exercises public driver effects; it is not a guest
CUDA result. Its wait is initially unsatisfied, and the actual public CPU signal
sets the real fence value and completes the native event. It does not set that
event from a fake producer. The production wait/cancellation path is separately
covered by the descriptor-control regression.

Guest CLI artifacts were rebuilt by the normal source-checking producer after a
test-only dependency changed Cargo.lock. Guest CLI source behavior is unchanged.
No full gVisor, Vulkan CTS or unrelated CPU/network acceptance was repeated.

## Outstanding public families

36 requests remain pending: allocation/residency and general sysmem pinning;
GPU VA ownership and updates; command/HW-queue submission; typed NT-handle sharing;
Linux sync_file interop; native WDDM 3.2 fences; process queries; host virtualization
sharing; and vendor Escape. The full inventory describes their dependencies.

WHPX private allocations cannot be assumed contiguous or file-backed. General
sysmem registration needs real retained contiguous aliases of canonical pages,
with the existing migration, pin, COW and retirement rules. Copy snapshots are
not an implementation of that contract. Native WDDM GPU VA is Windows-process
scoped; guest handle namespaces alone do not establish per-guest-process GPU VA
isolation.

The last original Linux NVIDIA trace from the previously installed dev backend
passed adapter queries, feature discovery, device creation and virtual context
creation/destruction, then reached an unimplemented CreatePagingQueue. No new
per-ioctl CUDA probe was run for this foundation batch. **cuInit, device query and
guest vector addition have not passed**, and remain required after the complete
public dependency chain and actual vendor-private boundary are ready.
