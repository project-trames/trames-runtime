# Android 13 on an Android phone with JIT v2, 2026-12-28

## Setup

See the [standalone Activity](../../tests/android-jit/README.md). Tests used a
moto X40 with Android SDK 36, Adreno 740, 4 KiB pages and a fresh private
copy of an initialized Android 13 ARM64 store for each cold start. The test
runs the original init second stage, starts four CPU slots, disables guest
networking and uses an Android slow-hardware timeout multiplier of five when
the image does not already specify one. Guest clocks run at normal speed.
The main Trames Android application and its data were left untouched.

## Findings

- [Hardware buffer import](android-host-hardware-buffers-20261228.md) let
  ANGLE initialize on the real device. Two boots faulted in the Android
  Vulkan driver during vkCmdBeginRenderPass. The trace included multisampled
  attachments and imageless framebuffers. With the optional imageless
  capability withheld on Android, ANGLE rendered the boot animation.
  This is a conservative Android profile pending broader driver coverage.
  It does not establish the root cause in the driver or bridge.
- An experimental 8 GiB window got through early init more quickly but
  could not start the complete framework reliably. Two system servers
  failed to create threads with the 4 GiB accounting budget. A separate
  host-managed run reached 8,007,732 KiB virtual size at 121 threads and
  failed to map a thread stack. The 16 GiB run later exceeded 9,000,000
  KiB at 140 threads. The smaller guest address range was discarded.
- The 16 GiB profile keeps the same guest placement and generated address
  checks. On this Android host the app cannot read max_map_count.
  Instead of staying at the base budget of six aligned reservations,
  the test observed twelve. The cache expansion is limited by the observed
  user VA extent, physical RAM and the soft address-space limit. On a
  failed reservation due to memory pressure, only an idle arena may be
  recycled. These are sparse VA reservations, separate from guest RAM.
- The initial 16 GiB test with the Android system allocator reached
  sys.boot_completed=1 between 445 and 450 seconds, then stopped the
  animation and reported QuickstepLauncher focus by 566 seconds. SystemUI
  logged a KeyguardService ANR. Scudo reported exhausted size classes and
  then aborted the host process on a map failure after 571 seconds. The
  final test links the hosted allocator through trames-host.

## Phone result with the hosted allocator

The standalone APK SHA-256 was
`d48c576ed5c7b8765ac212c3270261d68baf7f4dc44617eae6512064a595108f`.
Times below are approximate, measured from guest execution using the
last five-second progress sample before each phone screenshot.

- Launcher icons appeared at 486 seconds. The 491-second screenshot
  showed the wallpaper, clock, dock and navigation buttons. Host process
  RSS was 5,505,712 KiB. Guest properties showed sys.boot_completed=1
  and init.svc.bootanim=stopped. WindowManager reported focus on
  QuickstepLauncher.
- A tap at guest (379, 693) at 499 seconds launched Etar. The calendar
  splash appeared, and ActivityTaskManager resumed AllInOneActivity.
  A Home tap at 631 seconds encountered a navigation bar input timeout.
  During activity relaunch, Etar threw a NullPointerException calling
  File.listFiles in cleanupCachedEventFiles (AllInOneActivity.java:735).
  Launcher resumed after the crash. A later screenshot showed the clock
  and dock again without wallpaper or navigation buttons. This does not
  verify a clean Home transition or a usable calendar.
- Guest traced_probes aborted at about 60 seconds. SystemUI reported
  ANRs in KeyguardService and navigation input, then restarted. Host
  process peak RSS reached at least 6,898,156 KiB. Device MemAvailable
  fell to 158,488 KiB during the interaction test. The 4 GiB guest
  accounting limit does not bound total host memory use. The test was
  manually stopped at 783.74 seconds to release memory. The harness
  logged FINISH with Cancelled and returned successfully.

Desktop boot passed on this device. Interactive stability, memory
pressure, other GPUs and 16 KiB host pages remain open.

## Targeted validation

| Host | Passing tests | Ignored |
| --- | --- | --- |
| Android ARM64 | 4 fastmem, 96 JIT v2, 1 gralloc | 1 JIT |
| Linux ARM64 | 4 fastmem, 96 JIT v2, 139 Vulkan | 1 JIT, 25 Vulkan |
| macOS | 138 Vulkan | 39 Vulkan |

The ARM64 Android example passed release Clippy with warnings denied.
Rust formatting and Git whitespace checks passed.
