# Shared amd64 syscall batch and remaining inventory, 2026-12-04

This batch adapts all 75 same-named AArch64 entry paths identified by the
previous source audit. Guest ABI selection remains compile-time; AArch64 keeps
its identity dispatcher. The existing kernel resource graph, worker execution,
permissions and object-level synchronization remain shared.

| ABI | Fixed inventory | Entry paths | No entry path |
| --- | ---: | ---: | ---: |
| AArch64 | 318 | 278 | 40 |
| amd64 | 375 | 306 | 69 |

These are entry counts, including restricted/partial implementations, not
complete Linux conformance. The 40 AArch64 gaps are also absent on amd64;
29 additional gaps are x86-specific/legacy entries. Obsolete Linux numbers are
retained in the inventory; they are not all useful implementation targets.

## ABI work

- Native x86 semaphore control translates the 104-byte `semid_ds` to/from the
  existing 88-byte canonical record. SysV message/shared-memory and POSIX
  message queue records use the shared LP64 layouts.
- `openat2` uses x86 open flags on all existing owner/worker import paths;
  `mq_open` normalizes flags at entry. `preadv2/pwritev2` normalize 32-bit flags.
- BPF attribute and nested pointer copies retain the qualified guest-memory
  view. NUMA policy bitmap copies do likewise; mapping geometry, shared-memory
  attach/detach and mlock2 select the ABI at compile time.
- Hardware acceptance found an older shared `sched_rr_get_interval` ENOSYS
  placeholder. It now resolves the namespace-local target and copies a native
  timespec through the existing retained output path. The query and fair queue
  share the existing 250 microsecond cooperative quantum constant. This does
  not enable SCHED_FIFO/RR/DEADLINE or promise a host real-time deadline.

## Remaining entries on both ABIs (40)

| Name | AArch64 | amd64 |
| --- | ---: | ---: |
| `lookup_dcookie` | 18 | 212 |
| `nfsservctl` | 42 | 180 |
| `vhangup` | 58 | 153 |
| `quotactl` | 60 | 179 |
| `vmsplice` | 75 | 278 |
| `acct` | 89 | 163 |
| `kexec_load` | 104 | 246 |
| `init_module` | 105 | 175 |
| `delete_module` | 106 | 176 |
| `clock_settime` | 112 | 227 |
| `settimeofday` | 170 | 164 |
| `adjtimex` | 171 | 159 |
| `mq_notify` | 184 | 244 |
| `add_key` | 217 | 248 |
| `request_key` | 218 | 249 |
| `swapon` | 224 | 167 |
| `swapoff` | 225 | 168 |
| `remap_file_pages` | 234 | 216 |
| `migrate_pages` | 238 | 256 |
| `move_pages` | 239 | 279 |
| `fanotify_init` | 262 | 300 |
| `fanotify_mark` | 263 | 301 |
| `name_to_handle_at` | 264 | 303 |
| `open_by_handle_at` | 265 | 304 |
| `clock_adjtime` | 266 | 305 |
| `kcmp` | 272 | 312 |
| `finit_module` | 273 | 313 |
| `pkey_mprotect` | 288 | 329 |
| `pkey_alloc` | 289 | 330 |
| `pkey_free` | 290 | 331 |
| `kexec_file_load` | 294 | 320 |
| `process_madvise` | 440 | 440 |
| `quotactl_fd` | 443 | 443 |
| `memfd_secret` | 447 | 447 |
| `cachestat` | 451 | 451 |
| `map_shadow_stack` | 453 | 453 |
| `lsm_get_self_attr` | 459 | 459 |
| `lsm_set_self_attr` | 460 | 460 |
| `lsm_list_modules` | 461 | 461 |
| `mseal` | 462 | 462 |

## Additional amd64 entries (29)

| Name | amd64 |
| --- | ---: |
| `select` | 23 |
| `pause` | 34 |
| `getdents` | 78 |
| `utime` | 132 |
| `uselib` | 134 |
| `ustat` | 136 |
| `sysfs` | 139 |
| `modify_ldt` | 154 |
| `_sysctl` | 156 |
| `iopl` | 172 |
| `ioperm` | 173 |
| `create_module` | 174 |
| `get_kernel_syms` | 177 |
| `query_module` | 178 |
| `getpmsg` | 181 |
| `putpmsg` | 182 |
| `afs_syscall` | 183 |
| `tuxcall` | 184 |
| `security` | 185 |
| `set_thread_area` | 205 |
| `get_thread_area` | 211 |
| `epoll_ctl_old` | 214 |
| `epoll_wait_old` | 215 |
| `utimes` | 235 |
| `vserver` | 236 |
| `futimesat` | 261 |
| `signalfd` | 282 |
| `eventfd` | 284 |
| `uretprobe` | 335 |

## The 28 disabled upstream cases

They are four test definitions expanded across parameters, not 28 unrelated
syscall gaps. The unchanged source at the pinned revision says:

