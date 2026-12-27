# Experimental native Windows dxg objects

CUDA remains the responsibility of the unmodified NVIDIA Linux user-mode driver.
The Runtime implements the Linux `/dev/dxg` ABI and owns its translation to native
Windows D3DKMT. It does not implement CUDA APIs or replace the NVIDIA private
protocol. The corresponding Windows vendor driver remains responsible for vendor
commands. The Windows acceptance probe compiles PTX, launches dependent kernels
on the GPU, checks each downloaded value and releases the primary context.
See [the Hosted and WHPX validation](../validation/windows-cuda-20261227.md).

The Windows product accepts `--cuda` on `env run`, `env start` and
`env restart`. The launch grant also appends `/usr/lib/wsl/lib` to Linux
`PATH` and `LD_LIBRARY_PATH`, preserving existing graphics paths. The
legacy Windows process setting `TRAMES_DXG_EXPERIMENTAL=1` still works.
Neither mechanism changes the saved profile. A Linux environment variable
cannot grant a device to a running session. Other hosts have no native
backend. The pseudo device uses a namespace-local misc minor. The experiment
is for trusted applications in a dedicated environment.
WDDM gives one GPU address space to the Windows process, even when several Linux
processes run inside it. Do not assume GPU address isolation between them.

## Hosted and WHPX Guest

Both paths use the same process-scoped Linux ioctl implementation. Hosted
retains native objects directly. In Guest, the resident kernel performs all
Linux pointer access, handle resolution, copyout, cancellation and memory
accounting. Only the enabled Windows monitor advertises the DXG endpoint on
the existing per-vCPU GPU channel. It can run headless with Vulkan disabled.
A version handshake precedes device registration. An inherited monitor flag
cannot enable the endpoint by itself.

One monitor capability table per VM holds the original native objects.
Entries carry a type and a monotonically increasing ID. A request contains
fixed-width scalar slots and captured inline bytes. No guest CPU address
selects a host pointer. The table lock only covers lookup, insertion or
removal. KMT calls and the final object drops run outside it. The guest
holds the original capabilities through each request, including blocked
GPU work and output faults. The Guest protocol currently covers discovery,
device and context controls, the NVIDIA escapes and allocations below,
paging and monitored fences, GPU VA reservation, mapping, release, residency,
hardware queues, queue waits and ring submissions. Guest can also signal
and wait on monitored fences from the CPU and GPU. Each entry pairs a
retained object ID with its 64-bit fence value. The original Linux
implementation resolves any eventfd locally.

For a CPU wait, the Guest reserves a completion route before sending the
request. The monitor arms a one-shot Windows thread pool wait on the native
event. Its callback posts the route token through the existing GPU interrupt.
An early signal remains visible to the subscriber. Cancellation releases
the registration outside the capability table lock, disarms the wait and
drains callbacks before closing its handle. No vCPU needs to poll the fence.

A fence gets dedicated guest RAM frames. The monitor pins them and replaces
their GPA mappings with the actual KMT page, using its native write protection.
The binding restores those frames before releasing the original RAM grant
and driver mapping. Failure to restore is fatal to that monitor. The existing
GPU retirement interrupt releases RAM tokens after device use. There is no
periodic fence copy or new coordinator thread.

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
| `0xc020470d` Escape | Typed NVIDIA adapter, device and context requests with recognized inline payloads |
| Allocation/resource creation and destruction | Standard existing heaps and NVIDIA 1.4 buffers with retained anonymous sysmem or device memory |
| Residency, priority, offer/reclaim, cache and allocation properties | Captured typed handles/arrays and native driver outputs |
| Lock2 / Unlock2 | Existing-sysmem Lock2 returns its original guest VA; native Unlock2 |
| HW queue creation/destruction and progress fence | Original context and live fence page. NVIDIA inline and translated GPFIFO queue descriptors |
| Legacy/HW command submission and HW queue signal/wait | Typed captured handles and arrays; existing blocking pool; unknown vendor command metadata remains unsupported |
| GPU VA reserve/map/update/free | Owned reservations with whole-lease retirement on successful base free. Blocking transactions use the existing executor |
| NT sharing and import | Real native NT capabilities behind Linux CLOEXEC descriptors; original monitored-fence CPU view; retained standard-heap pins and native private output |
| dxg sync_file create/import/GPU wait | Shared monitored-fence origins; actual native events drive existing poll/epoll; imported source storage mode and full u64 values retained; GPU waits use existing blocking executor |

