# Native prefix terminal and RET identity

Linux native JIT cold admission recognizes MOVZ x16 low / MOVK x16 #1 LSL16 /
MOVZ x17 / HLT #transport in one reached16B guest-page window. Credit must cover
all four words, while terminal retires only the three MOVs; HLT remains pending
for Registry authorization/effects and worker retirement. Short credit retains
original exact execution. No RET lookahead: a boundary RET may be unmapped and
must not fault before reached execution. Existing Registry validates the full
five-word transport before any native operation. A compiled terminal stores only
module/function metadata and uses existing code identity invalidation. Changing
the core native_stub_fusion option clears incompatible compiled nodes.

Interpreter native_return caches only reached executable RET PC and the complete
provider instruction_identity tuple, the same code-epoch contract used by decoded
pages. Zero credit executes nothing. It always reads current x30. Warm permission
revocation, code patch including W+X, mm changes and flag disable invalidate or
bypass cached validation. There is no data pointer/borrow inside this cache.

The 2026-12-01 continuation keeps the engine entry and qualified cached rows
across audited read-only native calls. Mutating/unknown effects invalidate data
rows before Registry/Vulkan effects. Vulkan op79 writes guest output and therefore
uses that boundary. Pending work retains exactly-once asynchronous resumption.
See [the current effect/FP/ownership contract](shared-raw-tokens-continuation.md).
The JIT still uses its existing generated-code/Rust bridge and validates Registry
transport; there is no all-machine-code tail trampoline.

[Historical prefix measurements](../validation/thunk-55c-20261130.md) and
[current continuation evidence and rollback](../validation/four-gaps-20261201.md).
