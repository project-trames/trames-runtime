# Native links between compatible memory blocks — 2026-11-29

Warm helper-bearing blocks previously returned through Rust at every block edge.
Guarded/serial entries also repeatedly initialized their temporary memory frame;
serial entries discarded useful aliases at each return. Compatible GPR memory
blocks now jump through the existing native link cells, keeping one typed frame
and any valid page loans. Guest code and canonical bytes are unchanged.

Cold link admission keeps the existing same-page, generation, code identity,
canonical-target and exact-prefix rules. Helper ABI/FP shape must match. Hardware
alias frames also match affine direction and maximum width; guarded frames keep
the original per-operation helpers and may use different operand widths. Scalar,
FP/SIMD and other incompatible transitions retain their typed boundaries. There
is no new per-instruction policy, guest-text patch, CPU architecture state,
ordinary-memory fence, global lock or coordinator.

Incoming hardware edges reset only the preceding block's x22/x23 address proof;
a verified self-backedge retains its own proof. Removal revokes native incoming
memory edges before RX unmap, as it already did for scalar edges. A helper passes
its compile-time prefix on the existing slow call, so faults use the actual
block prefix rather than the entry block's length. That fault-only metadata
keeps heterogeneous chains precise and removes the old successful-return
estimate. See the [architecture contract](../architecture/software-execution.md).

## Correctness

AArch64 Linux passes **61 JIT unit tests and 158 differential tests**, with the
same 3 explicitly ignored large audits. All 8 new regressions also pass in the
optimized release/LTO configuration. They cover guarded/different-width helpers,
private page loans, incompatible frames, warm short budgets 1–20/64 with complete
state/byte comparisons, another block's live address proof, generation reuse,
heterogeneous fault prefixes and callee-saved registers/stack balance on normal,
budget and fault returns in both frame kinds. Apple passes all 153 differential
tests; native execution remains disabled there. Strict all-target JIT Clippy
passes on both platforms. iPad/default interpreter dependency graphs are unchanged.

Three recompiled negative controls reject removal of the incoming proof reset,
restoration of memory-edge eviction omission, and the old entry-length fault
estimate. Each fails an actual test assertion; final source was restored and
verified. Shared-source metadata was refreshed and its hash checked before each
control to avoid a cached Cargo artifact masquerading as a negative result.

## Matched host microbenchmark

Baseline is Runtime `d608ab26`; both versions use the same new `memory-blocks`
fixture, dependency lock, toolchain, release profile and guest words. The existing
ARM64 Linux VM uses 4 KiB pages and pinned virtual CPU 2. No new VM/distro was
provisioned. The final full Linux suite finished before measurement.

Eight balanced pair orders give each binary each position four times: 16
processes, each with four modes, one warm-up and five timed samples. Values are
the median of eight process medians. Each sample runs 65,536 iterations of two
unequal-length load/add/store blocks and verifies 589,825 retired instructions,
PC and both canonical words. Every process has zero interpreter fallback and
1,572,864 memory operations across six samples in each mode.

| Mode | Previous | Linked | Speedup |
| --- | ---: | ---: | ---: |
| serial | 18414.892 µs | 186.399 µs | 98.793x |
| guarded | 12897.225 µs | 4460.042 µs | 2.892x |
| private | 749.744 µs | 184.399 µs | 4.066x |
| readonly | 6737.399 µs | 6120.075 µs | 1.101x |

Across the six samples, native-machine entries fall from **786,438 to 19** and
786,419 blocks use native links in every mode. This is the existing entry counter,
not an estimate from static code size. Every entry-plus-linked-block total stays
786,438. Guarded and readonly modes retain **zero** inline hardware accesses and
the same original byte guards/helpers; their gains do not come from weakening
memory ownership. The readonly mode holds a second parked View and admits a
multi-View epoch while both data locations remain writable: it measures that
admission class, not simultaneous thread contention.

Private mode retains 1,572,850 inline/direct accesses in both versions. Serial
mode rises from zero to 1,572,838: this particular loop can keep its prepared
alias across native edges instead of losing it before the next block. Its large
ratio is specific to that old entry-churn behavior, not a general application
speedup. The readonly result is much smaller and still spends time in failed
alias probes/page exports and checked accesses. Working sets here are tiny;
thermal/device conditions, FP/SIMD transitions and real application behavior are
not represented. **None of these values is an Android Geekbench score or a KVM
comparison.**

Raw records, process ranges, source/binary/evidence hashes, negative results and
compressed logs are frozen in the [receipt directory](jit-memory-chain-20261129/).
Reproduce with `cargo run --release --locked -p trames-jit --features
native-aarch64 --example memory-blocks`. For the old lane, use the recorded base
with the same example copied in; save both executables, then run `cohort.py` next
to them on Linux. The controller expects names `memory-blocks-baseline` and
`memory-blocks-candidate` and fixed virtual CPU 2.

The Android 0.2.3 APK is cross-built/packaged separately. The owner disconnected
the phone after stopping the original attempt at Photo Library; no device update
or new Geekbench score is claimed. Frozen capability queries and checked writable
accesses in multi-View epochs remain subsequent measured optimization targets.
