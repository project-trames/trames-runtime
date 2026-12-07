# Experimental native Windows dxg discovery

CUDA remains the responsibility of the unmodified NVIDIA Linux user-mode driver.
The Runtime implements the Linux `/dev/dxg` ABI and owns its translation to native
Windows D3DKMT. It does not implement CUDA APIs or replace the NVIDIA private
protocol. The corresponding Windows vendor driver remains responsible for vendor
commands. Discovery alone does not establish guest CUDA support.

The Windows product can explicitly enable the discovery backend with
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
| `0xc0184709` QueryAdapterInfo | Pointer-free public SDK discovery and registry queries |

Native query kinds 1, 3, 4, 6, 8, 12, 13, 15, 18, 30, 31, 48, 49, 52–57,
and 65–66 are admitted with their exact fixed SDK sizes (QUERYREGISTRY has a
bounded inline variable output). Vendor-private query kind 0 is not admitted.
The existing unmodified DXCore thunk performs its wchar_t conversions; the
kernel-facing structures contain 16-bit Windows characters.

The full encoded ioctl, including direction and structure size, must match.
Unsupported ioctls return ENOTTY. Native query kinds not explicitly admitted
return EPERM (the dxgkrnl mapping for STATUS_NOT_SUPPORTED). Nonnegative native
NTSTATUS values are preserved on implemented queries; negative status is
translated with the WSL dxgkrnl errno mapping.

One guest TGID shares one handle namespace across its dxg opens. A forked child
cannot use an inherited description for GPU operations and gets ENOTTY, matching
dxgkrnl's original-process check. Every guest handle retains a native adapter;
lookup captures that actual object before releasing the short handle-index lock.
Closing or reusing the guest FD cannot redirect an accepted ioctl.

The original guest worker invokes the native API directly. There is no new
coordinator or service thread, and no process-wide lock is held over a driver
call. The small device/process index only associates opens with a process; each
process has its own handle index. Existing workers and retained shared objects
avoid the message and coordinator handoff costs of the retired design.

All guest inputs use ordinary CpuMemory access and are captured before native
side effects. IoctlControl retains the original provider result and CopiedOutput
while resolving an actual output page fault. It does not reopen an adapter on
resume. Unpublished handles are removed if output fails or the call is cancelled;
successful output commits those handles to the originating process.

## Remaining CUDA integration

No allocation, submission, fence mapping, or vendor Escape forwarding is
implemented yet. In particular, do not pass an arbitrary private payload to a
native driver after replacing only its outer pointer: the payload may contain
nested pointers, handles, or GPU-PV-specific state. Establish the real calls from
unmodified Linux vendor libraries first, retain original vendor processing, and
translate the ABI dependencies that are actually required. A generic KMT probe
or native nvcuda.dll result is not acceptance of guest CUDA.

Shared CPU/GPU memory must use retained real mappings in the Runtime memory
model. Guest VA, host VA, GPA and GPU VA are distinct. Fence values cannot be
made coherent by periodic copies, and host CPU addresses cannot be returned to a
guest as if they were guest mappings. The pinned Linux dxgkrnl device has no fd
mmap entry; some ioctls create and return mappings internally. That boundary
needs real integration with the existing memory import and hardware retirement
mechanisms before memory/submission support can be claimed. Native WDDM GPU VA
belongs to the Windows process; separate guest handle tables alone do not prove
GPU address-space isolation between guest processes in that host process.

The ABI reference for this implementation is Microsoft's WSL2-Linux-Kernel
`4ee82e228f384c4335f6b2048af72d6956f74c21`, `include/uapi/misc/d3dkmthk.h`
and `drivers/hv/dxgkrnl/{ioctl.c,dxgvmbus.c}`, together with libdxg
`5c28ebb4ead460c23ec5e87decb7d1af7285bb59`, `src/d3dkmt-wsl.cpp`.
The Win32 structures are checked against the installed Windows SDK 10.0.22621.
