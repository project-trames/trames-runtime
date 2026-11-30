# Memory acceleration Phase 1 — 2026-11-30

Continues baseline Runtime `4a2e572d`. Physical anonymous slots are independent of
4KiB CPU protection. Software-bounded native pages reuse interpreter admission;
protected aliases remain a separate capability. Both startup switches default on:
`TRAMES_MEMORY_ANONYMOUS_WINDOWS` and `TRAMES_MEMORY_DIRECT_EXPORTS` (0/false/off
restore legacy behavior). They are process-wide host environment configuration,
cached on first use, rather than per-VM manifest flags.

## Implementation and boundaries

Lazy anonymous materialization uses the existing bounded mmu::Pool even when
Lazy::available is false on Apple 16KiB, and in builds without native-code. Pool
VA/allocation failure still selects the existing heap fallback. Disabling window
expansion restores original eligibility: native-code plus available 4KiB aliases.
No hardware guest storage or executable anonymous range enters this path.

`DirectPage` is distinct from protected `NativePage`, with no conversion back.
`cpu_direct_page` and exact-length direct span methods compose interpreter_page
qualification: permission, ownership, backing/error, write charge, hardware and
existing userfault/pressure boundaries. Scalar BiasTlb and proven region/affine
spans use these methods. NativeOperand, MOPS and exclusive aliases retain the
original protected page/span methods. Existing custom providers inherit their
legacy protected exports through default trait methods.

Hardware-only export tests continue declining software-only 16KiB permission
groups. The raw unsafe NativeOperand::alias API keeps its protected-source caller
contract; it does not globally inspect/validate arbitrary integer pointers.
Controlled call sites continue using certified protected APIs, without another
pointer registry lookup on ordinary accesses.

Writable, unmaterialized ZERO reads are unstable across later write export.
View direct export retains the legacy protected path for that case. Serial
interpreter/native admission share one resolved-page helper; native write spans
publish data revision before the first possible store, while interpreter admission
keeps its existing canonical publication. No extra address conversion, global
algorithm lock, ordinary load/store barrier or per-store counter is introduced.
The existing CPU loan/region synchronization and shared-page paths are retained.

Small eagerly described mappings (<=64KiB) can still contain separate heap/zero
allocations; scalar direct export works, and spans decline actual fragmentation.
This phase targets range-lazy heap mappings. Optional 16KiB hardware-group Lazy
promotion is not implemented: single 4KiB permissions must never mprotect live
neighbors. Software capability supplies the intended fast bounded path.

## B1 results and rollback

Four complete B1–B5 cohorts and all eight original fixed-work example runs pass,
using the frozen Phase-0 workloads. Apple host granule is 16,384; Linux is 4,096.

| Resident lazy anonymous path | Apple before → after | Linux before → after |
| --- | ---: | ---: |
| Interpreter software exports | 4,096 → 4,096 | 4,096 → 4,096 |
| New bounded native exports | protected fallback 0 → 4,096 | 4,096 → 4,096 |
| Protected native aliases | 0 → 0 | 4,096 → 4,096 |
| 8MiB private_run qualified bytes | 0 → 8,388,608 | 8,388,608 → 8,388,608 |
| Actual copy callbacks | 2,048 → 8 | 8 → 8 |
| Longest compatible run | 0 → 1MiB | 1MiB → 1MiB |

The >=99% resident private software-native qualification and mapped-run goal is
met on the measured Apple case. Callback count is not a 256x application or
memory-bandwidth speedup claim. With windows off, Apple raw copy returns to 2,048
callbacks while bounded software export remains 100%. With direct exports off,
bounded native export returns to zero while copy remains eight callbacks. Both
off reproduce both legacy metrics. Linux native-code legacy eligibility already
uses windows/protected exports, so these rollbacks preserve its original path.

The new 64KiB raw-copy regression also passes **without native-code** on Apple
and Linux, with one actual callback. A host-independent 16KiB slot-accounting
regression retains all four 4KiB owners, retires only after the last one, preserves
a live adjacent host group and exercises reuse before a second retirement.
ReadOnly/COW, write revision, holes and ZERO pointer stability regressions pass.

## Cost and remaining work

Apple B3 random 8MiB scalar reads regress from 51.069 to 46.113 M reads/s (1 worker)
and 66.036 to 63.011 (4 workers) across phase baselines. Same-binary alternating
window-on/off cohorts isolate the allocation policy: 45.850 vs 50.734 M reads/s
(0.904x) and 62.939 vs 64.165 (0.981x). Linux control is 0.993x/1.004x with identical
legacy allocation. Mapped storage's extra owner/offset indirection and changed
locality are plausible contributors (source-based inference). Keep the planned
optimization enabled; Phases 2/3 address repeated lookup and this TLB miss path.
No improvement is claimed for the still-pending B2/B3/B4 targets.

Other B2/B4 medians stay within about 1% of their baselines. All original scalar/
typed-native/readonly examples retain raw three-repeat samples and unchanged
checksums; individual old/new medians vary from 0.914x to 1.233x across hosts,
workloads and modes. This phase does not attribute those broad variations to
native direct export (many example paths do not call it). Actual physical
reclamation continues passing on both hosts with unchanged retained-granule
resident counts.

A physical window reserves 1MiB VA, so sparse mapped slots can cost more VA and
host-granule padding than scattered heap objects. One live 4KiB slot can retain
an Apple 16KiB group; existing 32GiB VA budgeting and heap fallback remain.
The pool/space handles add two cold fields to interpreter-only anonymous state;
no scalar-access state is added. Window creation/release uses existing object
locks, never an algorithm-wide native lock. Startup flag checks occur at new-page
or page-export admission, not ordinary generated loads/stores. B1 diagnostics
explicitly probe protected aliases; production bounded JIT paths can avoid those
extra alias reservations by using kernel/heap direct loans.

## Verification

Apple memory: 307 unit passes/3 ignored plus 6 integration passes; Linux: 311/3
plus 6. Interpreter: 83 each. Linux explicit native JIT: 136 unit passes/4 manual
ignores and 159 statistics-enabled differential passes; Apple fallback 154.
Strict library Clippy and production-default memory builds pass. Locked FFI,
Mac, Linux, Android product and iOS device/simulator checks pass. Full CPU/guest
instruction semantics are compared by existing differential suites; no unchanged
network/GPU/shader acceptance is repeated. Receipt archives preserve samples,
rollbacks, artifact hashes, configuration and source fingerprints.
