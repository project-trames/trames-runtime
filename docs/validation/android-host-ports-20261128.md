# Android application host ports — 2026-11-28

Base: `6930b14bcce6abbd33b8518d22e56eb338970ad2`. Consumer:
[trames-android](https://github.com/project-trames/trames-android), native workspace
milestone 0.2.0. Shared Session/CPU APIs remain unchanged.

The Android full-Session link and real Alpine boot exposed host ABI gaps that a
small CPU probe could not reach. The Android target now uses public Bionic DNS
`android_res_nsend/nresult` on its existing DNS worker, Bionic `__errno`, the
original Linux `SIOCATMARK` ioctl instead of an unavailable sockatmark symbol,
and Linux timerfd/fallocate APIs where Android supplies them. Android retains
its existing sync_data backing flush; it does not link unavailable sync_file_range.
Other target implementations and target-specific linking remain separated by cfg.
Windows guest CLI builds select rust-lld.exe.

Rootfs `install_in` accepts an embedding-owned temporary directory for both
snapshotting and gzip expansion. Existing `install` callers preserve their
original default. Android app UIDs cannot use /data/local/tmp; the new entry
point avoids any process environment mutation. The private-cache test checks
missing-directory failure, original file contents, no leftover temporary files
and unchanged TMPDIR.

Physical Android acceptance reproduced an abort in View::frame_slow when lazy
anonymous pages were first reached: Android heap pointers carried top-byte tag
0xb4, colliding with the previous bit-63 anonymous-frame discriminator. On
Android AArch64 only, TOKEN is selected as bit 55 at compile time. This is
outside the supported lower userspace VA, including 52-bit VA, and below all
TBI/MTE tag bits. Retained Frame pointers round-trip without changing their tag.
The existing one-bit encoding, branch and mask remain; no runtime host detection,
new per-access check, tag stripping, allocator opt-out, guest code modification
or new CPU state bank is introduced. Other targets keep their existing encoding.
See [Android tagged-pointer contract](https://source.android.com/docs/security/test/tagged-pointers).

Validation:

- ARM64 Android full release core cross-build and JNI/APK link; interpreter-only
  cross-build followed by restoration of the JIT artifact.
- Non-debuggable validation app, ordinary UID 10226, moto X40, Android 16/API 36,
  actual host/guest page size 4096. Explicit probe also exercises lazy anonymous
  shared views and repeated TLB hits. Native flags 127, two native instructions,
  direct SVC and no generic fallback. No new abort after the fix.
- Physical app creates a checksummed Alpine, boots original shell ELF, renders
  PTYs, executes commands, shares files across two terminals, resizes with IME,
  pauses/resumes on lifecycle, preserves drafts through rotation and guest files
  across a clean stop/reopen. Both direct keys and Chinese/emoji text composition
  pass through Android's own input interface.
- Apple host and ARM64 Linux: scoped core tests (13 passed, 1 explicit fixture
  ignored in the default invocation), real Alpine fixture test (1 passed), strict
  consumer Clippy, private rootfs-cache test (1 passed on each).
- Consumer feature-graph, reviewed license closure and pinned terminal assets
  checks pass. Apple native emitter stays excluded at compile time.

Detailed frozen device reports, artifact hashes and screenshots belong to the
consumer's `docs/validation/android-workspace-20261128/`. This is one 4 KiB device;
16 KiB device execution, all Android OEMs, GPU/audio/video, systemd and Docker are
not established by this acceptance. APK 16 KiB alignment is packaging evidence.
