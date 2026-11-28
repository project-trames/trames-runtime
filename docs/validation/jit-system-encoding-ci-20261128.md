# System encoding integration format repair — 2026-11-28

Runtime `b627fdcd522a8de99ad556032ad3c0d5aa1b137c` and paired Android
`bb2d0120bab479113f35bc84a9a753c9365e2630` CI found one rustfmt module-order
difference in `crates/trames-accel/src/lib.rs`, inherited from the fast-forwarded
compression-stream change. The validated isolated CPU snapshot did not contain
that declaration; final merged-workspace formatting was missed.

The repair sorts only the `streams`/`strings` module declarations. Actual Runtime
and Android workspaces both pass `cargo fmt --all --check` afterward. Existing
CPU source/behavior and acceptance are unchanged and reused; no full CPU/product
suite is repeated for module ordering. Normal remote CI still verifies the
integrated workspace. Subsequent batches check the actual merged workspaces as
well as their source snapshots before publishing paired pins.

The subsequent full Ubuntu CI reached strict workspace Clippy and found an
unused Permissions import and unused test_guest_image helper on amd64. Their
only callers already require AArch64 Unix. The memory-encoding batch aligns the
import/helper cfg with those callers; Linux ARM64 and Apple scoped all-target
Clippy pass. This is a test-only compile gate, with no production runtime check.
Actual amd64 workspace verification remains a normal remote CI check; the
unavailable local C cross toolchain was not provisioned.
