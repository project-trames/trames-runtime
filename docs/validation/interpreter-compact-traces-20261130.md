# Interpreter Phase 2: compact rows and sequential traces — 2026-11-30

Baseline Runtime `95e25657`. This phase continues the same statically compiled
interpreter. No executable memory, generated host code or second engine is added.
Full application/5–8x-native acceptance remains separate from implementation.

## Implementation

- A single contiguous 34-slot register file contains X0..X30, SP, immutable
  ZERO and write-only SINK. Cold decoding resolves scalar operand roles. Vector
  register 31 remains a vector register. MOVK/BFM retain a separate old-destination
  source; immediate compare operands are never mistaken for register slots.
  Public X-register bounds checks remain. SP consumers and native register-bank
  accessors use the new storage; generated system offsets still derive from
  the owning CPU layout. Architectural state exports omit ZERO/SINK.
- Hot decode rows are exactly 16 bytes, with a u16 generation and direct tag.
  Original words occupy a separate 4KiB cold sidecar. A 1025th row is the page
  sentinel; generation wrap resets every row before reusing generation one.
  The inspected baseline actually used 40-byte rows, rather than the input
  plan's 48–56-byte estimate. Hot rows shrink from 40KiB to 16KiB per cached page;
  the total row/word payload is 20KiB plus the 16-byte sentinel. Pages remain
  lazy and the worker cache retains its existing 128-page bound.
- Preserve-none tails carry CPU, instruction pointer, trace-start pointer,
  state, remaining credit, page generation and three deferred-flag scalars.
  Sequential and untaken-branch paths advance row pointers, compare generation
  and dispatch the stored tag. They perform no per-instruction retirement update,
  credit test, page/alignment test or architectural PC store. Actual taken
  branches settle pointer distance; skipped forward slots never count as retired.
  Address producers and faults compute their reached PC from row position.
- Exact entry with fewer than 1024 credits uses a bounded cold loop over the
  same decoded operations. Larger exact entries slide until a branch/page
  boundary and then drain their final credit. Production scheduling permits
  forward progress until a backedge/external target/sentinel, bounded by 1023
  extra instructions; zero credit executes nothing. Public `run_slice`/`run`
  remain exact, and debugger/finite worker quotas and active perf pacing override
  cooperative scheduling.
  Default-on `interpreter_cooperative` is an environment flag.
- The existing worker quantum is already 65,536 and uses saturating credit
  subtraction. It needs no new polling, worker, service thread or synchronization.

## Validation and compiler conditions

Apple and Linux pass 66 interpreter unit tests, two register-state tests and both
256KiB-stack six-million-transition cases. The expanded comparisons exercise
all data widths with both short exact credit and 1024/2048 fast entries, scalar
SP/ZERO/SINK roles, both conditional-select outcomes, immediate/bitfield old
destinations, warm rows and fallback/fault publication. Added trace tests cover
1023/1024/1025 credits, long loops, page-end fetch faults, an unmapped data load
after 1020 sequential instructions, forward branch holes and cooperative bounds.

The real interpreter-composed worker test
`workers::tests::concurrent_workers_share_an_exact_non_divisible_budget` passes
for two concurrent workers and quotas 1, 17, 65,539 and 77,777. Its test target is
the iPad `trames-core --test kernel-conformance`, not Runtime's standalone
`trames-session` (which deliberately does not compile executor-dependent tests).
SP field consumers in those conformance tests were migrated to accessors.

Apple 154 / Linux native-code 159 JIT differential cases pass. Interpreter and
JIT strict all-target Clippy, iOS/Android interpreter checks, iPad FFI, flag
serialization and execution-boundary checks pass. Memory source is unchanged
from Phase 1, so its full suite and software-export coverage are reused.

Final Apple/Linux assembly audits inspect the complete handler bodies, not just
their first instructions: 43 distinct basic arithmetic/control specializations,
32 memory specializations and six select/fused-condition helpers have no stack
access and no ordinary BL/BLR. Existing extended compare-branch/LUT tags 26/27
still call their original helpers and can have frames; they are an explicit
remaining exception. Misses and checked/exact/decode paths may use frames but
tail transitions keep stack depth bounded.

Initial lowering reintroduced impossible panic edges for unchecked private
width metadata and credit arithmetic. Wrapping shifts preserve the already
validated architectural shift rules; narrowed division guards its actual
32-bit divisor. The bitfield hot path uses 32/64-bit rotate operations. Compact
condition/bit fields retain their decoded masks. These eliminate panic paths
without weakening public bounds or guest encoding validation. Conditional select
and flag-producing fused branches split into a few fixed tails to avoid register
pressure spills; there is no operand-register/addressing Cartesian product.

