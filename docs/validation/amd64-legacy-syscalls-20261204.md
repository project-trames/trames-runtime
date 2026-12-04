# AMD64 legacy syscall entry and full gVisor validation

The production change is Runtime `e748789e3cb5929ce905309d758174e358f506a5`,
on the explicitly requested `research/amd64-kvm` line. This adds eight native
LP64 entries without an amd64 interpreter or runtime architecture dispatch.
AArch64 continues to use its compiled shared ABI.

| AMD64 entry | Number | Shared implementation |
| --- | ---: | --- |
| `select` | 23 | Retained select sets/deadline; timeval import and remaining microsecond copyout |
| `pause` | 34 | Retained signal wait with the original mask; normal handler delivery and EINTR |
| `getdents` | 78 | Original OFD/cookies; legacy LP64 encoding before copy/cursor commit, including FUSE |
| `utime` | 132 | Retained namespace Times operation, seconds input |
| `utimes` | 235 | The same operation, validated microseconds input |
| `futimesat` | 261 | The same operation with dirfd and null-path fd semantics |
| `signalfd` | 282 | Existing signalfd4 operation with flags cleared |
| `eventfd` | 284 | Existing eventfd2 operation with flags cleared |

Unused native registers are normalized at entry. Modern counterparts cannot
accidentally select a legacy format. There is no guest scratch allocation.
Both directory layouts use align8(20 + name length); only the name/type positions
change, preserving partial-fault cursor commitment. ARM's layout enum has only
its native variant; legacy marker interpretation is compiled under guest-amd64.

