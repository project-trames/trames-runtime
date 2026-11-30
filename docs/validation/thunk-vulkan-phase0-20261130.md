# Thunk / Vulkan Phase 0 — 2026-11-30

Continues Runtime `d4f5faf7`. This phase removes default native-entry clock
reads, repeated immutable driver queries / extension table construction,
per-fence transport calls and the uncontended availability RMW. Later thunk,
memory and VFS phases remain pending; no end-to-end graphics speedup is claimed.

## Implementation and switches

- `TRAMES_NATIVE_TIMING=1|true|on` enables native diagnostics; default false.
  `Registry::set_timing` also supports embedders and isolated tests. Call,
  fallback, authorization and byte counters retain their original semantics.
  The exact executable-page validation cache has 256 folded slots, retaining
  the original page identity, permission and code-revision checks.
- Guest ICD caches immutable auxv and trace-option results. Guest process
  `TRAMES_VULKAN_BATCH_RESET=0` and `TRAMES_VULKAN_WAIT_BACKOFF=0` restore the
  original reset and wait policies. Options are sampled on first use. Trace
  presence keeps its original meaning, including a present value `0`.
- Bridge capability bit 8 advertises batched operation 50. Single resets keep
  their original allocation-free host path; old guests keep count zero and new
  guests fall back on old hosts. Larger arrays use at most 65,536 fences per
  transport call, avoiding a new API count limit. Each batch resolves every
  fence before its one driver reset. Existing per-object submission counts
  replace repeated pending-vector scans; the original submission owns that
  count until retirement. No graph scan is added to reset or submission.
- Non-callback fence, timeline and query waits use existing guest nanosleep:
  20us, 40us, 80us, ... capped at 1ms, with finite sleeps clipped to remaining
  timeout. No busy spin or new worker / coordination thread is introduced.
- Immutable properties, features, queue descriptions and memory types belong
  to their original instance / physical handle. Selected Backend and Device
  references avoid cache lookup locks and Arc increments on steady queries.
  Core formats use OnceLock slots; extended formats use a physical-object map.
  External-host buffer usage results use bounded packed relaxed atomic words:
  key and result cannot tear; eviction can repeat an immutable query.
  Device extension tables and instance query / surface tables load once.
  Dynamic heap budgets remain live. Optional pNext host-image-copy array and
  FormatProperties3 queries still use their original driver paths; these are
  explicit incomplete coverage of the plan's broad "all properties" wording.
- Host process `TRAMES_VULKAN_QUIET_UNLOCK=0` restores the original availability
  RMW. Default-on AArch64 contexts use the existing subscription bit with an
  explicit RCsc LDAR after releasing the original mutex. Other architectures
  retain the original RMW handshake. No extra lock, counter or hot DMB is added.

Host process options configure the Runtime; ICD options configure the original
Linux guest process environment. They are distinct from per-environment CPU
`[flags]` entries. The options are cached rather than read on every operation.

## Wait protocol and architecture conditions

Wait registration publishes the original interest under the existing listener
mutex and then executes a full fence, before the existing mutex retry. Unlock
releases the resource mutex before observing interest with LDAR. ARM's RCsc
release-store to acquire-load ordering and the registration DMB close the
store-buffering cycle: both sides cannot miss each other. Unsubscription still
uses the original listener mutex and removes only the original interest.

This is an AArch64 hardware / compiled-code argument, not a claim that portable
Rust acquire/release alone excludes store buffering. Rust Acquire can lower to
RCpc LDAPR on Apple CPUs; disassembly caught that case before delivery. The
load is deliberately explicit assembly over the aligned original AtomicUsize;
its compiler fence preserves unlock/load placement. It transfers no Rust data
payload: the original resource mutex still owns synchronization. The compiled
quiet branch contains LDAR, without availability RMW or hardware DMB. Actual
completion notification / last-Arc drops retain their original atomics/fences.

