# Android 13 on the Guest kernel, 2026-12-25

## Scope

Booted the original Waydroid second-stage init in a four-vCPU, 4096 MiB
resident Guest on Apple Silicon HVF and x86-64 WHPX. Both tests used
offline networking, an isolated writable store, Wayland and native Vulkan.
The monitor consumed frames offscreen. Screenshots came from Android's own
screencap. This checks the composed display and Android input, excluding
native window presentation, host keyboard forwarding and audio playback.

The Mac test used an APFS clone of an existing ARM64 environment. The
Windows test used a temporary x86-64 image assembled from the following
LineageOS 20 archives. The test checked each SHA-256 before import.

| Waydroid archive | SHA-256 |
| --- | --- |
| lineage-20.0-20260927-VANILLA-waydroid_x86_64-system.zip | `053552725bf4ae25e2d3f7e6f1947203294aa9d73dc17fe1f3abe646e5d3bd8a` |
| lineage-20.0-20260927-MAINLINE-waydroid_x86_64-vendor.zip | `d911b8353f6c807b94790b1c41c67e863a9f3dcd1cf3ec0232351398235afd7a` |

For Windows, import the two ext4 files with the existing Android importer.
Build the Trames Vulkan, gralloc and hwcomposer modules for Android API 33
with the x86-64 call stubs, install them under /vendor/lib64/hw and select
trames, angle, trames and trames for ro.hardware.vulkan, egl, gralloc and
hwcomposer respectively. Build the existing hal-service.cpp for x86-64
against this image's libhidlbase and platform libc++ ABI. Install it at
/vendor/bin/hw/trames-hal-service with mode 0755. The image's original
audio launcher is 32-bit but its HIDL implementations include 64-bit
versions. Build accelerator/android/media-service.cpp with the Android
13 AIDL compiler, the x86-64 VNDK v33 headers, the same AOSP resource
manager sources as the ARM build and the matching system/lib64 libraries.
Install it at /system/bin/trames-media-service with mode 0755. Otherwise
the original 32-bit OMX launcher restarts, MediaProvider waits for
IOmxStore and vold loses the emulated volume after a timeout.
No 32-bit CPU backend was used. The public ARM package and its
installer are unchanged. This test used a prepared environment, and does
not establish availability of a Windows Android image installer.

## Checks

Use the Guest session owner for an Android environment, with desktop
graphics enabled, VA-API disabled and a matching RAM image. After the
control endpoint is ready, run the following inside /system/bin/sh.

```sh
export PATH=/system/bin:$PATH
getprop ro.product.cpu.abilist
getprop sys.boot_completed
pidof zygote64 system_server surfaceflinger com.android.systemui
service check media.audio_policy
service check app_search
service check media.resource_manager
pidof com.android.providers.media.module
grep ' /storage/emulated ' /proc/self/mountinfo
am start -W -a android.settings.SETTINGS
dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'
screencap -p /data/local/tmp/settings.png
input keyevent KEYCODE_HOME
for dir in /sdcard /mnt/user/0/emulated/0 /sdcard; do
    for i in 1 2 3; do
        f=$(mktemp "$dir/TramesGuest-XXXXXX") || exit 1
        echo "$i" > "$f" && test "$(cat "$f")" = "$i" && rm "$f" || exit 1
    done
done
pidof com.android.providers.media.module system_server
logcat -b crash -d
```

Check the visible pixels, launcher focus, logs and service identities again
after at least two minutes. The first successful boot marker alone missed
a recurring AppSearch abort. An activity start also succeeded while
the composed display was black.

## Findings

* Binder metadata needs short synchronous object locks. Under contention
  the previous Guest try-lock path failed during service registration.
* On ARM64, an instruction-cache maintenance fault on an RX JIT alias
  needs the same access classification as the Hosted hardware backends.
* The Icing abort came from translating pending writeback to ENOMEM.
  Both msync and VMA close now use the common asynchronous executor, which
  waits without holding layout admission and resumes the original resource.
* ART and dex2oat request a region larger than twice their maximum heap.
  A 512 MiB heap could not fit a 1024 MiB plus alignment reservation into
  the fragmented x86 MAP_32BIT window. A 384 MiB heap still failed.
  The x86 image profile defaults both maxima to 256 MiB and preserves
  explicit vendor choices. The kernel's address selection rules are unchanged.
* On Windows, the same RGBA or BGRA allocation must survive gralloc FD
  transfer, Vulkan import and Wayland presentation. The bridge uses a
  retained D3D11 shared texture on the importing adapter. In a separate
  failure, ANGLE enabled VK_EXT_depth_clip_enable by name and supplied
  explicit clipping state. The bridge now enables the physical device
  feature when supported and selected by extension. The repaired WHPX
  trace had zero Vulkan errors and 23,422 queue submissions with no device
  loss. The second HVF run had 2,219 GPU frames and no device loss.
* The Windows Settings screen showed negative storage. The unlimited
  logical ceiling reached statfs even though /proc/partitions already
  reported the actual backing device. Mounted paths and file descriptors
  now use the same quota-aware volume query. Android df changed from 8.0E
  to 1.8T on Windows and reported 16G on the quota-bound Mac store.
* Android mounts a fresh tmpfs over /dev. Provision the existing FUSE
  character device there. Android 13 vold supplies MS_LAZYTIME and a
  trailing comma in its option string. Test the real flag combination,
  FUSE_INIT delivery and the superblock option in mountinfo.
