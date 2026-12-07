# Experimental native Windows dxg objects

CUDA remains the responsibility of the unmodified NVIDIA Linux user-mode driver.
The Runtime implements the Linux `/dev/dxg` ABI and owns its translation to native
Windows D3DKMT. It does not implement CUDA APIs or replace the NVIDIA private
protocol. The corresponding Windows vendor driver remains responsible for vendor
commands. Discovery alone does not establish guest CUDA support.

The Windows product can explicitly enable the native backend with
`TRAMES_DXG_EXPERIMENTAL=1`. Other hosts return no native backend; ordinary
sessions do not expose `/dev/dxg`. The pseudo device uses a namespace-local misc
minor, not a claim that Linux assigns dxgkrnl a stable device number.

## Implemented boundary

| Linux request | Current implementation |
| --- | --- |
| `0xc018473e` EnumAdapters3 | Native D3DKMT enumeration, guest-owned adapter handles |
| `0xc0104714` EnumAdapters2 | Same discovery backend with the default filter |
| `0xc00c4701` OpenAdapterFromLuid | Open the actual native adapter by LUID |
| `0xc0044715` CloseAdapter | Release the originating process's adapter handle |
| `0xc0184709` QueryAdapterInfo | Public SDK queries and the observed inline NVIDIA capability request |
| `0xc00c4749` IsFeatureEnabled | Native WDDM feature status for the retained adapter |
| `0xc0404702` CreateDevice | Modern native device, guest-owned typed handle |
| `0xc0044719` DestroyDevice | Release device and its guest context handles |
| `0xc0284704` CreateContextVirtual | Native context with the observed inline NVIDIA metadata layout |
| `0xc0044705` DestroyContext | Release the original native context |
| `0xc0204707`, `0xc004471c` Paging queue | Native queue and borrowed synchronization handle; live CPU fence mapping |
| `0xc0604710`, `0xc004471d` Synchronization object | Native mutex, semaphore, fence, CPU notification, monitored and periodic fence variants |
| `0xc1d04711`, `0xc0c84712`, `0xc0204731`, `0xc0504732`, `0xc0604733`, `0xc028473a`, `0xc050473b` Signal/wait | Captured typed objects and arrays; native asynchronous CPU wait; retained original eventfd notification |
| Video budget/reservation, clock calibration, heap flush | Native scalar adapter controls |
| Execution/reset/page-fault device state, device error | Native scalar device controls; window-bearing selectors remain unsupported |
| Four context scheduling priority controls | Native scalar context controls |
| Allocation/resource creation and destruction | Typed graph; nonshared standard existing heap with retained real anonymous RW sysmem; zero destroy flags |
| Residency, priority, offer/reclaim, cache and allocation properties | Captured typed handles/arrays and native driver outputs |
| Lock2 / Unlock2 | Existing-sysmem Lock2 returns its original guest VA; native Unlock2 |
| HW queue creation/destruction and progress fence | Retained original context; actual native fence page; observed pointer-free NVIDIA 180-byte inline input |
| Legacy/HW command submission and HW queue signal/wait | Typed captured handles and arrays; existing blocking pool; unknown vendor command metadata remains unsupported |
| GPU VA reserve/map/update/free | Owned actual reservations; only complete reservations may be freed; existing blocking executor for potentially blocking native transactions |
| NT sharing and import | Real native NT capabilities behind Linux CLOEXEC descriptors; original monitored-fence CPU view; retained standard-heap pins and native private output |
| dxg sync_file create/import/GPU wait | Shared monitored-fence origins; actual native events drive existing poll/epoll; imported source storage mode and full u64 values retained; GPU waits use existing blocking executor |

The [complete public inventory](dxg-public-abi.json) records all 67 encoded
requests in the pinned Linux header, their native symbol/signature route, family,
implementation state and translation dependencies. All 58 outer records available
for comparison in SDK 10.0.22621 have the same size; nine special-signature,
Linux-only or newer records were not compared. Size equality does not establish
field or lifetime equivalence. There are currently 61 requests with experimental
admitted implementations; that count does not claim every union variant works.

