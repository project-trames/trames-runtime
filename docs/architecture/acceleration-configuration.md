# Acceleration configuration after engineering6B

CPU options stay in environment `[flags]`: JIT/interpreter code shape, data TLB,
scheduling and native_stub_fusion. Native timing, CPU statistics/encoding audits,
Vulkan trace and driver-library selection remain diagnostics. No new per-store
configuration lookup, observer counter, fence or service thread was added.

## Current subsystem controls

| Host process option | Default | Disabled behavior |
| --- | --- | --- |
| TRAMES_MEMORY_FAST_PATHS | on | stable read-pointer/stripe admission and anonymous/direct export accelerators off |
| TRAMES_VULKAN_FAST_PATHS | on | previous tree/sparse/scan/byte/sync policies together |
| TRAMES_VFS_FAST_PATHS | on | existing hostfs/read-reply acceleration off |

Set0/false/off before process startup, restart to change. These values are cached
on first use; they are process-wide, **not** new per-VM `[flags]` entries. The
manifest remains strict about unknown fields. No process-global environment
mutation is used to fake independent per-VM configuration. Per-VM memory/Vulkan/
VFS rollback plumbing is not implemented in this round; existing core CPU manifest
flags are unchanged. This is a configuration scope limitation, not a hot-path
polling mechanism.

Vulkan off includes disabling optional dedicated shared imports, as the old
DEDICATED_IMPORTS control did: an explicit MAP_SHARED request can be declined;
generic native allocations still use their original path. It is not a promise
that every optional acceleration capability remains available when disabled.
Memory off keeps stable2048 software View rows, recycling, lazy anonymous version
updates and idempotent publication enabled; it does not recreate every historical
implementation. Their original backing/code/monitor/ownership tests remain.
VFS off **never restores per-operation fsync or StrictPerOp**. Guest explicit
sync/O_SYNC/O_DSYNC, threshold checkpoints and orderly close stay real boundaries.

## Removed immediately; no aliases

- TRAMES_MEMORY_ANONYMOUS_WINDOWS
- TRAMES_MEMORY_DIRECT_EXPORTS
- TRAMES_MEMORY_VIEW_TLB_SLOTS
- TRAMES_MEMORY_TLB_REUSE
- TRAMES_MEMORY_IDEMPOTENT_EXPORTS
- TRAMES_MEMORY_LAZY_VERSIONS
- TRAMES_VULKAN_QUIET_UNLOCK
- TRAMES_VULKAN_PRIVATE_FENCES
- TRAMES_VULKAN_SUBMISSION_SUMMARIES
- TRAMES_VULKAN_POOL_INDEX
- TRAMES_VULKAN_DEDICATED_IMPORTS
- TRAMES_VULKAN_COHERENT_WORDS
- TRAMES_VULKAN_COHERENT_PAGE_SKIP
- TRAMES_VULKAN_OBJECT_TABLE
- TRAMES_VULKAN_DESCRIPTOR_SLOTS
- TRAMES_VULKAN_RETAIN_INDEX
- TRAMES_VULKAN_DESCRIPTOR_BATCH_DRIVER

Old names have no effect. Remove them from launch configuration; use the relevant
coarse option for remaining runtime selection. Fine memory policies now have no
runtime-off alternative; complete rollback uses paired Runtime/product pins.
No silent aliases or new25-entry configuration object substitutes for removed
variables. Three Snapshot bool fields and their hot branches are deleted.
Coherent word/page-skip choices share the coarse setting but internal explicit
strategy values remain useful to byte-reference tests/benchmarks.

## Historical receipts and rollback

Earlier phase documents preserve exact historical flags, samples and attempts at
their recorded commits. They are evidence, not current launch instructions.
Current setup documentation links here. Paired Runtime pins in all four product
repos are the complete source rollback boundary. Never combine older Runtime
readers with the new logical WAL writer; storage rollback preserves new readers
and deferred ordinary durability, as documented in VFS phase1.

[This phase's measurements and verification](../validation/engineering-6b-20261130.md).
