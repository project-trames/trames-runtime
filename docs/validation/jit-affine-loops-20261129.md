# Affine native loops and the 1.30x memory budget — 2026-11-29

The owner's acceptance target is roughly **native elapsed time × 1.30** for JIT
memory execution. **The overall target is not met.** This batch makes eligible
loop bodies native, and records both the improvements and the remaining failures.
The baseline is Runtime `da42d305` / Android `e99559c`; those commits contain the
preceding host comparison and the same production engine as `9c308005`.

## Change

The previous hardware-alias path still performed address/page/region checks,
updated a diagnostic counter in memory on each access, and flushed/reloaded
registers and NZCV at block boundaries. Using a real LDR/STR after that work did
not make the whole access cheap.

The new cold compiler recognizes closed, same-code-page integer/memory loops
with constant-offset/strided bases and a backedge. It uses the existing scalar
lowerer, up to four base expressions, and an entry-scoped loan of resident,
contiguous protected aliases. Guest read **and** write permissions are checked
for a mixed span by a new optional CpuMemory capability; the default declines.
Existing read-only and write-only span interfaces retain their semantics.

Bounds, natural alignment, guest-page containment and affine induction are
proved before the native loop. The loop holds guest values in registers and
executes the original memory words with biased base registers. It has no memory
helper, per-access counter, per-iteration register-frame traffic or NZCV bridge.
Low unoccupied pointer/data registers keep their original roles when possible;
other loops use the existing reserved caller/callee register banks.

A pure positive SUBS/B.NE control counter can also run a budget-limited chunk
using the original loop instructions. The counter must not be consumed as data
or affect an incoming flag dependency. Its true value and final NZCV are restored
before any observer, checked retry or return. Other conditions keep an explicit
bounded native variant. Counters are aggregated from actual completed iterations
and precise prefixes on return, outside the hot loop.

Forward branches retain their original split/padding in the separate W^X code
cache. A controlled experiment on this host found that eliminating the original
forward branch made the two-address loop take about 50 µs instead of 14 µs,
even in ordinary heap memory. Changing only register roles did not remove that
gap. This is an observed host result, not a general claim about branch prediction.
The final stream and two-block complete bodies are verified **word-for-word
identical** to the original A64 loop fixtures, including their branches.

## Ownership, boundaries and limits

- No loaded guest executable or guest pointer is rewritten. No CPU extension
  state, global lock, coordinator, ordinary-memory fence or per-instruction
  feature/policy check is added. The new allocation/reservation choices are cold
  compiler decisions; loan admission is once per entry.
- Loans use the existing canonical memory, COW, residency, dirty/reservation
  publication and protected CPU aliases. No pointer survives the entry or is
  retained in the compiled cache. There is no lock held across the loop.
- The trace is admitted only when the existing instruction-epoch mask is empty.
  Dynamic/external code retains its original block guards. Native callbacks,
  syscalls, atomics/exclusives, barriers, vector operations, opaque providers,
  non-affine base changes, spills and unsupported control flow retain the
  ordinary JIT paths.
- Read/write loans can decline for fragmented/unready/shared pages and writable
  multi-View epochs. This optimization does not change their ownership model.
  Aligned operands stay in individual 4 KiB guest pages; valid unaligned code
  retains its existing lowering. A span is bounded to 1 MiB.
- Exact native fault sites publish all loop-carried dirty registers and flags,
  reconstruct the original bases/counter, then retry only the reached operation
  through its original checked boundary. Completed stores are not replayed.
  The 48-byte host frame preserves x19..x23, SP and LR on every return. Host x18,
  FP/SIMD state and the scalar/SVC frame ABI are unchanged.
- Interpreter/iPad dependency selection is unchanged; native JIT remains an
  explicit compile-time feature on supported AArch64 Linux/Android only.

## Correctness and builds

Final AArch64 Linux release validation passes **67 unit + 158 differential
tests**. Four tests are deliberately ignored: three existing exhaustive/manual
audits and the new manual performance diagnostic. The six new acceptance tests
cover full and limited budgets, counter-as-data, positive/high-bit counters,
pre/post-index and independent strides, forward branches, CBZ/CBNZ/high-bit TBZ
conditions, complete architectural state and bytes, guest R/W permission decline,
unaligned/epoch decline, exact loop words, and real read/store alias faults after
completed iterations. Both repaired and unrepaired faults preserve exact prefix
retirement; explicit host-register canaries cover normal, budget and fault exits.
The original memory-link tests explicitly exercise their original block ABI.

Apple passes **153 differential tests**; native execution remains cfg-excluded
there. Strict all-target Clippy passes on Apple/Linux. All JIT targets check for
`aarch64-linux-android`. Workspace formatting, unchanged notice inputs and
default-interpreter/optional-JIT dependency isolation pass. No phone was accessed.

