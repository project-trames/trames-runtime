# Interpreter 4.5B — const-tag checked callbacks and shared cold arithmetic

[Actual callback/tag mapping, original checked CodePage path and lifetime proof](../architecture/interpreter-checked-callbacks.md).
One global ALL table remains. Fifteen const-tag provider callbacks remove the
extra dynamic-tag switch on checked execution. Exact-credit drain reuses those
same bodies; pure cold arithmetic has one provider-free switch. Added120B/provider
vtable, no extra hot pure call, second CHECKED table, byte loan or permission policy.

The proposed CHECKED table was unnecessary for data=None: CodePage.fast_memory
already keys checked packing. data=Some declined pages can still double-expand;
that distinct gap is not hidden by this delivery.

## Four-cohort fixed work

Same seven-case harness as4.5A, same production dependencies/options, four
alternating cohorts/36 fresh processes. Actual interpreter both hosts, Linux4KiB
VM CPU2 pinned on same physical Apple host. No builds/tests overlap timers.
Output bytes/SHA agree; gzip first of four/process discarded. All samples retained.
No physical device or Apple application gzip measurement is claimed.

| Gzip input | Base ms | Candidate ms | Gain | Candidate/native |
| --- | --- | --- | --- | --- |
| 919,304B | 383.396 | 383.183 | 1.001x | 10.835x |
| 3,677,216B | 1533.557 | 1524.342 | 1.006x | 11.286x |

| Host / mode | Neutral gain | Two-block gain | Stream gain |
| --- | --- | --- | --- |
| apple / serial | 1.002x | 0.991x | 0.897x |
| apple / private | 0.995x | 0.967x | 1.013x |
| apple / guarded | 1.129x | 1.378x | 1.092x |
| apple / readonly | 1.060x | 1.079x | 1.116x |
| linux / serial | 1.006x | 0.994x | 0.990x |
| linux / private | 0.999x | 1.012x | 1.019x |
| linux / guarded | 1.054x | 0.992x | 1.068x |
| linux / readonly | 1.059x | 1.036x | 1.117x |

All negative cells, retained enabled (speed delta, not elapsed delta):

- linux guarded integer-33: -1.37%, 3.566x native.
- linux readonly integer-33: -0.69%, 3.543x native.
- linux serial memory-hot: -7.76%, 28.657x native.
- linux guarded memory-hot: -1.39%, 113.737x native.
- linux private memory-neutral: -0.08%, 25.256x native.
- linux serial memory-two-blocks: -0.56%, 47.193x native.
- linux guarded memory-two-blocks: -0.76%, 251.187x native.
- linux private cold-registers: -0.66%, 40.178x native.
- linux serial pointer-windows: -0.09%, 44.612x native.
- linux serial memory-stream-512k: -1.04%, 26.471x native.
- apple private memory-neutral: -0.47%, 24.457x native.
- apple serial memory-two-blocks: -0.87%, 49.701x native.
- apple private memory-two-blocks: -3.26%, 48.012x native.
- apple readonly cold-registers: -3.46%, 75.063x native.
- apple serial pointer-windows: -9.51%, 47.971x native.
- apple private pointer-windows: -0.39%, 35.779x native.
- apple serial memory-stream-512k: -10.34%, 30.646x native.

These are matched4.5B-vs4.5A cohorts, not compounded gains versus older phases.
Checked/shared zero regression remains missed wherever a negative cell is listed;
gzip8.5–9.5x remains an objective, not implied by text or some micro gains. Code
layout/indirect-call costs are real possible contributors, not a proved physical
cause of every cell's timing. Original hot native multimodality remains diagnostic.

## Size, cost and validation

| Host | Baseline text | Candidate text | Phase change | Cumulative vs normalized preplan |
| --- | --- | --- | --- | --- |
| apple | 1,268,900B | 1,264,996B | -3,904B | 51,712B |
| linux | 1,298,332B | 1,289,100B | -9,232B | 51,696B |

Preplan control is exact cc7a3203 interpreter/current other dependencies and same
harness as4.5A (no shim). Both cumulative deltas remain below64KiB; desired50KiB
is separately assessed by the values above. Linked text is not JIT RX-cache size.
Provider vtable is now152B instead of32B; all are immutable cold function pointers.
One indirect checked call remains. Process CPU/RSS (including fixture/setup) are
archived in costs.json; they are not exact vtable allocation attribution.

Both hosts84 interpreter units+integrations2+1+2 pass, including small-stack
millions of tail transfers. Full Apple fallback154 and real Linux native159
differentials, strict release all-target lints and iOS device/simulator interpreter
release checks pass. iPad FFI and Android-core host interpreter consumers checked/
built. Mac/HVF and Linux/KVM products also check but do **not instantiate this
interpreter**; their cached success is compatibility/reuse evidence only, not
another validation of the changed dispatcher. Earlier4.5A product scope is the
same. No install/device acceptance claim. Initial/intermediate logs retained.

Existing CPU flags remain. No new fine flag; full structural rollback uses paired
Runtime/product pins. Coarse data-TLB/extension/fusion options retain their original
semantics. Next optional4.5C assessment records the unresolved unleased shared
atomic/lifetime contract, then proceed to Vulkan/Thunk rather than mislabeling it.

[Raw samples, source/ELF hashes, costs, target/lint/differential logs and scripts](interpreter-45b-20261130/manifest.json).
