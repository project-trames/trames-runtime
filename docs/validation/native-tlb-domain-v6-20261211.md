# v6 common native TLB domain and write publication

2026-12-11. The WHPX domain and writable-binding publisher now live in
`trames-memory::{TlbDomain, TlbInterrupt, HardwareWrites}`. WHPX delegates to
these implementations; the ARM backend can use the same request/acknowledgement
and publication contract without duplicating scheduling or memory policy.

The domain registers weak native CPU handles on mm switches. A TLB request
uses the existing common Requests byte: either it prevents stopped native entry,
or it cancels an admitted run. Acknowledgement follows real architectural
invalidation. Detached/expired handles cannot delay another mm. Wait predicates
and notifications share the original object mutex; local flush servicing and
native cancellation occur outside it. No coordinator/reclaimer thread or busy
polling was added. The publisher retains metadata only, keeps its private empty
fast path, and registers nonempty memberships before writable PTE publication.
Its internal indexes remain private; backends use read-only address enumeration.

Validation of the accepted source:

- Apple affected hardware-memory tests: **41 passed / 2 ignored** with
  `native-code`; Linux native: **42 passed / 2 ignored** without that feature.
  Both include four new domain tests and the moved publication-membership test.
- Strict Apple memory Clippy passes, all targets, `--no-deps`, `native-code`.
- Windows memory affected tests: **37 passed / 2 ignored**, using the existing
  supported feature set. The first command
  mistakenly enabled Unix native-code facilities and failed on pre-existing
  Windows NativeRange omissions; removing that unsupported test-only feature
  fixes the command. No unrelated platform API was added for this refactor.
- Windows WHPX: **87 passed / 9 ignored**, profiling OFF and ON. One publisher
  test moved to the common memory crate (previous WHPX total was 88).
- Strict Windows WHPX Clippy passes. Four existing assertions now use the
  publisher's read-only API with unchanged expectations. The Windows helper
  wrote that test file with CRLF; the published LF version is byte-identical
  after newline expansion. Production sources match exactly; both source hash
  sets and the formatting-only proof are retained in the evidence.
- Windows 20-core stress: **PASS**, 4000 faults, 17 GPR/YMM canary groups;
  heavy mm resumes **0**, withdrawals **16000**, shootdowns **8239**,
  assignments **14199**, syscalls **22042**, 1.47 seconds in the native test.
  Executable SHA256:
  `6a128fb9cdc865264ee33dca330f49e5a094a0218fe97c7abcd3ed34ea83def5`.

Installed Windows Dev is still the measured Stage4B executable
`01ff14515e3088a1d26fcc8e80d66ad19f5051fed43baecf0272387d8229c047`.
No full Geekbench/Firefox rerun is required for this protocol relocation.
Stage4B performance failures and outstanding Stage4A native/performance work
remain explicitly open. This commit makes no performance improvement claim.

[Hashed evidence](native-tlb-domain-v6-20261211/evidence.sha256) includes source
archives, common cross-host tests, Windows native tests and 20-core stress.