| Definition | Cases | Upstream reason | Enablement |
| --- | ---: | --- | --- |
| `DISABLED_V4MappedLoopbackOnlyReservesV4` | 2 (TCP/UDP) | Newer Linux kernels fail, b/298680322 | Separate native-first diagnostic |
| `DISABLED_V4MappedAnyOnlyReservesV4` | 2 (TCP/UDP) | Same issue | Separate native-first diagnostic |
| `DISABLED_V4MappedEphemeralPortReserved` | 2 (TCP/UDP) | Same issue | Separate native-first diagnostic |
| `DISABLED_TestTCPPortExhaustion` | 22 address pairs | Reliably failing, b/162475855; up to 65,536 clients and accepted peers | Disposable isolated pressure-test environment |

Sources: [binding cases](https://github.com/google/gvisor/blob/89cacadae21eca4270a8f7c79281d0426d33ac5f/test/syscalls/linux/socket_inet_loopback.cc#L2035),
[port exhaustion](https://github.com/google/gvisor/blob/89cacadae21eca4270a8f7c79281d0426d33ac5f/test/syscalls/linux/socket_inet_loopback_nogotsan.cc#L43).

GoogleTest can execute these unchanged using `--gtest_also_run_disabled_tests`
plus an exact `--gtest_filter`. The normal Trames harness currently selects only
enabled cases, so such runs need a separately recorded diagnostic case plan,
matching native/guest ELF hashes, XML and exit status. Do not merely remove the
DISABLED prefix or merge failures/skips into the passing oracle. The six smaller
cases should first be checked against the selected native kernel. The 22 stress
cases require isolated networking, adequate FD/socket limits and memory/time
bounds; they were not run on the shared PVE host. None of the 28 were enabled
by default or executed in this batch.

Exact inventory (original GoogleTest names):

- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedLoopbackOnlyReservesV4/TCP`
- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedLoopbackOnlyReservesV4/UDP`
- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedAnyOnlyReservesV4/TCP`
- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedAnyOnlyReservesV4/UDP`
- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedEphemeralPortReserved/TCP`
- `socket_inet_loopback :: AllFamilies/SocketMultiProtocolInetLoopbackTest.DISABLED_V4MappedEphemeralPortReserved/UDP`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Any_ConnectV4Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Any_ConnectV4Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Any_ConnectV4MappedAny`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Any_ConnectV4MappedLoopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Loopback_ConnectV4Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Loopback_ConnectV4Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4Loopback_ConnectV4MappedLoopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedAny_ConnectV4Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedAny_ConnectV4Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedAny_ConnectV4MappedAny`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedAny_ConnectV4MappedLoopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedLoopback_ConnectV4Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedLoopback_ConnectV4Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV4MappedLoopback_ConnectV4MappedLoopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV4Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV4Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV4MappedAny`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV4MappedLoopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV6Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Any_ConnectV6Loopback`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Loopback_ConnectV6Any`
- `socket_inet_loopback_nogotsan :: All/SocketInetLoopbackTest.DISABLED_TestTCPPortExhaustion/ListenV6Loopback_ConnectV6Loopback`

Machine-readable disabled inventory: [JSON](gvisor-disabled-20261204.json).

## Acceptance evidence

Production source commit: `d53096fe` (following entry adaptation `3d20105d`).
The [source inventory](syscall-entries-shared-20261204.json) records every number
and source hash. [Build manifest](amd64-shared-syscalls-20261204/build.json) and
[summary](amd64-shared-syscalls-20261204/summary.json) identify the exact static
ELF, KVM runner and fixture sources. All compilation happened on the Mac.

- 44 amd64 ABI unit tests passed, including native semaphore output offsets,
  IPC_SET buffer boundaries, openat2 flag interpretation and invalid pointers.
- 595 AArch64 Linux handler unit tests passed; 1 existing ignored test remained.
  The first sandbox run passed 566 and rejected 29 host-network tests with
  EPERM; only those 29 were rerun outside that sandbox and all passed.
- 17 scheduling tests passed for each guest feature selection.
- AArch64 Linux kernel/handler check and Apple AArch64 Session check passed.
- The final identical static ELF passed 49 native-host-safe entry checks,
  then all 75 on KVM with 1 and 4 guest CPUs. Tests check resource effects and
  wire records, and include expected error paths (e.g. live-process mrelease,
  completed-AIO cancellation and nonexistent pivot_root). This is targeted
  integration acceptance, not full semantic coverage of every syscall.
- Native mode used an isolated IPC namespace and private `/dev/shm` file.
  Guest-only calls (including sync, mount, policy, BPF and Landlock) remained
  in the guest. All runs were sequential low-priority bounded services.
  Final KVM service runtimes were 124/131 ms; peak host memory 4.8/4.7 MiB,
  with no swap. Final health shows zero memory pressure and no failed or
  remaining test services. No native port-exhaustion test was launched.

The initial guest fixture needed `/tmp` creation in its empty VFS. After that
fixture repair, the first hardware run found the scheduling ENOSYS placeholder;
its failure log is preserved alongside the final passing runs. A four-CPU
launch also required absolute paths because systemd starts in its own working
directory. Neither fixture issue is recorded as a production-runtime pass.
