# v6 Stage 4B: futex broadcast and independent OUT/RIP probe

2026-12-11. Correctness checks below pass. The first formal performance run
**does not pass final v6 acceptance**. The matched comparison confirms no
aggregate Geekbench improvement; its modest Object gain is not a scaling fix.
The completed implementation retains the failed performance conclusions.

## Evidence before production changes

On published Runtime `93f24c86` / Windows `e008bfd`, the existing CTS environment
ran normal Geekbench 6.7.1 with actual 20 CPUs, systemd PID 1 and memory auto.
Only the multi-core Object Detection window had direct ETW enabled, for
10.0011952 seconds. Source was clean before collection. The native backend SHA
was `a6f305516e8fb0b749854033ff998a3208c0beb28732b23ed0b6838130e6cbd1`.

The default release PDB lacked application line information. Near-neighbour
symbols incorrectly labelled many distinct addresses as Vulkan/OnceLock code;
they are not evidence of a Vulkan hotspot. A release build with line symbols
retained the same optimization/thin-LTO settings but changed `.text`, so its PDB
was **not** applied to old addresses. A new, matched 10.0005317-second capture
was taken before deploying the futex change. Its backend SHA was
`50cbf2b0338b0870b01bcfc8fc99d1a7a9e3b8198840b66b4a60e94cfac67c7f`.

Both recordings stayed wholly inside Object Detection, lost zero events, and
used the default 1ms sampling interval. The line-symbol capture covered 20
named CPU workers: 34,902 samples, 1,024,702 switch-outs and 966,443 ready events.
Visible waits include `Epoch::take_with_engine` through workers.rs:572,
parking through workers.rs:1575, and condition-variable/mutex reacquisition.
The reader exports only the top 120 sampled stacks (7,186/34,902 samples here);
these overlapping stack categories cannot establish a global futex percentage.
Source inspection independently confirms the old broadcast called `Epoch::wake`
individually, each with its own queue mutex and notification planning.

**Collection cost:** the raw ten-second traces occupy 1,144,389,632 and
639,565,824 bytes. These are diagnostic runs, not performance acceptance. Their
Object multi scores are respectively 969 and 4058; they must not be treated as
untraced production performance or compared as a pure code-change A/B. Release
layout and collection volume differ. Formal runs below use ETW OFF. System-wide
raw ETL stays private; selected statistics and hashes are sufficient for review.

## Change

`Futexes::publish` normalizes vector members to their original ticket, groups
selected tickets by the original executor identity, and dispatches one batch per
executor after releasing all futex bucket/key locks. A one-ticket wake retains
its direct path without broadcast-group allocation. Rejected or expired targets
retain the original unbound-ready handoff.

`Epoch::wake_many` takes its original queue mutex once, resumes all matching
parked jobs, retains wake-before-park decisions, and calls notification planning
once. Per-executor condition-variable notifications are still issued as needed
to wake distinct sleeping workers. Exit requests dispatch after the mutex is
released. No coordinator, service, polling or reclamation thread was added.

An independent native probe bypassed `Machine.pending_io` and reentered WHP
at the authenticated monitor OUT. On the physical Windows machine:

```
WHPX_OUT_RIP_PROBE native_rip=0xffffffffffff0200 doorbell=0xffffffffffff0200 automatically_advanced=false direct_reentry_repeats_out=true explicit_completion_sets=1
```

WHP does not advance RIP automatically: direct reentry repeats the same OUT.
Explicit completion then reaches the next syscall with all tested return state
intact. The necessary RIP write is retained; **monitor.S is unchanged**.

## Correctness

- Apple Session: 595 passed / 7 unchanged ignored, combined coverage. Initial
  full run passed 576, with 19 socket EPERM failures caused by the sandbox;
  all 19 exact failed tests pass with loopback access. Four new regressions
  cover grouped/mixed/expired/rejected/vector tickets, single-target delivery,
  a 20-task parked/early-wake broadcast, and stopped/nonmember handoff.
- Linux native Session: full 595 passed / 7 ignored, 65.24 seconds.
- After replacing an overly complex tuple type with a named batch structure,
  affected futex coverage passes again: Apple 41, Linux 41. Unchanged passing
  coverage is reused. The initial new queue test incorrectly finished the
  entire test epoch after the first job; its fixture now parks checked jobs.
- Strict Session all-target Clippy passes on Apple and Linux (`--no-deps`,
  `-D warnings`, existing DXG large-enum exception; Apple native-memory feature).
- Physical Windows WHPX suite: **91 passed / 9 ignored**, both profiling OFF
  and ON. Strict WHPX all-target Clippy passes. New OUT probe is included.
- Native stress: 20 threads, 4000 faults, 17 GPR/YMM canary groups, PASS in
  1.47 seconds. Heavy mm resumes 0, withdrawals 16000, shootdowns 8237,
  assignments 14200 and syscalls 22042.

## First normal Release acceptance

Official Dev release build/install, no line-symbol override. Exact backend SHA:
`01ff14515e3088a1d26fcc8e80d66ad19f5051fed43baecf0272387d8229c047`.
Build metadata truthfully retains base Runtime `93f24c86` / Windows `e008bfd`
and dirty source; accepted source hashes identify this tested payload. It is
not relabelled as a later integration commit.

