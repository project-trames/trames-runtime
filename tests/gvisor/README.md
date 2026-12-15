# gVisor syscall compatibility tests

This standalone entry builds unmodified upstream C++ syscall tests and runs the
same static ARM64 or AMD64 ELF files on native Linux and Trames. It does not build/run
`runsc`, fetch Go toolchains, or introduce a production runtime dependency.

The default pilot is **11 groups / 408 enabled cases**. The optional broad
build below discovers the pinned Linux C++ BUILD targets. Pilot groups: brk, clock_getres, clock_gettime, dup, eventfd, getrandom, pipe, epoll,
mmap, futex and uname. Upstream disabled tests remain disabled; upstream runtime
skips and reference failures are reported separately. No expectation is relaxed
for Trames, and `TEST_ON_GVISOR`/save-restore mode are unset.

## Selection integrity and coverage

Before calling a run complete, distinguish the selected build, the upstream
BUILD targets, the discovered cases and the native-passing comparison. The
[2026-12-04 audit](../../docs/validation/gvisor-integrity-20261204.md) records
the retained ARM64 artifact checks and the separate amd64 syscall-entry gaps.
The historical ARM64 full selection is not an amd64 full-suite result.

`prepare.py --expanded --build` records the build exit status, selected targets,
missing binaries, and required helper hashes. A failed rebuild returns nonzero
even if old binaries remain. Missing runfiles also fail the build. Known graph
blockers remain explicitly listed in `expanded.json`.

`inventory.py` checks artifact/selection integrity in addition to test listing
and exits nonzero for missing selected groups or helpers. To audit retained
artifacts and an existing inventory without executing any test binary:

```sh
python3 tests/gvisor/integrity.py --binaries /tmp/gvisor-artifacts/bin \
  --inventory /tmp/gvisor-artifacts/inventory.json --output /tmp/integrity.json
```

`selection_complete` means that the selected artifacts and supplied inventory
agree. `all_graph_targets_available` additionally requires no graph blockers;
use `--require-all-targets` to enforce that stronger condition. It is not a
claim about every gVisor test package or syscall semantics. Architecture-only
blockers, upstream disabled cases and runtime skips must be reviewed separately.
Old records lacking a build exit status or original helper hashes retain those
limitations; auditing does not create missing historical evidence.

Current source entry counts can be refreshed without executing guest code:

```sh
python3 scripts/audit-syscall-entries.py --source /path/to/runtime \
  --amd64-header /path/to/x86_64-linux-gnu/asm/unistd_64.h \
  --output /tmp/syscall-entries.json
```

Omit `--amd64-header` on an ARM-only tree. This audit records source hashes and
entry locations, including dynamic credential/scheduler/AIO dispatch and retained
restart. Entry presence includes partial implementations; it does not classify
complete semantics or replace tests. Source-dispatch changes require reviewing
the auditor's supported forms.

