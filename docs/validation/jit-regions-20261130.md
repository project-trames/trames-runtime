# JIT Phase 3 region experiment — 2026-11-30

Historical first Phase 3 cohort; the [hot-head/span follow-up](jit-regions-followup-20261130.md)
supersedes the implementation limitations and adds a new matched cohort.

The bounded region compiler is implemented and configurable. **It is enabled by default** as requested by the owner. Negative
real-workload results are recorded and investigated with all planned
optimizations retained. The overall JIT 1.30x goal, interpreter, thunk/Vulkan, Memory and VFS rounds
remain active. This phase delivers mechanisms and
functional evidence, not a claim of a performance win or full plan completion.

## Configuration and precision

```toml
[flags]
jit_stats = false
jit_cooperative = true
jit_regions = true          # default true; retain during tuning
jit_memory_groups = true
jit_index_spans = true
jit_loop_alignment = true
```

Flags apply at cold compilation through common ExecutionOptions and Android's
existing environment manifest. Exact run/run_parallel, ptrace steps, hard quotas
and enabled per-block diagnostics retain the ordinary exact compiler. Choices
add no generated per-instruction feature checks. The benchmark also explicitly enables regions for reproducibility.

## Implemented

- At most 16 leaders / 192 guest instructions, both conditional successors,
  cross-4KiB discovery, reverse-postorder native branches and fall-through
  direct-branch elimination. SVC, boundaries, exclusives/atomics/ordered memory
  and MOPS stay outside the graph. CMPBR gets a near island; an out-of-range
  narrow edge declines during compilation to the existing native compiler.
- Forward blocks have no budget updates. Backward cycle cuts and external exits
  use non-setting SUB/TBNZ with static mean forward-distance estimates. No dynamic
  diamond path counter is maintained. Credits and production fault_retired are
  approximate; original PC, GPR/vector/NZCV state, memory effects and delayed
  writeback remain precise. A positive credit is lifted to at least 64; a region
  can overrun that lifted credit by at most 192 estimated instructions. Zero
  requests cannot execute. Worker credit deductions already saturate.
- Loop labels align to 32B in 64B-aligned private W^X arena fragments. Existing
  affine headers were already 64B aligned and stay unchanged. Alignment is not
  accepted as a proven explanation or cure for memory-hot multimodality.
- Same-base groups span at most 256B, retaining x30 across intervening arithmetic
  only when compile-time writes/scratch allocation prove it unchanged. Pairs,
  vectors and cold GPR data work. Probe rejection enters ordinary per-op TLB code;
  a late fault retries that instruction and its suffix, never preceding stores.
- Dominating local UXTB/UXTH/UBFX, constant masks and known-bound ANDs admit up to
  four invariant hot bases / 1MiB spans through canonical protected exports.
  Mixed rights use read_write_span. A second private version biases bases once
  and emits original register-indexed memory words. All exits unbias; any cold
  miss/fault unbiases and enters the ordinary version at the same guest PC before
  Rust observes state. Decline remains native. No guest executable byte changes.
- Two fixed external exits reuse the owned link cells; other fixed/register
  exits use the existing IBTC with cold collision refresh. Promotion detaches old
  arms and updates compatible incoming edges individually. Eviction revokes
  pointers before RX owners drop. Any whole-mm instruction identity change
  recompiles a region even when its root code page is unchanged.
- Ordinary and deferred-accounting callbacks have statically separate assembly
  bridges. The default helper retains its original load/call sequence. Both
  preserve full q0–q31 when active, restore host FP state before Rust and leave
  real SP/x18 under the original ABI. Inactive frames erase bias metadata.

## Regressions found and corrected

The first real shell/gzip run exited before its command loop. Feature ablation
isolated grouping. An unscaled byte offset was rounded into a scaled immediate:
`LDUR x0,[base,#4]` became an access at offset zero in an 8-byte group. Codegen
now selects byte-exact imm9 when scaling cannot represent the address, including
vector widths. Dedicated integer/vector mixed-width regression tests cover it.
The corrected real workload's output matches native SHA-256.

The initial failed group probe jumped directly to the first operation's helper,
bypassing a potentially valid ordinary TLB hit. It now enters the ordinary cold
copy. The first regional external-exit design used only IBTC; fixed cells and
cold collision refresh replace that unnecessary common-path lookup overhead.
Raw failed-run and intermediate cohort evidence is retained separately and is
not included in the final performance cohort.

## Remaining scope and costs

- Span admission happens only at an outer native entry. Native chains enter the
  ordinary region version. Cross-BB bound propagation, dynamic invariant masks,
  cold bases and bounds modified by writeback conservatively decline. Indexed
  regions do not also duplicate grouped fallbacks. These differ from the full
  proposed natural-loop admission scheme and remain follow-up work.
