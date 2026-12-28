# Android 13 cold launch in JIT v2

## What this measures

The [first interactive boot](android-jit-linux-images-20261228.md#control-with-the-timeout-property)
on e80c389c recorded boot animation exit at 709.74 s, a Launcher frame,
a click on Calendar at 725 s and a click on Home at 775 s. The two
clicks were manually timed. The interval includes the operator’s delay.
The control logged WAITED_HALF and failed forks. Its lowest sampled
guest MemAvailable was 58,080 KiB.

All cold-launch trials start Android from the same stopped, initialized Android
13 ARM64 store. Each trial gets a fresh writable clone. No running VM
snapshot, saved Android process, prewarmed translated code, modified
guest service or direct app launch is used. Image installation, host VM
startup and filesystem-cache warmup are outside this test. The observer
does not flush host caches. The Linux procedure follows.

* Use the Mac-hosted Lima Linux ARM64 VM with 8 GiB configured, no swap,
  4 guest execution slots and the same 4 GiB aggregate guest memory limit.
  Mesa lavapipe uses three LP threads and offscreen Wayland at 1024×768.
  The Linux VM has vm.max_map_count = 1,048,576. Raise the probe's own
  soft file descriptor limit to its existing hard limit of 1,048,576.
* Build an offline release example against trames-session with native
  AArch64 JIT v2. The observer asserts NATIVE_COMPILED, prepares the Android
  display, sets the existing per-boot QA property ro.hw_timeout_multiplier=5
  when absent, keeps networking off and runs the original init second_stage.
  No product defaults or guest clock rates change.
* Start the monotonic timer immediately before entering the session.
  Sample Android logs, process lists, memory and window focus. After the
  launcher resumes, capture changed retained linear buffers using their
  reported pitch and format. Compare five dock icon regions to the
  control desktop. Record the first detected match above 91% and send a
  Wayland pointer click at (380, 694). Look separately for the clock and
  first app icon as the launcher finishes drawing. The dock can respond
  before all widgets have loaded.
* Require a Calendar week grid match above 92% and window focus for
  org.lineageos.etar. Send a Home click at (512, 742). Require the dock
  again and a new Launcher3 focus sample after the second click.
  Each button event presses and releases Linux button 272. Frame times
  are observed upper bounds. Property values, log messages and focus
  by themselves do not count as visible frames.
* Sample Linux memory, mappings and descriptor counts about every three
  seconds. The probe cancels after a successful round trip or a time
  limit. A separate harness guard also cancels if Linux MemAvailable
  falls below 790,000 KiB. The guest's MemAvailable, Linux MemAvailable,
  process PSS and virtual reservations measure different things.

## Result on the Mac-hosted Linux VM

One complete run of this revision based on `5021f68a` reached a
visible dock in 119.238 s and returned to it from Calendar at 137.434 s.
A network soak was running in the same six-vCPU VM. Estimates from
`/proc/stat` less probe CPU time often exceeded one additional busy core.
This is a loaded observation. It does not establish a 90 s boot target
or a median. The Android guest itself had no network.

| Observable | Seconds from entry | Seconds from preceding click |
| --- | ---: | ---: |
| Dock first matched | 119.238 | |
| Calendar click delivered | 119.355 | |
| Clock and first icon visible on Launcher | 120.388 | |
| Calendar week grid visible | 134.368 | 15.013 |
| Home click delivered | 134.421 | |
| Dock visible again | 137.434 | 3.013 |

The two post-click focus samples agreed with the frames. Boot completion
was set and the animation had stopped. Cancellation followed at 142.970 s.
The last kernel sample and captured Android logs showed one system_server
start, no observed ANR, app crash, Watchdog WAITED_HALF, failed Zygote
fork or fatal guest memory error. Android logged two keyguard draw
timeouts, one activity pause timeout and one top-resumed-state timeout.
The timeouts and app launch latency still matter for usability.

| Sampled resource | Value |
| --- | ---: |
| Probe VmHWM | 6,850,656 KiB |
| Peak probe PSS | 6,336,674 KiB |
| Lowest Linux MemAvailable | 1,245,352 KiB |
| Lowest guest MemAvailable | 1,099,100 KiB |
| Peak probe maps | 80,546 |
| Peak probe file descriptors | 1,540 |
| Peak probe virtual size | 528.52 GiB |

The desktop appeared much earlier than in the historical control.
The two observations use different visibility markers and background
loads. A comparable speedup factor would require interleaved trials.
The host footprint remains large even with the translation quota.
Both mapping count and available host RAM need separate checks on
other machines. This is a session test with an initialized store,
an offscreen observer and QA timeout settings.

## Physical Android host

JIT v2 executed guest programs on the phone. Neither boot reached a
usable Android desktop. The first confirmed graphics failure was in
guest ANGLE during EGL initialization.

The same Runtime sources were compiled for aarch64-linux-android with
NDK 28.2.13676358, API 30. A shell-UID executable on the connected moto X40
(ARM64, SDK 36, 4 KiB pages, Adreno 740) opened a copy of the same Android
13 store. The image archive and the release executable matched their
host SHA-256 checksums after transfer. Neither the installed Trames app
nor its data was used. This tests a native session, without a phone UI
presenter. The observer on this platform counts Wayland window revisions
and logs guest events. It cannot read Linux linear planes.

The phone allowed 32,768 files per process. The shell could not read
`/proc/sys/vm/max_map_count`. With no usable sizing hint the JIT keeps
the 128 GiB aggregate VA budget. That permits six simultaneous 16 GiB
reservations after allowing alignment scratch and guards. The phone had
about 3.2 GiB available at the start and no swap. A test guard would
request cancellation below 780,000 KiB available. It never fired. The
phone retained its original system settings. The guest used the same
four slots, 4 GiB accounting limit and per-boot timeout property as the
Linux experiment.

* The first run entered init second_stage. Init started Zygote at
  11.663 s, the composer at 11.824 s and SurfaceFlinger at 33.767 s.
  The composer loaded the ANGLE libraries. The process list contained
  app_process64, servicemanager and surfaceflinger. By the 200 s test
  cutoff, only two window revisions had been reported and no boot
  completion or Launcher focus was observed. The probe reached a
  sampled VmHWM of 849,984 KiB. It was cancelled by the timer.
* A second fresh clone ran the identical executable with
  `TRAMES_VULKAN_TRACE=1`. Between the 240 s and 245 s samples the guest
  composer reported `Extension not supported: VK_KHR_swapchain`, Vulkan
  result -7 and `EGL_NOT_INITIALIZED`. Guest PID 62 then logged SIGSEGV
  at 0xffe600000000. The host stayed up and the observer was stopped
  at 265.192 s. Peak sampled VmHWM was 850,520 KiB and the lowest sampled
  phone MemAvailable was 2,551,320 KiB. There was no Calendar click.
  Two reported window revisions do not establish visible content.
  The phone's own `cmd gpu vkjson` lists VK_KHR_swapchain.
* Fourteen targeted release-mode JIT tests passed on the phone, including
  rotation across 12 address spaces, peer code invalidation, preserving
  observed instructions, idle eviction, delayed publication and recovery
  from a full code pool.
* On the same phone the Runtime graphics allocator returned errno 95
  for RGBA8 and BGRA8 at 1024×768 and RGBA8 at 65×37. Android selects
  the unsupported Context implementation in
  [trames-graphics](../../crates/trames-graphics/src/native.rs).
  The [Vulkan capability query](../../crates/trames-vulkan/src/backend/zink.rs)
  also lacks an Android host path for external image import.
* An independent NDK check on the Adreno allocated RGBA8 buffers with
  `AHardwareBuffer_allocate`, queried Vulkan properties, imported and
  bound dedicated memory to a matching VkImage. Both 1024×768 and 65×37
  succeeded. The reported strides were 1280 and 128 pixels, respectively.
  This covers allocation, import and binding only. A host implementation
  would still need ownership across submissions, CPU access synchronization,
  stride-aware mapping and an actual presentation check.

The next Android host check is to connect the native image allocator and
Vulkan import to the guest gralloc contract, then check the extensions
actually exposed to ANGLE. Advertising a swapchain before implementing
the corresponding image path cannot establish presentation support.
Further CPU tuning alone cannot supply that path.

## What changed

* A worker pins its Fastmem window through execution, faults and exits. An
  idle mm can give up its aliases without giving up its memory or its code.
  Reuse requires exclusive ownership of the window. All outstanding aliases
  retire under the original storage gates, including ones with retained
  handles. One inaccessible mapping covers the old window and its holes.
  The incoming address space uses the existing aligned reservation and
  its own weak allocator hints. A busy victim cannot be taken.
* The aggregate VA budget accounts for guards and alignment scratch. It
  starts from the previous 128 GiB, respects a smaller RLIMIT_AS and
  permits growth only after a high kernel-chosen mapping. Expansion is
  bounded by 64 times physical RAM, a quarter of the smaller of the
  observed VA extent and soft limit, and 4 MiB of VA per host map slot.
  That last hint budgets 4096 map slots per 16 GiB window. The physical
  capacity and host map limit are sampled once. An unavailable map limit
  disables expansion. Virtual reservations do not allocate the equivalent RAM.
  Code chunks including RW links are bounded across caches at one quarter
  of host physical RAM with a floor of one 256 MiB pool. A retired generation
  retains its charge through its final native user. Exhaustion can fall
  back to checked execution. These limits do not cap total RSS or VMA count.
* A checked store to executable memory still invalidates native peers.
  Changes to other content counters trigger source validation. Executable
  pages are excluded from JIT data projection to preserve byte observation.
  File writes reach the address spaces watching that file, with a conservative
  union span per observer. Unknown changes still notify every observer.
  Data-only discards preserve the executable mapping revision.
  The public InstructionEpochs tuple now carries four optional counters.
  Code constructing it directly must provide the fourth file counter
  or use None if the provider has no such notification source.
* Workers retain weak, per-mm page proofs across assignments. Slot numbers
  accelerate lookup only. Access, frame base, permissions and current
  identity must still agree. Unobserved pages require byte comparison.
  Custom providers keep the conservative validation path.
* A busy cooperative cache can delay new translations for the first 32
  checked visits to a missing PC. A per-cache table of relaxed counters
  influences promotion only. Checked prefixes stop at a change in control
  flow, an event, interruption, exclusive reservation, fault or code change.
  Deadline-limited, single-step and pending fault-retry paths keep their
  original dispatch rules.
* Fork can leave a clean private file leaf absent in the child when the
  provider explicitly supports reconstruction. Child access uses normal
  file admission and charging. Dirty private copies, shared mappings,
  isolated bytes and providers without this contract retain their previous
  handling.

## Development controls

These are individual observations on 4cb59eea plus successive patches.
The network was disabled throughout. Differences in host load, timing
and instrumentation preclude attributing the full speedup to one change.

| Development run | Dock (s) | Week (s) | Back (s) | Peak host VMAs |
| --- | ---: | ---: | ---: | ---: |
| Clean file refault on fork, early observer | 112.421 | 129.018 | 134.496 | 187,621 |
| Per-mm file counter and filtered observers, no aggregate code cap | 83.173 | 95.046 | 99.404 | 188,147 |
| Initial aggregate limits, 14 data windows | 94.301 | 127.510 | 135.241 | 44,249 |
| Recycled 14-window pool | 103.861 | 118.937 | 122.650 | 44,859 |

The early observer sampled frames at a lower rate. Before clean file
refault, the guest had six failed forks in a run that reached the dock
at 114.235 s. Afterward a newly forked child could start at about 48 MiB
RSS with a 109 MiB Zygote. With the initial aggregate limits the Linux
guard fired after Home. A 512 GiB RLIMIT_AS experiment constrained a
prototype to six windows and remained in boot animation at 230 s.
This workload is still sensitive to available VA. A separate wider
trial reached the dock at 82.376 s but competed with a Linux build and
hit the guard before the Calendar check. It is excluded from the
completed trials. No time-based changes to Android scheduling or
workload-specific exceptions were added to the execution engine.

## Regression checks

* Linux ARM64 passed 96 native JIT unit tests, 67 differential cases and
  one revocation test. The opt-in 512 MiB alias case passed separately.
  A second run of the 12-address-space rotation passed under a 512 GiB
  soft address-space limit, forcing reuse across six windows.
* Linux passed 708 memory tests (six ignored), 114 interpreter tests,
  90 filtered mapped-file tests and eight preemption tests including
  the opt-in native session inputs. Strict Clippy passed on platform,
  memory, interpreter, VFS and JIT libraries and tests. All JIT targets
  checked with native-aarch64 and profile-fallbacks enabled.
* macOS passed 689 memory tests (six ignored), 114 interpreter tests,
  90 filtered mapped-file tests, 14 platform tests and four preemption
  tests. The execution-boundary check passed. Native JIT execution here
  requires an ARM64 Linux or Android host.
* NDK 28.2.13676358, API 30, aarch64-linux-android checked the same
  five libraries. Strict JIT Clippy passed. The wider cross-target lint
  required allowing `missing_const_for_thread_local` on the command line.
  Three diagnostics in userfault.rs and cgroup_memory.rs also reproduce
  on unmodified `4cb59eea`. No lint allowance was added to the sources.

An additional Linux smoke test paired six fresh processes per version in
alternating order for each workload, with 2,000,000 iterations. The first
four cases ran on CPU 2 and the other two used four workers. Both versions
checked outputs against native execution. This compares `4cb59eea` with
this revision, including intervening main changes. It ran with the
network soak active and is too short for performance attribution.

| Median paired JIT time, candidate / reference | scalar | cold | memory | pointer | guarded | readonly |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Linux ARM64 | 0.961 | 1.003 | 1.008 | 1.000 | 0.997 | 0.999 |

Selected reproduction commands for a prepared Linux ARM64 tree follow.
The session fixtures must be available through `TRAMES_SESSION_CASES`.

```sh
cargo test --locked -p trames-jit-v2 --features native-aarch64 -- --test-threads=1
cargo test --locked -p trames-jit-v2 --features native-aarch64 --lib coalesced_half_gibibyte_aliases -- --ignored
(ulimit -Sv 536870912 && cargo test --locked -p trames-jit-v2 --features native-aarch64 --lib rotating_live_mms)
cargo test --locked --lib -p trames-memory -p trames-interpreter --features trames-memory/native-code -- --test-threads=1
cargo test --locked --lib -p trames-vfs mapped -- --test-threads=1
cargo test --locked -p trames-session --test preemption -- --include-ignored --test-threads=1
```
