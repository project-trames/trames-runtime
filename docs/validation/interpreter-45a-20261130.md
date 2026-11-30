# Interpreter 4.5A — one erased dispatcher

[Provider lifetime, pure-tail invariant, existing checked path and costs](../architecture/interpreter-erased-dispatch.md).
Base Runtime `c4eb470328ec5a281f4a30ba136fbb0e37a3611c`. One State and 64 static
handler table across Memory/View, with four cold provider callbacks. Pure tails
keep direct const-tag execution using a valid ZST provider. No guest RAM pointer,
Rust CPU reference, stronger permission policy or memory fence is introduced.

## Matched text proof

Current same seven-case default-feature host-cost harness and dependencies, with
only trames-interpreter replaced by exact `git archive cc7a3203` source, build
without compatibility shims on Apple and Linux. This normalized preplan baseline
avoids attributing newer memory/JIT/harness changes to interpreter text. All
three ELFs are frozen and hashed. This is a counterfactual size control, not an
old physical-device product or speed sample.

| Host | Old preplan / current deps | Phase baseline | Candidate | Phase reduction | Cumulative |
| --- | --- | --- | --- | --- | --- |
| Apple | 1,213,284B | 1,302,756B | 1,268,900B | 33,856B | 55,616B |
| Linux | 1,237,404B | 1,331,564B | 1,298,332B | 33,232B | 60,928B |

Both satisfy strict **<65,536B**, both still miss desired **<51,200B**. Do not
claim 45% reduction in whole ELF or compare different feature profiles. Four
vtable pointers/provider32B; State adds one8B stack pointer; one512B ALL replaces
provider-specialized tables. Dynamic checked/credit-drain code still has provider
specialization and adds indirect cold calls, motivating 4.5B.

## Four-cohort runtime evidence

36 fresh processes: Linux native/base/candidate micro+gzip and Apple native/base/
candidate micro, four alternating cohorts. Same physical Apple host (Linux4KiB
Lima VM CPU2 pinned), actual software interpreter on both hosts. No builder/test
runs overlap either host timers. Seven workloads, four modes, five samples after
warmup. Gzip discards only first of four/process; both output hashes/bytes match.
Apple application gzip/device timing is not claimed.

| Input | Base ms | Candidate ms | Gain | Candidate/native |
| --- | --- | --- | --- | --- |
| 919,304B | 385.311 | 383.227 | 1.005x | 10.756x |
| 3,677,216B | 1534.614 | 1529.254 | 1.004x | 11.291x |

| Host / mode | Neutral gain | Two-block gain | Stream gain |
| --- | --- | --- | --- |
| apple / serial | 1.036x | 0.930x | 0.999x |
| apple / private | 0.993x | 0.985x | 0.994x |
| apple / guarded | 0.803x | 0.651x | 0.798x |
| apple / readonly | 0.826x | 0.875x | 0.895x |
| linux / serial | 0.966x | 0.991x | 0.970x |
| linux / private | 1.062x | 0.995x | 1.061x |
| linux / guarded | 0.788x | 0.798x | 0.820x |
| linux / readonly | 0.833x | 0.843x | 0.834x |

All negative cells (retained enabled, cause not assigned from timing alone):

