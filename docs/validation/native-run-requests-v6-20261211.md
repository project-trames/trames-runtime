# v6 Stage 4A preparation: one native run-admission protocol

2026-12-11. The proven WHPX single-byte request/run-admission implementation now
lives in `trames-execution::run_request` (`no_std`). WHPX reexports it instead
of maintaining a private copy; HVF can reuse it for the upcoming shared-TTBR0
flush handshake. HVF has not yet opted into concurrent hardware mapping edits.

The original production operation tokens are identical after normalizing only
`std`/`core`, visibility and whitespace. Scheduler reasons retain Relaxed
ordering. The TLB bit alone publishes PTE changes with Release and consumes
with Acquire. Either an earlier request blocks native entry, or it observes
RUNNING and kicks the already admitted CPU. The original guard clears RUNNING
without consuming pending requests. No new thread, fence on guest access,
clock sampling or register operation was added.

Validation:

- Apple execution crate: **17 passed**, plus 2 compile-fail doc tests.
- Linux native execution crate: **17 passed**.
- Windows execution crate: **17 passed**, plus 2 compile-fail doc tests.
- Three original request tests moved with the implementation. Two new tests
  cover stopped-TLB admission and preservation of an independent memory request
  when a TLB completion is consumed.
- Strict Apple execution and Windows WHPX Clippy pass (`--no-deps`, all targets,
  `-D warnings`).
- Windows WHPX **88 passed / 9 ignored**, profiling OFF and ON. The former 91
  count included the three request tests now run in the common execution crate.
- Native stress: 20 threads, 4000 faults, 17 GPR/YMM canary groups, PASS; heavy
  mm resumes0, withdrawals16000, shootdowns8314, assignments13994, syscalls22042.
  Test executable SHA256:
  `230e603698edd4fcc1cad97676104bcf23148d40adff9491753ebc714b770deb`.
- A final rustfmt change only reorders the same five names in WHPX's one-line
  reexport; its separate final build check passes. The evidence distinguishes
  functional-validation source hashes from this formatting-only source.
- The first Windows execution-test invocation selected the product workspace,
  which cannot test a dependency with dev-dependencies. Selecting its owning
  `runtime/Cargo.toml` fixes the command; no source workaround was used.

The installed Dev remains the measured Stage4B binary
`01ff14515e3088a1d26fcc8e80d66ad19f5051fed43baecf0272387d8229c047`, all guests
stopped. This namespace-only reuse does not trigger another full Geekbench or
Firefox run. Stage4B's recorded performance failures remain; this preparation
makes no new performance claim and does not complete Stage4A.

[Hashed evidence](native-run-requests-v6-20261211/evidence.sha256) contains exact
operation-equivalence proof, source archives, cross-host logs and native stress.
