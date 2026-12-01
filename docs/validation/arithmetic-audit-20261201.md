# Explicit arithmetic boundaries before release profile change

[Owning range/charge/length proof](../architecture/release-arithmetic-audit.md).
Journal derived length/reference changes now use checked errors within the original
undo transaction; WAL end checked before any write. Native/local residency totals
saturate rather than wrap. Vulkan descriptor output size is checked, epoll data
addresses normalized once. No ordinary-write counter/RMW/fence or global lock.

Apple/Linux affected-crate release checks and4 journal cases pass, including
injected near-usize::MAX length/reference rollback. This commit retains global
overflow checks; matched profile-only switch and broader functional/performance
checks follow. Unchanged product interfaces have no new platform dependency;
previous product/iOS checks are reused for this prerequisite hardening only.
[Raw checks](arithmetic-audit-20261201/checks.json).
