# Windows dxg sync_file interop — 2026-12-08

Three additional encoded requests have experimental admitted paths:
CreateSyncFile, WaitSyncFile and OpenSyncObjectFromSyncFile. The public inventory
is **61 implemented / 6 pending**, with variant restrictions. No backend release,
installation or guest CUDA re-probe was used. Stable and WinUI files were untouched.

## Original Linux contract and implementation

The source of record is Microsoft's [dxgsyncfile.c at the pinned kernel
revision](https://github.com/microsoft/WSL2-Linux-Kernel/blob/4ee82e228f384c4335f6b2048af72d6956f74c21/drivers/hv/dxgkrnl/dxgsyncfile.c).
Each dxg-created point has its own dma_fence context and retains the actual shared
sync object and full u64 target. Its metadata identifies dxgkrnl/no_timeline.
Import and GPU wait require a dxg-origin point; they do not accept an arbitrary
software timeline or a dma_fence array as a native GPU dependency.

Runtime reserves the CLOEXEC descriptor before copying CreateSyncFile's input
or performing native effects. Actual KMT asynchronous CPU wait creates its
completion event. Native points attach that event to the existing HostEvents
hub when a consumer subscribes. Event completion notifies existing point and
file readiness; there is no polling timer, coordinator or new service thread.
Poll, epoll, sync_file merge and INFO retain their existing OFD semantics.
Native metadata and observed completion timestamps are reported from the actual
completion, not from a fabricated software signal.

The admitted creation variant requires an NT-shared monitored fence. Nonshared
creation remains unsupported. Mixed software/native merges work as ordinary
sync_files, but dxg import/wait rejects foreign or multi-point fence payloads.
Completed native points remain importable until the original point is replaced
by ordinary sync_file merge semantics.

Import opens a real native wait-only sync handle, retains the original CPU page
domain and emits the captured complete 40-byte Linux output with the original
u64 target and actual GPU VA. Fault recovery does not repeat the open or redirect
its FD to a reused descriptor. GPU wait imports the same capability and submits
the real native queue dependency on the existing file blocking executor. It does
not wait on the CPU for the target value. The job retains its typed objects until
native submission has accepted the dependency; the temporary local handle is
then retired, as pinned Linux does.

## Native storage-width investigation and fix

A first native test assumed every ordinary monitored fence stored 64 bits. It
observed 37 after signaling 281474976710693. A separate SDK program reproduced
that behavior without Runtime: this adapter reports Support64BitAtomics=0.
Ordinary shared fences truncated both initial and signaled values to 32 bits;
NoGPUAccess shared fences preserved the complete 64-bit values. Four creation/
initial-value cases, their actual CPU mappings and asynchronous native waits all
completed successfully. This was native behavior, not a Runtime integer cast.

The SDK's 16 NT open cases also identified a translation defect: native KMT
requires an import's NoGPUAccess bit to match its source. Eight matching cases
succeeded and eight mismatches returned STATUS_INVALID_PARAMETER. Linux's
sync_file import has no explicit field for this storage mode. Runtime now retains
it from the actual source instead of requesting a GPU-mappable alias of a
packet-only object. Other requested access/ordering flags remain native inputs.

Microsoft documents the [NoGPUAccess 64-bit storage and packet-only
contract](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dukmdt/ns-d3dukmdt-_d3dddi_synchronizationobject_flags).
Runtime exposes the actual mapping; it does not synthesize high bits for an
ordinary 32-bit native fence.

## Validation

| Check | Observed result |
| --- | --- |
| Native Runtime/VFS sync_file test | Passed in ordinary mapped and NoGPUAccess modes: actual CPU event wakes the original subscriber, real NT import/CPU view, real GPU wait accepted before source completion, native signal to 37 / 281474976710693, source-device destruction with imported CPU view retained |
| Independent SDK width/control matrix | Four creation/initial-value cases and 16 NT open modes; native widths/caps/flags established as above |
| Apple / native Windows dxg VFS cases | 15 passed on each host; the separate native GPU test is explicitly invoked with --ignored |
| Apple / native Windows sync_file cases | 5 passed on each host |
| Apple / native Windows FD table cases | 23 passed on each host |
| Apple host compilation | Passed |
| Linux amd64-musl host compilation | Passed |
| Native Windows CLI/WHPX compilation | Passed |
| Runtime execution-boundary guard | Passed |

Regressions cover EMFILE before input/effects, invisible reserved descriptors,
copyout cancellation and full captured-root resume, dup/close/reuse, captured
GPU waits after parent destruction, software-fence rejection, native event
wakeup without a resource poll in between, mixed native/software merging,
metadata and timestamps. The native test separately performs actual KMT effects
in both width modes. No guest CUDA kernel was submitted.

The existing NT resource/pin, NativeBuffer and WHPX acceptance is reused because
those implementations are unchanged. No full gVisor/Vulkan/CPU suite was repeated.
Six public routes remain: WDDM 3.2 native fences (2), process queries (2), host
virtualization sharing (1) and vendor Escape (1), plus unknown NVIDIA allocation/
command variants. **Guest cuInit, device query and vector addition have not passed.**