Raw CPU/row pointers are confined to one synchronous borrowed slice. State holds
no competing Cpu reference. Code arrays never move during a tail chain; cold
decode refreshes row grants after its mutable borrow. Raw data access still uses
the original Phase 1 loan/admission model and preserves provenance. Exact drain
clears data loans before canonical operations. Memory fault PC, delayed writeback,
live EOF, COW and software exclusive monitors retain the same contract.

## Overheads and deviations

The remaining-credit tail argument is unsigned, with saturating subtraction at
boundaries and actual retirement published separately. This preserves full u64
public budgets and cooperative overshoot without a signed-budget truncation.
Taken branches publish their target through the CPU's existing PC field before
the common boundary tail: Rust requires matching signatures for `become`, so a
tenth target argument cannot be added only to that callee. Sequential paths
still perform no PC store.

Cold exact drain intentionally uses canonical memory operations without filling
the data TLB. Very short explicit slices therefore pay their checked-access
cost. Cooperative production avoids that final drain. Decode pack/unpack and
sidecar access add cold work; hot operation reconstruction is inlined into its
constant-tag specialization. The six fixed condition helpers cost extra tails
and dispatches but prevent spills in the common loop/selection cases.

## Alternating micro measurements

Four alternating processes per variant and host use the frozen Phase 1 binaries,
250ms warmup and five samples per cell. Native processes bracket each complete
cohort. Linux is pinned to virtual CPU 2; Apple has no affinity binding. Physical
core/frequency and unrelated host activity remain uncontrolled. Speedups below
compare this phase against Phase 1, rather than multiplying historical ratios.

| Workload / mode | Linux speedup | Apple speedup |
|---|---:|---:|
| integer / all modes | 1.856–1.929x | 1.963–2.037x |
| hot / serial | 1.587x | 1.511x |
| hot / private | 1.551x | 1.514x |
| two blocks / serial | 1.643x | 1.587x |
| two blocks / private | 2.063x | 1.640x |
| stream / serial | 1.665x | 1.581x |
| stream / private | 1.535x | 1.531x |
| guarded memory range | 1.067–1.162x | 1.013–1.066x |
| readonly memory range | 1.128–1.153x | 1.077–1.111x |

The 5–8x-native full memory goal still fails. Private candidate/native ratios are
11.502 / 43.961 / 26.208 on Linux, and 7.592 / 45.105 / 25.439 on Apple for hot,
two blocks and stream respectively. Linux's native hot-cell brackets drifted
from 57,791ns to 191,413ns; its 11.502x ratio uses the median of those two native
process medians and is especially noisy. Apple hot brackets were 191,625ns and
191,458ns. Other cells remain in the raw receipt; neither a slow native bracket
nor a single hot-cell pass establishes overall acceptance.

Exact benchmark .text grows 47,744B Apple / 45,104B Linux against Phase 1,
below 64KiB for this round. Cumulative growth against the pre-interpreter Runtime
`cc7a3203` is 90,152B / 89,152B: the full plan's 64KiB code-growth aim is **not
met** on that cumulative interpretation. The cold exact executor, pack/unpack and
separate checked/admission routes contribute code as well as the frameless hot
families. This remains a code-size/performance tradeoff to revisit in later
phases, without claiming that compact metadata alone shrinks executable code.

The initial matched gzip cohort improved 1.983x/2.004x against Phase 1. A later
review found that worker perf pacing must also force precise scheduling; the
initial application ELF/measurements are retained separately. Only that affected
application binary is rebuilt and remeasured; unchanged CPU micro binaries and
their passing results are reused. The focused rerun uses the final application ELF:

| Gzip input | Native ms | Phase 1 ms | Phase 2 ms | Speedup | Candidate/native |
|---:|---:|---:|---:|---:|---:|
| 919304B | 35.475 | 788.070 | 396.694 | 1.987x | 11.182x |
| 3677216B | 138.594 | 3152.145 | 1585.222 | 1.988x | 11.438x |

All output lengths and SHA-256 hashes match. Four alternating processes per
variant retain three post-startup samples each; native processes bracket them.
These are interpreter-only Linux-hosted product runs, not physical iPad/phone
results. CoreMark/Python/GCC and final plan-wide acceptance remain outstanding.
The worker hard-quota and existing perf-source-resume cases pass after the
precision amendment. Empty standalone-session/wrong-filter invocations and
initial compile/admission failures are kept as setup history, not passing cases.

The [receipt manifest](receipts/interpreter-compact-traces-20261130/manifest.json)
contains final raw samples, scripts, complete-body handler audits, check logs and
source/ELF hashes. Frozen binaries are under
`target/local-ci/io/interpreter-p2-20261130`. This is not a full performance
acceptance; the ordered work continues with Phase 3.