## Final matched native comparison

The same existing Apple M6 ARM64 Linux VM is used: 4 KiB pages, 6 vCPUs / 8 GiB,
virtual CPU 2. Physical core placement/frequency are not pinned. Native and JIT
execute the same fixture bytes on the same host. The preceding
[host comparison](jit-host-cost-20261129.md) includes the independent Darwin
native calibration; this batch's primary comparison is native Linux versus JIT
inside that VM. There is no new VM or Android emulator.

Eight alternating orders give 16 sequential processes. Each cell warms 250 ms
then takes five samples; the table uses the median of eight process medians.
Builds, other batch tests and other benchmark lanes finished before measurement.
Every run checks complete data, PC, counter and exact retirement; all timed JIT
memory operations in serial/private modes are actual hardware/direct accesses,
with zero generic interpreter fallback.

| Workload | Native | Private JIT | JIT/native | 1.30x budget |
| --- | ---: | ---: | ---: | --- |
| Integer control | 1734.764 µs | 1735.487 µs | 1.000x | within |
| Two memory blocks | 14.333 µs | 14.416 µs | 1.006x | within |
| 512 KiB stream | 13.750 µs | 14.940 µs | 1.087x | within |
| Repeated one-address load/store | 54.833 µs | 191.684 µs | 3.496x | **not established** |

The one-address case remains strongly multimodal on both native and JIT runs;
individual JIT samples can match the native fast mode around 55 µs but many
remain near 192 µs. The median ratio does not meet the target. Its timing cause
is unresolved; no claim of a general 1.30x memory result is justified.

Serial mode is 1.006x for the two-block loop and 1.064x for the stream. Relative
to the preceding host experiment's private medians, two-block execution falls
from about 171 to 14.4 µs and stream execution from about 102 to 14.9 µs. These
cross-cohort improvements are indicative; the final native ratios above are the
matched measurements.

Guarded/two-View writable modes still need about 301/409x native for the tiny
two-block loop and 155/214x for the stream. The historical `readonly` fixture has
two Views, a parked peer and **writable** data; it is not a contention benchmark.
Its unchanged helper/ownership path remains outside the budget.

## Real application result and remaining work

The Android-core product session comparison runs the same BusyBox gzip ELF,
musl loader, static timer and input bytes through native Linux, old JIT, new JIT
and the unchanged interpreter. **gzip remains about 16.6–16.8x native**; old/new
JIT differences are within roughly two percent and do not demonstrate an
application speedup. Outputs are byte-identical. The owning transcript/receipt
is in trames-android's `docs/validation/jit-affine-loops-20261129.md`.

An additional compile-time-only diagnostic build profiles the entire disposable
application fixture (gzip plus shell/timer/hash utilities). Its temporary patch
is frozen and every production file was restored byte-for-byte afterward; its
timings are not acceptance results. Across the fixture, 1,374,146,420 successful
memory instructions include 1,304,481,653 inline hardware accesses (**94.93%**),
but only 106,004,482 direct/affine accesses (**7.71%**). The memory runner makes
**619,227,483 native entries** for 720,930,189 memory blocks: about **2.22 memory
operations per native entry**. The new affine trace runs only 36 times.

All 800,119 recorded outer dispatches are mode 24 with eligibility-reason mask
zero: native aliases are available, the epoch mask is empty, and the View has
exclusive admission without pressure/cgroup/userfault gating. Therefore lack of
host instruction support or global alias eligibility is not this fixture's
explanation. Most hardware accesses still pay page-cache/address lowering, and
many blocks still cross the native/Rust boundary. These counts locate work but
do not assign precise time percentages to each cost.

The next priority is general cross-block state/frame continuity and conditional
edge handling, followed by general/indexed address lowering. Writable multi-View
admission and the one-address timing modes remain separate failed classes.
The 1.30x budget remains open for the product as a whole.

The [receipt](jit-affine-loops-20261129/) freezes raw samples, aggregates, exact
source/binary hashes, compressed check logs and the pre-final layout experiment.
Reproduce the final comparison with the unchanged `host-cost` example and
`cohort.py`; it expects the recorded local VM/output paths. The ignored
`profile_native_heap_alias_and_entry_costs` test can be run alone in release to
separate generated-code, alias and entry costs. Its frozen pre-final logs are
diagnostics, not final-candidate acceptance data.

Run the offline acceptance tool with:

```sh
python3 scripts/check-jit-host-cost.py docs/validation/jit-affine-loops-20261129/micro.json
```

It currently exits 1 and reports the whole memory matrix as **NOT met**. This
manual performance check is separate from functional CI and adds no product
runtime checks.
