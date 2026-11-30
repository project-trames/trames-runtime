# Interpreter Phase 4: reached-word fusion — 2026-11-30

Baseline Runtime `b96d04c7`. The original static interpreter, memory providers,
page-loan protocol and precise public budget entry points remain the owners.
Environment `interpreter_fusion=true` admits this round and existing arithmetic
flag/branch pairs at cold code-page decoding; the flag participates in the key.

## Implementation and measured costs

- TST aliases (ANDS/BICS to ZERO), immediate or shifted, fuse with B.cond.
  Full 64-bit masks and signed branch displacements fit the original 16-byte
  rows. The first instruction publishes its original NZCV before the branch.
- Unsigned 8/32/64-bit offset loads fuse with CBZ/CBNZ of their destination.
  W/X branch width is independent of load width. A hit performs one TLB lookup
  and delayed destination write. Faults retain the load PC and old destination.
- Compatible same-base 64-bit LDP/LDP or STP/STP pairs use one complete resident
  span lookup. Address/writeback order and aliases match both original words,
  including a second store of the updated base and overlapping operands.
  First-load base clobbers are ineligible. The combined span is bounded to 64B;
  more separated operands, other widths and vector pairs retain original paths.
- Decoding joins only already reached neighbors in the same code page. No
  speculative fetch, extra guest read, executable allocation or second engine is
  added. Exact credit one executes the original first instruction. Pair2 misses
  and the exact cold drain execute the first pair alone, then rejoin its original
  second row; this also preserves second-word faults and self-modification.
  Cooperative positive credit retains the earlier bounded block policy.
- Tail dispatch now references the promoted immutable function table directly,
  removing the State table-pointer load. Handler addresses are never copied into
  a local stack array. Two fixed structure load/store tails avoid payload GPR
  pressure; no operand-register/addressing specialization product is added.
- Structure and pair hits use raw AArch64 vector bit moves between private RAM
  and CPU banks. These instructions change neither NZCV nor FPSR and add no
  hardware fence. The original provider/monitor admission is unchanged. A fresh
  raw register-bank borrow follows base writeback, so no derived bank pointer is
  reused across a mutable CPU access. Other architectures keep portable copies.

Pair2 cold flags share a byte, keeping its payload 24B; common cold pack/unpack
and pair/load executors are outlined. On Apple these choices reduced the initial
candidate .text by about 11KiB. Dynamic span subtraction uses wrapping arithmetic
under its private positive-length contract, removing an impossible panic edge.
Initial register-pressure spills were found by whole-body audits and corrected
before acceptance. No defensive hot page-identity queries, new locks, RMW counters
or barriers were added. Completion-hit counters exist only in unit-test builds.

## Correctness and platform validation

Apple/Linux each pass 81 interpreter units, two register-state cases, the public
reservation regression and two six-million-transition 256KiB-stack cases. New
matrices compare exact credits 1–16, 1024 and 2048 with the step oracle, cold and
warm rows, both flag settings and Memory/private View. A final test-only case
also follows tagged linked-list pointers through a base/destination alias and
cycles both admission flags through more keys than the page-cache associativity.
Seven fusion cases pass after that addition; the other 74 unchanged units and
production ELFs are reused. They cover all conditions,
32/64-bit shifts and masks, W/X load tests, SP/ZERO/SINK, pre/post writeback,
overlapping data, base aliases, active exclusive granules and cross-page errors.
Warmed pair stores replacing the next instruction refetch at its exact original
PC, after either first or second store. A last-page load does not prefetch its
unreached neighbor. Earlier live-EOF/COW coverage is reused: Memory implementation
and loan qualification are unchanged.

JIT differential passes are Apple 154 / Linux 159. Final interpreter/JIT strict
all-target Clippy, iOS/Android checks, iPad FFI, flag serialization and execution
boundaries pass. Private cold-layout/transfer follow-ups do not change Cpu's ABI
or JIT code; those earlier JIT passes are reused rather than rerunning unrelated
CPU categories.

Final complete-body audits cover 32 fixed memory and 77 other fast/helper tails
across Memory/View. Each provider has at most 55 distinct audited bodies, under
20KiB. New fused and structure families have no stack access or ordinary calls.
Existing extended compare/LUT tags 26/27 retain their documented framed helpers;
checked/decode/miss functions may use bounded frames.

