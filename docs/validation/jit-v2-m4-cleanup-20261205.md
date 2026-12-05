# JIT v2 M4: retired compiler cleanup

2026-12-05. Parent Runtime: `8906cbde`; parent product: `f96196b2`.

The owner requested the M4 cleanup ahead of the remaining device acceptance.
This checkpoint removes the old implementation and makes v2 the only JIT source
in the Runtime workspace. **Android product migration/device smoke and the
remaining M2/M3 gates are still pending.** The current iPad product continues to
compose the interpreter and does not acquire a JIT dependency.

## Removed and updated

- Removed the entire `crates/trames-jit` package: **63 tracked files, 50,873
  lines** at the parent commit, including its examples, tests, code arena,
  register mapping, region/span compiler and shared-batch implementation.
- Removed its workspace and lockfile entries, twelve old `audit-jit-*` scripts,
  and the old execution-IR and host-cost checkers. Their exact source remains in
  Git at the parent commit alongside the historical validation records.
- Removed the unused `ExecutionOptions` fields `cooperative`, `regions`,
  `memory_groups`, `loop_alignment`, `index_spans`, `shared_memory` and
  `shared_batches`, and their `jit_*` manifest keys. Updated the shared native
  continuation test helper. Interpreter options, native stub fusion and optional
  statistics remain. Manifests must delete the retired keys before upgrading;
  the existing strict schema rejects them. Tests check rejection and roundtrip.
- Migrated the standalone `benchmarks/native-route` dependency and lockfile to
  v2. Its exact-budget measurements remain precise interpreter execution and
  are labelled `jit-v2-precise`; they do not claim generated-code performance.
- Updated AArch64 CI to run v2 Clippy and serialized native tests, and record the
  existing v2 scalar/memory benchmark results. The CI smoke requires no four-CPU
  affinity allocation; four-worker performance measurements retain their own
  documented runner.
- Updated the product's generated QA runner to compose `trames_jit_v2::Cpu` and
  removed its old flag-ablation machinery and old host-feature API dependency.
  Python compilation and every source replacement anchor were verified against
  the actual CLI. The full release QA harness was not rebuilt in this cleanup.
- Replaced the current software-execution architecture overview, updated README
  and execution-backend links, marked four old compiler designs as archived, and
  documented removed configuration keys. Historical reports retain original
  measurements and source references.
- The boundary checker now rejects a reintroduced old package or directory in
  addition to checking the existing interpreter/product isolation rules.

## Verification

- Matching-ISA AArch64 Linux: v2 **30 unit + 35 differential tests passed**.
- Apple host: v2 **28 adapter differential tests passed**.
- `trames-distro` configuration/package library suite: **59 tests passed** on
  Apple and Linux, including removed-key rejection and remaining-flag roundtrip.
- Clippy for v2, engine and distro, all targets, native feature, `--no-deps -D
  warnings`, on Apple and Linux; Android and iOS v2 target checks.
- Shared interpreter native-continuation regression and iPad `trames-core` build.
- Formatting, runtime/product execution boundaries, third-party notices, QA
  Python/anchor checks, and execution of the new CI benchmark commands.

Deleting the lockfile's old package changed the existing guest CLI source hash.
The first distro builds correctly rejected the old artifact; the standard
`build-guest-cli.py` refreshed the static artifact before tests were rerun.
No guest CLI source or guest payload format changed.

Android remains on its existing paired Runtime revision until its separate
product migration. Updating it to this Runtime requires changing its dependency
to `trames-jit-v2`, replacing old diagnostic/host-feature APIs and removing
retired configuration fields. There is no compatibility crate retaining the
old compiler. Source rollback uses the previous paired Runtime/product commits.

## Subsequent physical-device evidence

The focused 4 KiB moto X40 checkpoint now passes native tests and an isolated
non-debuggable App-UID Session/gzip smoke. See [physical Android validation](jit-v2-android-device-20261205.md)
for exact scope, source composition and outstanding gates. Earlier statements
about unavailable devices describe this report's original checkpoint.