- linux guarded integer-33: -3.34% speed, 3.707x native.
- linux readonly integer-33: -1.30% speed, 3.580x native.
- linux serial memory-hot: -6.77% speed, 26.829x native.
- linux guarded memory-hot: -17.81% speed, 110.837x native.
- linux readonly memory-hot: -14.13% speed, 117.976x native.
- linux serial memory-neutral: -3.39% speed, 24.845x native.
- linux guarded memory-neutral: -21.24% speed, 109.835x native.
- linux readonly memory-neutral: -16.71% speed, 114.268x native.
- linux serial memory-two-blocks: -0.93% speed, 47.036x native.
- linux guarded memory-two-blocks: -20.19% speed, 269.766x native.
- linux private memory-two-blocks: -0.48% speed, 46.884x native.
- linux readonly memory-two-blocks: -15.74% speed, 278.282x native.
- linux serial cold-registers: -1.25% speed, 41.082x native.
- linux guarded cold-registers: -12.01% speed, 66.069x native.
- linux readonly cold-registers: -15.71% speed, 76.476x native.
- linux serial pointer-windows: -11.72% speed, 46.293x native.
- linux guarded pointer-windows: -14.48% speed, 95.629x native.
- linux private pointer-windows: -12.10% speed, 41.729x native.
- linux readonly pointer-windows: -12.45% speed, 108.262x native.
- linux serial memory-stream-512k: -3.00% speed, 27.006x native.
- linux guarded memory-stream-512k: -17.97% speed, 110.475x native.
- linux readonly memory-stream-512k: -16.63% speed, 125.397x native.
- apple serial integer-33: -4.39% speed, 3.724x native.
- apple guarded integer-33: -0.82% speed, 3.702x native.
- apple private integer-33: -2.76% speed, 3.772x native.
- apple readonly integer-33: -1.55% speed, 3.705x native.
- apple serial memory-hot: -1.40% speed, 7.974x native.
- apple guarded memory-hot: -18.68% speed, 32.168x native.
- apple readonly memory-hot: -18.08% speed, 36.302x native.
- apple guarded memory-neutral: -19.67% speed, 104.780x native.
- apple private memory-neutral: -0.66% speed, 24.845x native.
- apple readonly memory-neutral: -17.42% speed, 111.915x native.
- apple serial memory-two-blocks: -6.99% speed, 49.725x native.
- apple guarded memory-two-blocks: -34.94% speed, 262.311x native.
- apple private memory-two-blocks: -1.54% speed, 46.970x native.
- apple readonly memory-two-blocks: -12.51% speed, 262.613x native.
- apple serial cold-registers: -2.79% speed, 42.407x native.
- apple guarded cold-registers: -9.33% speed, 64.014x native.
- apple private cold-registers: -3.71% speed, 43.298x native.
- apple readonly cold-registers: -8.18% speed, 74.290x native.
- apple serial pointer-windows: -0.95% speed, 44.030x native.
- apple guarded pointer-windows: -17.34% speed, 97.068x native.
- apple private pointer-windows: -6.91% speed, 37.627x native.
- apple readonly pointer-windows: -14.50% speed, 115.647x native.
- apple serial memory-stream-512k: -0.14% speed, 27.473x native.
- apple guarded memory-stream-512k: -20.20% speed, 107.247x native.
- apple private memory-stream-512k: -0.60% speed, 27.534x native.
- apple readonly memory-stream-512k: -10.48% speed, 117.474x native.

Raw per-process medians/all samples and CPU/RSS are in comparison/micro/gzip/costs
receipts. Native memory-hot multimodality is retained, not credited to dispatcher.
Checked/Readonly zero regression and gzip8.5–9.5x remain measured goals, not proof
from the text win. Keep the implementation enabled and proceed to 4.5B.

## Validation and correction

Both hosts84 interpreter units plus integrations2+1+2 pass, including millions of
tail transfers on small host stacks. New cross-provider test warms one Engine
with Memory and borrowed Views, exact and fast traces, then destroys/replaces the
provider. Apple fallback differential154 and real Linux native differential159
pass. Both-host release all-target strict lint, iPad FFI/Mac/Linux product release
checks, Android-core interpreter host release build and device/simulator iOS
interpreter release checks pass. No mobile install or device performance claim.

The boundary caught a 3.5D test-only reference to native-only
NATIVE_THREAD_SANITIZER in the default-feature fallback build. Added the matching
feature cfg; initial Apple compile failures and corrected154 run retained. The
previous D reuse claim was inadequate for that changed fixture and is explicitly
corrected in D's receipt. No measured D ELF or production JIT instruction changed.

Existing core interpreter CPU flags remain. Dispatcher sharing is unconditional,
so full rollback uses the paired Runtime/product pin. No disk/guest ABI migration,
extra runtime flag, coordinator or ordinary access counter. 4.5C's unleased
shared-pointer cache remains subject to actual atomic/callback/page-lifetime proof.

[Raw samples, source/ELF hashes, failures, build/lint/target logs and scripts](interpreter-45a-20261130/manifest.json).

Linux owned tail symbol audit (aliases count once by address): [{'arm': 'base', 'symbols': 164, 'unique_addresses': 162, 'unique_bytes': 70868}, {'arm': 'candidate', 'symbols': 82, 'unique_addresses': 82, 'unique_bytes': 36264}]. This excludes remaining generic cold dispatch and full ELF dependencies.
