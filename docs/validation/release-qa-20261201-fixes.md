# Release QA focused fixes, 2026-12-01

This records validated fixes from the discovery round. The cross-product final
round and performance gate remain outstanding; this is not a release pass.

## Production changes

- Accept the original compact Wayland Vulkan surface packets (operations 110/111,
  16–128 bytes with complete FD words) through the existing socket/OFD permission
  checks. The fixed-size-only check rejected actual 32/40-byte ICD requests.
- Return Linux EINVAL for a nonleader `pidfd_open` without `PIDFD_THREAD`, while
  retaining leader, missing-task and supported thread-flag behavior.
- Execute bounded, closed LL/SC windows on already-admitted raw CPU RAM. Their
  exact operand uses a `DirectPage`, retaining the original raw write grant,
  alignment and permissions. No helper runs between LR and SC. This fixes the
  original musl semaphore cleanup loop at PC `0x700000065730`; no extra lock,
  coordinator, ordinary-memory fence or guest race result was introduced.
- Resolve an original retained volatile mount root from that mount's identity.
  A devpts instance root is not in the process pseudo cache. Disk-backed resumed
  operations previously lost this operand and returned EOPNOTSUPP.
- Identify already-loaded static musl codec images using the native loader's
  ELF64 program headers when `dladdr` has no result. This only examines native
  loader metadata and the original native function address, never guest ELF.
- Notify executable-file observers through their existing object-scoped code
  epochs, and include the original page source's byte revision in decode-page
  tokens. Both tokens must change: changing only the global token still reused
  stale decoded instructions after `pwrite` to an RX/RW memfd alias. Initial
  materialization and writes to unrelated data files do not fake code writes.
- Return from zero-length native `memset` without checking its destination,
  matching the original routine's no-access branch. A nonempty operation at
  the same unmapped address still faults.
- Deliver ICMP requests addressed to the virtual gateway to that gateway even
  when the request has a routed reply record. Previously an IPv6 request could
  incorrectly attempt native host egress to `fd00::1` and return ENETUNREACH.
- Publish the existing bounded-slice scheduling hint when a deferred structural
  operation completes, including completion before wait publication. Waking
  only sleeping workers starved an exec continuation while all slots executed
  unrelated signalfd readers. Image readiness also uses the existing atomic
  subscription handshake rather than a mutex-only notification contract.
- Track only cache slots that actually own native links when invalidating code.
  Clearing every allocated slot in the 32,768-entry cache dominated cold Node
  startup. The bounded index retains membership across eviction/reuse, and the
  complete native target tables, IBTC and linked-node metadata still invalidate.

## Test and harness changes

Counter-dependent JIT differential tests explicitly enable statistics. The
production option remains unchanged. The seccomp conformance fixture observes
handler progress across bounded epochs shared with its busy peer, retaining all
signal-frame, register and executor-ownership assertions.

The gVisor adapter labels the actual interpreter/software-JIT executor. The
original `mmap_eternal` workload has over three million map/unmap iterations;
its upstream source explicitly documents runs over 900 seconds. Its watchdog
is now 1,800 seconds. A shorter timeout remains incomplete coverage, not proof
of a memory leak. No upstream workload or assertion was changed.

## Focused validation

- Apple memory/native-code: 357 passed, 3 ignored.
- JIT differential suite: 159 passed; extended guarded/raw four-worker exclusive
  updates and the exact musl address regressions also passed.
- Apple and Linux focused pidfd and live Wayland-authentication tests passed.
- Apple all-feature VFS: 1,326 passed, 2 ignored; Linux: 1,335 passed, 2 ignored.
- GNU and static-musl stream codec tests: 6 each passed; Apple: 5 passed.
- Apple seccomp handler-progress regression passed.
- Original Node 24 JavaScript again returns `3` and exits successfully on JIT.
- Original mmap integration passed on memory/disk stores, including executable
  file aliases and `pwrite` invalidation; memory-budget integration passed with
  1/4 CPUs. Devices, namespaces, terminal memory/disk, SMP, full musl and Vulkan
  compute focused integration passed.
- Apple and Linux completed-checkpoint scheduling, IPv4/IPv6 gateway echo and
  zero-length native fill regressions passed. Original accelerator, virtual
  network, Linux compatibility, C ABI embedding, cgroups and Docker exec/storage
  focused integrations passed, with their original guest applications.
- Sparse JIT invalidation: 162 unit tests and 159 differential checks passed.
  Node/code-server version startup fell from about 24 to 13 seconds in diagnostic
  observations; this is not a qualified performance cohort. The default ten-second
  parent/child handshake still failed, including a one-CPU control.
- Original KVM `Signalfd.ReadDuringExecveInOtherProcess` passed in 2.639 seconds
  with the nondiagnostic candidate; prior 300-second attempts timed out.
- Original KVM gVisor focused set: all 11 prior failures passed, including six
  PTY cases and the pidfd case. Mount/ownership fixture corrections contributed
  to this set and are not all attributed to production changes.
- iPad simulator original Wayland windows, SHM, editor, IME, vkcube and vkmark
  acceptance passed. Simulator Metal completion is not a physical-device result.

Evidence is retained in the owning iPad workspace under
`target/release-qa-20261201/` and
`target/local-ci/io/release-qa-20261201/`, including original failed attempts,
frozen candidate identities and the simulator xcresult. Linux code-server and
remaining long/concurrent cases are tracked separately and are not claimed as
passing here.


Owner checkpoint, 2026-12-02: further handshake investigation is paused. New
page-scoped HardwareRange borrow hooks and sparse write-publication refresh
passed Apple/Linux memory regressions and 42 real KVM checks. The strict KVM
browser still passes open/reopen/disk edit but fails terminal execution; its
parent/child handshake passed the original ten-second allowance at about 6.45s.
Standalone original shell-environment and node-pty one-shot/interactive probes
passed; this does not establish full VS Code acceptance.

Host exec now accepts the standalone CLI's optional user wire field and uses
validated guest account IDs; unknown non-root accounts do not inherit the root
fallback. Seven Host tests passed on both platforms. Initial Apple socket-bind
failures were sandbox EPERM; unchanged tests passed with ordinary local socket
permissions. The frozen Mac build passed all 51 original controls operations,
including live binary transfers, 64MiB round trips, denials, cancellation and
timeouts.

The 48K-cache/2M-fault-site JIT candidate passed 164 unit and 159 differential
checks but still failed the unchanged ten-second handshake, with about 232MiB
additional peak RSS in a resource-only comparison. It was not adopted. Both
actual and isolated sources were checked to retain the original 32K/1M settings.
The owner subsequently requested a current-state checkpoint commit and paired
product pins. The final full round remains pending. Product candidate/source locations are detailed in the
owning workspace's progress document and WORK-STATE.md. All current QA jobs ended.

The checkpoint preserves the tested default 32K native cache and 1M recovery
slots. Temporary instrumentation and the rejected capacity/age experiments are
excluded. Existing whole-workspace formatting checks still report differences;
an unchanged HEAD allocator file reproduces baseline formatting drift. This
checkpoint does not include a broad formatting rewrite or claim that CI is green.

The current-state integration also corrects the host execution guard's test
filter: it reuses the existing production-source extractor instead of assuming
all test modules have one inline name. All production boundary assertions remain
unchanged. The complete runtime boundary script passed; a negative-production
callback remains visible after fixture extraction.
