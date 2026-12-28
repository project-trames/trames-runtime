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

These are functional observations with competing VM workloads, not timing
comparisons. A window revision alone does not prove visible content.
The probe cancels the session at its time limit. Completion of Android
boot, launcher interaction and non-black Android screencap output remain
separate acceptance checks.
