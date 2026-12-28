# Android 13 inside the ARM64 Android JIT test Activity

This is a standalone debug APK for trusted, disposable test images. It uses
JIT v2, the hosted kernel, an offline 4 GiB guest with four CPU slots, ANGLE
and the Wayland display. The single 1024×768 output plane is copied into
an Android bitmap. Taps are mapped back through the ImageView transform.
It does not implement a general compositor, multitouch, keyboard or networking.

## Build

Use the pinned Rust toolchain with the Android ARM64 target and the usual
guest CLI prerequisites. Set JAVA_HOME, ANDROID_HOME and ANDROID_NDK_HOME.
Put the JDK and Android platform-tools on PATH. The script uses SDK 36,
build-tools 36.0.0 and the API 30 NDK compiler. Run from the Runtime root.

```sh
bash tests/android-jit/build.sh
```

The local debug signing key is for testing only.

## Run

Select a test device with ANDROID_SERIAL. Set ANDROID_COPY to a stopped,
initialized Trames Android 13 ARM64 store. Do not use a live store.
The first installation requires org.trames.jitlab to be unused.
Keep the installed Trames application separate.

```sh
set -euo pipefail
adb install -t "${CARGO_TARGET_DIR:-target}/jitlab/lab.apk"
adb shell run-as org.trames.jitlab mkdir -p files/store
COPYFILE_DISABLE=1 tar -C "$ANDROID_COPY" -cf - manifest manifest.wal objects |
    adb shell -T run-as org.trames.jitlab tar -C files/store -xf -
adb shell am start -W -n org.trames.jitlab/.Main
adb shell run-as org.trames.jitlab tail -f files/boot.log
```

After the desktop appears, use another terminal to sample guest properties
and the focused activity. Each sample spawns guest commands, so disable
sampling after collecting the result.

```sh
adb shell run-as org.trames.jitlab touch files/observe
# After boot=1 and mCurrentFocus appear in the log
adb shell run-as org.trames.jitlab mv files/observe files/paused
```

The first two window revisions can be empty. Check for a visible
Launcher, a tap that opens an app, a return to Home and boot=1.
Check files/kernel-latest and files/boot.log for crashes and ANRs.
Time is measured from the start of guest execution, excluding staging.
The test stops after one hour or when files/stop appears.

```sh
adb shell run-as org.trames.jitlab touch files/stop
# Wait for FINISH in the live log
adb exec-out run-as org.trames.jitlab cat files/boot.log > boot.log
```

Removing org.trames.jitlab
deletes its private test store. Use a fresh copy for the next cold boot.