Existing Dev + CTS, systemd PID 1, memory auto, profiling ON, ETW OFF. All 32
workloads exit 0. The 12-CPU run is a same-executable diagnostic; each run
restores the exact original all-CPU configuration.

| Run | Single | Multi | Object single / multi | Duration |
|---|---:|---:|---:|---:|
| [20 CPUs](https://browser.geekbench.com/v6/cpu/19582945) | 1843 | 8507 | 1776 / 4804 | 382.993s |
| [12 CPUs diagnostic](https://browser.geekbench.com/v6/cpu/19582955) | 1979 | 7994 | 2244 / 5535 | 360.668s |

Scores were visibly verified on their official pages using native Firefox AX.
HTTP automation still could not read the pages. No challenge action, login or
score inferred from elapsed time was used. The same access also resolves the
previous Stage 2 uncertainty: its existing result was **1904 / 8922**, Object
multi 5224, so its >=8600 score gate passed.

This first Stage 4B run has Single >=1800 but Multi <8800. 20 CPUs lead 12 by
only 6.42%, and Object is 13.21% lower: both width gates fail. Stage 2 is not a
matched pre-batching baseline because Stage 3 intervenes. No gain or cause of
the score difference is asserted before the matched comparison.

Main backend PID 7608, final elapsed 394.330904 seconds including lifecycle:

| Profile scope | Count | Time |
|---|---:|---:|
| pf_fast | 42020 | 0.0847014s |
| synchronize | 5374631 | 0.7075376s |
| shared_prepare | 6896 | 0.2813360s |
| mm_pause | 1211 | 3.5453576s |
| tlb_shootdown | 153877 | 2.7708171s |
| shared_tlb_flush | 215213 | 1.1799673s |
| register set | 5586378 | 12.8904473s |
| register get | 119128 | 1.2510542s |

Comparable synchronize+shared_prepare is **0.9888736s** (<1.5s). Recorded
mm_pause+completion scopes sum to **6.3161747s**, above the <6s gate.
shared_tlb_flush overlaps completion accounting and is not added again.
Mean completion includes no-running-peer cases; it is not the isolated active
peer latency. Stage 2's independently measured ~96us active-peer stress failure
remains unresolved. No fallback-scan path was reintroduced.

## Matched comparison and remaining work

The first original Stage 3 baseline completed 32 workload announcements
but its CLI connection reset with Windows error10054 before a result URL; it is
not a successful score. The harness restored Stage 4B Dev and exact config.
A single bounded retry completed successfully and recorded only a new
`systemd ready` line in CTS stderr; the historical panic is not attributed to
this run. The first connection reset's root cause remains unconfirmed.

The same existing Dev bundle/data was used with its official installer to swap
only between the recorded original Stage 3 release and the measured Stage 4B
release. Both have actual 20 CPUs, systemd, memory auto, profiling ON and ETW OFF.
The Stage 4B binary and exact configs were restored afterward.

| Matched run | Single | Multi | Object single / multi | Duration |
|---|---:|---:|---:|---:|
| [Stage 3 A](https://browser.geekbench.com/v6/cpu/19582986) | 1856 | 8578 | 1915 / 4808 | 383.557s |
| [Stage 4B B](https://browser.geekbench.com/v6/cpu/19582999) | 1951 | 8473 | 2153 / 4926 | 376.257s |

Object multi rises 2.45%, aggregate multi falls 1.22%, and single rises 5.12%.
One matched pair does not separate run variance from a small code effect.
The implementation mechanically reduces repeated queue custody/notification
planning; these measurements do not demonstrate an aggregate performance gain
or pass the Object/width gates. No additional barrier micro-optimization was
stacked onto this change. Both B runs and all failed gates are retained.

The original Stage 3 byte-identical binary scored Object multi 969 with ETW
versus 4808 in the untraced matched run. Profiling was OFF in the former and ON
in the latter, so this is not a pure ETW-only A/B. It is strong collection
perturbation evidence, not a production code regression. Formal acceptance
continues with ETW disabled and the diagnostic scores excluded.

## Firefox and final state

The same measured Stage 4B release passes real Firefox WebGL2: first window
7.273s, PASS title 10.781s, capture 12.790s, normal close/exit0 at 14.730s.
Twelve frames, pixel `[255,127,0,255]`, GL error0, contextLost=false. Capture
metadata verifies NVIDIA GeForce RTX4070SUPER with one GPU plane; GL's sanitized
GTX980/Mesa string is not used as the physical-device identity. This is similar
to Stage 2 (7.021/10.782s) and improves on v5 (8.53/15.05s); the owner's 3s goal
is still unmet. The rendered image is inspected in the evidence screenshot.

Final checks prove the measured B SHA is installed, Stable hashes/metadata are
unchanged, CTS and Firefox configs and fixture are restored exactly, and all
Dev guests are stopped. No third installation/registry or temporary TRAMES_HOME
was introduced. [Evidence](whpx-v6-stage4b-20261211/evidence.zip) and its
[SHA256](whpx-v6-stage4b-20261211/evidence.sha256) retain source identities,
correctness logs, all formal/diagnostic results and selected ETW data. Original
full configs, claim keys, raw ETL and raw frame buffers are excluded.

HVF private TTBR1 isolation was independently validated and pushed as Mac
`b20e0d7`; shared TTBR0, ARM BBM/shootdown and full Stage 4A acceptance remain.