The [complete public inventory](dxg-public-abi.json) records all 67 encoded
requests in the pinned Linux header, their native symbol/signature route, family,
implementation state and translation dependencies. All 58 outer records available
for comparison in SDK 10.0.22621 have the same size; nine special-signature,
Linux-only or newer records were not compared. Size equality does not establish
field or lifetime equivalence. There are currently 62 requests with experimental
admitted implementations; that count does not claim every union variant works.

Public bring-up proceeds from this full inventory and dependency graph. Implement
and check related families together, then perform consolidated native acceptance.
Do not rebuild and deploy solely to discover the next unimplemented public ioctl.
Targeted driver observations remain useful for genuinely unknown private formats.

Native query kinds 1, 3, 4, 6, 8, 12, 13, 15, 18, 30, 31, 48, 49, 52–57,
and 65–66 are admitted with their exact fixed SDK sizes (QUERYREGISTRY has a
bounded inline variable output). Vendor-private query kind 0 admits only the
observed 50,600-byte NVIDIA output layout after checking the native physical
adapter vendor ID. The Linux driver can supply uninitialized allocator bytes
in this buffer. The native input is cleared except for the exact 20-byte NVML
1.4 discovery prefix when supplied. Responses come from the live driver.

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

## NVIDIA CUDA on Windows

The private formats in `dxg_nvidia.rs` cover a measured subset of driver
610.88. Unknown layouts fail before the native effect. They need their own
translation and hardware validation.

* NVML uses adapter-only escapes. The adapter owns a set of private RM
  clients. Linux receives a local ID for each root. Child creation, control
  and release require the original parent and class. Probed GPU IDs scope
  attachment and identification requests. Freeing a parent retires its
  subtree. An InfoROM object requires a subdevice whose parent advertised
  its class in the [device class list](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/sdk/nvidia/inc/ctrl/ctrl0080/ctrl0080gpu.h).
  It admits only the [last BBX flush time](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/sdk/nvidia/inc/ctrl/ctrl90e7/ctrl90e7bbx.h).
  The driver can return an unavailable reading even when KMT succeeded.
  Fixed inline queries cover identity, framebuffer usage, row remapping,
  PCIe, clocks, thermal limits, power and aggregate media statistics.
  The [utilization history query](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080perf.h)
  uses the V2 inline ring. Its pointer-based predecessor remains disabled.
  Fan, thermal, clock event and power masks are scoped to the owning
  subdevice. Only selected bits from the matching discovery response may
  reach the driver. Unused result storage is cleared before submission.
  Failed discovery calls invalidate earlier masks.
  NVML may visit more than one output when the first is inactive. Each
  GET_ACTIVE index must be below the head count returned by GET_NUM_HEADS
  on that display object. GET_CONNECT_STATE uses only outputs reported by
  GET_SUPPORTED on that same object, with default flags.
  The public [adapter performance](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ns-d3dkmthk-_d3dkmt_adapter_perfdata)
  and [GPU version](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ns-d3dkmthk-_d3dkmt_gpuversion)
  queries take a physical adapter index and return temperature and firmware
  information. The [accounting mode query](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/sdk/nvidia/inc/ctrl/ctrl0000/ctrl0000gpuacct.h)
  requires a probed GPU and a zero PID. Host process enumeration, individual
  session records, ECC injection, counter resets and power or clock setters
  remain disabled. Closing the adapter releases surviving roots while their native
  adapter is still valid.
  NVML builds its table in userspace from multiple requests. For each
  admitted inline query the driver fills the complete buffer. Guest
  copies the full length back after local handle translation and any
  required pointer clearing. A new counter in an existing result layout
  needs no separate transport operation.
