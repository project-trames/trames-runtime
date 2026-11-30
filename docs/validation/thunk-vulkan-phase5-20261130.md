# Thunk / Vulkan Phase 5 — 2026-11-30

Continues Runtime `2b952132`. Default-on environment flag
`native_stub_fusion` controls reached interpreter stub prefixes, software native
RET completion and synchronous calls within a worker CPU fragment. iPad FFI and
Android wire the flag explicitly; hardware backends retain their default hooks.

## CPU and memory boundaries

The input calls JIT `Session::invalidate()` code-cache invalidation. Its actual
owner, `trames-jit/src/session.rs`, retires operand loans, shared write ownership
and span biases. Removing this lifetime boundary would leave borrowed pointers
across Registry/Vulkan memory effects. The HLT-local traversal is redundant:
`run_borrowed` already owns a `Session::Borrow` whose Drop retires all these loans
before returning to the worker; standalone Cache tests establish the same guard.
This round removes the redundant terminal traversal and retains that one RAII
retirement, including faults and unwind. Ordinary JIT epoch checks are unchanged.

Interpreter pages mark the three MOVs after reaching the HLT of a standard stub.
All four original words must already have the current same-page generation;
there is no speculative instruction fetch. A 16-byte compact row keeps its
original MOV and packs the function into unused immediate bits. Hot dispatch
sets X16/X17 once and advances three original instructions. Exact short tails
execute the original words. Cross-page prefixes retain ordinary dispatch.
Registry still authorizes all five words before effects. No second entry policy
or native permission model is introduced.

On successful nonfallback software returns, the existing HLT completion can
execute the reached `RET X30` with remaining credit. It fetches that word after
native effects: memcpy or mapping changes can replace/revoke the return word.
A declined fetch remains for the ordinary CPU fault path. The target is exactly
ordinary interpreter RET semantics; alignment faults occur on the next fetch.
Stepping and perf/overlap instrumentation preserve their observation boundaries.
Hardware keeps its own exception and BTI behavior through default trait hooks.

The existing JIT three-MOV block is retained. A dedicated five-word JIT terminal
node from the input remains unimplemented; this round applies software RET
completion and removes redundant loan traversal for that backend. The measured
worker benchmark exercises the interpreter and does not establish a JIT-specific
native-roundtrip gain.

## Worker continuation

Synchronous Registry and epoch-authorized Vulkan calls run in one worker CPU
fragment with a reused userfault access scope. Each CPU entry ends its operand
loans before native effects and reborrows on continuation; no Rust CPU/provider
alias crosses the callback. Arguments, native authorization and the original
GPU progress implementation remain authoritative.

Checkpoint/errors and blocked GPU progress are moved to the existing dispatch
without reinvocation. Accepted asynchronous compilation retains its original HLT
retirement. Video/audio retain their established paths. Debugger, perf and native
overlap instrumentation use existing observation boundaries. At most 32 calls
complete before existing worker control/timer checks; finite credit then
continues within that assignment, rather than ending early or minting credit.
There is no new actor, global lock, polling bus or per-guest-store work.

## Validation and cost

Apple/Linux final worker targets each pass **79 cases, 2 manual timings ignored**,
including both instrumented and production paths for GPU wait, accepted compile,
stop/cancel, source checkpoint and native memory faults. Exact multi-call tests
retire 65 Registry calls/390 instructions and 65 GPU queries/585 instructions once.
Interpreter: 83 passes on each host, including reached prefix, exact budget,
code replacement, execute revocation and RET credit checks. Configuration: 49
passes on each host. Explicit Linux native JIT: 136 unit passes/4 manual ignores
and 159 statistics-enabled differential passes; Apple fallback differential: 154.
Strict shared CPU/session/JIT/configuration Clippy passes on both hosts. iOS
device/simulator and locked FFI/Mac/Linux/Android checks pass.

Real GPU acceptance compares the same Phase-3 guest ICD with pre-phase and
candidate runners, both using the patched static MoltenVK build. Ten profiled
pairs (five cases, 1/4 CPUs) preserve compute output/render pixels and call counts:
153/152/153 for default/coherent/template compute, 101/116 for compatible-dynamic/
clear-attachments render. Ten further unprofiled pairs exercise in-fragment calls
and preserve the same outputs. Unchanged shader, command and guest-wire tests
from Phases 1–4 are reused.

| Isolated call workload | Apple off → on, ns/call | Gain | Linux off → on, ns/call | Gain |
| --- | ---: | ---: | ---: | ---: |
| Registry 8-byte memset | 95.311 → 89.352 | 1.067x | 143.488 → 140.862 | 1.019x |
| Vulkan opcode-79 metadata query | 159.837 → 149.433 | 1.070x | 170.597 → 158.378 | 1.077x |

Timings use frozen kernel-conformance programs, one warmup cohort and four
alternating five-cycle cohorts (cycle zero discarded). Each sample verifies
100,000 committed calls and 600,000/900,000 retired instructions. No builder,
GPU acceptance or other test runs during these measurements; Linux precedes
Apple. Comparisons disable/enable the feature in the candidate, rather than
claiming an identical pre-phase executable. The disabled cached stub retains a
small dispatch-to-original-MOV branch. The GPU query uses the real production
Backend metadata path without a native GPU draw or shader workload. These are
host CPU thunk costs, not application/frame-rate or physical iPad measurements.

The input's large native-roundtrip reduction is **not established**: measured
improvements are modest. Registry memory work and CPU loan/translation entry
remain; RET completion adds one post-call execute fetch to preserve code-write
semantics. Scope reuse does not retain CPU operand loans across effects. The
flag stays enabled. CPU remains 1,024 bytes and compact rows remain 16 bytes;
ExecutionOptions gains one bool (13 bytes total). Inline pending/error/progress
state adds transient worker stack bookkeeping, with no new per-call heap
allocation. Existing control/timer checks occur at most every 32 completed calls;
long native bodies can extend their wall-clock interval.

The full worker suite exposed a pre-existing timing-dependent signal fixture.
Its sender spun through a finite global budget and could finish before the
250-microsecond preemption interval. The Phase-4 worker control reproduces the
same `rt_sigtimedwait` result (0 instead of 10). The fixture now explicitly calls
`sched_yield` after sending, preserving all wakeup assertions without relying on
host CPU speed. Production scheduling is unchanged.

The initial explicit native JIT differential command omitted `TRAMES_JIT_STATS=1`.
It failed 43 diagnostic counter assertions with zero counters; the established
statistics-enabled command passes all 159 differential cases. Functional native
unit cases had already passed. The initial iOS cross-check inherited a macOS
SDKROOT; selecting each iOS SDK explicitly fixes both target builds.

An initial runner rebuild also omitted the patched static MoltenVK directory.
Operation tracing identified guest fence-status polls (51) replacing native
completion waits (201): a render case used 116 instead of 101 calls. This is a
build-capability difference, not the phase's CPU performance result. Matched
patched builds are required for final comparisons. The dynamic fallback's extra
calls, syscalls and wait latency remain visible in its archived diagnostic run.
