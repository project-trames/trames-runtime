# Release overflow checks — profile-only comparison

Same hardened Runtime `54e45e117a53e13d665f17e413a943803b50520e`, same
harnesses, release thin LTO; only overflow-checks changes. The AndroidCore
real-app consumer inherits its root workspace profile, so that root was switched
as well. Frozen binaries precede the subsequent page-token/raw/continuation
changes. This result does not attribute those later changes to the profile.

Four alternating cohorts, 152 fresh processes, sequential Apple/Linux hosts on
the same physical machine, no builders/tests/guest work overlap. Linux CPU2 for
single-worker cells and 0–3 for B3/B4. Original B2/B3/B4 and separately admitted
B4, VFS metadata/create/stat/read, 7 CPU payloads x4 memory modes, actual
Linux native-JIT and interpreter gzip applications. All memory/VFS checksums,
CPU work counts and gzip output SHA256 match in every arm. No formal sample is
excluded. Gzip timer sample0 is the predefined warmup; retain all raw samples.
Process CPU/RSS and setup+teardown are separate wait4 fields, not micro timers.

| Host / workload | Median speedup (checks on / off) |
| --- | --- |
| apple / host-cost (28 cells) | 0.8773–1.2293x |
| apple / memory-hot-bench (7 cells) | 0.9008–1.1231x |
| apple / memory-ownership-bench (2 cells) | 0.9427–1.1404x |
| apple / vfs-hot-bench (7 cells) | 0.9234–0.9985x |
| linux / host-cost (56 cells) | 0.9286–1.1335x |
| linux / interpreter-app (2 cells) | 0.9905–1.0082x |
| linux / jit-app (2 cells) | 0.9971–1.0012x |
| linux / memory-hot-bench (7 cells) | 0.9589–1.0962x |
| linux / memory-ownership-bench (2 cells) | 1.0002–1.0519x |
| linux / vfs-hot-bench (7 cells) | 0.9790–1.0233x |

All cell medians, individual process medians and negative results are in `runs-summary.json.gz`. A range is not an end-to-end app score or a cumulative-round claim.

Cells below0.95x are retained:

- apple host-cost interpreter guarded/memory-stream-512k: 0.9325x.
- apple host-cost interpreter private/memory-hot: 0.9449x.
- apple host-cost interpreter private/memory-stream-512k: 0.9158x.
- apple host-cost interpreter private/memory-two-blocks: 0.8773x.
- apple host-cost interpreter private/pointer-windows: 0.8991x.
- apple memory-hot-bench b4 B4/2: 0.9008x.
- apple memory-ownership-bench b4 B4/4: 0.9427x.
- apple vfs-hot-bench m1 M1/1: 0.9234x.
- linux host-cost interpreter private/memory-stream-512k: 0.9286x.
- linux host-cost interpreter serial/pointer-windows: 0.9392x.
- linux host-cost jit guarded/memory-neutral: 0.9482x.

No cause is assigned to compiler/layout/scheduling from these timings alone.
Both positive and negative cells remain enabled; this is not a universal >=1x
or predicted-percentage pass. Compiled .text/__text and total file sizes are
recorded per artifact; these are not generated JIT RX cache measurements.

Apple/Linux release memory, interpreter, VFS, Linux syscall and Vulkan unit
suites pass. Linux native JIT157 units plus159 native differential cases pass.
Apple's first sandboxed socket run failed EPERM; the same release suite passes
with host-local sockets allowed. Raw failed attempt and permitted receipt are
retained. Actual driver and paired product checks are recorded with the final
four-feature receipt; do not count ignored tests as driver passes.

Arithmetic safety uses the preceding [owning-boundary audit](../architecture/release-arithmetic-audit.md), checked failures and rollback, not a keyword scan.
Rust indexing, permissions, explicit atomics and guest architectural wrapping
arithmetic remain. Rollback: set overflow-checks=true in Runtime and each product
workspace profile (including standalone native-route workspace), rebuild the
host binaries. It is a build-time profile, not a runtime environment flag.
