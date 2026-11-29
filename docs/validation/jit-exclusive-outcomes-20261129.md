# Native STXR differential outcomes — 2026-11-29

The Linux software CPU job compared one native STXR attempt with an interpreter
attempt and required both status registers to be identical. A native status of
1 and reference status of 0 is permitted when the host loses its local exclusive
monitor, including a context switch between the short native LDXR/STXR pair.
The original failure included `[c85f7c40, d503271f, c8017c40, d4000001]`, budget
64, in a worker View. See the [original Linux failure](https://github.com/project-trames/trames-android/actions/runs/46188850393/job/141114806403).

Arm describes the monitor reset and failed store on context-switch return in
section 3.2.4 of [Implementation Software Synchronization Primitives in A64](https://documentation-service.arm.com/static/68c223238a337a2bc6645c0a).

The test now reuses the exclusive-category comparison helper: run the native
attempt, execute the reference prefix, then select the same permitted STXR
outcome in the reference. Both outcomes still compare every architectural bank,
PC, retired instructions, fault retirement and all 32 surrounding data bytes.
The ordinary memory/differential comparator remains strict. Production code,
guest instruction bytes and instruction generation are unchanged; no retry,
forced success, state model or execution-time check was added.

The HINT matrix covers all 128 immediates, budgets 1 and 64, and serial, guarded
worker and private-epoch memory. It also changes the value before STXR so a
reported failure cannot conceal a write, and inserts CLREX to require a failed
store deterministically. A separate test checks the original guest reservation
token and complete state across the LDXR/HINT slice boundary, independently of
host monitor loss. Every native case requires zero interpreter fallback.

The Linux full JIT suite passes: 53 unit tests and 158 differential tests, with
3 expected ignored unit tests. Apple passes all 153 differential tests; native
execution remains compile-time disabled there. The original failing test also
passes 12 repeated invocations across 4 concurrent Linux processes. A separate
cross-slice test had the same strict-success assumption; its revised reservation
and status-dependent byte assertions were rebuilt and passed on both platforms
after those full suites. Scoped system/exclusive tests, strict Linux all-target
JIT Clippy and workspace formatting pass. Source and validation-log hashes are
frozen in the [receipt](jit-exclusive-outcomes-20261129.json).

Reproduce the affected tests on AArch64 Linux:

```sh
cargo test --locked -p trames-jit --features native-aarch64 \
  --test differential system_encoding_category
cargo test --locked -p trames-jit --features native-aarch64 \
  --test differential exclusive_category
cargo clippy --locked -p trames-jit --features native-aarch64 \
  --all-targets -- -D warnings
```

The Android application continues using the same installed 0.2.2 production
code for the separate full Geekbench attempt. This test correction is not a
Geekbench performance improvement or evidence of a completed score.