Linux source references: [select timeout normalization](https://github.com/torvalds/linux/blob/v6.14/fs/select.c#L656)
and [legacy timestamp imports](https://github.com/torvalds/linux/blob/v6.14/fs/utimes.c#L159).
In particular select normalizes whole microsecond seconds, whereas utimes rejects
microseconds outside 0..999999.

## Focused acceptance

- 48 AMD64 ABI unit tests passed, including the four new layout/import tests.
- Four retained signal-copy tests passed, including pause mask/pending preservation.
- AArch64 shared file tests: 22 passed. Event tests: 17 passed in the sandbox;
  the five socket-permission failures all passed when rerun with socket access.
- Apple AArch64 Session and Linux AArch64 handler/kernel checks passed.
- The same static C fixture exercised all eight raw syscall numbers on native
  Linux and KVM, including SA_RESTART pause interruption, select timeout copyout,
  partial getdents faults, timestamp precision and fd flags. Native passed;
  four-vCPU KVM passed in 131 ms with a 4.4 MiB service peak.
- Related original gVisor pilot: native 92 passed / 2 skipped; initial KVM
  90 passed / 3 skipped / 1 timeout. The failing 30-exec/four-reader test passed
  with a longer watchdog, taking 20.031 seconds (4 vCPUs, two host CPUs of quota).
  Its source and expectations were unchanged.
- `TEST_ON_GVISOR` is off for the main comparison. Enabling it selects gVisor's
  historical creator-task signalfd workaround, which is not Linux's reader-task
  semantics and gives a false blocking failure for Trames.

## Complete selection and environment

The pinned, unmodified upstream source is
`89cacadae21eca4270a8f7c79281d0426d33ac5f`.
The Mac cross-build produced 261 static amd64 test executables and ten runfiles.
Their hashes, build exit status and selection passed the artifact audit.
Inventory: **14,606 enabled cases, 29 upstream-disabled cases**, with 260 groups
containing enabled cases. The public socketopt target explicitly has no cases;
its zero-case group remains in the audit.

Two upstream BUILD targets are outside this build: pointer_auth selects no AMD64
source, while prctl still requires the unbuilt Go test_app runfile. The complete
*available enabled selection* does not mean all upstream targets are buildable.

The 29 disabled cases are enumerated in [disabled.json](amd64-legacy-syscalls-20261204/disabled.json):
28 existing loopback cases plus the AMD64-only FPSigTest.DISABLED_XFeaturesInFrame.
They are not silently enabled, omitted from the inventory, or counted as passed.

| Disabled family | Cases | Upstream reason / activation decision |
| --- | ---: | --- |
| V4MappedLoopbackOnlyReservesV4, V4MappedAnyOnlyReservesV4, V4MappedEphemeralPortReserved | 6 (TCP/UDP each) | Upstream b/298680322 records failures on newer kernels. First compare native and guest diagnostically with the original assertions. |
| TestTCPPortExhaustion | 22 address pairs | Upstream b/162475855 reports reliable failures; each case can create up to 65,536 client connections plus accepted sockets. Requires its own fresh network namespace and explicit resource budget. |
| XFeaturesInFrame | 1, AMD64 only | Upstream b/478302010 and b/478302512. Requires an XSAVE/signal-frame capability comparison before promotion to the enabled baseline. |

These can be invoked separately with GTest's `--gtest_also_run_disabled_tests`
without editing the tests. This validation preserves the normal enabled selection;
no disabled family has been certified for promotion by this run.

PVE runs prebuilt artifacts only. Tests use one low-priority service, at most
200% CPU, 768 MiB RAM, no service swap, 512 tasks and 1,048,576 open fds.
Native and KVM phases run sequentially. Each native case owns fresh user, PID,
mount, network, IPC and UTS namespaces and a private root; guest cases use fresh
stores. Inner UID/GID 0..65535 maps to host 1000000..1065535. This protects the
shared host but can produce native privilege/namespace/chroot limitations that
must remain visible in the comparison.

The tested GNU CLI uses Cargo’s dev profile with debug information disabled;
this is functional coverage of the production CLI path, not a release-profile
performance measurement. Slow-case watchdog outcomes must retain that context.
KVM uses four guest CPUs and a 512 MiB guest budget. The declared platform is
LP64-only with INT3 and multiprocess support; 32-bit ABI, alignment-check trapping
and legacy vsyscall emulation are not declared. Upstream 32BIT:FALSE no-op cases
are classified separately as not_applicable_guest_abi, never as exercised passes.

Only exact original case identities, complete XML and consistent process exit
status can establish a pass. Crashes, watchdog timeouts and missing XML remain
visible. The known 20/30-second alarm workload and 30-exec signalfd workload get
explicit watchdog headroom. A subtest OOM can fail that subtest without stopping
the entire bounded service. Progress is checkpointed for resumption.

The initial native fixture used chroot and lacked /dev/full and /dev/fd.
The retry fixture instead pivots to a private root, detaches the inherited root,
and provides the missing device links. A bounded PVE check verified nested user
namespace creation and the device paths. Native init now restores its Linux
parent-death SIGKILL after the mapped UID transition: a second check killed the
supervisor and verified prompt namespace exit. These checks took 0.83/1.14 s,
with 17.8/22.7 MiB peaks. Original full-run results remain intact.

The native ReadvTestNoFixture.TruncatedAtMax case touched a roughly 2 GiB vector
and hit the 768 MiB service limit. Kernel evidence identifies a **test cgroup**
OOM (exit 137), not a host-wide OOM. See
[native-resource-limits.json](amd64-legacy-syscalls-20261204/native-resource-limits.json).

### PVE run stopped for the owner-requested migration

The PVE native selection completed all 14,606 unique cases: 13,269 passed,
823 skipped, 232 failed, 268 fixture_failed, eight no_result and six timeouts.
An independent saved-XML audit confirmed every XML outcome and found no mismatch;
14 abnormal/timeout outcomes remain visible. The stopped KVM selection contains
2,535 cases: 2,385 passed, 51 skipped, 81 failed, ten invalid_result,
four timeouts and four not_applicable_guest_abi. It is **incomplete**.
The KVM page-table leak long test reached its 1,800-second limit without a
resident-memory increase; this does not establish either a leak or its absence.

The owner moved testing to Windows 192.168.2.2 on December 5. Both PVE services
were stopped, including the queued retry. Native raw evidence and stopped KVM
raw evidence were copied to the local build workspace before removing the
PVE task directory and temporary VM-image conversion directory. Other PVE
services and test directories were preserved.

### Dedicated Hyper-V test VM

Created `Trames-Test-AMD64` under `C:\TramesTestVM` on the owner's Windows 11 Pro
host (i7-12700K, 20 logical CPUs, approximately 64 GiB RAM). It has an 80 GiB
dynamic VHDX, eight vCPUs and 16 GiB fixed memory. Hyper-V exposes virtualization
extensions; Ubuntu 24.04 amd64 reports VT-x and a usable `/dev/kvm`.
This is nested KVM inside Hyper-V, and its timings must retain that context.
The ordinary Ubuntu cloud QCOW2 image was verified against the official SHA256
list, converted to VHDX and compared byte-for-byte at the virtual-disk layer.
The transferred VHDX was hash-checked before resizing. Cloud-init installs only
system test prerequisites and public-key SSH access; tests/Runtime remain
precompiled on the Mac.

Access from the development Mac uses Windows as the SSH jump host:
`ssh -J a123e@192.168.2.2 trames@192.168.150.139`.
The inner DHCP address can change; query `Get-VMNetworkAdapter Trames-Test-AMD64`
on Windows (or its Default Switch neighbor table) when reconnecting.

Ubuntu required the `uidmap` package and root's subordinate UID/GID ranges
1000000..1065535 for the existing mapped native fixture. Initial failed smoke
attempts retain their logs and were not used as syscall results. The driver now
stops on a nonzero pre-test native bootstrap failure. The corrected 78-case
native smoke completed: **75 passed / three skipped**. The raw eight-syscall
fixture passed both native and KVM. See [Hyper-V evidence](amd64-legacy-syscalls-20261204/hyperv/environment.log).

Full available enabled selection completed on the new VM: **14,606 / 14,606**
unique cases on both native and KVM. The service exited successfully.

| Outcome | Native | KVM |
| --- | ---: | ---: |
| Passed | 13,764 | 13,893 |
| Skipped | 761 | 526 |
| Assertion failed | 75 | 147 |
| No result | 2 | 0 |
| Invalid result | 0 | 19 |
| Timeout | 4 | 17 |
| Guest ABI not applicable | 0 | 4 |

On the 13,764 native-passing cases, KVM passed 13,594 (**98.7649%**), failed
120 assertions, had 18 invalid results, 14 timeouts, 14 skips and four ABI
no-ops. All 19 signalfd cases passed. Counts exceeding the native overall pass
count do not imply greater compatibility: native skips/failures are outside the
reference oracle. Exact plans/results and comparison groups are in the
[Hyper-V evidence](amd64-legacy-syscalls-20261204/hyperv/comparison-summary.json).
The raw baseline archive is retained in the local build workspace; its digest
is recorded alongside the evidence.

### First repair batch

The AMD64 fcntl frontend's earlier whitelist returned ENOSYS for native scalar,
async-owner and pipe-capacity controls already implemented by shared Runtime.
The Session frontend now routes them to the existing retained OFD controls;
F_GETFL/F_SETFL keep native open-flag translation. The direct frontend also
uses existing shared validation instead of the whitelist. Bad-fd and O_PATH
error precedence, native command truncation and retained dispatch are covered
by a new ABI regression, with all 49 ABI tests passing. Apple AArch64 and Linux
AArch64 handler checks pass. No additional coordinator, lock or architecture
runtime dispatch was added.

The statfs/truncate/xattr groups also need a mounted /dev/shm in the minimal
rootfs; this fixture correction is validated separately with the old runner.
Hardware repair acceptance completed on the same Hyper-V VM and original
GTest ELFs:

| Rerun | Selected | Passed | Skipped | Failed/abnormal/timeout |
| --- | ---: | ---: | ---: | ---: |
| Fixture correction, original dev runner | 67 | 64 | 3 | 0 |
| fcntl repair, same dev profile as baseline | 1,113 | 1,107 | 6 | 0 |
| fcntl plus original eight-entry regression, release | 1,191 | 1,182 | 9 | 0 |
| proc/CPU topology repair, release | 163 | 161 | 2 | 0 |
| FUSE ioctl/async control regression, release | 42 | 42 | 0 | 0 |

The dev rerun independently confirms 100 assertion failures, 12 invalid results
and seven timeouts becoming passes after the fcntl entry correction. The additional FUSE ioctl case also passes after the same fcntl repair. Four more
passes come from the missing /dev/shm fixture. Five proc/topology failures become
passes after the next repair: proc CPU text and fdinfo flags now follow a VFS
compile-time guest-amd64 feature forwarded by Linux/Kernel; ARM output retains
its native format. The virtual topology includes one die, matching the existing
one-package/one-cluster model. CPU text reports generic virtual properties, not
the host's marketing model. AMD64 and ARM proc regression tests, topology mask
boundaries and Apple/Linux AArch64 handler checks passed.

Every rerun XML was independently checked against its saved case identities
and process exit status: zero mismatches. Build records distinguish dev/release
and exact Runtime revisions. `build-amd64-gvisor-cli.py --profile release`
selects an optimized build explicitly; the default remains dev for reproducibility.

The [repair overlay](amd64-legacy-syscalls-20261204/hyperv/repair-overlay.json)
retains original baseline outcomes and hashes for each replacement. It records
**129 nonpassing outcomes becoming passes**. Using those exact verified reruns,
13,723/13,764 native-passing cases now have a passing result (**99.7021%**).
This is the full baseline plus focused reruns at multiple revisions/profiles,
not a second full run of one final binary.

### Remaining diagnosed work at the first repair checkpoint

The [second repair batch](amd64-gvisor-differences-20261205.md) records the
subsequent fixes and reruns; the counts below preserve this checkpoint.

Among native-passing cases, 10 assertion failures remain: six ptrace register/
SYSEMU cases, two copy_file_range cases, one process_vm/execute-only ELF case and one mmap case. Six invalid-result cases remain in
x87/SSE exceptions, sysret and sigreturn. Seven timeouts remain: the page-table
long test, readv's roughly 2 GiB transfer, three socket-transfer stress cases,
one Unix socket pair case and the thousand-thread process workload.
Four 32-bit ABI no-ops and 14 runtime skips remain separately visible.
No remaining result was silently counted as a pass; exact identities and
assertion text are in the repair overlay. These are open follow-up items.


Service `trames-gvisor-full-20261205` runs native then KVM sequentially from
`/var/tmp/trames-gvisor-20261205`, with six guest CPUs, a 6 GiB guest resident
budget, 10 GiB service memory, no service swap, 600% CPU, 2,048 tasks and the
original 1,048,576 fd limit. Both phases independently run all 14,606 enabled
case identities with exact ELF hashes; old incomplete KVM rows are not reused.


## Entry inventory

[The source audit](amd64-legacy-syscalls-20261204/syscall-entries.json) records
AMD64 **314/375** entries and AArch64 **278/318** entries. These are entry-presence
counts, not a claim of complete Linux semantics. There are still 61 missing
AMD64 entries and 40 missing AArch64 entries; the audit lists each original name
and number.

### Remaining entry names

A dash means this name is not a missing entry in that architecture’s pinned
inventory; it is not an assertion about equivalent semantics. Retired/reserved
Linux names remain visible in the source inventory denominator.

| Name | AArch64 number | AMD64 number |
| --- | ---: | ---: |
| `_sysctl` | — | 156 |
| `acct` | 89 | 163 |
| `add_key` | 217 | 248 |
| `adjtimex` | 171 | 159 |
| `afs_syscall` | — | 183 |
| `cachestat` | 451 | 451 |
| `clock_adjtime` | 266 | 305 |
| `clock_settime` | 112 | 227 |
| `create_module` | — | 174 |
| `delete_module` | 106 | 176 |
| `epoll_ctl_old` | — | 214 |
| `epoll_wait_old` | — | 215 |
| `fanotify_init` | 262 | 300 |
| `fanotify_mark` | 263 | 301 |
| `finit_module` | 273 | 313 |
| `get_kernel_syms` | — | 177 |
| `get_thread_area` | — | 211 |
| `getpmsg` | — | 181 |
| `init_module` | 105 | 175 |
| `ioperm` | — | 173 |
| `iopl` | — | 172 |
| `kcmp` | 272 | 312 |
| `kexec_file_load` | 294 | 320 |
| `kexec_load` | 104 | 246 |
| `lookup_dcookie` | 18 | 212 |
| `lsm_get_self_attr` | 459 | 459 |
| `lsm_list_modules` | 461 | 461 |
| `lsm_set_self_attr` | 460 | 460 |
| `map_shadow_stack` | 453 | 453 |
| `memfd_secret` | 447 | 447 |
| `migrate_pages` | 238 | 256 |
| `modify_ldt` | — | 154 |
| `move_pages` | 239 | 279 |
| `mq_notify` | 184 | 244 |
| `mseal` | 462 | 462 |
| `name_to_handle_at` | 264 | 303 |
| `nfsservctl` | 42 | 180 |
| `open_by_handle_at` | 265 | 304 |
| `pkey_alloc` | 289 | 330 |
| `pkey_free` | 290 | 331 |
| `pkey_mprotect` | 288 | 329 |
| `process_madvise` | 440 | 440 |
| `putpmsg` | — | 182 |
| `query_module` | — | 178 |
| `quotactl` | 60 | 179 |
| `quotactl_fd` | 443 | 443 |
| `remap_file_pages` | 234 | 216 |
| `request_key` | 218 | 249 |
| `security` | — | 185 |
| `set_thread_area` | — | 205 |
| `settimeofday` | 170 | 164 |
| `swapoff` | 225 | 168 |
| `swapon` | 224 | 167 |
| `sysfs` | — | 139 |
| `tuxcall` | — | 184 |
| `uretprobe` | — | 335 |
| `uselib` | — | 134 |
| `ustat` | — | 136 |
| `vhangup` | 58 | 153 |
| `vmsplice` | 75 | 278 |
| `vserver` | — | 236 |
