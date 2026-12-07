# Windows dxg allocation and GPU VA batch — 2026-12-08

This checkpoint implements another 17 public requests as admitted experimental
variants, bringing the fixed 67-request inventory to 48 implemented / 19 pending.
It is **not guest CUDA acceptance**. No new per-ioctl CUDA probe, CLI release or
installation was used to discover public interfaces. Stable and the concurrent
WinUI frontend were not changed, and no third deployment or registry was created.

## Implemented contracts

- Allocation/resource ownership, nonshared standard existing-heap creation,
  zero-flag destruction, residency, priority, offer/reclaim, cache invalidation,
  allocation properties, existing-sysmem Lock2 and native Unlock2.
- NativeBuffer pins the original anonymous RW pages and resident charges. First
  registration can migrate private storage once to retained canonical file
  pages. It preserves existing SharedPage identities, retires private WHPX GPA
  bindings before reentry, and creates real contiguous aliases when needed.
  Later CPU/native writes use those physical bytes; no copyback or polling exists.
- GPU VA reservation, map, update and complete-reservation free retain actual
  typed native objects. Automatically mapped VA retains its allocation until
  its VA lease retires, preventing stale bookkeeping after native implicit frees.
- Pure GPU VA transactions use the existing blocking executor and actual native
  completion source. Only referenced reservations are locked, in stable order.
  Short controls remain on the original worker. No new coordinator, service
  thread or event reactor was introduced.
- Original-mm pinning is deferred through the existing checkpoint/page-fault
  path. Captured inputs and completed effects survive copyout faults. Unpublished
  resource graphs roll back on cancellation; FD reuse cannot redirect accepted
  work. Native allocation pins retire per allocation, outside handle-index locks.

Static translation follows WSL kernel
`4ee82e228f384c4335f6b2048af72d6956f74c21` and libdxg
`5c28ebb4ead460c23ec5e87decb7d1af7285bb59`, with native layouts checked against
SDK 10.0.22621. Linux standard allocation type 2 is CROSSADAPTER; native type 2
is INTERNALBACKINGSTORE. Numeric equality is not forwarded. Unknown private
allocation payloads/extents, arbitrary file/shared-provider pins, general Lock2
imports, nonzero destroy flags and NT sharing remain unsupported.

Pinned dxgkrnl copies a newly created resource before allocation handles, then
the captured global_share member. It does not copy native allocation GPU VA or
CreateAllocation flags. Regression coverage preserves those untouched members.
Shared-resource creation is rejected until typed NT-handle translation exists;
a guest resource ID is never invented as a native sharing token.

## Native SDK diagnosis

An independent SDK program tested 72 existing-heap combinations: three actual
memory sources (VirtualAlloc, pagefile section, real file mapping), three flag
sets, ExistingSysMem on/off, NonSecure on/off, and private-data length 0/24.
All 18 accepted cases retained ExistingSysMem and used private length 0; all
native releases succeeded. The other 54 returned STATUS_INVALID_PARAMETER.
This found and corrected our erroneous removal of ExistingSysMem, rather than
attributing that failure to the GPU. Kernel-internal VMBus private size 24 must
not be copied onto the native public entry point.

A separate SDK reservation/free matrix produced:

| Free request within a fresh 192 KiB reservation | Native status | Later cleanup |
| --- | --- | --- |
| Whole reservation | 0 | Not needed |
| Middle 64 KiB | 0xc000000d | Whole reservation releases successfully |
| First 64 KiB | 0 | Suffix free returns 0xc000000d |
| Last 64 KiB | 0xc000000d | Whole reservation releases successfully |

These observations do not establish a vendor bug or prove split-reservation
semantics. The implementation admits only complete-reservation frees, rejecting
partial requests before native effects. It never fabricates surviving intervals
after the successful short-prefix case.

The native contracts include asynchronous paging fences and immediate address
reuse after free. GPU DoNotWait is a dependency flag, not a guarantee that the
host CPU call cannot block. See Microsoft's
[UpdateGpuVirtualAddress contract](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/nf-d3dkmthk-d3dkmtupdategpuvirtualaddress),
[update fence semantics](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ns-d3dkmthk-_d3dkmt_updategpuvirtualaddress),
[free contract](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/nf-d3dkmthk-d3dkmtfreegpuvirtualaddress)
and [automatic mapping lifetime](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/nf-d3dkmthk-d3dkmtmapgpuvirtualaddress).

## Validation

| Check | Observed result |
| --- | --- |
| Native NVIDIA KMT allocation/residency/GPU VA batch | Passed: real file-backed sysmem create, make resident and paging-fence wait, residency query, get/set priority, reserve/map/free, automatic-VA allocation retention and final pin retirement |
| Native driver-dependent offer/reclaim/cache invalidation/eviction | All four returned status 0; actual outputs preserved |
| Independent SDK allocation matrix | 72 cases; 18 accepted; 18 successful native releases |
| Independent SDK GPU VA free matrix | Four cases recorded above |
| Real WHPX private-page migration and hardware reentry | Passed: subsequent guest instructions read/write canonical native alias; old storage remains retired |
| Apple memory suite | 364 passed, 3 existing ignored |
| Native Windows NativeBuffer regressions | 3 passed, including split-file aliases on the actual 4 KiB host |
| Apple dxg VFS regressions | 10 passed |
| Native Windows dxg VFS regressions | 10 passed |
| Apple and native Windows descriptor-control regressions | 28 passed on each host |
| Native Windows CLI and WHPX compilation | Passed |
| Linux amd64-musl host compilation | Passed using Clang's cross target |
| Runtime execution-boundary guard | Passed |

The split-file alias test returns early on 16 KiB Apple hosts; its real alias
branch ran on Windows. No GNU-target success is inferred from musl: the local
GNU C shim check cannot run without x86_64-linux-gnu-gcc. The final Linux check
uses the existing musl target and its actual target-selected C resolver shim.

GPU VA update/property/Unlock2 admitted paths have static translation and type
checks; this native batch does not claim successful driver execution of every
operation/variant. The native allocation test does not submit a shader, and the
WHPX and allocation acceptance cases are separate boundary tests, not a guest
CUDA workload. Original NVIDIA Linux libraries remain unmodified. **cuInit,
device query and guest vector addition have not passed.** No full gVisor,
Vulkan CTS or unrelated CPU/network suite was repeated.

## Remaining dependencies

The inventory's 19 pending requests cover command/HW-queue submission (6), typed
NT sharing (4), process queries (2), host virtualization sharing (1), Linux
sync_file interop (3), WDDM 3.2 native fences (2) and vendor Escape (1). These and
the real vendor-private allocation/command schemas must be handled before
consolidated installed-dev CUDA acceptance. Native WDDM GPU VA remains scoped to
the Windows host process; guest handle namespaces alone do not establish GPU VA
isolation between guest processes in that process.