- Regions still compile a canonical exact block first; overlapping CFGs and
  grouped cold suffixes increase cold decode/RX footprint. Indexed variants can
  double a region's code. More than two fixed exits retain an IBTC lookup.
- FP activation now follows a compile-time must analysis across all CFG edges.
  Untaken FP successors do not load the physical bank. A two-word cold activation
  probe appears only where needed; proven-active internal edges bypass it. Loop
  bodies remain 32B aligned after the probe. Grouped FP may activate before its
  earlier scalar operations, but no longer at an unrelated region entry.
- Forward budgets now use static predecessor means, not longest-path estimates.
  These are not measured branch weights; unequal diamonds can still over/under
  estimate numeric credit. Exact APIs remain unaffected.
- Shared writable pages still use canonical callbacks; no new unsafe shared
  alias or RawGuard protocol is introduced here. Phase 4 owns that cost.

## Validation and measurements

Linux AArch64: **119 unit passes / 4 existing manual audits ignored**, including
17 region cases; **159 differential passes** after the split native callback
bridge. The exact differential paths are unchanged by subsequent region-only
mean/FP tuning. Strict all-target native JIT Clippy and the Linux flags roundtrip
pass. Apple reuses **154 differential passes**, with **10 environment passes**
and strict JIT/common-engine Clippy. Android AArch64 native JIT library build and
complete Core all-target check pass. iOS AArch64 CPU and execution/project
boundaries pass. Core's unchanged exact startup probe passed before final
region-only tuning. No phone, APK, emulator or new VM is involved.

Matched timing uses the existing AArch64 Linux VM (4KiB pages, 6 vCPU / 8GiB),
fixed virtual CPU 2. Physical placement/frequency remain uncontrolled. All tracked
compilers/tests ended first. Native before/after brackets two baseline and two
candidate lanes. Four samples discard the first, giving six timed samples per
family/case. Same loader, BusyBox, input, output and timer; fork/exec, I/O and wait
are included, fixture setup/PTY polling excluded. This compares Linux native
with Linux-hosted product JIT, not Darwin native or Android app-UID execution.
All children exit zero; lengths and SHA-256 match.

| Input bytes | Native ms | Phase 2.2 ms | Phase 3 ms | Phase 3/native | Change vs Phase 2.2 |
|---:|---:|---:|---:|---:|---:|
| 919304 | 35.072 | 108.381 | 116.011 | 3.308x | +7.04% time |
| 3677216 | 132.938 | 402.352 | 396.405 | 2.982x | -1.48% time |

The small input regresses; the large input has a modest improvement. These are
whole-process workload observations, not proof of any one micro-optimization's
speedup. Optimizations remain enabled by default at the owner's explicit
request; negative results are retained for further tuning.

The 8-cycle alternating micro matrix still has **4 passes / 8 failures** at
1.30x. Private/serial two-block loops are about 1.006x / 1.035x; streaming is
1.141x / 1.088x. Private/serial memory-hot remains about 3.495x / 3.496x despite
aligned loop headers. Guarded/readonly cells remain 218–483x. Alignment alone
has not resolved the hot-loop distribution; shared writable callbacks await
Phase 4. **Neither the full memory gate nor gzip 1.30x is met.**

Same-ELF flag ablation, with three timed samples per disabled configuration and
six bracketed all-enabled samples, is exploratory (single disabled process,
uncontrolled physical frequency/layout):

| Input copies | All ms | No groups ms | No spans ms | No alignment ms | No regions ms |
|---:|---:|---:|---:|---:|---:|
| 1 | 117.427 | 115.810 | 116.077 | 116.472 | 110.008 |
| 4 | 403.819 | 390.144 | 401.277 | 396.305 | 407.008 |

Read these as overhead leads, not reasons to disable features: grouping/fallback
and cold compilation still cost time on this mixed-rights workload. The native
micro example exposes ablation environment values; the product example uses
`TRAMES_HOST_COST_FLAGS` JSON to write its actual temporary manifest before
startup. Neither adds a production guest-loop check.

Independent fresh sampler processes report peak Linux `RUSAGE_CHILDREN` RSS:
**77.80MiB baseline / 91.86MiB candidate**, a **14.06MiB** increase
(18.1%). This includes fixture import, VFS, runtime and code/data caches;
it is not an isolated RX-size measurement or the VM's 8GiB allocation.

Compressed raw logs, samples, scripts, semantic source hashes, plan hashes and
ELF identities: [receipt manifest](receipts/jit-regions-20261130/manifest.json).
Frozen ELFs remain in `target/local-ci/io/region-20261130`; they are not committed.
Intermediate failed and negative cohorts are separately named in the manifest.
No speedup is claimed from those cohorts. Native/base comparator identities are
retained from the Phase 2.2 receipt. Remaining JIT acceptance and the interpreter,
thunk/Vulkan, Memory and VFS rounds remain open.
