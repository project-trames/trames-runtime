# Windows CUDA acceptance, 2026-12-27

## Setup

The test machine ran Windows x64, NVIDIA driver 610.88 and an RTX 4070
SUPER. The guest was amd64 Linux with glibc. The same stopped environment
was run once with Hosted and once with a WHPX Guest using four vCPUs and
4096 MiB RAM. Each command started a fresh process. The monitor used the
existing GPU channel in headless mode.

Both runs loaded the original Linux DXCore and CUDA loaders and the active
Windows DriverStore's matching Linux libraries. The driver API returned
13030. No CUDA API shim, call recorder or CPU fallback was used in the
acceptance runs. These files and the model weights are absent from the
source tree. Windows preparation and the C probe are in the Windows
product's `tests/gpu/README.md` and `tests/gpu/cuda-vector.c`.

## Results

| Check | Hosted | WHPX Guest |
| --- | --- | --- |
| No opt-in, even with inherited `TRAMES_SESSION_DXG=1` | No device | No device |
| `TRAMES_DXG_EXPERIMENTAL=1` | Character device | Character device |
| NVML model, driver and total memory | RTX 4070 SUPER, 610.88, 12282 MiB | Same |
| PTX JIT, copies, launches, fences and teardown | PASS | PASS |
| Local TEI HTTP response | 200, gpu+optimized | 200, gpu+optimized |
| Normalized values equal to the Docker reference | 5120 of 5120 | 5120 of 5120 |

The vector probe retains a primary context, allocates three GPU buffers and
loads PTX through the driver. Three rounds each check every one of 65,539
32-bit results, including a partial last block. The final round uses 1,025
dependent launches. There are 1,027 launches in total. This crosses the
1,024-entry submission slot wrap. Success requires synchronization, download,
module unload, buffer release and primary context release.

The inference check used the original TEI 1.9.4 entrypoint, router and
dependent libraries, with local Qwen/Qwen3-Embedding-0.6B revision
`97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3`, FP16 and last-token pooling.
The Candle log reported FlashQwen3 on CUDA. An offline loopback server
processed a batch of five synthetic English and Chinese strings including
a duplicate, then shut down. All five vectors had 1024 finite components
and unit norm within 1e-5. The largest absolute component difference against
the same batch served by Docker on this machine was zero. The duplicate
vectors matched. No production listener or traffic was moved.

## Scope

These results apply to this driver, hardware, workload and set of private
packet formats. They do not establish general CUDA, NVML, multi-GPU or
cross-process isolation support. The supported NVML query is
`nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader`.
The default dashboard can show unavailable sensor and utilization fields.
Do not expose the device to untrusted workloads. A Windows process owns one
GPU address space. See [the DXG design](../architecture/dxg.md) for object
ownership, memory lifetimes and the implemented command subset.
