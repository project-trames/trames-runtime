# Linux linear image import and Android on JIT v2, 2026-12-28

## Scope

Mac-hosted Lima Linux ARM64, Mesa lavapipe (llvmpipe LLVM 20.1.2),
4 execution slots, 4 GiB guest memory limit. The test session used a
fresh writable clone of an initialized Android 13 ARM64 environment,
network off, offscreen Wayland presentation, Vulkan enabled and original
`/system/bin/init second_stage`. A temporary session example observed the
first return from `trames_jit2_enter` and sampled Android via a host-spawned
guest shell. No Android HAL or guest code changes were used.

This exercises Linux hosted execution. It does not establish performance,
native macOS JIT support, a Linux desktop presenter or Android-host support.

## Driver checks

Run the ordinary library tests for trames-graphics, trames-wayland and
trames-vulkan on both hosts. For an additional real-driver check on Linux:

```sh
VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json \
  cargo test --locked -p trames-vulkan hardware_linux_gralloc -- --ignored
```

The driver reported 4096-byte host import alignment. A 65×37 RGBA8
image uses a 272-byte row on this driver versus the ordinary CPU allocator's
320 bytes. The test clears both RGBA8 and BGRA8 using a real Vulkan command
after closing the imported FD and freeing the guest memory handle. It then
destroys the image and checks the last pixel of every row from the retained
display mapping. It also checks rejection of nonzero offsets and repeat
binding. The android_wlegl test exercises retained FD transfer, stale
resize metadata and incompatible pixel formats.

The Linux path uses a sealed memfd-backed host allocation, linear image
tiling and coherent memory. The original FD is resolved through the guest
image table. No host DMA-BUF export is implied. The consuming device checks
the actual pitch, extent, storage size, alignment and memory type before
binding. Other drivers need their own verification.

## Android observations

The same setup on Runtime 7bbb0a28 before the Linux import path repeatedly
logged `VK_KHR_swapchain` missing, `EGL_NOT_INITIALIZED`, and a composer
fault at 0xffe600000000 with both JIT v2 and the precise interpreter.
The following trials use a 64c19e74 snapshot with the Linux image changes.
All runs returned from generated code and used fresh store copies.

- In a 220 s run Binder found SurfaceFlinger and the compositor entered
  boot animation. The observer counted 147 Wayland window revisions at
  its 215 s sample. The initial SurfaceFlinger and composer PIDs survived.
- With Vulkan logging and a 425 s limit, Zygote verified 4,425 mainline
  classes and preloaded 16,430 classes. PID 87 forked PID 716. Both
  `/proc/716/stat` and the framework log confirmed system_server.
  The log contained `SystemServer: Entered the Android system server!`
  and initialization of its four-thread pool. A checksum warning for
  service-connectivity.jar preceded that entry. Its effect is unknown.
  The last frame sample counted 349 window revisions at 415 s.
- The first two runs' screencap PNGs were black. A third run sampled
  retained Linear handles in the Wayland scene, using ImageInfo dimensions
  and pitch while holding the scene lease. A 1024×768 RGBA8 plane at
  revision count 96 contained the teal arc from the boot animation.
  Android reported playing /product/media/bootanimation.zip and identified
  ANGLE's renderer as llvmpipe. Some 4×4 format probes were rejected.
  Around 315–318 s, installd and SurfaceFlinger encountered fatal
  `BackingIo(24)` faults (EMFILE) and Zygote restarted. The Linux process
  had a soft open-file limit of 1,024.
- A fourth run used the same release probe with a fresh store. For this
  process only, the shell raised the Linux soft limit to the existing
  hard limit with `ulimit -Sn "$(ulimit -Hn)"`. No runtime defaults,
  system-wide limits or Android limits changed. One sample counted 1,180
  descriptors, including 1,069 storage objects and seven shared memfds.
  Binder found the activity, package and window services. Zygote (PID 70)
  spawned system_server (421), SystemUI (759) and Launcher3 (1106).
  The probe first observed `sys.boot_completed=1` between the 465 s and
  475 s samples. Event logs recorded creation of QuickstepLauncher and
  an application-not-responding event for com.android.phone. Activity
  Manager reported QuickstepLauncher as the top resumed activity, but
  window focus subsequently belonged to a SystemUI ANR dialog. The
  Wayland plane still showed the Lineage boot animation at that point.
  At 636.38 s init reported Zygote killed by signal 9 and started a
  replacement at 637.64 s. The window and activity services disappeared
  while `sys.boot_completed` still read 1. The boot animation process
  exited with status 0 at 674.85 s. No desktop frame was confirmed.
  The open-file count reached 1,441 in five-second samples. The sampled
  kernel logs did not show a repeat of the EMFILE faults.

