# Shared AArch64 and amd64 vDSO

The common Linux image publishes versioned `LINUX_2.6.39` exports for
`__kernel_clock_gettime`, `__kernel_clock_getres`, `__kernel_gettimeofday`,
`__kernel_getrandom`, and the original `__kernel_rt_sigreturn`. The ELF remains
one RX load segment with an adjacent, separately mapped, read-only vvar page.
The checked-in instruction image is generated from freestanding clock/random C
and the signal-return assembly by `crates/trames-linux/src/vdso/rebuild.py`.
The producer rejects allocated sections outside its bounded text/rodata image.

## Clock publication and counter domains

`Cpu::clock_sample` reports the guest CNTVCT counter, its frequency and whether
it advances during host suspend. Linux AArch64 software execution uses its
architectural counter; Apple software execution uses the existing continuous
one-GHz source. Mac HVF explicitly reports its awake-only Mach domain.

The original syscall worker publishes bounded calibrations for the existing
session monotonic origin, original host realtime, and session boottime. Eight
sampling brackets select the narrowest; widths above one microsecond disable
extrapolation. A retained SharedFile supplies the actual shared vvar storage
for software and hardware aliases. The host uses aligned atomic metadata;
guest readers validate a sequence, with the fences required by that protocol.
Host snapshots load each aligned word once, including unaligned fragment reads.
No immutable Rust byte slice is offered over host-updated clock metadata.

Clock IDs 0/5 use realtime, 1/4/6 use the original virtual monotonic domain,
and 7 uses boottime. Calibration older than 250ms, an odd/changed publication,
an unsupported ID, or unavailable counter takes the original syscall. Awake-only
backends retain the realtime/gettimeofday/boottime syscall path: a counter that
stops during a long suspend cannot bound the age of those observations.
Backends without a coherent sample (including current KVM) publish zero
frequency and retain syscalls for clock values and random bytes; getres does
not require that counter. An exported symbol alone is not evidence of
fast-path use.
CPU/dynamic clocks and gettimeofday timezone handling retain their original
syscall ABI. Fast getres preserves this virtual kernel's existing resolution.

Forked processes share the same publication. Exec preserves the original
monotonic and boottime origins. Budget resume reuses the original publication
and sequence rather than remapping a fresh page with a possibly reused sequence.
Guest removal/replacement does not redirect later host publication into a
replacement guest allocation. No monitor, polling bus or new worker is created;
the writer lock protects this one publication, not ordinary guest/native code.

The expiry is a bounded calibration policy, not a claim of immediate detection
of arbitrary external host wall-clock adjustments. Actual host suspend and
manual global clock steps are outside the automated validation in this batch.

## getrandom opaque state

The query ABI returns a whole 4096-byte anonymous private state, read/write
permissions and zero reserved fields. A whole state owns exactly the page whose
existing WIPEONFORK/DONTDUMP policies it registers. The internal cache contains
at most 512 host CSPRNG bytes. Consumption clears bytes; cache age is limited to
five counter seconds. Unsupported/large requests and reentry use the original
getrandom syscall. No independent PRNG/key stream is implemented.

The ABI requires a separate opaque state per thread unless the caller supplies
external locking. Its busy byte and compiler signal fences support same-thread
signal reentry; they do not add an algorithm/global lock or ordinary CPU memory
barriers. Private fork and budget resume advance an atomic generation in the
shared vvar domain. An in-flight caller validates its captured generation after
refill and before return, including when a child signal handler has already
reseeded the wiped state. Invalidation falls back to fresh syscall output.

Validation and known exclusions are recorded in the product repository's
`docs/validation/vdso-clock-followup-20261202.md`. CI runs an original glibc
consumer alongside direct versioned export probes, fork/exec, expiry, signals,
and signal-handler fork. The full image works across existing interpreter,
software JIT, KVM and HVF interfaces; capabilities determine safe fast paths.

## WHPX wall-clock lifecycle

The amd64 image already exports versioned clock/gettimeofday/time/getcpu/getrandom
entries and their unprefixed aliases. WHPX supplies the partition's calibrated
TSC domain and uses the original Runtime host realtime/boottime samples. It does
not turn the partition reference counter itself into a wall clock.

An awake-only backend may enable wall extrapolation with
`Cpu::CLOCK_SUSPEND_OBSERVED` only if it registers the original clock observer and
makes its counter sample unavailable during host suspend. WHPX uses the public
`PowerRegisterSuspendResumeNotification` callback, retained with its process-owned
partition. Suspend sets the domain unavailable and synchronously publishes zero
frequency to every live original clock page. Resume republishes host wall/boot
samples using the same page and sequence. The existing guest pause observer still
handles Runtime pause/resume separately. No polling loop, message pump, or new
Runtime thread is involved. Other backends retain their previous counter policy.

The 250 ms expiry, seqlock and syscall fallback continue to apply. Native tests
exercise the registered callback and verify invalidation/rebase without sleeping
the physical Windows computer; actual S3/S4 and arbitrary manual clock steps are
not claimed as automated acceptance. Guest seccomp tests deny fallback syscalls
to prove realtime/coarse/gettimeofday/time really use the fast entries.