* Device and context escapes require a matching adapter, device and optional
  context. Only recognized version 1.2 commands and inline data are accepted.
  The unused header word is cleared.
* A version 1.4 buffer has exactly one allocation. Both packed byte extents
  must agree and be page aligned. The driver requests CreateResource with
  or without AllowNotZeroed. Its private descriptor conveys the backing.
  The separate standard-heap ExistingSysMem flag would change this contract.
  Resource teardown is synchronous and retains CPU pins until completion.
* A GPFIFO queue embeds an allocation handle. Resolve that exact object on
  the context's device and validate the mapped GPU range for every entry.
  The native handle is substituted for the call and the Linux value restored
  before copyout. A submission with the sentinel command address and length
  one refers to this queue. Its 536-byte private area declares a 280-byte
  record. The unused tail is cleared and only the recognized record is
  submitted. The inline slot wraps at 1024. The outer 64-bit progress fence
  is passed unchanged. Replacing or freeing a mapping revokes its queue
  binding even when the new allocation occupies exactly the same GPU VA.
* QueryStatistics, EnumProcesses, ShareObjectWithHost and the two WDDM 3.2
  native-fence requests remain pending.

Shared CPU/GPU memory must use retained real mappings in the Runtime memory
model. Guest VA, host VA, GPA and GPU VA are distinct. Fence values cannot be
made coherent by periodic copies, and host CPU addresses cannot be returned to a
guest as if they were guest mappings. The pinned Linux dxgkrnl device has no fd
mmap entry; some ioctls create and return mappings internally. That boundary
uses the existing memory import and hardware retirement mechanisms for fence
pages. Anonymous RW sysmem registration uses `pin_native_rw` at the original
quiescent mm boundary. Its first registration migrates private bytes once into
retained file-backed canonical SharedPages, retiring relocatable private WHPX
GPA bindings before reentry. Existing pins retain their exact SharedPage identity.
Overlapping registrations reuse those pages and may build real contiguous file
aliases; no ongoing copies or copyback participate in CPU/GPU coherence.
Device registration also accepts the original linear, nontruncatable shared
anonymous mapping before another address space can own it. Fork and ordinary
access continue to see those shared bytes.

Guest promotes eligible anonymous pages into a contiguous supervisor RAM
offer. Private pages split out of an anonymous hardware extent retain the
original subpage gate until stale translation owners retire. The mapping
journal revokes their old translations before reentry. Untouched neighbors
keep their original storage. Guest uses the same private-page retirement
rule for individually allocated user RAM. Supervisor tables and imported
device pages cannot be migrated this way.

An intact registration or a consecutive subrange reuses the original RAM
with a fresh device token. For a changed range, the joined mm may move
previously registered private bytes only after all older pins have retired
and COW has been resolved. It never rebinds a shared provider. The monitor
checks overlapping active intervals and pins the exact offer in its GuestRam
broker before giving KMT the native view. Regular file providers, general
Lock2 mappings and unknown vendor allocation extents remain unsupported.

GPU VA release must start at the reservation base. On the acceptance machine
the SDK rejects interior frees and consumes the whole reservation on a
successful short prefix free. The implementation retires the entire lease.
Automatically mapped VA retains its allocation until the lease retires.
Native allocation destruction implicitly frees such VA, so an independent
stale lease would risk freeing a reused address.
The ABI reference for this implementation is Microsoft's WSL2-Linux-Kernel
`4ee82e228f384c4335f6b2048af72d6956f74c21`, `include/uapi/misc/d3dkmthk.h`
and `drivers/hv/dxgkrnl/{ioctl.c,dxgvmbus.c}`, together with libdxg
`5c28ebb4ead460c23ec5e87decb7d1af7285bb59`, `src/d3dkmt-wsl.cpp`.
The Win32 structures are checked against the installed Windows SDK 10.0.22621.