Memory revision publication remains the Phase 1 slice-loan contract: fast private
writes coalesce page/serial revision updates. This is not claimed to be per-write
revision-bit equivalence with a reference interpreter that never borrows pages.
Architectural state, explicit atomics, faults and instruction identity retain the
original guarantees.

## Measurement

Four alternating process cycles compare this phase with Phase 3. Linux uses
virtual CPU 2; the extended SMP cohort uses CPUs 2–5. Native processes bracket
micro/gzip runs. All builders/tests were stopped; Linux micro, gzip, applications,
SMP and Apple micro run sequentially on the shared physical Mac. Physical core,
frequency and unrelated host activity remain uncontrolled.

| Workload / mode | Linux speedup | Apple speedup |
|---|---:|---:|
| integer-33 / serial | 1.101x | 1.124x |
| memory-hot / serial | 1.016x | 0.986x |
| memory-two-blocks / serial | 1.008x | 0.983x |
| memory-stream-512k / serial | 0.974x | 0.998x |
| integer-33 / private | 1.106x | 1.112x |
| memory-hot / private | 0.982x | 0.993x |
| memory-two-blocks / private | 0.987x | 1.001x |
| memory-stream-512k / private | 0.945x | 0.993x |
| integer-33 / guarded | 1.105x | 1.117x |
| memory-hot / guarded | 1.000x | 0.984x |
| memory-two-blocks / guarded | 0.974x | 1.067x |
| memory-stream-512k / guarded | 0.981x | 0.989x |
| integer-33 / readonly | 1.110x | 1.116x |
| memory-hot / readonly | 0.991x | 0.999x |
| memory-two-blocks / readonly | 1.012x | 1.011x |
| memory-stream-512k / readonly | 0.967x | 1.005x |

Integer gains of 10–12% recover most of the previous round's regression.
The direct constant table removes the extra dependent pointer load observed in
Phase 3; code layout and fusion also change, so this is not an isolated causal
measurement. Memory cells show small gains/regressions rather than a broad
throughput improvement. The full 5–8x-native memory goal remains unmet.

| Gzip input | Native ms | Phase 3 ms | Phase 4 ms | Speedup | Candidate/native |
|---:|---:|---:|---:|---:|---:|
| 919304 | 35.834 | 381.479 | 377.261 | 1.011x | 10.528x |
| 3677216 | 138.295 | 1516.455 | 1509.462 | 1.005x | 10.915x |

All gzip lengths/hashes match. Each lane retains twelve post-startup samples per
input. These are Linux-hosted product interpreter runs, not physical devices.

## Full application comparison against Phase 3

| Workload | Phase 3 seconds | Phase 4 seconds | Speedup |
|---|---:|---:|---:|
| coremark | 15.355000 | 15.135500 | 1.015x |
| cpu-memory | 0.162773 | 0.165222 | 0.985x |
| vim-default | 1.599787 | 1.589111 | 1.007x |
| python-imports | 4.488317 | 4.558591 | 0.985x |
| gcc-build-run | 4.920348 | 4.910947 | 1.002x |
| smp-work | 0.752044 | 0.755369 | 0.996x |

CoreMark uses fixed unmodified upstream `1f483d5b8316753a742cbf5590caf5bd0a4e4777`,
stock Alpine GCC 14.2.0 and -O2. Its 37,000 iterations run over 14 seconds in
every formal lane with official CRC validation. The separate 1000-iteration pilot
reports the expected insufficient-duration error and is not a scored pass.
Fixed assembly retired counts match. Vim starts with its default signed package,
terminal probes answered normally; Python/GCC outputs match. The 60M-iteration
per-thread SMP result uses the original C/atomic-assembly fixture and matches
QEMU's output. Its initial 3M diagnostic is retained separately.

Official signed Alpine packages and CoreMark were prepared in a disposable RAM
rootfs, then imported into an independent disk store via the existing generic
rootfs importer. The normal CLI accepts only its pinned minirootfs and correctly
rejected the larger archive; a temporary helper uses the original import API.
Shared-mount symlink restrictions were bypassed by the temporary RAM mount,
which is removed on exit. No user environment/store or Vim configuration changes.

The benchmark harness now records null quota plus /proc/self/cgroup when the VM
has no cgroup v2 cpu.max mount; it does not pretend an unavailable quota was
measured. These metadata/setup fixes do not trigger new CPU/GPU correctness runs.

