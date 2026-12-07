# Windows dxg NT sharing — 2026-12-08

Four additional encoded requests have experimental admitted paths: ShareObjects,
OpenSyncObjectFromNtHandle2, QueryResourceInfoFromNtHandle and
OpenResourceFromNtHandle. The inventory is **58 implemented / 9 pending**.
This counts routes, not every variant, and does not establish guest CUDA support.
No release/install/probe cycle, third deployment or registry was used. Stable
and WinUI files were untouched.

## Capability and memory ownership

The pinned Linux kernel/libdxg revisions and SDK remain those recorded in the
[allocation checkpoint](windows-dxg-allocations-20261208.md). ShareObjects uses
the actual five-argument native entry, initialized native OBJECT_ATTRIBUTES and
documented resource/synchronization access classes. Like pinned Linux dxgkrnl,
the ioctl accepts one object and ignores the guest attributes/access fields.
Native NT handle values are never returned to Linux.

A Linux CLOEXEC anonymous descriptor retains the actual NT capability. Its FD
slot is reserved before the native effect and published after successful output.
Output faults resume the accepted operation; cancellation releases its reserved
slot and native object. Captured capabilities survive close, dup and numeric FD
reuse through the existing OFD model. No extra thread or polling path was added.

Imported monitored fences retain the original real CPU mapping, even if KMT
returns a different CPU VA alias. This preserves one canonical physical page
domain and the original mapping lifetime. The actual imported native sync handle
is still used for GPU/CPU synchronization. There are no snapshots or copybacks.

Resource sharing currently admits immutable one-allocation standard existing
heaps with NT security sharing. The resource owns its complete native allocation
set and original sysmem pins. Imports retain the original NT capability/source;
GPU VA leases retain the imported allocation. Consequently closing the source,
unmapping/replacing its guest VA or dropping the import cannot retire pages still
visible to the GPU. Nonshared allocation ownership remains per allocation.
Keyed mutex, shared append, arbitrary private resource formats and imported
Lock2 CPU views remain unsupported.

Resource-info returns actual native sizes without dereferencing the runtime-data
pointer, as Linux does. Open-resource writes actual runtime/resource/allocation
bytes, then complete zero-initialized 80-byte Linux allocation records, then the
resource handle and actual total size. GPU VA/reserved fields in these records
are zero. Captured inputs and partially completed output are not replayed after
a fault. Shared allocations cannot be individually destroyed; the whole group
is retired by its final owner.

## Native evidence

An independent SDK matrix performed ten share cases: a real monitored sync and
standard shared heap, each with five access masks. Sharing returned status 0 in
all cases. Access 0 produced ACCESS_DENIED on subsequent open/query; GenericRead,
GenericAll and the documented object access classes permitted real imports.
Imported fences completed actual CPU signal/event waits and exposed values
11–14 in their native CPU view. Native resource query/open/retirement succeeded.

The NVIDIA standard-heap resource returned 586 allocation-private bytes, with
NVDA / 0x10004 / 586 / NVKM header and DWORD width/height at 0x30/0x34. The
admitted import verifies that form and the retained source extent. Width and
height are adjacent DWORDs; interpreting them as one u64 was an implementation
error found and fixed during native validation. General vendor formats are not
inferred from this one descriptor. Captured vendor binaries/SDK headers are not
included in the repository.

Microsoft documents the actual [ShareObjects signature and object access
classes](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/nf-d3dkmthk-d3dkmtshareobjects)
and [native resource import buffers](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ns-d3dkmthk-_d3dkmt_openresourcefromnthandle).

## Validation

| Check | Observed result |
| --- | --- |
| Native Runtime NT sharing test | Passed: two devices, real shared monitored fence/event/value 9, canonical CPU alias identity, shared standard heap query/import, make-resident/paging wait, imported GPU VA and final pin retirement |
| Independent SDK access matrix | Ten share calls succeeded; four useful access masks per class opened successfully; access 0 correctly denied |
| Native nonshared allocation/residency/GPU VA regression | Passed |
| Native HW queue/fence regression | Passed |
| Apple / native Windows dxg VFS cases | 14 passed on each host |
| Apple / native Windows descriptor ioctl cases | 28 passed on each host |
| Apple / native Windows FD table cases | 23 passed on each host |
| Apple host compilation | Passed |
| Linux amd64-musl host compilation | Passed |
| Native Windows CLI/WHPX compilation | Passed |
| Runtime execution-boundary guard | Passed |

The VFS cases test EMFILE before native effects, invisible reserved FD slots,
copyout cancellation/resume, dup/close/reuse, complete captured sync output,
original-page aliasing, private-output order, source destruction and guest
unmap/remap while an import retains the original pin. Native tests separately
perform actual KMT effects. A Mac test attempt exhausted disk space; after
removing reproducible incremental artifacts, the affected tests were rerun.

The memory implementation is unchanged; its prior memory/WHPX acceptance is
reused. No full gVisor/Vulkan/CPU suite was repeated. Nine encoded routes remain:
Linux sync_file (3), WDDM 3.2 native fences (2), process queries (2), virtualization
sharing (1) and vendor Escape (1). Unknown NVIDIA command/allocation variants are
additional work. **Guest cuInit, device query and vector addition have not passed.**
