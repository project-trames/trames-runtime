# Native GPR chains, operand cache and packed code — 2026-11-29

The owner's memory acceptance budget is **native elapsed time × 1.30**.
**The overall target remains open.** Eligible affine loops and the general block
path are reported separately; a hardware LDR/STR does not establish low total
execution overhead. The baseline is the published affine-loop JIT artifact from
[the preceding checkpoint](jit-affine-loops-20261129.md), Runtime `5dfcf13c` /
Android `1d099a0`; the receipt fixes exact source and binary hashes.

## Implementation and ownership

- Hardware-mode guarded integer and memory blocks share one outer AAPCS64
  frame. Their scalar/SVC fast entries remain independent. Typed FP scopes and
  software-mode smaller scalar frames retain their original boundaries.
- Target-owned shape entries clear the affine descriptor and update its
  direction/width before native continuation. Scalar predecessors may carry an
  unknown earlier descriptor and therefore use the target's reset entry.
  Page-cache rows retain separate R/W rights. No store right is inferred from
  a load, and every incoming block resets its own invariant-address proof.
- A target publishes its reset entry once while cached. Repeated changes of
  a conditional predecessor reuse it; the regression test alternates targets
  without any further executable publication. Eviction revokes incoming body
  and reset links before RX ownership ends; generation handles reject reused
  slots. No borrowed data pointer is kept in a cached code object.
- Native links can cross code pages when both canonical full blocks have the
  same checked whole-mm instruction identity and epoch mask. CpuMemory's
  existing epoch capability covers all possible in-borrow identity changes.
  Entry guards and helper identity exits therefore apply across pages; page
  tokens remain a cold recompilation optimization. Tests retain exact budgets,
  target replacement, execution-permission faults and canonical code stores.
- The folded operand cache grows from 64 to 512 rows (16 KiB of rows per frame).
  The same EOR/UBFX probe uses a wider constant index: no extra hot instruction
  or permission check. Unstable Memory clears only its sole previous export
  before reborrow; stable exclusive helpers still clear every old loan.
- Guest-readable RX data may supply a read-only protected alias. Executable
  pages never supply write or exclusive aliases, including RWX pages. Backing,
  residency, private ownership and complete host-granule constraints remain.
  A read-code/write-code regression confirms the old compiled target is revoked
  before the modified instruction runs. Guest executable bytes are never
  changed by translation.
- Small main blocks and reset entries now share cache-private executable pages,
  aligned to 64 bytes. Large fragments keep dedicated mappings. Published words
  and function addresses remain fixed; append touches only unpublished tail
  bytes during a quiescent RX→RW→RX interval. Each cache has a separate arena,
  including reentrant independent engines; standalone leaf helpers remain
  separate. Rc ownership and the cache's exclusive borrow enforce lifetime and
  quiescence without adding an entry check, service thread, lock or barrier.
  The worst-case small-fragment mapping bound is unchanged. Tokens retire before
  the last page owner, and weak cursors do not retain evicted mappings.

A failed append restores RX before allocating a fresh page. The allocator stops
if a previously published page cannot regain RX even after restoration retry;
it never returns executable handles backed by NX/RW storage. Failure injection
checks restoration and continued execution of old fragments. No guest callback
or allocation occurs in the writable interval. This condition is confined to
native cache publication and does not change guest memory permissions.

## Validation

Final Linux release tests pass **78 unit + 158 differential** cases; four
existing/manual diagnostics remain deliberately ignored. New coverage includes
mixed widths/directions, all short slice boundaries, exact faults and host
register canaries, eviction/reuse, cached shape reuse, cross-page code mutation,
RX table loads, packed ownership/word identity/RX permissions and restoration
failure. The real Android Core CPU startup probe passes.

The native executable-data export test passes on Linux with 4 KiB host pages
and on this Mac with 16 KiB host pages. Strict all-target Clippy passes for JIT
and Memory on Apple/Linux; Android AArch64 all-target cross-check passes. The
changed cross-page differential test also passes with Apple's interpreter-only
selection; the prior unchanged Apple differential checks are reused. Dependency
isolation and execution-boundary checks pass. The JIT/code allocator remain
compile-time opt-in and absent from interpreter/iPad graphs.