Exact benchmark .text grows 28,032B Apple / 39,968B Linux in this round.
Cumulative growth versus the same-feature pre-plan baseline is 85,672B / 93,648B:
the full 64KiB executable-growth target fails despite cold-layout/code-sharing
reductions. Hot bodies stay below 20KiB per provider; cold codecs/exact executors
and new canonical miss routes account for additional executable code.

## Overall interpreter acceptance

The fresh four-cycle cohort compares pre-interpreter Runtime `cc7a3203` directly
with this final production implementation. The legacy runner uses matching root
`ce6d6249`; its CLI/core/CPU adapter production source is unchanged through the
current root snapshot, and both runners use the same frozen CLI-common checkout.
The old gzip binary matches the Phase 1 receipt SHA-256 exactly. Native micro
and gzip processes bracket their cohorts; no historical ratios are multiplied.

| Workload | Pre-plan seconds | Final seconds | Speedup |
|---|---:|---:|---:|
| coremark | 36.748500 | 15.268500 | 2.407x |
| cpu-memory | 1.219961 | 0.166022 | 7.348x |
| vim-default | 1.912709 | 1.584768 | 1.207x |
| python-imports | 5.443934 | 4.596373 | 1.184x |
| gcc-build-run | 5.244158 | 4.877527 | 1.075x |
| smp-work | 0.990873 | 0.814259 | 1.217x |

| Gzip input | Native ms | Pre-plan ms | Final ms | Speedup | Candidate/native |
|---:|---:|---:|---:|---:|---:|
| 919304 | 34.906 | 1334.547 | 374.764 | 3.561x | 10.736x |
| 3677216 | 133.774 | 5327.666 | 1493.274 | 3.568x | 11.163x |

Every formal CoreMark lane validates and exceeds ten seconds. Fixed assembly
instruction counts, Python/GCC/SMP output and gzip hashes match. End-to-end app
timings include their original startup, loader, filesystem and exit costs; a
large private-memory micro gain is not claimed as an equivalent whole-app gain.
The full 5–8x-native memory and cumulative 64KiB text aims remain unmet. The
round delivers the planned static-handler families and three fusion classes under
the owner's best-effort policy; those numeric misses remain recorded.

| Overall workload / mode | Linux speedup | Apple speedup |
|---|---:|---:|
| integer-33 / serial | 1.456x | 1.456x |
| memory-hot / serial | 2.857x | 4.851x |
| memory-two-blocks / serial | 2.937x | 6.773x |
| memory-stream-512k / serial | 2.805x | 2.548x |
| integer-33 / private | 1.466x | 1.538x |
| memory-hot / private | 3.898x | 6.113x |
| memory-two-blocks / private | 3.883x | 7.190x |
| memory-stream-512k / private | 3.904x | 3.697x |
| integer-33 / guarded | 1.469x | 1.579x |
| memory-hot / guarded | 1.021x | 0.997x |
| memory-two-blocks / guarded | 1.041x | 1.000x |
| memory-stream-512k / guarded | 1.028x | 0.960x |
| integer-33 / readonly | 1.468x | 1.559x |
| memory-hot / readonly | 0.961x | 0.939x |
| memory-two-blocks / readonly | 0.975x | 1.002x |
| memory-stream-512k / readonly | 0.959x | 0.915x |

The historical `readonly` label is a writable two-View workload, not immutable
ROM. Its checked/shared paths regress about 2–9% in several cells; those costs
remain open rather than disabling new families. The cohort does not isolate
dispatch, canonical helper/code-layout and provider costs as separate causes.

Native hot-cell samples are bimodal on both hosts (roughly 55us and 191–206us).
Linux's native before/after process medians are 54,833ns / 191,459ns; Apple's are
202,083ns / 191,541ns. A single 7x Apple hot-cell ratio is not overall acceptance.
Private two-block/stream final/native ratios remain about 45x / 24–26x on both
hosts. All samples and native brackets are retained without removing slow/fast
clusters or claiming a physical-frequency explanation.

[Raw receipt manifest](receipts/interpreter-fusion-20261130/manifest.json) records
matched binaries/inputs, source hashes, scripts, full-body audits and checks.
Local ELFs remain frozen in the measurement directories; none are committed.
