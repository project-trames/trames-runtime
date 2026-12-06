# JIT v2: coalesced preemption, persistent proofs and range retirement

2026-12-06, Asia/Hong_Kong. Base Runtime `5c90ae22`, product `8540fd93`.
This repairs the paths measured in [the seven score regressions](jit-v2-score-regressions-20261206.md).

## Changes

The original queue mutex now owns the deadline armed by the embedding wait.
Planning first consumes eligible idle capacity and already requested returns.
Only a newly required earlier deadline notifies HostWait; ordinary rebinds,
unchanged future timers/protocol deadlines and idle capacity send no redundant
socket wake. The owner services demand and replaces the armed deadline under the
same publication lock. Existing 250 µs fairness, affinity, maintenance and real
deadlines remain; generated stop checks stay LDR/CBNZ without a clock/counter.

The worker retains instruction identity, numeric epochs and code generation
across returns. Stable persistent scopes skip whole-pool validation. A source
publication revision enrolls new/changed records while preserving proven pages;
genuinely unobserved hardware code is checked separately. One differential
regression exposed this distinction: HardwareStorage can be host-written outside
an ordinary byte observer. First executable storage migration now withdraws its
old proof through the VM-local IC epoch; later raw host rewrites remain detected
by the unproven-source path. This does not impose a data-store counter or disable
normal linking. Proof state retains no strong VM or guest RAM ownership.

Host page size uses OnceLock. Arena residency uses BTreeMap; overlapping changed
intervals merge at host-granule boundaries before range lookup. A journal that
has expired or describes full fork/COW replacement retains the original complete
metadata comparison. Only actual invalidations retire bindings. Vm::sync repeats
its version test after acquiring the Arena mutex.

FastmemMapping retires contiguous aliases with one range mmap(PROT_NONE).
Canonical gates are deduplicated and locked in a common order across VMs. They
remain held through physical retirement so host borrows cannot miss a still-live
alias. Canonical storage remains retained until completion. Retired handles
cannot reactivate or revoke a subsequently reused address. Slab-slot discard
still follows its original ownership boundary; no guest permission or COW rule
is relaxed.

## Validation

Linux AArch64: **57 native JIT + 52 differential + 396 memory tests pass**.
The existing normally ignored 512 MiB teardown test is also run explicitly and
passes: the complete range retires in **one mmap**, without VMA expansion.
The three normal memory ignores remain unchanged. Apple passes **44 JIT
differential + 384 memory + 3 queue-planner tests**. Scoped JIT/Memory/Session
Clippy with `-D warnings` passes on Apple and Linux; Android AArch64 native/profile
check also passes. All **6 integrated Session preemption tests pass** with the
final backend. Exact source hashes and transcripts are in the
[receipt](jit-v2-boundary-costs-20261206/receipt.json). Unrelated CPU/network/graphics acceptance is not repeated.

New regressions include 1000 rebinds with idle capacity or an unchanged armed
timer and zero duplicate wake requests; actual oversubscribed spinners on one,
two and six slots; nanosleep waking while every slot is busy; 100 assignment
returns with only one whole-pool validation; a new code generation forcing a
fresh proof; two raw hardware instruction rewrites after observer withdrawal;
seventeen changed granules among sixty-four resident ones with exactly two
retirement ranges; shared physical gates in opposite VM target orders; six
synchronizers executing only one Arena sync; and stale handles retained across
alias retirement and target reuse. Existing concurrent LL/SC, host-borrow, SMC,
fork/protect/unmap and original instruction/fault-state tests remain included.

## Performance

The complete ordinary release / Geekbench 6.7.1 Preview run completed all **32
workloads**, guest marker **`LINUX_GEEKBENCH_DONE:0`**, structured result
**`completed: true`** and successful official upload. No profiler, syscall trace,
debugger or concurrent build ran. The official result's complete single/multi
workload table was read back in the in-app browser.

Tested production source is Runtime `c61e77c7647556550376be34c28d498a18972c85`,
paired product `7873dd8ba98c1fe6b1a1490a24eb168fbcbda9a3`. Source hashes remain identical to the
validated sources above. The subsequent result-record commit changes evidence
only. Binary SHA-256 and fixture SHA-256 are in the receipt.

