# Android host hardware buffers, 2026-12-28

The moto X40 (Adreno 740, ARM64, 4 KiB pages) passed both tests below
four times with the final release binaries. We ran standalone tests via
ADB without installing an APK. Build with NDK 28.2.13676358 targeting API 30.

```sh
cargo test --locked --release --target aarch64-linux-android -p trames-vulkan -p trames-wayland --lib --no-run
```

Run the respective test binaries on the device with these filters.

- `hardware_android_gralloc_clear_survives_fd_and_memory_release` imported
  guest gralloc images into Vulkan through operation 272. The test closed
  the guest FD and released the memory handle before clearing the image.
  It acquired and released foreign queue ownership, waited for completion
  and checked every visible pixel in RGBA8 and BGRA8 at 65×37 and 1024×768.
  It also checked CPU writeback and refresh across locks, invalid lock
  sequences, nonzero binding offsets and duplicate bindings. BGRA8 support
  depends on the Android driver.
- `native_plane_bounds_survive_stale_waydroid_resize_metadata` checked that
  the Wayland lease retained the native plane after the FD and image were
  dropped, used native bounds with stale dimensions and rejected a format
  mismatch.

Android session, VFS and native JIT v2 cross-checks passed. Strict Android
Clippy passed for libraries. The test build allowed the existing
`missing_const_for_thread_local` lint on the command line.

Graphics, Vulkan and Wayland suites passed on macOS (198 passed, 39 ignored)
and ARM64 Linux (200 passed, 25 ignored). The separate Linux gralloc test
also passed with lavapipe.

This covers buffer sharing. The [previous phone boot](android-jit-cold-boot-20261228.md#physical-android-host)
stopped at ANGLE swapchain support. Guest swapchain creation, presentation
to an Android Activity, a full boot and 16 KiB devices remain unverified.
