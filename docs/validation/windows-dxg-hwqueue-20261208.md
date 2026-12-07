# Windows dxg commands and HW queues — 2026-12-08

Six additional encoded requests now have admitted experimental paths: HW queue
create/destroy, legacy/HW command submission and HW queue signal/wait. The public
inventory is **54 implemented / 13 pending**, with variant restrictions. This is
not guest CUDA acceptance. No CLI release/probe cycle, third deployment, private
registry or TRAMES_HOME override was used. Stable and WinUI files were untouched.

## Static boundary and implementation

The fixed Linux kernel/libdxg sources remain the versions documented in the
[allocation checkpoint](windows-dxg-allocations-20261208.md). Native layouts and
field offsets for all six requests were independently compiled against SDK
10.0.22621, including the 384-byte legacy command's inline context/primary arrays.
Guest handles become retained typed native objects. Private bytes, GPU addresses,
arrays and fence values are captured before submission. No guest CPU address is
forwarded as a host pointer.

Queues retain their original contexts. Their borrowed progress synchronization
objects and real CPU fence mappings retain the queue, including across guest
handle destruction. MappingLease cleanup uses the original mm. HW queue copyout
orders queue, progress handle, CPU VA, GPU VA and private output as pinned dxgkrnl
does; private-output faults resume without recreating the queue.

Queue setup and other short controls run on the guest worker. Submissions reuse
the existing GPU job/blocking executor and actual completion notification,
returning the CPU slot. Captured objects survive parent destruction and FD reuse.
Command GPU VA ownership is checked under only its actual reservation lock;
unrelated ranges/GPUs do not acquire that lock. No new coordinator, service thread,
polling bus or event reactor was introduced.

Ordinary command submission currently requires owned GPU VA, empty vendor
metadata and no presentation token; legacy NullRendering is preserved. Native
identifiers replace every context/allocation/history/queue/fence handle in the
admitted structures. HW signal/wait admits monitored fences and the equivalent
public signal flags, excluding the CPU-event and private/internal variants.

## Original NVIDIA HW queue input and SDK evidence

The unmodified libnvdxgdmal SHA-256 is
`8d9b719509f93f461bcf8c985e68577fd9630be03202f8bfb6d6463d2bb11c3e`.
Static analysis of its queue callback identified a 180-byte type-3 inline input:
the existing NVDA 1.0 header, zero priority, byte 17 equal to 2 and an otherwise
zero input body. This form contains no input CPU pointer or nested KMT handle.
Other priorities/forms remain unsupported; in particular the extended form
includes additional address/object members and cannot be forwarded blindly.
The actual vendor driver produces private output; Runtime does not manufacture
its queue or fence result.

An independent 24-case SDK matrix compared three virtual-context flag sets and
the separate hardware-context API, queue flags 0/1 and empty/two inline payload
forms. HwQueueSupported virtual contexts (0x14 and 0x10) with the admitted inline
input succeeded for both queue flags: four successful cases. Each signaled a
real monitored fence on the GPU to 11, queued its GPU wait, completed a native
CPU event wait and observed the real CPU-mapped value 11. A follow-up native
destruction returned status 0.

The same valid contexts with empty queue data returned STATUS_INSUFFICIENT_RESOURCES
(0xc000009a). That result was an input-contract issue; it did not establish GPU
resource exhaustion. The separate CreateHwContext entry returned STATUS_NOT_IMPLEMENTED
on this machine. Although the SDK calls the parent hHwContext, the tested native
entry accepts the original HwQueueSupported virtual context with the proper
vendor input. Runtime does not create a replacement context or invent a parent.

Microsoft documents the queue's
[parent, progress fence and CPU/GPU mapping fields](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ns-d3dkmthk-_d3dkmt_createhwqueue).
Actual VirtualQuery protection still limits CPU imports; an SDK GPU-writable
address does not grant writable host CPU access.

## Validation

| Check | Observed result |
| --- | --- |
| Native Runtime NVIDIA HW queue test | Passed: original virtual context, real GPU fence signal/wait to 11, native CPU event, live CPU mapping and final alias retirement |
| Independent SDK matrix | Four successful GPU signal/wait cases among 24 cases; layouts and offsets verified |
| Independent SDK native queue destruction | Status 0 |
| Apple dxg VFS regressions | 12 passed |
| Native Windows dxg VFS regressions | 12 passed |
| Inline metadata admission/rejection | 1 passed on Apple and Windows |
| Native Windows CLI/WHPX compilation | Passed |
| Linux amd64-musl host compilation | Passed |
| Runtime execution-boundary guard | Passed |

New VFS cases cover ordered partial copyout and private-output fault recovery,
unpublished queue cancellation, context-tree cleanup, four captured submission
forms, provider-error preservation, one-shot completion, parent destruction and
FD reuse. Those are mock-boundary tests. The separate native test performs actual
GPU queue/fence effects. It does not submit a CUDA kernel or validate every
vendor command format.

No memory implementation changed from the allocation checkpoint; its 364-test
memory suite, three real Windows NativeBuffer cases, WHPX reentry test and 28
descriptor-control cases on each host are reused. No full gVisor/Vulkan/CPU suite
was repeated.

## Remaining work

Thirteen encoded requests remain pending: NT sharing (4), Linux sync_file (3),
native WDDM 3.2 fences (2), process queries (2), host virtualization sharing (1)
and vendor Escape (1). Unknown NVIDIA allocation/submission schemas remain
additional variant work. Static analysis already shows NVIDIA's Commands=1
sentinel submission with inline variable command lists; it must not be treated
as an ordinary owned GPU buffer or forwarded without its own translation.
**Guest cuInit, device query and vector addition have not passed.**
