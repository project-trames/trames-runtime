# JIT versus native host execution — 2026-11-29

This measures the current Runtime against native execution, rather than against
an older JIT. Production code is unchanged from
`9c30800573ec96c605b7456e86622d7ca68738fa`. The new
[`host-cost` example](../../crates/trames-jit/examples/host-cost.rs) runs the same
A64 loop words directly, through JIT, or through the interpreter. It does not
modify guest executable bytes.

## Host and comparison boundary

The physical host is an Apple M6 / Mac18,5, 12 CPUs, 24 GiB, macOS 27.0.1
(26A434), with 16 KiB pages. The existing ARM64 Linux VM has 6 vCPUs, 8 GiB,
kernel 7.0.0-44-generic and 4 KiB pages. Linux runs are pinned to virtual CPU 2;
the underlying physical core and host frequency are not pinned. No new VM was
provisioned and the disconnected phone was not accessed.

Native JIT is currently compiled only on supported AArch64 Linux/Android, not
Darwin. Therefore Mac runs the direct native baseline; Linux runs a second
native baseline plus the actual JIT and interpreter. The example rejects `jit`
on unsupported hosts instead of silently measuring the interpreter. The Linux
native baseline controls for running on this same VM. Mac/VM differences include
CPU placement, scheduling and page sizes, and are not a measurement of pure
virtualization overhead. This is not an Android device or Geekbench score.

## Method and correctness

Four balanced orders place each lane in each position once: Mac native, VM
native, VM JIT and VM interpreter, 16 processes in total. Every workload/memory
mode warms for 250 ms, then records five samples. Tables use the median of four
process medians. All builds and other benchmark lanes finished before the final
cohort; normal Mac background applications remained running. A preliminary
cohort overlapped a compiler and is retained locally but is not used here.

Native inline assembly uses the original instruction words rather than a C/Rust
translation of the algorithm. A Mach-O/ELF symbol and byte audit finds each of
the four complete loop sequences exactly once in `host_cost::native_body` on
both platforms. The native function is 532 bytes on each. Setup, zeroing and
checksum verification are outside timing. Every software run verifies complete
data checksums, PC, final counter and exact retirement (body plus one terminal
SVC); every JIT run asserts zero generic interpreter fallback. Native returns to
Rust instead of executing that last SVC, so this is not a syscall benchmark.

The modes retain their existing benchmark meanings:

- `serial`: coordinator-owned Memory, no parallel View.
- `private`: one View in a private epoch, allowing the existing hardware aliases.
- `guarded`: a View without the private-epoch admission; original checked helpers.
- `readonly`: historical name for a two-View private epoch with a parked peer.
  The measured data is **writable**. It exercises this admission class, not
  read-only data and not simultaneous thread contention.

## Native versus private-path JIT

Times are microseconds for one complete loop, not nanoseconds per instruction.
Both slowdown columns use the same-VM native baseline.

| Workload | Mac native | VM native | VM JIT private | JIT/native | VM interpreter private | Interpreter/native |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Integer, 8,650,752 body instructions | 1812.833 | 1831.999 | 1869.583 | 1.021x | 8878.414 | 4.846x |
| Two memory blocks, 589,824 instructions | 15.542 | 14.396 | 170.979 | 11.877x | 2764.728 | 192.048x |
| 512 KiB stream, 327,680 instructions | 14.688 | 14.417 | 101.541 | 7.043x | 1440.562 | 99.921x |

Integer JIT modes are 1.010–1.026x same-VM native in this cohort. Pure arithmetic
is close to native here, within the limits of this host experiment. The VM-native
versus Mac-native ratios for these three loops are 1.011x, 0.926x and 0.982x;
the large memory JIT gaps are present against either baseline.

The repeated single-address loop is deliberately excluded from the stable
comparison table: raw native samples are strongly multimodal, approximately
57–268 µs across Mac and VM. Its process-median aggregates are 200.708 µs Mac,
66.438 µs VM and 314.853 µs private JIT. Reporting their quotient as a precise
memory-overhead estimate would be misleading. The cause of this native timing
variation has not been established. Its raw data is included in the receipt.

## Other memory paths

These are elapsed-time ratios to the same-VM native loop, using the same final
cohort. Perfect tiny native loops make these ratios especially large; they are
not general application slowdowns.

| Workload | JIT serial | JIT private | JIT guarded | JIT two-View `readonly` |
| --- | ---: | ---: | ---: | ---: |
| Two memory blocks | 13.140x | 11.877x | 383.469x | 454.484x |
| 512 KiB stream | 8.052x | 7.043x | 173.205x | 220.006x |

Guarded/two-View modes record zero inline hardware accesses and can still be
slower than the interpreter. Private/serial modes record nearly all operations
through existing inline hardware aliases. Zero generic interpreter fallback
does not mean zero Rust memory helpers or zero address/entry bookkeeping.
This experiment separates those costs but does not profile their exact shares
inside a real application. It makes no whole-program KVM comparison.

The separately recorded Android-core BusyBox gzip experiment runs the same
Linux ELF natively and through the actual product session/PTY boundary. It finds
roughly 15–17x JIT/native elapsed time, rather than the tiny-loop factors above.
Its owning source, raw transcripts and receipt are in trames-android's
`docs/validation/jit-host-cost-20261129.md`.

## Reproduction and checks

Build this example in release mode on the two hosts using the locked workspace:

```sh
cargo build --release --locked -p trames-jit --features native-aarch64 --example host-cost
target/release/examples/host-cost native
```

On AArch64 Linux, run each of the following sequentially, alternating their order
with the Mac native command across four cycles. Do not compile concurrently.

```sh
taskset -c 2 target/release/examples/host-cost native
taskset -c 2 target/release/examples/host-cost jit
taskset -c 2 target/release/examples/host-cost interpreter
```

Apple and AArch64 Linux release builds and strict example Clippy pass; workspace
formatting passes. The Apple negative guard exits 2 before any measurement.
Dependency/notice and compile-time interpreter/JIT isolation checks pass. No
production engine source or dependencies changed, so the preceding 61 Linux JIT
unit + 158 differential and 153 Apple differential results are reused rather
than rerunning unrelated CPU/network/graphics acceptance.

Raw samples, aggregates, byte-audit output, machine conditions, source/binary
hashes and compressed check logs are in the [receipt directory](jit-host-cost-20261129/).
