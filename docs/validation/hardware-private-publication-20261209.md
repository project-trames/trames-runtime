# Hardware private publication, 2026-12-09

Phase 3C of the Windows WHPX performance plan. `View::mark_hardware_private_writes`
first reads the existing atomic dirty bit with relaxed ordering and stores only
when it was false. The bit is monotonic during private execution; joined commits
clear it. Original View admission and joined ownership order the epochs. There
is no new fence, RMW, global lock, guest byte reference, or dirty-page scan.

Existing memory regression suites passed on Apple arm64 (366 passed, 3 ignored),
native Linux amd64 (353 passed, 3 ignored), and native Windows amd64 (318 passed,
3 ignored). The four integration binaries passed on each host (1/2/4/1 tests).
Apple product workspace check and Apple/Linux memory `native-code` library strict
clippy passed. Windows WHPX release passed 60 tests, 1 ignored, with profiling
both disabled and enabled; its strict clippy passed. Unchanged paging and
allocator results from the Phase 3B record are reused.

Validation command corrections: standalone memory clippy without `native-code`
reports existing unused raw ordered accessors; the production feature check
passes. Windows `cargo test -p trames-memory` also tries Unix-only examples using
`libc::sysconf`; `--lib --tests` correctly selects the applicable regressions.
Neither diagnostic required changes to the unrelated accessors or examples.

Windows publication profiling and application measurements accompany the paired
product pin in `trames-windows/docs/validation/windows-whpx-publication-20261209.md`.
This change alone does not establish the Firefox 3–5 second target.