* With concurrent FUSE daemon readers, the daemon can finish FORGET
  while RELEASE is still handling a file. Repeated create, close, reopen
  and unlink on the ARM image triggered MediaProvider assertions about
  missing handles and active nodes. The transport now holds a lookup
  reference through the RELEASE or RELEASEDIR response, including a late
  successful OPEN or CREATE after cancellation. A second reader must see
  no final FORGET until the first finishes the release, even on error.

## Final observations

Wait for the emulated volume and MediaProvider before the file loop.
An early Windows probe returned ENOENT before vold had created /sdcard.

| Final run | HVF arm64 | WHPX x86-64 |
| --- | --- | --- |
| sys.boot_completed | 1 | 1 |
| system_server, SystemUI, MediaProvider PIDs after the loop | 201, 359, 864 | 202, 370, 890 |
| Settings displayed and HOME focused Launcher3 | yes | yes |
| Create, write, read back, unlink | 9/9 | 9/9 |
| Separate write, sync, read, unlink in /data/local/tmp and both shared paths | passed | passed |
| GPU submissions / device losses | 18,540 / 0 | 24,523 / 0 |

Both sessions ran for over two minutes from startup. System server and UI
PIDs were stable after launch, MediaProvider kept its PID across file
operations and the final crash buffers were empty. The Mac monitor saw
2,280 GPU frames. The VFS FUSE suite passed 319 tests. Two additional
release-order regressions passed in a seven-test create group. Linux
ARM64 cargo check and the two freestanding kernel builds also passed.

The initial runs on both images left two questions for follow-up. BootAnimation logged its
end and service.bootanim.exit was 1, but the sleeping bootanimation
process remained. On reused stores, Icing reported a key mapper CRC
mismatch at startup. The app_search service registered and the recurring
system_server abort did not return. The Trames stop endpoint does not
demonstrate clean Android framework shutdown or search index durability.
No installed stable or development environment was replaced.

## Follow-up on Binder close and Android shutdown

The animation printed its final frame message but sometimes left Binder
readers asleep. IPCThreadState closes the driver FD from another thread.
A blocked ioctl still retains the open file, so waiting for the last
reference to disappear can strand those readers. Closing any descriptor
now asks each existing reader to return once. This preserves queued work
and allows a duplicate to continue using the same connection. See the
[Android 13 Binder flush](https://android.googlesource.com/kernel/common/+/refs/heads/android13-5.15/drivers/android/binder.c#6279)
and [IPCThreadState shutdown](https://android.googlesource.com/platform/frameworks/native/+/refs/tags/android-13.0.0_r83/libs/binder/IPCThreadState.cpp#696).

Before the fix, manually running svc power shutdown from a resident
shell returned status 0 even though ART logged an empty boot classpath
and failed to start. Supplying the classpath from the Android-generated
file produced the framework shutdown broadcast, activity and package
manager shutdown and the low-level power-off in an isolated guest. The
Android Guest now imports the generated classpaths when available and
submits the original svc command on STOP. PID 1 remains responsible for
power-off. Early boot without ART still allows teardown, and a 30-second
protocol deadline bounds the wait if the framework cannot finish.

For the storage check, keep the writable store across boots. Check
init.svc.bootanim and pidof bootanimation after sys.boot_completed.
Check the boot classpath before testing Java commands. Record both
AppSearch warnings and the outcome of an actual indexed query.

The follow-up used the same writable ARM64 HVF store throughout.
The test APK targeted Android 13 with no requested permissions. It
created a database called qa with a Probe schema, a prefix-indexed
plain text message field, namespace session and document ID 1. Write
mode put the string tramespersist, checked the batch result and closed
the mutated session. Read mode used a fresh session, searched for that
term in the namespace and required exactly one matching document with
the original message. It never re-created the schema or document.
Check /data/system/shutdown-checkpoints after each Trames stop and
restart to distinguish framework shutdown from monitor teardown.

Android 13 [closes a modified session by requesting persistence](https://android.googlesource.com/platform/packages/modules/AppSearch/+/refs/tags/android-13.0.0_r83/framework/java/android/app/appsearch/AppSearchSession.java#632).
The [service](https://android.googlesource.com/platform/packages/modules/AppSearch/+/refs/tags/android-13.0.0_r83/service/java/com/android/server/appsearch/AppSearchManagerService.java#1201)
schedules a full writeback asynchronously. [Icing's lighter writeback](https://android.googlesource.com/platform/external/icing/+/refs/tags/android-13.0.0_r83/icing/store/document-store.cc#1316)
persists the document log alone. These are different durability boundaries.

| Before Guest stop | Next boot had a new Android shutdown checkpoint | Icing key mapper CRC warning | Search |
| --- | --- | --- | --- |
| Write and close | yes | absent | passed |
| Read only and close | yes | present | passed |
| Write and close again | yes | absent | passed |

All four corrected HVF starts reached sys.boot_completed=1 and
init.svc.bootanim=stopped with no remaining animation PID. All four
monitor exits were clean, with zero GPU device losses. A Java command
started directly through exec also returned successfully. The CRC
warning is reproducible even after the framework's shutdown path.
These observations are consistent with recovery of derived index data.
They do not prove which background writer dirtied it or establish
durability for all Android clients. No index was deleted or rewritten
by Trames and no diagnostics were suppressed.

The follow-up passed 31 Binder tests, 6 Android distro tests, the
Linux ARM64 VFS and distro build check and both freestanding Guest
builds. The WHPX device run in this report predates the close and
shutdown follow-up.
