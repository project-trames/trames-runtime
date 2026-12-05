# JIT v2: physical Android 4 KiB acceptance checkpoint

2026-12-05 (Asia/Hong_Kong). Runtime `e83f6adf`, Android product source template
`b697080c`. The owner connected the phone and authorized physical-device tests.
**The focused device checkpoint passes. Full M3/M4 acceptance remains open.**

## Device and scope

- moto X40, SM8550, AArch64, **4,096-byte host pages**, SELinux **Enforcing**.
- `ro.build.version.release` reports **16**; the build fingerprint contains
  `motorola/rtwo_g/rtwo:15/V1TRS35H.60-33-7/2590e-1eb53d:user/release-keys`.
  Both observations are retained rather than inferring a stock firmware version.
- CPU features include LSE atomics and BTI. Shell cannot read `vm.max_map_count`.
- SDK/NDK/JDK were already installed on this Mac. NDK 28.2.13676358, API 30
  native toolchain, Java 17, compile/target SDK 36. No emulator was used.

The Android repository still pins an older Runtime and uses old JIT diagnostic
APIs. Validation therefore used a **separate source snapshot and package**,
`org.trames.android.jitv2validation`, retaining its real Android application,
JNI/control bridge, PTY and Session modules, and binding them to this Runtime.
The production Android repository and its deployed validation package were not
updated. This is a full app build of a validation composition, not a completed
production Android source migration.

The snapshot replaces the retired CPU diagnostic suite with a v2 probe, removes
retired `ExecutionOptions` fields from application construction and depends on
`trames-jit-v2`. It uses a separate application ID and test environment data.
Source, template revision, APK hashes and fixture hash are retained in
[`receipt.json`](jit-v2-android-device-20261205/receipt.json). The compressed
harness contains the exact modified sources, Gradle configuration and lockfile;
it excludes the Alpine binary, available by its pinned URL/hash.

## Results

### ADB shell UID native regression

The current v2 crate was built for `aarch64-linux-android` using NDK clang.
The actual binaries ran on the phone, serialized to preserve the process VA
budget:

- **30 unit tests passed** (11.22 s).
- **35 differential tests passed** (37.64 s), including the scalar encoding
  corpus, memory/guard faults, vectors, RAS/IBTC and exact architectural state.
- The unit suite includes **1,000 four-worker acquire/release LL/SC cohorts**,
  **1,000 peer SMC invalidations**, and **1,000 joined fork/COW, protection and
  unmap/remap epochs**, with zero failures. LSE contention and host-borrow
  park/wakeup regressions pass.
- BTI enforcement passed: a deliberately missing landing pad in a child causes
  the expected SIGILL; correctly published entries execute. The assembly x18
  preservation test also passes on Android.

These are shell-UID execution results, separate from application acceptance.

### Non-debuggable app UID

The validation APK and instrumentation APK built successfully, and Gradle
`lintValidation` passed (warnings remain in the existing lint report).
Both APKs were installed with `adb install -r` under the separate package name.

Instrumentation verifies **UID 10228**, **debuggable=false** and native execution:

- `MOV; ADD; STR; LDR; SVC` executes **5 native guest instructions**, no checked
  fallback. The store/load triggers and repairs an actual Fastmem projection.
- Guest registers and original code words are checked. x18 has the same value
  before and after execution. This checks preservation of the live platform
  register; it is not a separately built shadow-call-stack sanitizer runtime.
- The App-UID probe succeeds with enforcing SELinux: native W^X publication,
  `SYS_mremap` projection, BTI-bearing code and the JVM/ART process coexist.
  No forced unrelated ART-owned SIGSEGV forwarding test was performed.

### Real Alpine Session and PTY

The App itself copies the pinned Alpine 3.22.6 archive from a validation-only
asset into private cache, verifies the original SHA, imports a fresh environment
and starts the original Session implementation using v2. The resulting profile
has **6 guest CPUs and 1,056 MiB** RAM. PTY commands all exit **0**:

1. `uname -m` reports `aarch64`, and the shell prints its success marker.
2. Concatenate `/bin/busybox` twice; gzip, decompress and compare bytes. The
   input and restored output both have SHA-256
   `c613954771016c69f2c8ebd73cc0eb4f5c2b3943b331053d02c1f4c6adbfd64f`.
3. Run three gzip child processes concurrently, wait and compare all outputs.

Instrumentation returns Android `RESULT_OK` (`INSTRUMENTATION_CODE: -1`), with
`guest_exit_codes=["0","0","0"]`. No guest fault is reported; the diagnostic
terminal is closed and the environment stopped by the existing helper.
The environment count remains unchanged across command execution. The isolated
package retains test environments from interrupted setup attempts for inspection.

This is a functional roundtrip/concurrency smoke, **not a native/JIT timing
comparison**. It does not establish the gzip ≤1.35× performance gate.

## Harness setup issues resolved

Two setup problems were observed before the passing run:

- A directory created by ADB under app external files was shell-owned, causing
  fixture access EACCES. The App now reads its own asset/private cache. Android's
  asset tool automatically expands `.gz` assets and drops the suffix; using a
  `.bin` asset preserves the exact compressed bytes and their checksum.
- The wrapper and original CommandAcceptance both launched Activity instances.
  This waited indefinitely before commands. The wrapper now initializes via the
  Application and lets CommandAcceptance own the single Activity lifecycle.

Only the isolated test package was force-stopped during these setup retries.
Neither issue required a Runtime/JIT source change.

## Reproduction and outstanding gates

The exact harness is in
[`validation-harness.tar.gz`](jit-v2-android-device-20261205/validation-harness.tar.gz).
Extract into a scratch directory, attach this Runtime at `runtime`, place the
pinned Alpine gzip bytes at `app/src/main/assets/jitv2-alpine.bin`, configure the
existing SDK/JDK environment and run `scripts/build.sh`. Install the validation
and validation-androidTest APKs, then run:

```sh
adb shell am instrument -w -r -e suite jitv2 \
  org.trames.android.jitv2validation.test/org.trames.android.CpuAcceptance
```

Shell binaries come from `cargo test -p trames-jit-v2 --features native-aarch64
--target aarch64-linux-android --no-run`; push them into an owned
`/data/local/tmp` test directory and invoke `--test-threads=1`.

Still outstanding: a **physical 16 KiB** host; a denied-mremap environment;
explicit unrelated ART signal-forwarding and instrumented SCS scenarios; full
Session/gVisor acceptance; remaining physical code-page SMC/paired atomics;
performance gates; and migration/build/smoke of the actual Android product
checkout. This phone's passing 4 KiB results do not close those gates.