No phone was accessed, no emulator/VM was provisioned, no APK or score is claimed.
All runs use the existing ARM64 Linux VM on the Mac: 4 KiB pages, 6 vCPU/8 GiB,
virtual CPU 2. Physical-core placement and frequency are not pinned. These are
native Linux versus Linux-hosted JIT measurements on the same Mac, not Darwin
JIT execution or Android app-UID acceptance.

## Application and microbenchmark measurements

| Input | Native | Previous JIT | Final JIT | Final/native | Elapsed reduction |
| --- | ---: | ---: | ---: | ---: | ---: |
| 919,304 B | 35.745 ms | 623.463 ms | 512.831 ms | 14.347x | 17.74% |
| 3,677,216 B | 137.513 ms | 2346.988 ms | 1871.616 ms | 13.610x | 20.25% |

The final version reduces elapsed gzip time by about **18–20%**, but remains
**13.6–14.3x native**. This is a validated improvement, not fulfillment of the
1.30x goal. RX admission alone shows no substantial isolated application gain;
the final combined layout/path changes are measured against the old artifact.

| Private workload | Native | JIT | JIT/native |
| --- | ---: | ---: | ---: |
| integer-33 | 1750.229 µs | 1757.709 µs | 1.004x |
| memory-two-blocks | 14.333 µs | 14.417 µs | 1.006x |
| memory-stream-512k | 14.334 µs | 15.604 µs | 1.089x |
| memory-hot | 80.980 µs | 191.669 µs | 2.367x |

The repeated one-address case remains multimodal on this host; its ratio does
not establish compliance. Guarded/two-View writable cases also remain outside
the budget. The offline whole-matrix checker reports **NOT met** (exit 1).

The application timer covers fork/exec, compression, file I/O and wait. Fixture
creation and terminal polling are outside it. The same BusyBox ELF, musl loader,
static timer and exact input bytes run natively and through Android Core. Compute
thunks are disabled. Native before/after bracket the interleaved old/candidate
lanes; each lane takes four samples/case, discards its first, and the two old and
candidate lanes provide six timed samples each. Outputs, child status and hashes
are checked. The prior interpreter artifact is unchanged and is not retimed.

Microbenchmarks execute the same A64 fixture words on native/JIT, warm each cell
250 ms, take five samples, and alternate lane order for eight cycles. Ratios use
the median of eight process medians. Exact output/state/retirement is asserted;
the complete matrix's 1.30x check runs offline and adds no product checks.

## Diagnostic evidence and remaining work

A temporary compile-time-only instrumented build sampled the whole disposable
fixture, including shell/timer/gzip/hash commands. Timings from it are not used
for acceptance. Before the cache/RX changes, shared native frames reduced about
619 million C entries to 175 million without demonstrating a gzip speedup. This
rules out treating fewer entries alone as a performance result.

After 512-row/cross-page/RX admission, that diagnostic reports 1,374,146,451
successful memory instructions, 1,351,387,397 hardware accesses (**98.34%**),
106,605,766 memory-capable native entries and 1,068,498,242 blocks in those chains.
The entries/blocks diagnostics now include compatible scalar links. Only
74,643,029 accesses use the register-held affine/address route; most hardware
accesses still pay general lowering. Export counters record 22,759,399 attempts,
15,178,266 successes, 7,350,965 ownership/rights declines, 203,967 unavailable CPU
aliases and 26,201 residency/write-readiness declines. These are diagnostic
counts for the whole fixture, not precise time shares.

All temporary files were restored byte-for-byte. Restored source timestamps
were explicitly refreshed before the final pure-production builds so Cargo
could not reuse an instrumented dependency. Final binary hashes and compressed
check logs are frozen in the receipt. The final executable code packing was
measured separately without instrumentation.

The 1.30x goal remains open for general/indexed addressing, cross-block register
and flag traffic, single-target conditional edges, writable multi-View admission
and the unstable one-address host timing modes. There is no generic interpreter
fallback to remove as a substitute for this work. No extension shadow state,
ordinary-memory fence, global algorithm lock or guest-address rewrite is added.