The ordering follows the primary ARM model's `bob` release/acquire rule and
full-barrier rules in [aarch64hwreqs.cat](https://raw.githubusercontent.com/herd/herdtools7/master/herd/libdir/aarch64hwreqs.cat),
used by [aarch64.cat](https://raw.githubusercontent.com/herd/herdtools7/master/herd/libdir/aarch64.cat).
Tests and TSan exercise registrations and object lifetime; they do not prove a
weak-memory litmus or instrument the raw LDAR itself. Supported builds here are
Apple and Linux AArch64 with their original release mutex implementations.

## Validation

- Apple: accel 41, shared 37 and Vulkan 68 unit tests pass. Linux: 41, 37 and
  69 pass respectively. Strict all-target Clippy passes on both hosts.
- A 20,000-round concurrent subscribe/retry/unlock regression passes on both
  hosts and with instrumented Linux std + C compiler-builtins under TSan.
  Existing wake-after-unlock, independent-context and retirement cases pass.
- Apple M6 original patched MoltenVK adapter: 17 explicitly selected native GPU
  tests pass serially. Linux lavapipe explicitly runs the new reset/cache case;
  no zero-selected-test result is counted. Tests cover batch failure without
  earlier resets, single legacy wire, pending rejection, direct property parity,
  instance cache identity and concurrent packed-cache collisions.
- Native Linux ICD-source tests cover cached gates/options, incompatible ABI,
  8-fence one-call reset, 65,537-fence two-call reset, legacy / disabled paths,
  single-call no-allocation transport, clipped timeout, timeline and max delay.
  With a simulated 50us completion, adaptive sleep reaches 60us versus 1ms;
  this is a deterministic scheduling regression, not real GPU latency evidence.
- Actual AArch64 musl ICD builds with the verified Alpine libc and original
  SONAME, then passes metadata/source/binary consistency checks. iOS device
  and simulator Rust targets pass using the installed Xcode SDKs. Product
  pairing/build receipts are recorded separately when the new pin is installed.

The original native test suite aborts when its driver tests run concurrently
(`Unable to load enumerate_physical_devices`). The same failure was reproduced
on unchanged `d4f5faf7`; serial tests pass. It is retained as an existing native
harness/driver concurrency limitation, not hidden by a production global lock.
The first iOS check selected Command Line Tools; setting DEVELOPER_DIR to the
installed Xcode resolved the missing SDK setup failure. A copied Apple benchmark
executable was SIGKILLed despite passing codesign verification; replacing the
same bytes with a fresh inode resolved execution. Failed setup runs are not
passing receipts.

## Four-cycle measurements and costs

Matched release baseline is `d4f5faf7`, on the same Apple M6 with its AArch64
Linux VM. Builds and tests stop before measurements; hosts run sequentially.
The standalone examples retain output checks. Ratios below are median baseline
ns / median candidate ns; values below 1 are regressions.

| Case | Apple | Linux VM |
| --- | ---: | ---: |
| native 8-byte memset entry | 1.849x | 2.400x |
| uncontended Context | 0.962x | 1.057x |
| normalized physical properties (op 4) | 0.902x | 1.468x |
| memory properties (op 5) | 1.054x | 17.447x |
| features (op 7) | 1.044x | 1.019x |
| physical initialization | 0.910x | 1.004x |

Native entry falls from 46.30ns to 25.04ns on Apple and 60.05ns to 25.02ns in
Linux; enabling diagnostics costs 50.51ns / 57.97ns. Steady property calls still
pay their original packet, guest permission, normalization and output work.
An initial implementation regressed Apple property queries about 3–4% because
it acquired the instance cache mutex / Arc on every query; direct retained
references remove that work. Final short Apple measurements remain noisy:
identical property code measured 128.19ns with quiet unlock selected versus
110.18ns with its rollback selected (the property path does not use that option).
Thus the table records the regression without assigning all of it to caching.
The 0.2–0.5ns Context differences and initialization variance do not establish
an application-level gain. Initial and final cohorts remain separate evidence.

Additional overhead is explicit:

- Registry grows 6,896B → 22,264B: +15,368B per registry, predominantly the
  64 → 256 exact-validation slots. This trades worker memory for fewer aliases.
- Physical inline storage is 8,144B Apple / 6,656B Linux, plus 824B original
  property wire bytes and 96B / 24B queue data in these drivers: 9,064B / 7,504B
  before Arc / map allocator overhead. Extended-format entries allocate lazily.
  Full Device size is 3,952B; its full NativeCommands table is 888B / 872B.
- Initial cache filling and function-table resolution move driver work to
  creation. Optional extended formats pay an object-local map mutex on query.
  Common format / import hits and selected property queries add no such lock.
- Adaptive waits can perform about six extra early polls / nanosleeps before
  reaching 1ms for long work; they trade that cost for short-completion latency.
  Real guest/syscall and GPU timing still need the later integrated acceptance.
- Multi-fence reset allocates bounded owned ID / Rc / raw lists. Single reset
  remains allocation-free. No host pointer into mutable guest arrays is retained.

[Receipts](thunk-vulkan-phase0-20261130/manifest.json) retain raw cohorts, source
and ELF hashes, build / test logs and the emitted unlock body. Unchanged CPU,
network and application acceptance is reused; later phases remain ordered work.
