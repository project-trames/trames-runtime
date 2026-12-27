# Windows CUDA acceptance, 2026-12-27

## Setup

The test machine ran Windows x64, NVIDIA driver 610.88 and an RTX 4070
SUPER. The guest was amd64 Linux with glibc. The same stopped environment
ran under both Hosted and WHPX Guest with four guest vCPUs and 4096 MiB
of Guest RAM. Each foreground probe started a fresh process. Resident
checks started a service and ran commands through `env exec`. The monitor used the
existing GPU channel in headless mode.

Both runs loaded the original Linux DXCore and CUDA loaders and the active
Windows DriverStore's matching Linux libraries. The driver API returned
13030. No CUDA API shim, call recorder or CPU fallback was used in the
acceptance runs. These files and the model weights are absent from the
source tree. Windows preparation and the C probe are in the Windows
product's `tests/gpu/README.md` and `tests/gpu/cuda-vector.c`. The expanded
checks use `tests/gpu/cuda-runtime.cu` and `tests/gpu/cuda-pytorch.py`.
The same CUDA Runtime binary ran in a local CUDA 12.9.1 container and both
Trames kernels. PyTorch used a separate offline installation with CUDA 12.8.

## Results

| Check | Hosted | WHPX Guest |
| --- | --- | --- |
| No opt-in, even with inherited `TRAMES_SESSION_DXG=1` | No device | No device |
| `TRAMES_DXG_EXPERIMENTAL=1` | Character device | Character device |
| `env start NAME --cuda` followed by `env exec` | Device and driver paths | Same |
| Restart without either opt-in | No device or added paths | Same |
| NVML model, driver and total memory | RTX 4070 SUPER, 610.88, 12282 MiB | Same |
| `nvidia-smi -L` and read-only telemetry | Listed, 32 fields returned | Same |
| `nvidia-smi -q -x` device fields compared with Docker | 123 available, 94 N/A | Same |
| Supported memory clocks and graphics clocks | 5 groups, 790 entries | Same |
| `nvidia-smi -q -d UTILIZATION,CLOCK` history | 8 sample groups | Same |
| CUDA Runtime 12.9 and VMM probe | 11 of 11 | 11 of 11 |
| PyTorch 2.7.0+cu128 with cuDNN 9.7.1 | 11 CPU reference checks | Same |
| PTX JIT, copies, launches, fences and teardown | PASS | PASS |
| Local TEI HTTP response | 200, gpu+optimized | 200, gpu+optimized |
| Normalized values equal to the Docker reference | 5120 of 5120 | 5120 of 5120 |

The vector probe retains a primary context, allocates three GPU buffers and
loads PTX through the driver. Three rounds each check every one of 65,539
32-bit results, including a partial last block. The final round uses 1,025
dependent launches. There are 1,027 launches in total. This crosses the
1,024-entry submission slot wrap. Success requires synchronization, download,
module unload, buffer release and primary context release.

The CUDA 12.9 probe ran streams, pinned transfers, stream-ordered pools,
graph capture and replay, mapped host allocations, registration, managed
memory, callbacks, reset, three concurrent callers and virtual memory
management. The last check mapped a 2 MiB allocation at two GPU addresses,
released the handle and first mapping, then verified every word through the
remaining address. The same host-registration probe previously failed on
pre-written Guest pages and on larger Hosted mappings. It now checks five
successive windows starting from 8 MiB plus 13 bytes at an unaligned offset,
including a smaller window and one extending beyond both former ends.
Every byte in the windows and surrounding guards was checked after unregister.

PyTorch used a pinned asynchronous upload, stream dependency and synthetic
inputs. Both kernels passed FP32 matrix multiplication, both input gradients,
FP16 and BF16 multiplication, three CUDA graph replays after input changes,
convolution, a real FFT and scaled dot-product attention. The test requires
CUDA tensors before transfer to the CPU for comparison. The corresponding
Docker run passed the same checks.

The inference check used the original TEI 1.9.4 entrypoint, router and
dependent libraries, with local Qwen/Qwen3-Embedding-0.6B revision
`97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3`, FP16 and last-token pooling.
The Candle log reported FlashQwen3 on CUDA. An offline loopback server
processed a batch of five synthetic English and Chinese strings including
a duplicate, then shut down. All five vectors had 1024 finite components
and unit norm within 1e-5. The largest absolute component difference against
the same batch served by Docker on this machine was zero. The duplicate
vectors matched. No production listener or traffic was moved.

Each resident service then handled ten batches of five inputs and two
batches of 32, for 114 normalized vectors per kernel. A separate offline
Docker container used the same image, a read-only mount of the model
volume and the same synthetic inputs. Its ten small batches and all
small batches on Trames matched the five-input reference exactly. Across
26 Docker batches of 32, the largest same-position component difference
was 0.000555796 and the minimum cosine similarity was 0.99999665845.
Comparing each kernel against those Docker batches produced the same
bounds. Every large-batch vector occurred exactly in at least one Docker
batch for the same input, allowing repeated inputs at different positions.
Large batches are not bitwise reproducible at a fixed position.

The XML comparison grouped repeated leaves by their path below the GPU,
excluding the process and accounting lists. All 217 paths matched Docker
in availability, including features the board reports as unavailable.
Temperature, consumption and load can change between samples. The full
ordered clock table, including every repeated frequency, matched exactly.
The accounting mode is visible. The separate `accounted_processes` request
remains blocked.

## Scope

These results apply to this driver, hardware, workload and set of private
packet formats. They do not establish general CUDA, NVML, multi-GPU or
cross-process isolation support. The Windows preparation script's
`--telemetry` option checks the exact NVML fields used here. They include
identification, memory, sensor readings, power, clocks and PCIe status.
The default dashboard reported the GPU readings without an error. Its
process table cannot report Windows host processes. Unsupported hardware
features such as ECC on this card can still appear as unavailable.
Do not expose the device to untrusted workloads. A Windows process owns one
GPU address space. See [the DXG design](../architecture/dxg.md) for object
ownership, memory lifetimes and the implemented command subset.
