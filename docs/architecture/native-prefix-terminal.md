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

The current CPU Session::Borrow ends and invalidates data rows before external
Registry/Vulkan effects. No function-name based whitelist bypasses this boundary.
Vulkan op79 is a concrete guest-memory write. A future no-exit trampoline needs
explicit provider/FP scope and effect ownership before retaining DataTlb/BiasTlb/
Span loans or returning directly through IBTC. Removing validation merely because
a function is called query/strlen/memcmp would not establish this contract.
No new policy/lock/thread/barrier compensates for a missing proof.

[Measurements, limitations and rollback](../validation/thunk-55c-20261130.md).