Public bring-up proceeds from this full inventory and dependency graph. Implement
and check related families together, then perform consolidated native acceptance.
Do not rebuild and deploy solely to discover the next unimplemented public ioctl.
Targeted driver observations remain useful for genuinely unknown private formats.

Native query kinds 1, 3, 4, 6, 8, 12, 13, 15, 18, 30, 31, 48, 49, 52–57,
and 65–66 are admitted with their exact fixed SDK sizes (QUERYREGISTRY has a
bounded inline variable output). Vendor-private query kind 0 admits only the
observed 50,600-byte NVIDIA inputs: either all zero or DWORD 122305 at offset
3368 with all other bytes zero. The original Linux libraries produced these
exact inputs; independent native SDK queries succeeded for both. The DWORD's
meaning is not inferred to be a protocol version. Unknown sizes, scalar values
or nonzero members are rejected. The native physical-adapter vendor ID must be
NVIDIA before either private format is admitted. Responses come from the live
native driver.

CreateDevice translates only modern flags with equivalent SDK meanings. It
returns the guest device handle at offset 12, as dxgkrnl does; Linux reserved
and legacy command-buffer output fields never become native input pointers.
CreateContextVirtual currently admits the observed 3,200-byte NVIDIA 1.0 header
and inline name/path metadata. The original libnvdxgdmal constructor initializes
these bytes and bounds its two UTF-16 arrays to 256 elements. An independent
SDK probe created and destroyed a context from the original bytes. There are no
nested CPU addresses in this admitted form. Native modified private data is
returned before the context handle, matching dxgkrnl. Other private layouts
remain unsupported.

The existing unmodified DXCore thunk performs its wchar_t conversions; the
kernel-facing structures contain 16-bit Windows characters.

The full encoded ioctl, including direction and structure size, must match.
Unsupported ioctls return ENOTTY. Native query kinds not explicitly admitted
return EPERM (the dxgkrnl mapping for STATUS_NOT_SUPPORTED). Nonnegative native
NTSTATUS values are preserved on implemented queries; negative status is
translated with the WSL dxgkrnl errno mapping.

One guest TGID shares one handle namespace across its dxg opens. A forked child
cannot use an inherited description for GPU operations and gets ENOTTY, matching
dxgkrnl's original-process check. Each guest adapter/device/context retains its native object;
lookup captures that actual object before releasing the short handle-index lock.
Closing or reusing the guest FD cannot redirect an accepted ioctl.
Native contexts retain their device, and devices retain their adapter. Destroying
a guest device removes its child context handles before releasing the native
device. A context created concurrently with device destruction is rolled back
if the original parent is no longer in the handle table. Native destruction runs
after releasing the short index lock. Cancelled copyout releases unpublished
devices/contexts as well as adapters.


Short native controls run directly on the original guest worker. There is no new
coordinator or service thread, and no process-wide lock is held over a driver
call. The small device/process index only associates opens with a process; each
process has its own handle index. Existing workers and retained shared objects
avoid the message and coordinator handoff costs of the retired design.

GPU VA and command/HW queue submission jobs can block on native queue pressure
and per-reservation ownership.
They use the existing file blocking executor and actual completion notification,
returning the guest CPU slot. Only reservations referenced by an update are
locked, in a stable order; unrelated adapter ranges remain independent. No
original-mm pause is needed for these pure device jobs. GPU DoNotWait remains
an input GPU-dependency flag, not a workaround for host CPU blocking.

All guest inputs use ordinary CpuMemory access and are captured before native
side effects. IoctlControl retains the original provider result and CopiedOutput
while resolving an actual output page fault. It does not reopen an adapter on
resume. Unpublished handles are removed if output fails or the call is cancelled;
successful output commits those handles to the originating process.

Native fence pages are imported into newly allocated guest virtual addresses,
using the existing SharedMapping/SharedPage borrow domain. A process-wide weak
mapping cache keeps aliases of the same retained native page in that domain.
Actual VirtualQuery protection determines the maximum guest write permission;
read-only imported storage cannot yield a safe mutable byte borrow or a writable
WHPX GPA mapping. There are no fence snapshots or periodic copies. Native owners
sharing a physical fence page are retained together until its final imported
alias retires. MappingLease queues unmapping in the original structural mm,
including cancellation and parent destruction, through the existing cleanup path.