The host remains the six-vCPU Linux AArch64 Lima/VZ VM, 8 GiB, 4 KiB host pages;
the guest is Debian 13 with 4 GiB reported to Geekbench. Compare
[before](https://browser.geekbench.com/v6/cpu/19564370) and
[after](https://browser.geekbench.com/v6/cpu/19564805):

| Metric | Before | After | Change |
| --- | ---: | ---: | ---: |
| Single-core score | 1474 | 1484 | +0.7% |
| Multi-core score | 2747 | 3495 | +27.2% |
| Wall seconds | 585.852 | 440.252 | -24.9% |
| Aggregate user seconds | 658.747 | 511.063 | -22.4% |
| Aggregate system seconds | 132.548 | 100.794 | -24.0% |

All seven workload/mode pairs that fell in the preceding score comparison are
higher in this run:

| Previously regressed workload/mode | Before | After | Change |
| --- | ---: | ---: | ---: |
| Background Blur (multi) | 2956 | 3537 | +19.7% |
| Photo Filter (multi) | 894 | 1193 | +33.4% |
| Photo Library (multi) | 1831 | 3426 | +87.1% |
| Object Detection (single) | 1593 | 1634 | +2.6% |
| Asset Compression (multi) | 5793 | 6457 | +11.5% |
| HDR (multi) | 4969 | 5048 | +1.6% |
| File Compression (multi) | 2020 | 2103 | +4.1% |

The recovery is incomplete relative to the earlier pre-preemption run: Background
Blur multi remains below 3886, Object Detection single below 1672, and HDR multi
below 5066. The current targeted fixes do not imply all earlier loss is removed.

All sixteen workloads, including observed decreases:

| Workload | Single before → after | Change | Multi before → after | Change |
| --- | ---: | ---: | ---: | ---: |
| File Compression | 1130 → 1165 | +3.1% | 2020 → 2103 | +4.1% |
| Navigation | 1430 → 1358 | -5.0% | 2861 → 2999 | +4.8% |
| HTML5 Browser | 1578 → 1440 | -8.7% | 4908 → 4322 | -11.9% |
| PDF Renderer | 1191 → 1244 | +4.5% | 641 → 1913 | +198.4% |
| Photo Library | 1675 → 1664 | -0.7% | 1831 → 3426 | +87.1% |
| Clang | 1217 → 1184 | -2.7% | 3640 → 3977 | +9.3% |
| Text Processing | 967 → 1037 | +7.2% | 671 → 1230 | +83.3% |
| Asset Compression | 1660 → 1679 | +1.1% | 5793 → 6457 | +11.5% |
| Object Detection | 1593 → 1634 | +2.6% | 3625 → 4122 | +13.7% |
| Background Blur | 1714 → 1654 | -3.5% | 2956 → 3537 | +19.7% |
| Horizon Detection | 2253 → 2141 | -5.0% | 7712 → 7826 | +1.5% |
| Object Remover | 1504 → 1685 | +12.0% | 2789 → 5870 | +110.5% |
| HDR | 1905 → 1889 | -0.8% | 4969 → 5048 | +1.6% |
| Photo Filter | 1247 → 1387 | +11.2% | 894 → 1193 | +33.4% |
| Ray Tracer | 2079 → 2082 | +0.1% | 8445 → 8412 | -0.4% |
| Structure from Motion | 1522 → 1516 | -0.4% | 5392 → 4433 | -17.8% |

PDF Renderer multi rises from 641 to 1913 (+198.4%), Text Processing from 671 to
1230 (+83.3%) and Object Remover from 2789 to 5870 (+110.5%). However, HTML5
Browser multi falls 11.9% and Structure from Motion multi falls 17.8%; the
single-core total is almost flat. These are single full runs, with no confidence
interval or post-fix sampled attribution. Do not attribute every score movement
to a particular changed path or infer that every kernel bottleneck is gone.

The retained native reference is 3963 / 14324 on the same VM with Ubuntu 24.04.5
and 7.73 GiB reported, versus this Debian guest's 4 GiB. It indicates substantial
remaining overhead but is not an equal-environment ≤1.35× acceptance gate. No
native-parity claim is made.

The [full scores](jit-v2-boundary-costs-20261206/scores.json), redacted complete
transcript, passive host-observed stage markers and checksums accompany the
receipt. Observation timestamps describe when a line reached the host; they
are not exact per-workload CPU measurements. Result-claim credentials are absent
from all archived evidence.