These are functional observations with competing VM workloads, not timing
comparisons. A window revision alone does not prove visible content.
The probe cancels the session at its time limit. Android's boot property
and a resumed activity alone do not establish an interactive desktop.
Recheck the host open-file requirement with production storage and
investigate the ANRs before using this as a usability test.

## Interactive follow-up

Each follow-up boot used a fresh clone, the same four slots and 4 GiB
guest limit, and the process-local FD adjustment above (1,048,576).
The probe reused the interpreter embedding's per-boot property helper
after Android display preparation. It appends `ro.hw_timeout_multiplier=5`
only when absent. Android logged a 60,000 ms Watchdog timeout. Guest
clocks, the installed store and the product launch defaults were unchanged.
A changed window revision triggers presentation. The probe samples
retained linear scene planes and uses the reported pitch and format to
decode the output. Input goes through the Wayland server's Focus, Pointer
and Button events, with button 272 pressed and released.

### Control with the timeout property

On e80c389c, Zygote (60) created system_server (302) around 206 s.
The 455 s probe observed boot completion. Boot animation exited normally
at 709.74 s and a sampled 1024×768 RGBA8 plane showed Launcher3. At
725 s a click at (380, 694) opened Calendar. The week grid was visible
and the focused window belonged to
`org.lineageos.etar/com.android.calendar.AllInOneActivity`. At 775 s a
click at (512, 742) returned to the launcher. Both its focused window and
a desktop frame with the clock were observed before cancellation at 797 s.

No Zygote restart or ANR was seen in the captured interval. Watchdog
reported WAITED_HALF and several process starts failed with
`ZygoteStartFailedEx: fork() failed` around the Calendar interaction.
Guest MemAvailable samples fell to 58,080 KiB. This is a correlation.
The failing fork's errno and the cause of the earlier SIGKILL remain open.

### Multi-process JIT

The control had six resident Fastmem arenas. Two short user-space CPU
samples attributed 55.33% and 48.39% to interpreter stepping. A first
experiment admitted arenas lazily, reclaimed idle aliases under pressure
and allowed wider hosts a larger aggregate VA budget. All 597 observed
address-space IDs acquired an arena on sampled binds. Nevertheless
SystemUI reported an ImageWallpaper service ANR, NetworkPolicy timed out
and the last boot sample before cancellation at 647 s still showed the
animation. Profiles showed repeated instruction comparisons and page
identity lookups. An arena on entry alone does not show that every
instruction ran natively.

A second experiment also kept worker-local page validation records for
each live VM. It rechecked generation and instruction epochs on reentry
and continued to compare bytes for unobserved pages. The JIT and memory
library suites passed on Linux ARM64, including a 12-mm rotation with a
512 GiB soft AS limit. Zygote created system_server around 30 s and
boot animation exited at 221 s. At 245 s Android reported boot completion,
but the pixels read "Phone is starting..." and Settings' FallbackHome
held focus. Event logs recorded a SystemUI KeyguardService ANR. Launcher3
later resumed with null window focus. A Linux VM memory guard requested
cancellation at 738,876 KiB available. The probe stopped at 358 s without
confirming a desktop.

| Probe | Peak sampled host maps | Host VmHWM (KiB) | Peak sampled open FDs |
| --- | ---: | ---: | ---: |
| Control | 13,136 | 4,207,608 | 1,548 |
| Experimental arena admission | 63,246 | 4,589,956 | 1,224 |
| Plus per-VM validation records | 137,372 | 7,641,636 | 1,397 |

Samples cover the entire Linux probe at roughly five-second intervals.
The final experiment had about 1,626,100 KiB of proportional resident
memory in anonymous RX mappings in one sample. The guest's 4 GiB limit
does not bound host translations and metadata. These runs differed in
duration, concurrent build load and progress through boot. They provide
no throughput estimate. Neither experimental change was adopted.
Before increasing the number of resident arenas, bound aggregate code
and mapping pressure across processes and repeat the input round trip.

The [cold-launch follow-up](android-jit-cold-boot-20261228.md) covers
the subsequent cache limits, idle window reuse, file refaults on fork,
and frame and input measurements.