CPU waits register a real native event and return the Runtime execution slot
through existing IoSubscription/HostEvents. Asynchronous notification retains
the original eventfd counter before the native effect. FD reuse cannot redirect
completion. CPU-notification submissions use independent actual KMT events so
Win32 event coalescing cannot lose the Linux eventfd count. No new event reactor,
polling timer or service thread is introduced.

Linux sync_file points from shared monitored fences use those same actual events
through existing HostEvents. Merging with software points preserves all pending
dependencies, metadata and completion timestamps. dxg import/wait accepts a
single dxg-origin point, retaining its NT capability and full u64 fence value.
Software/foreign and multiple-point fences cannot be substituted with a synthetic
GPU fence. GPU wait submission returns the guest execution slot through the
existing blocking executor, without waiting on the CPU for the GPU dependency.
NT imports preserve the source's NoGPUAccess storage mode: native KMT requires
it to match. On adapters without 64-bit atomics, ordinary mapped fences can store
32-bit values; NoGPUAccess guarantees 64-bit packet-based fences. The actual
native value is exposed without reconstruction or widening.

## Remaining CUDA integration

WDDM 3.2 native fences, process queries,
host virtualization sharing and vendor Escape remain pending (6 encoded
requests). Command/HW-queue submission now has admitted experimental variants.
Unknown vendor command packets still require their own translation, including
NVIDIA's sentinel Commands=1 inline submission form. The inventory names their dependencies
explicitly. Do not pass an arbitrary private payload to a native driver after
replacing only its outer pointer: the payload may contain
nested pointers, handles, or GPU-PV-specific state. Establish the real calls from
unmodified Linux vendor libraries first, retain original vendor processing, and
translate the ABI dependencies that are actually required. A generic KMT probe
or native nvcuda.dll result is not acceptance of guest CUDA.

Shared CPU/GPU memory must use retained real mappings in the Runtime memory
model. Guest VA, host VA, GPA and GPU VA are distinct. Fence values cannot be
made coherent by periodic copies, and host CPU addresses cannot be returned to a
guest as if they were guest mappings. The pinned Linux dxgkrnl device has no fd
mmap entry; some ioctls create and return mappings internally. That boundary
uses the existing memory import and hardware retirement mechanisms for fence
pages. Anonymous RW sysmem registration now uses pin_native_rw at the original
quiescent mm boundary. Its first registration migrates private bytes once into
retained file-backed canonical SharedPages, retiring relocatable private WHPX
GPA bindings before reentry. Existing pins retain their exact SharedPage identity.
Overlapping registrations reuse those pages and may build real contiguous file
aliases; no ongoing copies or copyback participate in CPU/GPU coherence.
File/shared providers still need their own truncation/pin contracts. General
Lock2 mappings and unknown vendor allocation extents remain unsupported.

Only complete GPU VA reservations may be freed. Independent SDK tests on the
acceptance machine reject interior frees, and a successful short prefix free
does not leave a separately freeable suffix. The implementation does not infer
split ownership from that success. Automatically mapped VA retains its actual
allocation until the VA lease retires: native allocation destruction implicitly
frees such VA, so an independent stale lease would risk freeing a reused address.
Native WDDM GPU VA belongs to the Windows process; separate guest handle tables alone do not prove
GPU address-space isolation between guest processes in that host process.

The ABI reference for this implementation is Microsoft's WSL2-Linux-Kernel
`4ee82e228f384c4335f6b2048af72d6956f74c21`, `include/uapi/misc/d3dkmthk.h`
and `drivers/hv/dxgkrnl/{ioctl.c,dxgvmbus.c}`, together with libdxg
`5c28ebb4ead460c23ec5e87decb7d1af7285bb59`, `src/d3dkmt-wsl.cpp`.
The Win32 structures are checked against the installed Windows SDK 10.0.22621.
