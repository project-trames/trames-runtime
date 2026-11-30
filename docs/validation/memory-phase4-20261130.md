# Memory acceleration Phase 4 — 2026-11-30

Continues Runtime `8903a8e7ca1faf90464aff7d972340ac0ad74650`. Anonymous ordinary
writes avoid unobserved version updates. Exact monitor history and explicit
metadata layout retain the existing CPU/native borrow protocol.

## Implementation

ConcurrentPage::changed keeps dirty membership, but increments version only when
required by executable bytes, a backing/hardware consumer, an actual written
monitored region, or disabled lazy configuration. Inspection found real additional
consumers in AnonymousPage::version and ImportedPage::version, so all backings
retain their original byte versions, including charge_reads=false providers.
Public SharedPage::changed/with_write remains eager.

TRAMES_MEMORY_LAZY_VERSIONS is a cold host-process option, default on; 0/false/off
restores eager ConcurrentPage updates. Snapshot captures it once. No environment
lookup is added to ordinary stores. Repeated-export reuse remains independently
configurable through the Phase-3 option.

A historical 64-bit mask records 64B regions reached by actual exclusive reads.
A region's first read performs one relaxed OR under its original guard. Ordinary
stores only load this mask; they need no version RMW for unrelated regions after
a monitor elsewhere. Same-region first initialization cannot pass a held writer;
disjoint initialization does not monitor its bytes. Existing 16B reservation-row
invalidation/ABA behavior is retained. The existing unmonitored latch is common
to native and interpreter-only builds, avoiding a new OnceLock acquire on each
unmonitored store.

Bounded native batches retain their sorted, unioned physical ownership masks and
also track exact write masks. Monitored read-only source bytes can share a page
with an unmonitored destination. Such a batch preserves the source token;
writing its monitored region still declines. The stack Page record stays 24B
(mask replaces a padded bool), without a new allocation. Whole-page cached JIT
SharedNativePage capability keeps its existing page-wide monitor gate.

Single-bit fetch_or/LSE acquisition and bounded batch hooks already existed
before the memory baseline; they are reused, not reported as new gains. Multi-bit
all-or-none CAS and the original release/unwind paths remain. The optional
unowned zero-RMW scalar path is not implemented: a held==0 check can race a native
Rust slice acquisition. The architecture document records the actual interleaving
and why compiler/native-buffer effects cannot be assumed limited to guest data.
No new lock, busy-wait bus, service thread, per-store counter or hardware barrier
is introduced.

## Layout investigation and costs

Frame's explicit native layout stays 176B. bytes/charge/base/root move from
72/80/88/96 to 0/8/16/24; permissions/private_access move from 160/173 to 32/35.
Cold error/write_error fields move from 24/48 to 104/128.

An initial implementation reduced instruction work but regressed Linux B4 by
26%/34%. A same-binary eager/lazy control also regressed, so the default was kept
on while investigating. Production rustc layout showed held at 120 and the new
read-mostly monitored_regions at 144, only 24B apart. The 160B header was unchanged
by separating read-mostly metadata from the contended lock: monitored_regions=0,
unmonitored=9, held=152. Critical scalar gates are now at least 128B away from
held, without an alignment/padding allocation. A layout-only frozen control
improved Linux 2/4-worker B4 from 29.157/28.506 to 47.979/53.168 Mops/s
(1.646x/1.865x). This supports a false-sharing explanation; no specific coherence
transaction trace is claimed. Initial samples and both diagnostic ELFs are kept.
Apple diagnostic samples vary substantially; its formal final cohort is below.

The region-history word adds 8B per created MutablePage; untouched VMAs still
allocate no page headers. Production native header is 160B (unit builds are 168B
with their existing test counter). The new snapshot option adds 8B including
padding (Apple native Snapshot 776B). Marking an actual first monitor adds a cold
relaxed RMW per 64B region. No ordinary access updates a reader/refcount. Monitors
remain historical; there is no token-lifetime service/counting scheme.

## Formal matched measurements

Four alternating frozen Phase-3/Phase-4 cohorts per B1–B5 case, Linux then Apple,
without builders. All value/retirement-independent memory checks pass.

| Case | Apple ratio / time reduction | Linux ratio / time reduction |
| --- | ---: | ---: |
| B2 Guarded time | 9.9% lower | 12.0% lower |
| B2 Exclusive time | 9.4% lower | 10.7% lower |
| B2 ReadOnly | essentially unchanged | essentially unchanged |
| B3 1 worker throughput | 0.996x | 1.006x |
| B3 4 workers throughput | 0.952x | 1.008x |
| B4 2 workers throughput | 1.331x | 1.183x |
| B4 4 workers throughput | 1.291x | 1.222x |

Apple B3 4-worker has a measured 4.8% regression; no improvement is claimed there.
B1 retains full bounded exports and eight 8MiB-copy callbacks. Common B5 registry
lookups stay below 2.2ns; signal timing is not a gain of this phase.

A fresh four-cohort Phase-0/Phase-4 B4 comparison checks the original goal:

| B4 | Phase 0 Mops/s | Phase 4 Mops/s | Cumulative ratio |
| --- | ---: | ---: | ---: |
| Apple 2 workers | 29.727 | 55.240 | 1.858x |
| Apple 4 workers | 41.576 | 54.871 | 1.320x |
| Linux 2 workers | 22.333 | 45.557 | 2.040x |
| Linux 4 workers | 31.359 | 53.084 | 1.693x |

The original 3–6x B4 target is unmet on all four cases. Ordinary View array calls
still acquire/release their original region on each call; scoped batches amortize
this cost. Baseline already contained the proposed LSE acquisition improvement.
A separate same-final-binary eager/lazy comparison gives Apple 1.467x/1.194x and
Linux 2.291x/2.341x for 2/4 workers. This controls counter policy within the new
layout, not an overall Phase-3 speedup. All original fixed-work examples and
physical-reclamation assertions pass.

## Validation

Native-code Apple/Linux memory: 326/330 unit passes, 3 manual ignores each,
6 integrations each. Interpreter-only: 305/308 unit passes plus 6 integrations.
Interpreter: 83 each; Apple JIT integration 154; explicit Linux native JIT 136
units (4 ignores) plus 159 differential cases with TRAMES_JIT_STATS=1. Strict
Clippy passes native and default variants. Final Linux TSan with instrumented std
and C compiler-builtins passes 86 default / 96 native-code parallel tests (one
manual ignore each), including delayed first-monitor/ABA, unrelated regions,
monitored read-source batch, overlap, unwind and concurrent first touch.

Three independent flag combinations exercise all parallel cases on each host;
final layout/parsed-value receipts are retained. Root FFI, Mac, Linux, Android
and explicit iOS device/simulator checks pass. Phase-3 worker lifecycle tests are
reused; no worker or device/graphics code changes in this phase.