See [the first Mac results and fix/rerun checkpoint](../../docs/validation/gvisor-syscalls-20261117.md#fix-and-rerun-checkpoint).

The [network ABI repair checkpoint](../../docs/validation/gvisor-network-abi-fixes-20261117.md)
records a complete ancillary-message matrix and focused network/security reruns
after the broad inventory.
The [ancillary completion checkpoint](../../docs/validation/gvisor-unix-ancillary-20261117.md)
closes its remaining 84 Unix control-message failures and expands the message API check.

The [Unix endpoint checkpoint](../../docs/validation/gvisor-unix-endpoints-20261119.md)
repairs RAW creation, shutdown/readiness, zero-length receives, reset errors and
datagram reconnect/accept semantics, with paired hot-path measurements.

The [Unix flow-control checkpoint](../../docs/validation/gvisor-unix-flow-control-20261119.md)
adds real addressed-sender accounting, receive completion, socket options and
autobind, reaching 98.76% of native-passing Unix cases; 72 user-namespace-dependent
cases remain, with explicit performance samples and limitations.

The [user-namespace checkpoint](../../docs/validation/gvisor-user-namespaces-20261119.md)
closes all 72 remaining Unix failures with scoped UID/GID maps and capability
ownership, reaching 5826/5826 native-passing Unix cases. Expanded namespace
coverage and remaining network gaps are reported separately.

The [execution stability checkpoint](../../docs/validation/executor-completion-stability-20261119.md)
repairs completion and wait-publication races, restores repeated full interpreter
runs without filtered tests, and preserves the complete 6194-case result.

## Build on native ARM64 Linux

Install a C++17 compiler, CMake, Ninja, Python 3 and ordinary static glibc/libstdc++
development libraries. The checksum-pinned source archives are described in
`upstream.json`. Abseil, GoogleTest and Benchmark use gVisor's dependency versions.
The small Bazel 6.5 runfiles implementation preserves the original runfiles API;
its public header is generated by the upstream copy recipe. The original
errno-preserving allocator, test main and test utilities are retained.

```sh
python3 tests/gvisor/prepare.py --output /tmp/gvisor-build --build --jobs 4 \
  --export /tmp/gvisor-artifacts/bin
```

`--cache DIR` reuses already verified archives, including a read-only cache when
all inputs are present. Only test sources, their small libraries and selected
binaries are built. The command rejects edited existing source files rather
than replacing them, checks static ARM64 ELF outputs, and writes a source/compiler/
binary hash record. A current build/cache is well below 1 GiB.

## Native reference

Run in a disposable Linux CI machine. Root is needed for fresh mount, PID, UTS,
IPC and network namespaces. Each test is PID 1 in a new namespace; its working
directory is temporary. The driver sets its own FD limit to 1,048,576, required
by the upstream 66,000-FD stress tests. This does not change global kernel limits.

```sh
sudo python3 tests/gvisor/run.py native --binaries /tmp/gvisor-artifacts/bin \
  --output /tmp/gvisor-native --timeout 20
```

The resulting `plan.json` contains exact case names and binary hashes. Default
selection runs every enabled case in the listed groups. An explicit
`--max-cases-per-suite 20` samples a pilot; the plan records this restriction.
`--case-filter 'BrkTest.*'` selects focused original tests.

## Trames comparison on Mac

Copy the same `bin` directory and reference plan to the Mac. Use the Dev runner
and a verified Alpine archive; static tests use the same glibc regardless of the
rootfs. Each case starts a fresh Trames runtime process in a dedicated registry,
with six CPUs, an 8 GiB lazy memory budget, no windows/GPU/audio/network, and all
host interoperability permissions denied. Normal product environments are not
used. Output is read from the stopped store through the existing owner VFS path.

```sh
python3 tests/gvisor/run.py trames --binaries /tmp/gvisor-artifacts/bin \
  --reference /tmp/gvisor-native/plan.json \
  --runner '/path/to/Trames Dev.app/Contents/MacOS/trames-mac-run' \
  --rootfs /path/to/alpine-minirootfs.tar.gz --output /tmp/gvisor-trames \
  --timeout 20
python3 tests/gvisor/compare.py --native /tmp/gvisor-native \
  --trames /tmp/gvisor-trames --output /tmp/gvisor-comparison
```

For tests with additional interpreter dependencies, pass `--custom-rootfs`
alongside `--rootfs PATH` to import a prepared ARM64 Linux archive. For
example, `ExecTest.InterpreterScript` uses the original runfile with
`#!/bin/bash` and requires Bash plus its dynamic loader and libraries. The
runner records the archive digest. The mount and rename suites remount the isolated guest sysfs
with the same writable mount flags as the native reference.

Each output directory must be new. Case stdout/stderr and original GoogleTest
XML remain available. Timed-out processes are terminated as their own process
group; abnormal exits/missing XML remain failures, never successful skips.
The disposable Trames store is removed on normal completion; `--keep-registry`
retains it for debugging. No application build/deployment is needed.

`--reuse PREVIOUS_OUTPUT` reuses passing/skipped cases only with matching binary
and environment fingerprints; failures are retried. Reused evidence remains
linked to its original logs. `compare.py --native-retry RETRY_OUTPUT` can overlay
a documented reference-fixture retry and checks binary identities/case sets.
`--trames-retry RETRY_OUTPUT` does the same for guest retries and additionally
checks the runtime hash. Focused subsets are accepted; incomplete or duplicate
results are rejected. The comparison retains each replaced status and source.
The strict pass fraction uses only native-passing cases as its denominator;
unexpected Trames skips are not counted as passes.

## Limits

This is a compatibility diagnostic, not a latency benchmark or conformance claim.
Cold startup/namespace overhead is included in timings. Privileged tests must
remain isolated. Adding more groups may require their original helper binaries,
runfiles, mounts, capabilities, network fixtures or UAPI headers; use the upstream
BUILD graph as the reference. No unsupported test should be silently omitted.

For interpreter coverage on the development host, use the product
`trames-run` CLI with the same original reference plan and binaries:

```sh
python3 tests/gvisor/interpreter.py --runner /path/to/trames-run \
  --rootfs /path/to/alpine-minirootfs.tar.gz --binaries /tmp/gvisor-artifacts/bin \
  --reference /tmp/gvisor-native/plan.json --output /tmp/gvisor-interpreter \
  --suites mount --case-filter 'MountTest.UserNamespaceSysfs*'
```

The interpreter harness copies a clean imported store for each case and uses
the same guest setup as the Mac harness, including writable sysfs for mount and
rename. It retains original per-case XML and the executable hashes. Interpreter
results on the development host do not exercise a physical iPad.

For broad interpreter runs, `--chunk-size 50` starts each original GTest chunk
in a fresh store. It audits the exact XML case set and exit status, then splits
aborted or timed-out chunks into retries. Affinity, isolated loopback and TUN/TAP
cases keep separate processes. `--suite-timeout NAME=SECONDS` preserves the
upstream suites' intentional long waits. `--exec-file /GUEST=HOST` imports extra
fixture executables, such as Bash and its loader, and records their hashes.
The `host_pty` suite uses the product's `--pty` terminal. `--network full`
permits guest bridge, veth and TUN traffic that loopback-only policy rejects.

## Broad Linux/ARM64 coverage

`--expanded` resolves the original `cc_binary`/`cc_library` dependency graph
without evaluating arbitrary Starlark. It selects ARM64/Linux source branches,
links the original alwayslink test registrations, and preserves ordinary lazy
static extraction for `test_main` (some upstream programs supply their own main).
Unknown dependencies and runfiles are explicit build blockers. No test assertion
or upstream source is rewritten. `expanded.json` records the selected sources,
helpers, blockers and the one compiler compatibility adjustment: Ubuntu fortify
must be disabled for the upstream sticky-bit test's intentional missing-mode
errno probe. Native and Trames use the same resulting ELF.

```sh
python3 tests/gvisor/prepare.py --output /tmp/gvisor-expanded --expanded \
  --build --jobs 4 --export /tmp/gvisor-artifacts/bin
cc -O2 -Wall -Wextra -Werror -static tests/gvisor/native-init.c \
  -o /tmp/gvisor-native-init
sudo python3 tests/gvisor/batch.py native \
  --binaries /tmp/gvisor-artifacts/bin --output /tmp/gvisor-native-expanded \
  --native-init /tmp/gvisor-native-init --jobs 4 --timeout 20 \
  --suite-timeout alarm=60 --suite-timeout itimer=90 --time-budget 1800
python3 tests/gvisor/inventory.py --binaries /tmp/gvisor-artifacts/bin \
  --output /tmp/gvisor-inventory.json
```

The tiny native init owns PID/session 1, enables only loopback inside the
reference network namespace, and runs each test as PID 2. The harness temporary
ancestor is searchable (0755) so tests can deliberately drop UIDs and exercise
their own directory permissions. Test roots/mounts/PID/IPC/UTS/network state are
private to the disposable CI VM, not the Mac or production environments.
Native reference failures, skips and timeouts do not count as Trames successes
or valid Linux-passing comparison cases. Keep exported binaries immutable while
references/guests are running.

Copy the same artifacts and reference output to the Mac, then:

```sh
python3 tests/gvisor/batch.py trames --binaries /tmp/gvisor-artifacts/bin \
  --reference /tmp/gvisor-native-expanded \
  --reference-timings /tmp/gvisor-native-expanded \
  --runner '/path/to/Trames Dev.app/Contents/MacOS/trames-mac-run' \
  --rootfs /path/to/alpine-minirootfs.tar.gz --output /tmp/gvisor-trames-expanded \
  --fresh-store --chunk-size 50 --jobs 4 --cpus 2 --timeout 5 \
  --suite-timeout alarm=65 --suite-timeout itimer=95 --time-budget 1800
python3 tests/gvisor/normalize.py --source /tmp/gvisor-trames-expanded \
  --output /tmp/gvisor-trames-audited
python3 tests/gvisor/compare.py --native /tmp/gvisor-native-expanded \
  --trames /tmp/gvisor-trames-audited --output /tmp/gvisor-expanded-comparison
```

This mode uses a Trames-only bridge with NAT disabled. It does not bind test
listeners to the host network. Each worker owns a new registry. The imported
store is APFS-cloned before every process, including isolated retries. The
original GTest fixtures run chunks of at most 50 selected names; no enabled
case is sampled away. A full original XML report and the matching case set are
required for every passing result. Stdout is used only to split an aborted or
hung chunk into retries, never as passing evidence. A singleton group/case
remains available with `--chunk-size 1`. A global GTest fixture failure is
separate from an assertion failure or a successful skip.

The active-case watchdog extends the base timeout for known native-passing slow
cases to `max(base, min(90, 3 * native_seconds + 2))`. Explicit alarm/itimer
allowances cover their original 20–30-second waits. Timing is only a timeout
allowance, not a performance comparison. Unfinished work under `--time-budget`
stays `not_run_budget`; disk pressure stays `disk_limit`/`not_run_disk_limit`.
The default disk floor is 8 GiB. Neither condition becomes a pass or skip.

Batch partitions balance complete case lists, splitting large parameterized
groups across workers without duplication. Raw worker plans, XML/stdout/stderr
and merged outcomes remain linked. Changing the worker count or selecting a
subset of suites reuses each matching case by name. A second continuation still
points back to the original XML. Missing or mismatched passing XML triggers a
fresh run. Fully cached partitions skip guest setup. With matching
runtime/ELF/rootfs/network/CPU/runfile fingerprints, use `--reuse OLD_BATCH`.
`--reuse-completed` also retains unchanged, already confirmed assertion/abort
results; timeouts are retried. Completed singleton results can be reused by a
chunked continuation. Keep the previous raw evidence directory.

The `batch.py` product path automates Mac HVF; the AMD64 Linux/KVM path is
described below. iPad execution, upstream DISABLED cases and gVisor-only
save/restore modes remain separate coverage, irrespective of how many Linux
syscall cases pass.

`normalize.py` independently checks every reported pass against its exact saved
XML case and exit status. It can refine an old `mismatched_result` containing a
GTest `NonTestSuiteFailure` into `fixture_failed`; neither becomes a pass. This
postprocessing does not alter raw logs, original assertions or executables.
`summarize.py` exports a complete per-case CSV and compact group/family JSON.
The harness evidence guards can be run without rebuilding any product:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/gvisor -p '*_test.py'
```

## AMD64 cross-build and shared Linux host

`prepare.py --architecture amd64 --toolchain /absolute/toolchain.cmake --expanded`
selects AMD64 source branches at build time and validates ELF machine 62. The
compiler wrapper must carry the Linux target/sysroot/linker options, including
for the original freestanding rseq runfile. Test source and assertions remain
unmodified. The toolchain and source hashes belong in the validation record.

`linux.py` runs the full inventory using native isolation or the Linux production
CLI (`--runner`). Native requires a private prepared rootfs readable by mapped
host uid/gid 1000000 and a static `native-init` inside it. For example:

```sh
python3 tests/gvisor/linux.py native --binaries /path/bin \
  --inventory /path/inventory.json --rootfs /path/native-rootfs --output /path/native
python3 tests/gvisor/linux.py kvm --runner /path/trames --binaries /path/bin \
  --inventory /path/inventory.json --rootfs /path/guest-rootfs --output /path/kvm
```

Run these sequentially inside a bounded transient service, with
`LimitNOFILE=1048576`, `OOMPolicy=continue`, a measured host memory allowance,
`MemorySwapMax=0`, lowered priority, CPU and task limits. Native rootfs is a
**dedicated copy**, owned by the mapped uid; do not change an ordinary rootfs or
host directory's ownership. Each test gets fresh namespaces and a private tmpfs
root. The harness exposes only its test binaries, original runfiles, required
device nodes and result directory to native tests. This deliberately restricted
reference can fail privilege and nested-root expectations; those remain explicit
native failures rather than filtered cases.

`--resume` requires the original plan and binary identities. `--suites` and
`--case-filter` are diagnostic selections; omit both for the complete enabled
inventory. `--retry-failed-from /path/complete-run` selects only failures from
a complete matching run after a documented fixture/watchdog correction.
Disabled upstream tests remain separately inventoried. Do not enable
`--test-on-gvisor` globally as a shortcut to conformance: upstream signalfd tests
then deliberately select gVisor's historical non-Linux semantics.

See [the AMD64 entry and suite record](../../docs/validation/amd64-legacy-syscalls-20261204.md).

## Linux external IPC fixtures and diagnostic variants

`prepare.py --build --expanded --export ...` builds and exports `peer-fixture`
with the same cross compiler, checks its static ELF architecture and records its
source/binary hashes. `linux.py` uses the helper for bind_external,
connect_external, pipe_external and ping_socket. The native reference uses
`rootfs-native`, readable by its mapped unprivileged host identity; the KVM
runner uses the normal rootfs. The original test ELFs remain unchanged.

The IPC helper runs independent socket/FIFO peer processes, checks startup and
FIFO payloads, propagates failed peers and terminates its peers on completion.
The socket attach path is a separate bind mount. KVM peers run inside the guest:
these cases cover the shared Unix/FIFO namespace contract, **not host socket or
FIFO passthrough**. Plans record `peer_scope` and the exact fixture hash.
The ping fixture grants its test a 131,072 descriptor soft budget; the native
ping permission sysctl changes only inside its fresh test network namespace.

`linux.py --case-filter` accepts colon-separated fnmatch patterns. The existing
`--test-on-gvisor` option selects upstream's userspace-kernel test mode. It can
exercise version-gated ACL/identity/netfilter assertions without changing the
guest's `6.0.0-trames` release or editing the test. Keep this mode separate from
the default baseline and retain both sets of results.

For upstream tests with missing prerequisites or early exits, build explicit
supplemental variants:

```sh
python3 tests/gvisor/diagnostic_variants.py --workspace /path/to/gvisor-amd64 \
  --out /path/to/diagnostics
```

The tool leaves the original sources and ELFs intact, saves exact patches,
compiler/link commands and original/variant hashes, and exports a separate
inventory. It supplies PACKET_COPY_THRESH for MmapCopy, brings up TUNNoPacketInfo's
interface and selects IPv4 traffic, makes fault handler assertions determine a child exit code while the
parent emits complete GTest XML, and gives process_vm_readv's variadic LP64
arguments their declared widths. Results from these different ELFs must remain
supplemental; they cannot replace original baseline case results.

## Hosted kernel migration baselines

Keep one initial outcome per selected case. Use `compare.py` separately for the
native Linux oracle and retries. A migrated run can lose prior passes even when
its total number of passes increases.

```sh
python3 tests/gvisor/migration.py --arch aarch64 --binaries "$BIN_DIR" \
    --plan "$RUN/plan.json" --results "$RUN/results.json" \
    --baseline tests/gvisor/baselines/hosted-hvf-20261212.json \
    --output "$RUN/migration.json"
python3 -B tests/gvisor/migration_test.py
```

For amd64 use `--arch x86_64` and the WHPX baseline. The binary input can also
be a tar archive containing `bin/*_test`. Output paths must be new. Omit
`--baseline` to freeze a full local record. Add `--compact` when publishing a
baseline without raw results. Each suite's codes follow sorted case IDs. The
selection digest binds the IDs to the suite names and ELF digests.

The comparator rejects incomplete or duplicated results, differing ABIs,
changed binaries, changed case selections and any lost pass, including a skip.
Review changed configuration fields before attributing differences to code.
A matching historical record verifies the archived inputs only. Run the same
cases on the target build for a migration verdict.
