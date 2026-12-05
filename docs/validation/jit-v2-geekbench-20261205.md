# Geekbench 6.7.1 physical Android investigation

2026-12-05, Asia/Hong_Kong. Device: moto X40 / SM8550, 4 KiB pages,
SELinux Enforcing. The requested workload is the unchanged official
**Geekbench 6.7.1 Linux ARM Preview** under a real Debian 13 Session, using
the independent non-debuggable `org.trames.android.jitv2validation` App UID.
This is a guest Linux CPU test, not the native Android Geekbench application.

**No completed CPU score has been obtained at this checkpoint.** Startup and
sysinfo work after the [constrained signal-restorer fix](jit-v2-signal-restorer-20261205.md).
The benchmark reaches Single-Core / File Compression but has required diagnosis
before completing the first workload. A fresh full run is in progress after the
fixes below; this document must not be cited as a passing performance gate.

## Inputs and resources

Official archive:
`https://geekbench-cdn.b-cdn.net/Geekbench-6.7.1-LinuxARMPreview.tar.gz`.
SHA-256: `6e59acb83e6dea3671e2e295365fc37c40fdd280cdbddd50acf248910e14a0e3`.
The four extracted Geekbench files retain their original bytes; all four
guest-side SHA-256 checks matched. The archive, executables and proprietary
workloads remain outside Git. Input hashes and the Debian/combined-fixture
receipts are in [receipt.json](jit-v2-geekbench-20261205/receipt.json).

The test temporarily uses **6 guest CPUs / 4096 MiB**. Eight CPUs were rejected
by the existing available-parallelism resource limit; six is the observed
allowed profile size, not an eight-core score. CommandAcceptance backs up and
restores the original **6 CPUs / 1023 MiB** profile. The production Android App,
its environments and Android source checkout remain unchanged. The test image
contains its own Debian and `/opt/geekbench` installation. The Preview CLI
requires Internet access and automatically uploads completed results.

## Fault-handler lookup

A five-second App-UID simpleperf sample of the slow first attempt collected
466 samples with none lost. `mmu::fault::handle` accounts for **69.74%** of
sampled CPU time. Disassembly places the concentrated PCs in the fallback scan
of the address-range registry. A single 16 GiB Arena can place the normal hash
table's high-water mark near its 32768-slot limit, causing a scan of mostly
empty slots on every Fastmem fault.

Large ranges now maintain a separate occupied-slot index. The signal handler
examines that index rather than the sparse normal registry. Registration and
retirement update it outside generated code; ordinary guest memory instructions
gain no checks, locks or metadata operations. Retirement removes the long-range
index before allowing reuse of its normal registry slot.

A second five-second sample in the same named workload collected 375 samples,
none lost. The handler no longer appears among symbols above 1%; cache dispatch
and interpreter work are visible instead. This is a diagnostic comparison at
different execution points, **not** a controlled end-to-end speedup measurement.
The index-only retry still failed to complete the first workload in roughly ten
minutes and was stopped normally, restoring the original resource profile.

## Unsupported SIMD and AES paths

A separate diagnostic build enabled `profile-fallbacks` and temporarily logged
the most frequent `(guest PC, instruction word)` counts to Android logcat.
It observed hundreds of millions of fallbacks, including repeated:

| Encoding | Instruction |
| --- | --- |
| `0e200800`, `0e200821` | `REV64 vN.8b, vN.8b` |
| `9e670102` | `FMOV d2, x8` |
| `5ee28400`, `5ee28421` | Scalar integer `ADD dN, dN, d2` |
| `4e284b07` | `AESE v7.16b, v24.16b` |
| `4e286821` | `AESMC v1.16b, v1.16b` |

The translator now accepts validated REV64 byte/halfword/word forms, scalar
64-bit ADD/SUB, 32/64-bit FMOV bit transfers between GPRs and SIMD registers,
and all four AES round/mix forms when the host reports AES support. GPR fields
are rewritten independently of vector fields. Lazy FP state entry and the
existing guest register mapping remain in use. Reserved REV64 64-bit element
encodings stay rejected; optional FP16 transfer forms stay on the reference
path. This is general instruction coverage, without workload/PC specialization.

The rerun APK has `profile-fallbacks` disabled and contains no temporary logcat
counter hook. Diagnostic runs are not scored benchmark results.

## Regression and lifecycle observations

- Android phone: **31 native unit tests + 37 differential tests passed**.
  New tests compare full architectural state, including vector upper bits,
  FPSR/NZCV and cold/zero GPR operands.
- AArch64 Linux: **30 existing unit + 37 differential tests passed**, followed
  by the newly added reserved-REV64 unit test. Scoped JIT Clippy passes.
- Apple: **30 differential tests passed** using its reference execution path;
  memory/JIT Clippy passes. Native emission is Linux/Android only.
- Address-index changes: **38 Apple / 40 Linux MMU tests passed**, including
  long-range retirement, holes and hash-slot reuse. Memory Clippy passes.
- Android release APK, instrumentation APK and `lintValidation` build succeeds.

Stopping an earlier pre-index slow attempt triggered a Rust assertion while
retiring a Fastmem alias. The tombstone is retained. The retirement assertion
now includes the actual mmap errno; VMA counts are logged by the test harness
once per minute. Neither of the next two normal stops reproduced that failure.
The index retry's VMA count ranged from about 2500 to 15000 and subsequently
fell. **The earlier stop failure's cause is unresolved**; these observations do
not establish map-count exhaustion or prove the failure fixed.

## Evidence

The [artifact directory](jit-v2-geekbench-20261205/receipt.json) retains input
hashes, APK/source hashes, test/build logs, simpleperf recordings/reports,
fallback counts, stopped attempt transcripts and an App/harness source archive.
The Android template revision is `b697080c`; Runtime base before these changes
is `0dc46dff`. The source archive excludes binary guest images/workloads.
Its runners contain the exact original local paths and test environment ID;
adjust these when reproducing on another workstation.
